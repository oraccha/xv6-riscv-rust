//! Processes, the scheduler, and sleep/wakeup.
//!
//! Rust port of kernel/proc.c. `struct proc`, `struct cpu`,
//! `struct context` and `struct trapframe` keep their C layout, since
//! trap.c, exec.c, syscall.c, sys*.c, swtch.S and trampoline.S use them.
//!
//! Locking:
//! * p->lock is a plain C-layout Spinlock taken with acquire()/release(),
//!   because it is held across swtch(): the scheduler acquires it and the
//!   process releases it (and vice versa). Short critical sections that
//!   start and end in one function use the ProcLock guard.
//! * Parent pointers live in WAIT, a SpinLock<Parents> that is the
//!   C version's wait_lock: "wait_lock must be held when using
//!   p->parent" is now enforced by the type. It must be acquired before
//!   any p->lock.
//! * The pid counter lives in a SpinLock<c_int> (pid_lock + nextpid).

use core::ffi::{c_char, c_int, c_void};
use core::mem::size_of;
use core::ptr::{self, addr_of_mut};
use core::sync::atomic::{AtomicBool, Ordering};

use crate::ffi::{self, kpanic};
use crate::printk::Cstr;
use crate::file::{File, filedup, fileclose};
use crate::fs::{Inode, fsinit, idup, iput, namei};
use crate::kalloc::{kalloc, kfree};
use crate::log::{begin_op, end_op};
use crate::param::{MAXVA, PGSIZE, TRAMPOLINE};
use crate::riscv::{intr_get, intr_off, intr_on, make_satp, r_tp, wfi};
use crate::spinlock::{SpinLock, SpinLockGuard, Spinlock, acquire, holding, initlock, pop_off, push_off, release};
use crate::string::safestrcpy;
use crate::vm::{PTE_R, PTE_W, PTE_X, PageTable, copyin, copyout, kvmmap, mappages, uvmalloc, uvmcopy, uvmcreate, uvmdealloc, uvmfree, uvmunmap};

pub const NPROC: usize = 64; // maximum number of processes (param.h)
pub const NCPU: usize = 8; // maximum number of CPUs (param.h)
pub const NOFILE: usize = 16; // open files per process (param.h)
const ROOTDEV: c_int = 1; // device number of file system root disk (param.h)

// memlayout.h
const TRAPFRAME: usize = TRAMPOLINE - PGSIZE;
const fn kstack(p: usize) -> usize {
    TRAMPOLINE - (p + 1) * 2 * PGSIZE
}
const _: () = assert!(TRAMPOLINE < MAXVA);

/// Saved registers for kernel context switches. (struct context)
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Context {
    pub ra: u64,
    pub sp: u64,

    // callee-saved
    pub s: [u64; 12], // s0..s11
}

impl Context {
    const ZERO: Context = Context { ra: 0, sp: 0, s: [0; 12] };
}

/// Per-CPU state. (struct cpu)
#[repr(C)]
pub struct Cpu {
    pub proc: *mut Proc,     // The process running on this cpu, or null.
    pub context: Context,    // swtch() here to enter scheduler().
    pub noff: c_int,         // Depth of push_off() nesting.
    pub intena: c_int,       // Were interrupts enabled before push_off()?
}

