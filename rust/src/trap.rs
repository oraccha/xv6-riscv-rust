//! Traps: system calls, interrupts and exceptions, from user space and
//! from the kernel, and the clock tick counter.
//!
//! Rust port of kernel/trap.c. The C version's `ticks` and `tickslock`
//! become a single SpinLock<u32>, TICKS.

use core::ffi::c_void;
use core::ptr::addr_of_mut;

use crate::ffi::{self, kpanic};
use crate::param::{PGSIZE, TRAMPOLINE};
use crate::plic::{plic_claim, plic_complete};
use crate::proc::{kexit, setkilled, yield_};
use crate::riscv::{
    SSTATUS_SPIE, SSTATUS_SPP, intr_get, intr_off, intr_on, make_satp, r_satp, r_scause, r_sepc, r_sstatus, r_stval,
    r_time, r_tp, w_sepc, w_sstatus, w_stimecmp, w_stvec,
};
use crate::spinlock::SpinLock;
use crate::syscall::syscall;
use crate::uart::uartintr;
use crate::virtio_disk::virtio_disk_intr;
use crate::vm::vmfault;

// Device interrupt numbers (memlayout.h)
const UART0_IRQ: i32 = 10;
const VIRTIO0_IRQ: i32 = 1;

// scause values
const SCAUSE_ECALL_FROM_U: u64 = 8; // environment call (system call) from user mode
const SCAUSE_LOAD_PAGE_FAULT: u64 = 13;
const SCAUSE_STORE_PAGE_FAULT: u64 = 15;
const SCAUSE_S_EXTERNAL: u64 = 0x8000_0000_0000_0009; // supervisor external interrupt, via PLIC
const SCAUSE_S_TIMER: u64 = 0x8000_0000_0000_0005; // supervisor timer interrupt

/// Clock ticks since boot. Processes in pause() sleep on the counter's
/// address and are woken at every tick.
pub static TICKS: SpinLock<u32> = SpinLock::new(c"time", 0);

pub fn ticks_chan(ticks: &u32) -> *mut c_void {
    ticks as *const u32 as *mut c_void
}

unsafe extern "C" {
    // in kernelvec.S, calls kerneltrap().
    fn kernelvec();
    // trampoline.S
    static mut uservec: [u8; 0];
}

#[unsafe(no_mangle)]
pub extern "C" fn trapinit() {
    // TICKS is initialized statically.
}

// set up to take exceptions and traps while in the kernel.
#[unsafe(no_mangle)]
pub extern "C" fn trapinithart() {
    w_stvec(kernelvec as *const () as u64);
}

/// Which kind of device interrupt devintr() handled.
#[derive(PartialEq, Eq)]
enum Intr {
    Timer,
    Device,
}

//
// handle an interrupt, exception, or system call from user space.
// called from, and returns to, trampoline.S
// return value is user satp for trampoline.S to switch to.
//
#[unsafe(no_mangle)]
pub extern "C" fn usertrap() -> u64 {
    if r_sstatus() & SSTATUS_SPP != 0 {
        kpanic(c"usertrap: not from user mode");
    }

    // send interrupts and exceptions to kerneltrap(),
    // since we're now in the kernel.
    w_stvec(kernelvec as *const () as u64); //DOC: kernelvec

    // Raw pointers, re-read at each use: syscall() can replace
    // p->pagetable and the trapframe contents (exec), so no reference
    // to the proc may be held across it.
    let p = unsafe { ffi::myproc() };

    unsafe {
        // save user program counter.
        (*(*p).trapframe).epc = r_sepc();
    }

    let scause = r_scause();
    let mut which = None;
    if scause == SCAUSE_ECALL_FROM_U {
        // system call

        if unsafe { ffi::killed(p) } != 0 {
            kexit(-1);
        }

        // sepc points to the ecall instruction,
        // but we want to return to the next instruction.
        unsafe { (*(*p).trapframe).epc += 4 };

        // an interrupt will change sepc, scause, and sstatus,
        // so enable only now that we're done with those registers.
        intr_on();

        syscall();
    } else if let Some(intr) = devintr() {
        which = Some(intr);
    } else if (scause == SCAUSE_STORE_PAGE_FAULT || scause == SCAUSE_LOAD_PAGE_FAULT)
        && unsafe { vmfault((*p).pagetable, (*p).sz, r_stval() as usize, (scause == SCAUSE_LOAD_PAGE_FAULT) as i32) } != 0
    {
        // page fault on lazily-allocated page
    } else {
        unsafe {
            printk!("usertrap(): unexpected scause 0x{:x} pid={}\n", scause, (*p).pid);
            printk!("            sepc=0x{:x} stval=0x{:x}\n", r_sepc(), r_stval());
            setkilled(p);
        }
    }

    if unsafe { ffi::killed(p) } != 0 {
        kexit(-1);
    }

    // give up the CPU if this is a timer interrupt.
    if which == Some(Intr::Timer) {
        yield_();
    }

    prepare_return();

    // the user page table to switch to, for trampoline.S
    // return to trampoline.S; satp value in a0.
    make_satp(unsafe { (*p).pagetable } as usize)
}

