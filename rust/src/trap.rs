//! Traps: system calls, interrupts and exceptions, from user space and
//! from the kernel, and the clock tick counter.
//!
//! Rust port of kernel/trap.c. The C version's `ticks` and `tickslock`
//! become a single SpinLock<u32>, TICKS.

use core::ptr::addr_of_mut;

use crate::proc::Chan;
use crate::ffi::{self, kpanic};
use crate::param::{PGSIZE, TRAMPOLINE};
use crate::plic::{plic_claim, plic_complete};
use crate::proc::{kexit, yield_};
use crate::riscv::{
    SSTATUS_SPIE, SSTATUS_SPP, intr_get, intr_off, intr_on, r_satp, r_scause, r_sepc, r_sstatus, r_stval,
    r_time, r_tp, w_sepc, w_sstatus, w_stimecmp, w_stvec,
};
use crate::spinlock::SpinLock;
use crate::syscall::syscall;
use crate::uart::uartintr;
use crate::virtio_disk::virtio_disk_intr;
use crate::vm::UserAddr;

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

pub fn ticks_chan(ticks: &u32) -> Chan {
    Chan::of(ticks)
}

unsafe extern "C" {
    // in kernelvec.S, calls kerneltrap().
    fn kernelvec();
    // trampoline.S
    static mut uservec: [u8; 0];
}

pub fn trapinit() {
    // TICKS is initialized statically.
}

// set up to take exceptions and traps while in the kernel.
pub fn trapinithart() {
    // kernelvec is kernel code, always mapped.
    unsafe { w_stvec(kernelvec as *const () as u64) };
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
    unsafe { w_stvec(kernelvec as *const () as u64) }; //DOC: kernelvec

    // syscall() can replace the page table and the trapframe contents
    // (exec); d's accessors read them anew at each use.
    let p = ffi::current();
    let d = p.data();

    // save user program counter.
    d.trapframe().epc.set(r_sepc());

    let scause = r_scause();
    let mut which = None;
    if scause == SCAUSE_ECALL_FROM_U {
        // system call

        if p.killed() {
            kexit(-1);
        }

        // sepc points to the ecall instruction,
        // but we want to return to the next instruction.
        d.trapframe().epc.set(d.trapframe().epc.get() + 4);

        // an interrupt will change sepc, scause, and sstatus,
        // so enable only now that we're done with those registers.
        intr_on();

        syscall();
    } else if let Some(intr) = devintr() {
        which = Some(intr);
    } else if (scause == SCAUSE_STORE_PAGE_FAULT || scause == SCAUSE_LOAD_PAGE_FAULT)
        && d.fault(UserAddr(r_stval() as usize))
    {
        // page fault on lazily-allocated page
    } else {
        printk!("usertrap(): unexpected scause 0x{:x} pid={}\n", scause, p.pid());
        printk!("            sepc=0x{:x} stval=0x{:x}\n", r_sepc(), r_stval());
        p.setkilled();
    }

    if p.killed() {
        kexit(-1);
    }

    // give up the CPU if this is a timer interrupt.
    if which == Some(Intr::Timer) {
        yield_();
    }

    prepare_return();

    // the user page table to switch to, for trampoline.S
    // return to trampoline.S; satp value in a0.
    d.satp()
}

//
// set up trapframe and control registers for a return to user space
//
pub fn prepare_return() {
    let p = ffi::current();
    let tf = p.data().trapframe();

    // we're about to switch the destination of traps from
    // kerneltrap() to usertrap(). because a trap from kernel
    // code to usertrap would be a disaster, turn off interrupts.
    intr_off();

    // send syscalls, interrupts, and exceptions to uservec in trampoline.S
    let uservec_offset = addr_of_mut!(uservec) as usize - addr_of_mut!(ffi::trampoline) as usize;
    // uservec in the trampoline page, which every page table maps at
    // TRAMPOLINE. Interrupts are off, so no trap comes before sret.
    unsafe { w_stvec((TRAMPOLINE + uservec_offset) as u64) };

    // set up trapframe values that uservec will need when
    // the process next traps into the kernel.
    tf.kernel_satp.set(r_satp()); // kernel page table
    tf.kernel_sp.set((p.kstack() + PGSIZE) as u64); // process's kernel stack
    tf.kernel_trap.set(usertrap as *const () as u64);
    tf.kernel_hartid.set(r_tp()); // hartid for cpuid()

    // set up the registers that trampoline.S's sret will use
    // to get to user space.

    // set S Previous Privilege mode to User.
    let mut x = r_sstatus();
    x &= !SSTATUS_SPP; // clear SPP to 0 for user mode
    x |= SSTATUS_SPIE; // enable interrupts in user mode
    // set S Exception Program Counter to the saved user pc.
    // sret then resumes the user process where it left off.
    unsafe {
        w_sstatus(x);
        w_sepc(tf.epc.get());
    }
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
    if which == Intr::Timer && ffi::myproc().is_some() {
        yield_();
    }

    // the yield() may have caused some traps to occur,
    // so restore trap registers for use by kernelvec.S's sepc instruction.
    // The values saved on entry, for the interrupted kernel code.
    unsafe {
        w_sepc(sepc);
        w_sstatus(sstatus);
    }
}

fn clockintr() {
    if (ffi::cpuid()) == 0 {
        let mut ticks = TICKS.lock();
        *ticks = ticks.wrapping_add(1);
        ffi::wakeup(ticks_chan(&ticks));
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