/// per-process data for the trap handling code in trampoline.S.
/// sits in a page by itself just under the trampoline page in the
/// user page table. not specially mapped in the kernel page table.
/// uservec in trampoline.S saves user registers in the trapframe,
/// then initializes registers from the trapframe's
/// kernel_sp, kernel_hartid, kernel_satp, and jumps to kernel_trap.
/// prepare_return() and userret in trampoline.S set up
/// the trapframe's kernel_*, restore user registers from the
/// trapframe, switch to the user page table, and enter user space.
/// (struct trapframe)
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Trapframe {
    pub kernel_satp: u64,   //   0: kernel page table
    pub kernel_sp: u64,     //   8: top of process's kernel stack
    pub kernel_trap: u64,   //  16: usertrap()
    pub epc: u64,           //  24: saved user program counter
    pub kernel_hartid: u64, //  32: saved kernel tp
    pub ra: u64,              //  40
    pub sp: u64,              //  48
    pub gp: u64,              //  56
    pub tp: u64,              //  64
    pub t0: u64,              //  72
    pub t1: u64,              //  80
    pub t2: u64,              //  88
    pub s0: u64,              //  96
    pub s1: u64,              // 104
    pub a0: u64,              // 112
    pub a1: u64,              // 120
    pub a2: u64,              // 128
    pub a3: u64,              // 136
    pub a4: u64,              // 144
    pub a5: u64,              // 152
    pub a6: u64,              // 160
    pub a7: u64,              // 168
    pub s2: u64,              // 176
    pub s3: u64,              // 184
    pub s4: u64,              // 192
    pub s5: u64,              // 200
    pub s6: u64,              // 208
    pub s7: u64,              // 216
    pub s8: u64,              // 224
    pub s9: u64,              // 232
    pub s10: u64,             // 240
    pub s11: u64,             // 248
    pub t3: u64,              // 256
    pub t4: u64,              // 264
    pub t5: u64,              // 272
    pub t6: u64,              // 280
}

const _: () = {
    use core::mem::offset_of;
    assert!(size_of::<Trapframe>() == 288);
    assert!(offset_of!(Trapframe, a0) == 112);
    assert!(offset_of!(Trapframe, a7) == 168);
    assert!(offset_of!(Trapframe, t6) == 280);
};

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProcState {
    Unused,
    Used,
    Sleeping,
    Runnable,
    Running,
    Zombie,
}

/// Per-process state. (struct proc)
#[repr(C)]
pub struct Proc {
    pub lock: Spinlock,

    // p->lock must be held when using these:
    pub state: ProcState,  // Process state
    pub chan: *mut c_void, // If non-zero, sleeping on chan
    pub killed: c_int,     // If non-zero, have been killed
    pub xstate: c_int,     // Exit status to be returned to parent's wait
    pub pid: c_int,        // Process ID

    // these are private to the process, so p->lock need not be held.
    pub kstack: usize,              // Virtual address of kernel stack
    pub sz: usize,                  // Size of process memory (bytes)
    pub pagetable: *mut PageTable,  // User page table
    pub trapframe: *mut Trapframe,  // data page for trampoline.S
    pub context: Context,           // swtch() here to run process
    pub ofile: [*mut File; NOFILE], // Open files
    pub cwd: *mut Inode,            // Current directory
    pub name: [c_char; 16],         // Process name (debugging)
}

const _: () = {
    use core::mem::offset_of;
    assert!(size_of::<Cpu>() == 128);
    assert!(offset_of!(Cpu, noff) == 120);
    assert!(size_of::<Proc>() == 352);
    assert!(offset_of!(Proc, state) == 24);
    assert!(offset_of!(Proc, chan) == 32);
    assert!(offset_of!(Proc, killed) == 40);
    assert!(offset_of!(Proc, xstate) == 44);
    assert!(offset_of!(Proc, pid) == 48);
    assert!(offset_of!(Proc, kstack) == 56);
    assert!(offset_of!(Proc, sz) == 64);
    assert!(offset_of!(Proc, pagetable) == 72);
    assert!(offset_of!(Proc, trapframe) == 80);
    assert!(offset_of!(Proc, context) == 88);
    assert!(offset_of!(Proc, ofile) == 200);
    assert!(offset_of!(Proc, cwd) == 328);
    assert!(offset_of!(Proc, name) == 336);
};

impl Proc {
    const fn zeroed() -> Proc {
        Proc {
            lock: Spinlock::zeroed(),
            state: ProcState::Unused,
            chan: ptr::null_mut(),
            killed: 0,
            xstate: 0,
            pid: 0,
            kstack: 0,
            sz: 0,
            pagetable: ptr::null_mut(),
            trapframe: ptr::null_mut(),
            context: Context::ZERO,
            ofile: [ptr::null_mut(); NOFILE],
            cwd: ptr::null_mut(),
            name: [0; 16],
        }
    }
}