//
// set up trapframe and control registers for a return to user space
//
#[unsafe(no_mangle)]
pub extern "C" fn prepare_return() {
    let p = unsafe { ffi::myproc() };
    let tf = unsafe { &mut *(*p).trapframe };

    // we're about to switch the destination of traps from
    // kerneltrap() to usertrap(). because a trap from kernel
    // code to usertrap would be a disaster, turn off interrupts.
    intr_off();

    // send syscalls, interrupts, and exceptions to uservec in trampoline.S
    let uservec_offset = addr_of_mut!(uservec) as usize - addr_of_mut!(ffi::trampoline) as usize;
    w_stvec((TRAMPOLINE + uservec_offset) as u64);

    // set up trapframe values that uservec will need when
    // the process next traps into the kernel.
    tf.kernel_satp = r_satp(); // kernel page table
    tf.kernel_sp = (unsafe { (*p).kstack } + PGSIZE) as u64; // process's kernel stack
    tf.kernel_trap = usertrap as *const () as u64;
    tf.kernel_hartid = r_tp(); // hartid for cpuid()

    // set up the registers that trampoline.S's sret will use
    // to get to user space.

    // set S Previous Privilege mode to User.
    let mut x = r_sstatus();
    x &= !SSTATUS_SPP; // clear SPP to 0 for user mode
    x |= SSTATUS_SPIE; // enable interrupts in user mode
    w_sstatus(x);

    // set S Exception Program Counter to the saved user pc.
    w_sepc(tf.epc);
}

// interrupts and exceptions from kernel code go here via kernelvec,
// on whatever the current kernel stack is.
#[unsafe(no_mangle)]
pub extern "C" fn kerneltrap() {
    let sepc = r_sepc();
    let sstatus = r_sstatus();
    let scause = r_scause();

    if sstatus & SSTATUS_SPP == 0 {
        kpanic(c"kerneltrap: not from supervisor mode");
    }
    if intr_get() {
        kpanic(c"kerneltrap: interrupts enabled");
    }

    let Some(which) = devintr() else {
        // interrupt or trap from an unknown source
        printk!("scause=0x{:x} sepc=0x{:x} stval=0x{:x}\n", scause, r_sepc(), r_stval());
        kpanic(c"kerneltrap");
    };

    // give up the CPU if this is a timer interrupt.
    if which == Intr::Timer && !unsafe { ffi::myproc() }.is_null() {
        yield_();
    }

    // the yield() may have caused some traps to occur,
    // so restore trap registers for use by kernelvec.S's sepc instruction.
    w_sepc(sepc);
    w_sstatus(sstatus);
}

fn clockintr() {
    if unsafe { ffi::cpuid() } == 0 {
        let mut ticks = TICKS.lock();
        *ticks = ticks.wrapping_add(1);
        unsafe { ffi::wakeup(ticks_chan(&ticks)) };
    }

    // ask for the next timer interrupt. this also clears
    // the interrupt request. 1000000 is about a tenth
    // of a second.
    w_stimecmp(r_time() + 1_000_000);
}

// check if it's an external interrupt or software interrupt,
// and handle it.
// returns which kind, or None if not recognized.
fn devintr() -> Option<Intr> {
    match r_scause() {
        SCAUSE_S_EXTERNAL => {
            // this is a supervisor external interrupt, via PLIC.

            // irq indicates which device interrupted.
            let irq = plic_claim();

            match irq {
                0 => {}
                UART0_IRQ => uartintr(),
                VIRTIO0_IRQ => virtio_disk_intr(),
                _ => printk!("unexpected interrupt irq={}\n", irq),
            };

            // the PLIC allows each device to raise at most one
            // interrupt at a time; tell the PLIC the device is
            // now allowed to interrupt again.
            if irq != 0 {
                plic_complete(irq);
            }

            Some(Intr::Device)
        }
        SCAUSE_S_TIMER => {
            // timer interrupt.
            clockintr();
            Some(Intr::Timer)
        }
        _ => None,
    }
}