// Exported under their C names so the tables can be inspected from gdb.
#[unsafe(no_mangle)]
pub static mut cpus: [Cpu; NCPU] = [const {
    Cpu {
        proc: ptr::null_mut(),
        context: Context::ZERO,
        noff: 0,
        intena: 0,
    }
}; NCPU];

#[unsafe(no_mangle)]
pub static mut proc: [Proc; NPROC] = [const { Proc::zeroed() }; NPROC];

static mut INITPROC: *mut Proc = ptr::null_mut();

static NEXTPID: SpinLock<c_int> = SpinLock::new(c"nextpid", 1);

/// Each process's parent, indexed like `proc`.
pub struct Parents {
    parent: [*mut Proc; NPROC],
}

// Pointers into the static proc table; only touched with WAIT held.
unsafe impl Send for Parents {}

// helps ensure that wakeups of wait()ing
// parents are not lost. helps obey the
// memory model when using a parent pointer.
// must be acquired before any p->lock.
static WAIT: SpinLock<Parents> = SpinLock::new(
    c"wait_lock",
    Parents {
        parent: [ptr::null_mut(); NPROC],
    },
);

unsafe extern "C" {
    // swtch.S
    fn swtch(old: *mut Context, new: *mut Context);
    // trampoline.S
    static mut userret: [u8; 0];
}

fn proc_ptr(i: usize) -> *mut Proc {
    unsafe { (&raw mut proc as *mut Proc).add(i) }
}

fn proc_index(p: *mut Proc) -> usize {
    let i = (p as usize).wrapping_sub(proc_ptr(0) as usize) / size_of::<Proc>();
    if i >= NPROC || proc_ptr(i) != p {
        kpanic(c"proc: not a proc");
    }
    i
}

/// All entries of the process table.
fn procs() -> impl Iterator<Item = *mut Proc> {
    (0..NPROC).map(proc_ptr)
}

/// Holds p->lock until dropped, for critical sections that begin and
/// end in the same function.
struct ProcLock(*mut Proc);

impl ProcLock {
    fn new(p: *mut Proc) -> ProcLock {
        unsafe { acquire(&raw mut (*p).lock) };
        ProcLock(p)
    }
}

impl Drop for ProcLock {
    fn drop(&mut self) {
        unsafe { release(&raw mut (*self.0).lock) };
    }
}

// Allocate a page for each process's kernel stack.
// Map it high in memory, followed by an invalid
// guard page.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn proc_mapstacks(kpgtbl: *mut PageTable) {
    for i in 0..NPROC {
        let pa = kalloc();
        if pa.is_null() {
            kpanic(c"kalloc");
        }
        unsafe { kvmmap(kpgtbl, kstack(i), pa as usize, PGSIZE, (PTE_R | PTE_W) as c_int) };
    }
}

// initialize the proc table.
#[unsafe(no_mangle)]
pub extern "C" fn procinit() {
    // NEXTPID and WAIT are initialized statically.
    for (i, p) in procs().enumerate() {
        unsafe {
            initlock(&raw mut (*p).lock, c"proc".as_ptr());
            (*p).state = ProcState::Unused;
            (*p).kstack = kstack(i);
        }
    }
}

// Must be called with interrupts disabled,
// to prevent race with process being moved
// to a different CPU.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cpuid() -> c_int {
    r_tp() as c_int
}

// Return this CPU's cpu struct.
// Interrupts must be disabled.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mycpu() -> *mut Cpu {
    let id = unsafe { cpuid() } as usize;
    unsafe { (&raw mut cpus as *mut Cpu).add(id) }
}

// Return the current struct proc *, or zero if none.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn myproc() -> *mut Proc {
    push_off();
    let p = unsafe { (*mycpu()).proc };
    pop_off();
    p
}

fn allocpid() -> c_int {
    let mut next = NEXTPID.lock();
    let pid = *next;
    *next += 1;
    pid
}

// Look in the process table for an UNUSED proc.
// If found, initialize state required to run in the kernel,
// and return with p->lock held.
// If there are no free procs, or a memory allocation fails, return 0.
unsafe fn allocproc() -> *mut Proc {
    let Some(p) = procs().find(|&p| unsafe {
        acquire(&raw mut (*p).lock);
        let unused = (*p).state == ProcState::Unused;
        if !unused {
            release(&raw mut (*p).lock);
        }
        unused
    }) else {
        return ptr::null_mut();
    };

    unsafe {
        (*p).pid = allocpid();
        (*p).state = ProcState::Used;

        // Allocate a trapframe page.
        (*p).trapframe = kalloc() as *mut Trapframe;
        if (*p).trapframe.is_null() {
            freeproc(p);
            release(&raw mut (*p).lock);
            return ptr::null_mut();
        }

        // An empty user page table.
        (*p).pagetable = proc_pagetable(p);
        if (*p).pagetable.is_null() {
            freeproc(p);
            release(&raw mut (*p).lock);
            return ptr::null_mut();
        }

        // Set up new context to start executing at forkret,
        // which returns to user space.
        (*p).context = Context::ZERO;
        (*p).context.ra = forkret as *const () as usize as u64;
        (*p).context.sp = ((*p).kstack + PGSIZE) as u64;
    }

    p
}

// free a proc structure and the data hanging from it,
// including user pages.
// p->lock must be held.
unsafe fn freeproc(p: *mut Proc) {
    let p = unsafe { &mut *p };
    if !p.trapframe.is_null() {
        kfree(p.trapframe as *mut c_void);
    }
    p.trapframe = ptr::null_mut();
    if !p.pagetable.is_null() {
        unsafe { proc_freepagetable(p.pagetable, p.sz) };
    }
    p.pagetable = ptr::null_mut();
    p.sz = 0;
    p.pid = 0;
    p.name[0] = 0;
    p.chan = ptr::null_mut();
    p.killed = 0;
    p.xstate = 0;
    p.state = ProcState::Unused;
}

// Create a user page table for a given process, with no user memory,
// but with trampoline and trapframe pages.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn proc_pagetable(p: *mut Proc) -> *mut PageTable {
    // An empty page table.
    let pagetable = uvmcreate();
    if pagetable.is_null() {
        return ptr::null_mut();
    }

    unsafe {
        // map the trampoline code (for system call return)
        // at the highest user virtual address.
        // only the supervisor uses it, on the way
        // to/from user space, so not PTE_U.
        let trampoline = addr_of_mut!(ffi::trampoline) as usize;
        if mappages(pagetable, TRAMPOLINE, PGSIZE, trampoline, (PTE_R | PTE_X) as c_int) < 0 {
            uvmfree(pagetable, 0);
            return ptr::null_mut();
        }

        // map the trapframe page just below the trampoline page, for
        // trampoline.S.
        if mappages(pagetable, TRAPFRAME, PGSIZE, (*p).trapframe as usize, (PTE_R | PTE_W) as c_int) < 0 {
            uvmunmap(pagetable, TRAMPOLINE, 1, 0);
            uvmfree(pagetable, 0);
            return ptr::null_mut();
        }
    }

    pagetable
}

// Free a process's page table, and free the
// physical memory it refers to.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn proc_freepagetable(pagetable: *mut PageTable, sz: usize) {
    unsafe {
        uvmunmap(pagetable, TRAMPOLINE, 1, 0);
        uvmunmap(pagetable, TRAPFRAME, 1, 0);
        uvmfree(pagetable, sz);
    }
}

// Set up first user process.
#[unsafe(no_mangle)]
pub extern "C" fn userinit() {
    unsafe {
        let p = allocproc();
        INITPROC = p;

        (*p).cwd = namei(c"/".as_ptr());

        (*p).state = ProcState::Runnable;

        release(&raw mut (*p).lock);
    }
}

// Grow or shrink user memory by n bytes.
// Return 0 on success, -1 on failure.
#[unsafe(no_mangle)]
pub extern "C" fn growproc(n: c_int) -> c_int {
    let p = unsafe { &mut *myproc() };
    let mut sz = p.sz;

    if n > 0 {
        let new = sz + n as usize;
        if new > TRAPFRAME {
            return -1;
        }
        sz = unsafe { uvmalloc(p.pagetable, sz, new, PTE_W as c_int) };
        if sz == 0 {
            return -1;
        }
    } else if n < 0 {
        sz = unsafe { uvmdealloc(p.pagetable, sz, sz.wrapping_add(n as isize as usize)) };
    }
    p.sz = sz;
    0
}

// Create a new process, copying the parent.
// Sets up child kernel stack to return as if from fork() system call.
#[unsafe(no_mangle)]
pub extern "C" fn kfork() -> c_int {
    unsafe {
        let p = myproc();

        // Allocate process.
        let np = allocproc();
        if np.is_null() {
            return -1;
        }

        // Copy user memory from parent to child.
        if uvmcopy((*p).pagetable, (*np).pagetable, (*p).sz) < 0 {
            freeproc(np);
            release(&raw mut (*np).lock);
            return -1;
        }
        (*np).sz = (*p).sz;

        // copy saved user registers.
        *(*np).trapframe = *(*p).trapframe;

        // Cause fork to return 0 in the child.
        (*(*np).trapframe).a0 = 0;

        // increment reference counts on open file descriptors.
        for i in 0..NOFILE {
            if !(*p).ofile[i].is_null() {
                (*np).ofile[i] = filedup((*p).ofile[i]);
            }
        }
        (*np).cwd = idup((*p).cwd);

        safestrcpy((*np).name.as_mut_ptr(), (*p).name.as_ptr(), 16);

        let pid = (*np).pid;

        release(&raw mut (*np).lock);

        WAIT.lock().parent[proc_index(np)] = p;

        let _np = ProcLock::new(np);
        (*np).state = ProcState::Runnable;

        pid
    }
}

// Pass p's abandoned children to init.
// Caller must hold wait_lock, which the guard argument proves.
fn reparent(p: *mut Proc, parents: &mut SpinLockGuard<'_, Parents>) {
    let initproc = unsafe { INITPROC };
    for pp in parents.parent.iter_mut() {
        if *pp == p {
            *pp = initproc;
            unsafe { wakeup(initproc as *mut c_void) };
        }
    }
}

// Exit the current process.  Does not return.
// An exited process remains in the zombie state
// until its parent calls wait().
#[unsafe(no_mangle)]
pub extern "C" fn kexit(status: c_int) -> ! {
    unsafe {
        let p = myproc();

        if p == INITPROC {
            kpanic(c"init exiting");
        }

        // Close all open files.
        for fd in 0..NOFILE {
            let f = (*p).ofile[fd];
            if !f.is_null() {
                fileclose(f);
                (*p).ofile[fd] = ptr::null_mut();
            }
        }

        begin_op();
        iput((*p).cwd);
        end_op();
        (*p).cwd = ptr::null_mut();

        let mut parents = WAIT.lock();

        // Give any children to init.
        reparent(p, &mut parents);

        // Parent might be sleeping in wait().
        wakeup(parents.parent[proc_index(p)] as *mut c_void);

        acquire(&raw mut (*p).lock);

        (*p).xstate = status;
        (*p).state = ProcState::Zombie;

        drop(parents);

        // Jump into the scheduler, never to return.
        sched();
    }
    kpanic(c"zombie exit");
}

// Wait for a child process to exit and return its pid.
// Return -1 if this process has no children.
#[unsafe(no_mangle)]
pub extern "C" fn kwait(addr: usize) -> c_int {
    let p = unsafe { myproc() };

    let mut parents = WAIT.lock();

    loop {
        // Scan through table looking for exited children.
        let mut havekids = false;
        for i in 0..NPROC {
            if parents.parent[i] != p {
                continue;
            }
            let pp = proc_ptr(i);
            // make sure the child isn't still in exit() or swtch().
            let _pp_lock = ProcLock::new(pp);

            havekids = true;
            unsafe {
                if (*pp).state == ProcState::Zombie {
                    // Found one.
                    let pid = (*pp).pid;
                    if addr != 0
                        && copyout((*p).pagetable, (*p).sz, addr, &raw const (*pp).xstate as *const c_char, size_of::<c_int>()) < 0
                    {
                        return -1;
                    }
                    parents.parent[i] = ptr::null_mut();
                    freeproc(pp);
                    return pid;
                }
            }
        }

        // No point waiting if we don't have any children.
        if !havekids || unsafe { killed(p) } != 0 {
            return -1;
        }

        // Wait for a child to exit.
        unsafe { sleep_prepare(p as *mut c_void) }; //DOC: wait-sleep
        drop(parents);
        unsafe { sleep() };
        parents = WAIT.lock();
    }
}

// Per-CPU process scheduler.
// Each CPU calls scheduler() after setting itself up.
// Scheduler never returns.  It loops, doing:
//  - choose a process to run.
//  - swtch to start running that process.
//  - eventually that process transfers control
//    via swtch back to the scheduler.
#[unsafe(no_mangle)]
pub extern "C" fn scheduler() -> ! {
    let c = unsafe { mycpu() };

    unsafe { (*c).proc = ptr::null_mut() };
    loop {
        // The most recent process to run may have had interrupts
        // turned off; enable them to avoid a deadlock if all
        // processes are waiting. Then turn them back off
        // to avoid a possible race between an interrupt
        // and wfi.
        intr_on();
        intr_off();

        let mut found = false;
        for p in procs() {
            unsafe {
                acquire(&raw mut (*p).lock);
                if (*p).state == ProcState::Runnable {
                    // Switch to chosen process.  It is the process's job
                    // to release its lock and then reacquire it
                    // before jumping back to us.
                    (*p).state = ProcState::Running;
                    (*c).proc = p;
                    swtch(&raw mut (*c).context, &raw mut (*p).context);

                    // Don't re-enable interrupts on release.
                    (*mycpu()).intena = 0;

                    // Process is done running for now.
                    // It should have changed its p->state before coming back.
                    (*c).proc = ptr::null_mut();
                    found = true;
                }
                release(&raw mut (*p).lock);
            }
        }
        if !found {
            // nothing to run; stop running on this core until an interrupt.
            wfi();
        }
    }
}

// Switch to scheduler.  Must hold only p->lock
// and have changed proc->state. Saves and restores
// intena because intena is a property of this
// kernel thread, not this CPU. It should
// be proc->intena and proc->noff, but that would
// break in the few places where a lock is held but
// there's no process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sched() {
    unsafe {
        let p = myproc();

        if holding(&raw mut (*p).lock) == 0 {
            kpanic(c"sched p->lock");
        }
        if (*mycpu()).noff != 1 {
            kpanic(c"sched locks");
        }
        if (*p).state == ProcState::Running {
            kpanic(c"sched RUNNING");
        }
        if intr_get() {
            kpanic(c"sched interruptible");
        }

        // mycpu() is re-read after swtch: we may resume on another CPU.
        let intena = (*mycpu()).intena;
        swtch(&raw mut (*p).context, &raw mut (*mycpu()).context);
        (*mycpu()).intena = intena;
    }
}

// Give up the CPU for one scheduling round.
#[unsafe(export_name = "yield")]
pub extern "C" fn yield_() {
    unsafe {
        let p = myproc();
        acquire(&raw mut (*p).lock);
        (*p).state = ProcState::Runnable;
        sched();
        release(&raw mut (*p).lock);
    }
}

// A fork child's very first scheduling by scheduler()
// will swtch to forkret.
extern "C" fn forkret() -> ! {
    static FIRST: AtomicBool = AtomicBool::new(true);

    unsafe {
        let p = myproc();

        // Still holding p->lock from scheduler.
        release(&raw mut (*p).lock);

        if FIRST.swap(false, Ordering::Relaxed) {
            // File system initialization must be run in the context of a
            // regular process (e.g., because it calls sleep), and thus cannot
            // be run from main().
            fsinit(ROOTDEV);

            // We can invoke kexec() now that file system is initialized.
            // Put the return value (argc) of kexec into a0.
            let argv = [c"/init".as_ptr(), ptr::null()];
            let argc = ffi::kexec(c"/init".as_ptr(), argv.as_ptr());
            (*(*p).trapframe).a0 = argc as i64 as u64;
            if argc == -1 {
                kpanic(c"exec");
            }
        }

        // return to user space, mimicing usertrap()'s return.
        crate::trap::prepare_return();
        let satp = make_satp((*p).pagetable as usize);
        let userret_offset = addr_of_mut!(userret) as usize - addr_of_mut!(ffi::trampoline) as usize;
        let trampoline_userret: extern "C" fn(u64) -> ! = core::mem::transmute(TRAMPOLINE + userret_offset);
        trampoline_userret(satp)
    }
}

// Register current process as waiting for wakeups on chan.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sleep_prepare(chan: *mut c_void) {
    let p = unsafe { myproc() };

    let _lock = ProcLock::new(p);
    if chan.is_null() {
        kpanic(c"sleep_prepare: zero chan");
    }
    unsafe { (*p).chan = chan };
}

// Put the thread to sleep.  Assumes sleep_prepare() was called before.
// If the channel registered by sleep_prepare() has been woken up in
// the meantime, do not go to sleep, and instead return immediately.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sleep() {
    unsafe {
        let p = myproc();

        acquire(&raw mut (*p).lock);
        if !(*p).chan.is_null() {
            (*p).state = ProcState::Sleeping;
            sched();
        }
        release(&raw mut (*p).lock);
    }
}

// Wake up all processes sleeping on channel chan.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wakeup(chan: *mut c_void) {
    for p in procs() {
        let _lock = ProcLock::new(p);
        unsafe {
            if (*p).chan == chan {
                // If the process is waiting for wakeups on this channel,
                // signal that the wakeup happened by clearing p->chan.
                (*p).chan = ptr::null_mut();

                // If this waiting process has gotten so far as to actually
                // go to sleep, also set it back to RUNNING.
                if (*p).state == ProcState::Sleeping {
                    (*p).state = ProcState::Runnable;
                }
            }
        }
    }
}

// Kill the process with the given pid.
// The victim won't exit until it tries to return
// to user space (see usertrap() in trap.c).
#[unsafe(no_mangle)]
pub extern "C" fn kkill(pid: c_int) -> c_int {
    if pid == 0 {
        return -1;
    }

    for p in procs() {
        let _lock = ProcLock::new(p);
        unsafe {
            if (*p).pid == pid {
                (*p).killed = 1;
                if (*p).state == ProcState::Sleeping {
                    // Wake process from sleep().
                    (*p).state = ProcState::Runnable;
                }
                return 0;
            }
        }
    }
    -1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn setkilled(p: *mut Proc) {
    let _lock = ProcLock::new(p);
    unsafe { (*p).killed = 1 };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn killed(p: *mut Proc) -> c_int {
    let _lock = ProcLock::new(p);
    unsafe { (*p).killed }
}

// Copy to either a user address, or kernel address,
// depending on usr_dst.
// Returns 0 on success, -1 on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn either_copyout(user_dst: c_int, dst: usize, src: *const c_void, len: usize) -> c_int {
    unsafe {
        let p = myproc();
        if user_dst != 0 {
            copyout((*p).pagetable, (*p).sz, dst, src as *const c_char, len)
        } else {
            ptr::copy(src as *const u8, dst as *mut u8, len);
            0
        }
    }
}

// Copy from either a user address, or kernel address,
// depending on usr_src.
// Returns 0 on success, -1 on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn either_copyin(dst: *mut c_void, user_src: c_int, src: usize, len: usize) -> c_int {
    unsafe {
        let p = myproc();
        if user_src != 0 {
            copyin((*p).pagetable, (*p).sz, dst as *mut c_char, src, len)
        } else {
            ptr::copy(src as *const u8, dst as *mut u8, len);
            0
        }
    }
}

// Print a process listing to console.  For debugging.
// Runs when user types ^P on console.
// No lock to avoid wedging a stuck machine further.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn procdump() {
    unsafe {
        printk!("\n");
        for p in procs() {
            let state = match (*p).state {
                ProcState::Unused => continue,
                ProcState::Used => "used",
                ProcState::Sleeping => "sleep ",
                ProcState::Runnable => "runble",
                ProcState::Running => "run   ",
                ProcState::Zombie => "zombie",
            };
            printk!("{} {} {}\n", (*p).pid, state, Cstr((*p).name.as_ptr()));
        }
    }
}
