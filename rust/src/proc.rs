//! Processes, the scheduler, and sleep/wakeup.
//!
//! Rust port of kernel/proc.c. `Context` and `Trapframe` keep their C
//! layout because swtch.S and trampoline.S use them.
//!
//! A `Proc` has two parts, and each is reached in its own way:
//! * `ProcInner` (state, chan, killed, xstate, the saved context, and
//!   the name) is in p->lock, a `SpinLock`, and can only be reached
//!   through a `ProcGuard`, which holds it. p->lock is held across
//!   swtch(): the scheduler's guard and the process's guard (in
//!   sched()) each end the other's critical section, so sched() takes
//!   the guard of the caller as proof that the lock is held. A new
//!   process, which has no guard yet, unlocks it in forkret().
//! * `ProcData` (memory size, page table, trapframe, open files, cwd)
//!   is private to the process. Its fields are `Cell`s, reached
//!   through `Current::data()`, so only the running process touches its
//!   own data, and holding a reference to it across calls that change it
//!   (exec, fdalloc, ...) is harmless. Inside this file, a process's
//!   data is also touched while no one else can: by fork before the
//!   child is runnable, and by wait/freeproc once the child is a zombie.
//!
//! The pid is an atomic: it is written only while the process is not
//! running, and read without p->lock (getpid, sleep locks, kill).
//!
//! Parent pointers live in WAIT, a SpinLock<Parents> that is the C
//! version's wait_lock: "wait_lock must be held when using p->parent"
//! is enforced by the type. It must be acquired before any p->lock.

use core::cell::{Cell, UnsafeCell};
use core::ffi::{c_char, c_int};
use core::marker::PhantomData;
use core::mem::size_of;
use core::num::NonZeroUsize;
use core::ops::{Deref, DerefMut};
use core::ptr::{self, NonNull, addr_of_mut};
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use crate::ffi::{self, kpanic};
use crate::error::{Error, Result};
use crate::file::FileRef;
use crate::fs::{IRef, fsinit, namei};
use crate::kalloc::PageBox;
use crate::log::begin_op;
use crate::param::{MAXVA, PGSIZE, TRAMPOLINE};
pub use crate::param::TRAPFRAME;
use crate::printk::Cstr;
use crate::riscv::{intr_get, intr_off, intr_on, r_tp, wfi};
use crate::spinlock::{SpinLock, SpinLockGuard, pop_off, push_off};
use crate::vm::{PTE_R, PTE_W, PageTable, PhysAddr, UserAddr, UserPageTable, kvmmap};

pub const NPROC: usize = 64; // maximum number of processes (param.h)
pub const NCPU: usize = 8; // maximum number of CPUs (param.h)
pub const NOFILE: usize = 16; // open files per process (param.h)
const ROOTDEV: c_int = 1; // device number of file system root disk (param.h)

// memlayout.h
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
pub struct Cpu {
    proc: Cell<Option<&'static Proc>>, // The process running on this cpu, or None.
    context: UnsafeCell<Context>,      // swtch() here to enter scheduler().
    pub noff: Cell<c_int>,             // Depth of push_off() nesting.
    pub intena: Cell<bool>,            // Were interrupts enabled before push_off()?
}

// Each hart uses only its own entry of cpus[], as mycpu() returns it.
// A kernel thread may move to another hart only by swtch(), with
// interrupts off, so it must not keep a &Cpu across sched(); only the
// scheduler, which never moves, keeps one. (Interrupts on the same
// hart are like reentrant calls, which Cells allow.) context is used
// only by swtch().
unsafe impl Sync for Cpu {}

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
///
/// The fields are Cells: the kernel uses the trapframe only from the
/// process that owns it (trampoline.S only while that process is in
/// user space), and through shared references.
#[repr(C)]
pub struct Trapframe {
    pub kernel_satp: Cell<u64>,   //   0: kernel page table
    pub kernel_sp: Cell<u64>,     //   8: top of process's kernel stack
    pub kernel_trap: Cell<u64>,   //  16: usertrap()
    pub epc: Cell<u64>,           //  24: saved user program counter
    pub kernel_hartid: Cell<u64>, //  32: saved kernel tp
    pub ra: Cell<u64>,            //  40
    pub sp: Cell<u64>,            //  48
    pub gp: Cell<u64>,            //  56
    pub tp: Cell<u64>,            //  64
    pub t0: Cell<u64>,            //  72
    pub t1: Cell<u64>,            //  80
    pub t2: Cell<u64>,            //  88
    pub s0: Cell<u64>,            //  96
    pub s1: Cell<u64>,            // 104
    pub a0: Cell<u64>,            // 112
    pub a1: Cell<u64>,            // 120
    pub a2: Cell<u64>,            // 128
    pub a3: Cell<u64>,            // 136
    pub a4: Cell<u64>,            // 144
    pub a5: Cell<u64>,            // 152
    pub a6: Cell<u64>,            // 160
    pub a7: Cell<u64>,            // 168
    pub s2: Cell<u64>,            // 176
    pub s3: Cell<u64>,            // 184
    pub s4: Cell<u64>,            // 192
    pub s5: Cell<u64>,            // 200
    pub s6: Cell<u64>,            // 208
    pub s7: Cell<u64>,            // 216
    pub s8: Cell<u64>,            // 224
    pub s9: Cell<u64>,            // 232
    pub s10: Cell<u64>,           // 240
    pub s11: Cell<u64>,           // 248
    pub t3: Cell<u64>,            // 256
    pub t4: Cell<u64>,            // 264
    pub t5: Cell<u64>,            // 272
    pub t6: Cell<u64>,            // 280
}

const _: () = {
    use core::mem::offset_of;
    assert!(size_of::<Trapframe>() == 288);
    assert!(offset_of!(Trapframe, a0) == 112);
    assert!(offset_of!(Trapframe, a7) == 168);
    assert!(offset_of!(Trapframe, t6) == 280);
};

impl Trapframe {
    // Every field is a Cell<u64>, for which all zeros is a valid value.
    const ZERO: Trapframe = unsafe { core::mem::zeroed() };

    /// Overwrite all of this trapframe with a copy of src.
    pub fn copy_from(&self, src: &Trapframe) {
        if ptr::eq(self, src) {
            return;
        }
        // Trapframe is all Cells, so writing through a shared reference
        // is allowed, and two distinct trapframes are distinct pages.
        unsafe { ptr::copy_nonoverlapping(src, self as *const Trapframe as *mut Trapframe, 1) };
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProcState {
    Unused,
    Used,
    Sleeping,
    Runnable,
    Running,
    Zombie,
}

/// The part of a process protected by p->lock.
pub struct ProcInner {
    pub state: ProcState,  // Process state
    pub chan: Option<Chan>, // If Some, sleeping on chan
    pub killed: bool,       // If true, have been killed
    pub xstate: c_int,      // Exit status to be returned to parent's wait
    context: Context,       // swtch() here to run process
    name: [u8; 16],         // Process name (debugging)
}

/// The part of a process private to it, so p->lock need not be held.
pub struct ProcData {
    sz: Cell<usize>,                      // Size of process memory (bytes)
    pagetable: Cell<Option<UserPageTable>>, // User page table
    // data page for trampoline.S. Set by allocproc() and taken by
    // freeproc(), while no one else uses the process.
    trapframe: UnsafeCell<Option<PageBox<Trapframe>>>,
    pub ofile: [Cell<Option<FileRef>>; NOFILE], // Open files
    pub cwd: Cell<Option<IRef>>,          // Current directory
}

/// Per-process state. (struct proc)
pub struct Proc {
    inner: SpinLock<ProcInner>, // p->lock, and the fields it protects
    pid: AtomicI32,             // Process ID
    data: ProcData,             // private to the process
}

// data is reached only by the process itself, or by this file while no
// one else can (see the top of the file).
unsafe impl Sync for Proc {}

impl Proc {
    const fn new() -> Proc {
        Proc {
            inner: SpinLock::new(
                c"proc",
                ProcInner {
                    state: ProcState::Unused,
                    chan: None,
                    killed: false,
                    xstate: 0,
                    context: Context::ZERO,
                    name: [0; 16],
                },
            ),
            pid: AtomicI32::new(0),
            data: ProcData {
                sz: Cell::new(0),
                pagetable: Cell::new(None),
                trapframe: UnsafeCell::new(None),
                ofile: [const { Cell::new(None) }; NOFILE],
                cwd: Cell::new(None),
            },
        }
    }

    /// Acquire p->lock.
    pub fn lock(&self) -> ProcGuard<'_> {
        ProcGuard {
            p: self,
            g: self.inner.lock(),
        }
    }

    /// The process name, for debugging.
    pub fn name(&self) -> [u8; 16] {
        self.lock().name
    }

    pub fn set_name(&self, b: &[u8]) {
        let mut name = [0; 16];
        let n = b.len().min(name.len() - 1);
        name[..n].copy_from_slice(&b[..n]);
        self.lock().name = name;
    }

    pub fn pid(&self) -> c_int {
        self.pid.load(Ordering::Relaxed)
    }

    pub fn setkilled(&self) {
        self.lock().killed = true;
    }

    pub fn killed(&self) -> bool {
        self.lock().killed
    }

    /// Virtual address of this process's kernel stack.
    pub fn kstack(&self) -> usize {
        kstack(proc_index(self))
    }
}

/// Holds p->lock and gives access to the fields it protects.
pub struct ProcGuard<'a> {
    p: &'a Proc,
    g: SpinLockGuard<'a, ProcInner>,
}

impl Deref for ProcGuard<'_> {
    type Target = ProcInner;
    fn deref(&self) -> &ProcInner {
        &self.g
    }
}

impl DerefMut for ProcGuard<'_> {
    fn deref_mut(&mut self) -> &mut ProcInner {
        &mut self.g
    }
}

impl ProcData {
    pub fn sz(&self) -> usize {
        self.sz.get()
    }

    /// Change the size of user memory without (de)allocating it, for
    /// lazy sbrk: vmfault() allocates pages below sz on demand.
    pub fn set_sz(&self, sz: usize) {
        if sz > TRAPFRAME {
            kpanic(c"set_sz");
        }
        self.sz.set(sz);
    }

    /// Run f on the user page table. (It is out of its Cell meanwhile,
    /// so f must not reach this process's page table another way.)
    fn with_pagetable<R>(&self, f: impl FnOnce(&mut UserPageTable) -> R) -> R {
        let Some(mut pt) = self.pagetable.take() else { kpanic(c"no page table") };
        let r = f(&mut pt);
        self.pagetable.set(Some(pt));
        r
    }

    /// The satp value for the user page table.
    pub fn satp(&self) -> u64 {
        self.with_pagetable(|pt| pt.satp())
    }

    /// Switch to a new user memory image of sz bytes, made for this
    /// process's trapframe. Returns the old one.
    pub fn set_image(&self, pagetable: UserPageTable, sz: usize) -> Option<UserPageTable> {
        if sz > TRAPFRAME {
            kpanic(c"set_image");
        }
        self.sz.set(sz);
        self.pagetable.replace(Some(pagetable))
    }

    /// Map the lazily allocated page containing user address va.
    /// Returns false if va is not such a page, or out of memory.
    pub fn fault(&self, va: UserAddr) -> bool {
        let sz = self.sz();
        self.with_pagetable(|pt| pt.fault(sz, va))
    }

    pub fn trapframe(&self) -> &Trapframe {
        // Changed only by allocproc() and freeproc(), before the process
        // runs and after it has exited.
        match unsafe { &*self.trapframe.get() } {
            Some(tf) => tf,
            None => kpanic(c"no trapframe"),
        }
    }

    /// The trapframe's physical address, for the page table to map.
    pub fn trapframe_pa(&self) -> PhysAddr {
        PhysAddr::of(NonNull::from(self.trapframe()))
    }

    /// Install a trapframe, or take it away, returning the old one.
    /// For allocproc() and freeproc(), whose guard says p->lock is held
    /// and the process is not running, so no one uses the trapframe.
    fn replace_trapframe(&self, _g: &ProcGuard<'_>, tf: Option<PageBox<Trapframe>>) -> Option<PageBox<Trapframe>> {
        unsafe { core::mem::replace(&mut *self.trapframe.get(), tf) }
    }

    /// Copy src to user address dst.
    #[inline(never)] // (called from many places)
    pub fn copyout(&self, dst: UserAddr, src: &[u8]) -> Result<()> {
        let sz = self.sz();
        self.with_pagetable(|pt| pt.copyout(sz, dst, src))
    }

    /// Copy dst.len() bytes from user address src into dst.
    #[inline(never)] // (called from many places)
    pub fn copyin(&self, dst: &mut [u8], src: UserAddr) -> Result<()> {
        let sz = self.sz();
        self.with_pagetable(|pt| pt.copyin(sz, dst, src))
    }

    /// Copy a nul-terminated string from user address src into dst.
    /// Returns its length, not including the nul.
    #[inline(never)] // (called from many places)
    pub fn copyinstr(&self, dst: &mut [c_char], src: UserAddr) -> Result<usize> {
        let sz = self.sz();
        self.with_pagetable(|pt| pt.copyinstr(sz, dst, src))
    }
}

/// The process running on this CPU, as returned by current(). Only
/// through it can a process reach its private data.
///
/// Not Send or Sync, so it cannot be stored where another process
/// could pick it up.
#[derive(Clone, Copy)]
pub struct Current {
    p: &'static Proc,
    _not_send: PhantomData<*const ()>,
}

impl Deref for Current {
    type Target = Proc;
    fn deref(&self) -> &Proc {
        self.p
    }
}

impl Current {
    pub fn data(&self) -> &'static ProcData {
        &self.p.data
    }
}

// Exported under their C names so the tables can be inspected from gdb.
#[unsafe(no_mangle)]
pub static cpus: [Cpu; NCPU] = [const {
    Cpu {
        proc: Cell::new(None),
        context: UnsafeCell::new(Context::ZERO),
        noff: Cell::new(0),
        intena: Cell::new(false),
    }
}; NCPU];

#[unsafe(no_mangle)]
pub static proc: [Proc; NPROC] = [const { Proc::new() }; NPROC];

/// The first user process, made by userinit() in the first free slot.
fn initproc() -> &'static Proc {
    &proc[0]
}

static NEXTPID: SpinLock<c_int> = SpinLock::new(c"nextpid", 1);

/// Each process's parent, indexed like `proc`.
pub struct Parents {
    parent: [Option<&'static Proc>; NPROC],
}

// helps ensure that wakeups of wait()ing
// parents are not lost. helps obey the
// memory model when using a parent pointer.
// must be acquired before any p->lock.
static WAIT: SpinLock<Parents> = SpinLock::new(c"wait_lock", Parents { parent: [None; NPROC] });

unsafe extern "C" {
    // swtch.S
    fn swtch(old: *mut Context, new: *mut Context);
    // trampoline.S
    static mut userret: [u8; 0];
}

fn proc_index(p: &Proc) -> usize {
    let i = (p as *const Proc as usize).wrapping_sub(proc.as_ptr() as usize) / size_of::<Proc>();
    if i >= NPROC || !ptr::eq(&proc[i], p) {
        kpanic(c"proc: not a proc");
    }
    i
}

// Allocate a page for each process's kernel stack.
// Map it high in memory, followed by an invalid
// guard page.
pub fn proc_mapstacks(kpgtbl: &mut PageTable) {
    for i in 0..NPROC {
        let Some(stack) = PageBox::new() else { kpanic(c"kalloc") };
        // The stacks are never freed.
        unsafe { kvmmap(kpgtbl, kstack(i), PhysAddr::of(stack.into_raw()), PGSIZE, PTE_R | PTE_W) };
    }
}

// initialize the proc table.
pub fn procinit() {
    // The table, NEXTPID and WAIT are initialized statically.
}

// Must be called with interrupts disabled,
// to prevent race with process being moved
// to a different CPU.
pub fn cpuid() -> c_int {
    r_tp() as c_int
}

// Return this CPU's cpu struct.
// Interrupts must be disabled (see Cpu).
pub fn mycpu() -> &'static Cpu {
    if intr_get() {
        kpanic(c"mycpu: interruptible");
    }
    mycpu_intr_off()
}

/// mycpu(), for callers that have just turned interrupts off or
/// checked that they are (push_off, pop_off).
pub(crate) fn mycpu_intr_off() -> &'static Cpu {
    match cpus.get(cpuid() as usize) {
        Some(c) => c,
        None => kpanic(c"mycpu"),
    }
}

// Return the current process, or None if none.
pub fn myproc() -> Option<&'static Proc> {
    push_off();
    let p = mycpu().proc.get();
    pop_off();
    p
}

/// The current process, for code that only runs in a process's context
/// (system calls, sleep): panics if there is none.
pub fn current() -> Current {
    match myproc() {
        Some(p) => Current { p, _not_send: PhantomData },
        None => kpanic(c"no current process"),
    }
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
// If there are no free procs, or a memory allocation fails, return None.
fn allocproc() -> Option<ProcGuard<'static>> {
    let mut g = proc.iter().map(Proc::lock).find(|g| g.state == ProcState::Unused)?;
    let p = g.p;

    p.pid.store(allocpid(), Ordering::Relaxed);
    g.state = ProcState::Used;

    // Allocate a trapframe page.
    let Some(tf) = PageBox::new_with(Trapframe::ZERO) else {
        freeproc(&mut g);
        return None;
    };
    p.data.replace_trapframe(&g, Some(tf));

    // An empty user page table. freeproc() frees the trapframe only
    // after the page table.
    let Some(pagetable) = (unsafe { UserPageTable::new(p.data.trapframe_pa()) }) else {
        freeproc(&mut g);
        return None;
    };
    p.data.pagetable.set(Some(pagetable));

    // Set up new context to start executing at forkret,
    // which returns to user space.
    let context = Context {
        ra: forkret as *const () as usize as u64,
        sp: (p.kstack() + PGSIZE) as u64,
        s: [0; 12],
    };
    g.context = context;

    Some(g)
}

// free a proc structure and the data hanging from it,
// including user pages.
// p->lock must be held, which the guard argument proves, and p must
// not be running: it is a zombie, or allocproc() is giving up on it.
fn freeproc(g: &mut ProcGuard<'_>) {
    let d = &g.p.data;
    drop(d.pagetable.take()); // frees the user memory
    // Then the trapframe, now that the page table that mapped it is gone.
    drop(d.replace_trapframe(g, None));
    d.sz.set(0);
    g.name = [0; 16];
    g.p.pid.store(0, Ordering::Relaxed);
    g.chan = None;
    g.killed = false;
    g.xstate = 0;
    g.state = ProcState::Unused;
}

// Set up first user process.
pub fn userinit() {
    let Some(mut g) = allocproc() else { kpanic(c"userinit") };
    if !ptr::eq(g.p, initproc()) {
        kpanic(c"userinit: not proc[0]");
    }

    g.p.data.cwd.set(namei(b"/"));

    g.state = ProcState::Runnable;
}

// Grow or shrink user memory by n bytes.
pub fn growproc(n: c_int) -> Result<()> {
    let d = current().data();
    let mut sz = d.sz();

    if n > 0 {
        let new = sz + n as usize;
        sz = d.with_pagetable(|pt| pt.grow(sz, new, PTE_W)).ok_or(Error)?;
    } else if n < 0 {
        let new = sz.wrapping_add(n as isize as usize);
        sz = d.with_pagetable(|pt| pt.shrink(sz, new));
    }
    d.set_sz(sz);
    Ok(())
}

// Create a new process, copying the parent.
// Sets up child kernel stack to return as if from fork() system call.
// Returns the child's pid.
pub fn kfork() -> Result<c_int> {
    let p = current();
    let d = p.data();
    let name = p.name(); // (before taking the child's lock)

    // Allocate process.
    let mut g = allocproc().ok_or(Error)?;
    let np = g.p;
    // The child is not runnable yet, and its lock is held.
    let nd = &np.data;

    // Copy user memory from parent to child.
    if !d.with_pagetable(|pt| nd.with_pagetable(|npt| npt.copy_from(pt, d.sz()))) {
        freeproc(&mut g);
        return Err(Error);
    }
    nd.sz.set(d.sz());

    // copy saved user registers.
    nd.trapframe().copy_from(d.trapframe());

    // Cause fork to return 0 in the child.
    nd.trapframe().a0.set(0);

    // increment reference counts on open file descriptors.
    for (nf, of) in nd.ofile.iter().zip(&d.ofile) {
        let f = of.take();
        nf.set(f.clone()); // filedup
        of.set(f);
    }
    let cwd = d.cwd.take();
    nd.cwd.set(cwd.clone()); // idup
    d.cwd.set(cwd);

    g.name = name;

    let pid = np.pid();

    drop(g);

    WAIT.lock().parent[proc_index(np)] = Some(p.p);

    np.lock().state = ProcState::Runnable;

    Ok(pid)
}

// Pass p's abandoned children to init.
// Caller must hold wait_lock, which the guard argument proves.
fn reparent(p: &Proc, parents: &mut SpinLockGuard<'_, Parents>) {
    for pp in parents.parent.iter_mut() {
        if pp.is_some_and(|pp| ptr::eq(pp, p)) {
            *pp = Some(initproc());
            wakeup(Chan::of(initproc()));
        }
    }
}

// Exit the current process.  Does not return.
// An exited process remains in the zombie state
// until its parent calls wait().
pub fn kexit(status: c_int) -> ! {
    let p = current();
    let d = p.data();

    if ptr::eq(p.p, initproc()) {
        kpanic(c"init exiting");
    }

    // Close all open files.
    for of in &d.ofile {
        drop(of.take()); // fileclose
    }

    {
        let _op = begin_op();
        drop(d.cwd.take()); // iput
    }

    let mut parents = WAIT.lock();

    // Give any children to init.
    reparent(&p, &mut parents);

    // Parent might be sleeping in wait().
    if let Some(parent) = parents.parent[proc_index(&p)] {
        wakeup(Chan::of(parent));
    }

    let mut g = p.lock();

    g.xstate = status;
    g.state = ProcState::Zombie;

    drop(parents);

    // Jump into the scheduler, never to return.
    sched(&mut g);
    kpanic(c"zombie exit");
}

// Wait for a child process to exit and return its pid.
// Fails if this process has no children.
pub fn kwait(addr: UserAddr) -> Result<c_int> {
    let p = current();

    let mut parents = WAIT.lock();

    loop {
        // Scan through table looking for exited children.
        let mut havekids = false;
        for (i, pp) in proc.iter().enumerate() {
            if !parents.parent[i].is_some_and(|parent| ptr::eq(parent, p.p)) {
                continue;
            }
            // make sure the child isn't still in exit() or swtch().
            let mut g = pp.lock();

            havekids = true;
            if g.state == ProcState::Zombie {
                // Found one.
                let pid = pp.pid();
                if !addr.is_null() {
                    p.data().copyout(addr, &g.xstate.to_ne_bytes())?;
                }
                parents.parent[i] = None;
                freeproc(&mut g);
                return Ok(pid);
            }
        }

        // No point waiting if we don't have any children.
        if !havekids || p.killed() {
            return Err(Error);
        }

        // Wait for a child to exit.
        parents = sleep_on(Chan::of(p.p), parents); //DOC: wait-sleep
    }
}

// Per-CPU process scheduler.
// Each CPU calls scheduler() after setting itself up.
// Scheduler never returns.  It loops, doing:
//  - choose a process to run.
//  - swtch to start running that process.
//  - eventually that process transfers control
//    via swtch back to the scheduler.
pub fn scheduler() -> ! {
    // The scheduler never moves to another hart, so it may keep c.
    let c = mycpu();

    c.proc.set(None);
    loop {
        // The most recent process to run may have had interrupts
        // turned off; enable them to avoid a deadlock if all
        // processes are waiting. Then turn them back off
        // to avoid a possible race between an interrupt
        // and wfi.
        intr_on();
        intr_off();

        let mut found = false;
        for p in &proc {
            let mut g = p.lock();
            if g.state == ProcState::Runnable {
                // Switch to chosen process.  It is the process's job
                // to release its lock and then reacquire it
                // before jumping back to us.
                g.state = ProcState::Running;
                c.proc.set(Some(p));
                // Both contexts are saved ones: ours, and p's, which
                // p->lock protects.
                unsafe { swtch(c.context.get(), &mut g.context) };

                // Don't re-enable interrupts on release.
                c.intena.set(false);

                // Process is done running for now.
                // It should have changed its p->state before coming back.
                c.proc.set(None);
                found = true;
            }
        }
        if !found {
            // nothing to run; stop running on this core until an interrupt.
            wfi();
        }
    }
}

// Switch to scheduler.  Must hold only p->lock (the guard argument)
// and have changed proc->state. Saves and restores
// intena because intena is a property of this
// kernel thread, not this CPU. It should
// be proc->intena and proc->noff, but that would
// break in the few places where a lock is held but
// there's no process.
pub fn sched(g: &mut ProcGuard<'_>) {
    let p = current();

    if !ptr::eq(g.p, p.p) {
        kpanic(c"sched: not the current process");
    }
    if mycpu().noff.get() != 1 {
        kpanic(c"sched locks");
    }
    if g.state == ProcState::Running {
        kpanic(c"sched RUNNING");
    }
    if intr_get() {
        kpanic(c"sched interruptible");
    }

    // mycpu() is re-read after swtch: we may resume on another CPU.
    let intena = mycpu().intena.get();
    // Our context, under p->lock, and this cpu's scheduler's.
    unsafe { swtch(&mut g.context, mycpu().context.get()) };
    mycpu().intena.set(intena);
}

// Give up the CPU for one scheduling round.
pub fn yield_() {
    let p = current();
    let mut g = p.lock();
    g.state = ProcState::Runnable;
    sched(&mut g);
}

// A fork child's very first scheduling by scheduler()
// will swtch to forkret.
extern "C" fn forkret() -> ! {
    static FIRST: AtomicBool = AtomicBool::new(true);

    let p = current();

    // Still holding p->lock from scheduler, whose guard runs again only
    // after a sched() of ours has locked it again.
    unsafe { p.inner.force_unlock() };

    if FIRST.swap(false, Ordering::Relaxed) {
        // File system initialization must be run in the context of a
        // regular process (e.g., because it calls sleep), and thus cannot
        // be run from main().
        fsinit(ROOTDEV);

        // We can invoke kexec() now that file system is initialized.
        // Put the return value (argc) of kexec into a0.
        let Ok(argc) = ffi::kexec(c"/init", &[c"/init"]) else {
            kpanic(c"exec");
        };
        p.data().trapframe().a0.set(argc as u64);
    }

    // return to user space, mimicing usertrap()'s return.
    crate::trap::prepare_return();
    let satp = p.data().satp();
    let userret_offset = addr_of_mut!(userret) as usize - addr_of_mut!(ffi::trampoline) as usize;
    unsafe {
        let trampoline_userret: extern "C" fn(u64) -> ! = core::mem::transmute(TRAMPOLINE + userret_offset);
        trampoline_userret(satp)
    }
}

/// A wait channel: the address of the object that sleepers wait on,
/// as in C, where any pointer will do. Made from a reference, so it is
/// never zero. (Objects of size 0 may share an address; don't use one.)
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Chan(NonZeroUsize);

impl Chan {
    pub fn of<T: ?Sized>(x: &T) -> Chan {
        Chan(NonNull::from(x).addr())
    }
}

/// Wait on chan, releasing g while asleep, and return g's lock held
/// again. The caller rechecks its condition, as in C:
///
///     while !cond(&g) { g = sleep_on(chan, g); }
///
/// is sleep_prepare(chan); release(lk); sleep(); acquire(lk). Because
/// sleep_prepare() runs while g is still held, a wakeup() that comes
/// after the caller saw the condition false, but before sleep(), is not
/// lost: it clears p->chan, and sleep() then returns at once.
pub fn sleep_on<'a, T>(chan: Chan, g: SpinLockGuard<'a, T>) -> SpinLockGuard<'a, T> {
    let lk = SpinLockGuard::spinlock(&g);
    sleep_prepare(chan);
    drop(g);
    sleep();
    lk.lock()
}

// Register current process as waiting for wakeups on chan.
fn sleep_prepare(chan: Chan) {
    let p = current();

    let mut g = p.lock();
    g.chan = Some(chan);
}

// Put the thread to sleep.  Assumes sleep_prepare() was called before.
// If the channel registered by sleep_prepare() has been woken up in
// the meantime, do not go to sleep, and instead return immediately.
fn sleep() {
    let p = current();

    let mut g = p.lock();
    if g.chan.is_some() {
        g.state = ProcState::Sleeping;
        sched(&mut g);
    }
}

// Wake up all processes sleeping on channel chan.
pub fn wakeup(chan: Chan) {
    for p in &proc {
        let mut g = p.lock();
        if g.chan == Some(chan) {
            // If the process is waiting for wakeups on this channel,
            // signal that the wakeup happened by clearing p->chan.
            g.chan = None;

            // If this waiting process has gotten so far as to actually
            // go to sleep, also set it back to RUNNING.
            if g.state == ProcState::Sleeping {
                g.state = ProcState::Runnable;
            }
        }
    }
}

// Kill the process with the given pid.
// The victim won't exit until it tries to return
// to user space (see usertrap() in trap.c).
pub fn kkill(pid: c_int) -> Result<()> {
    if pid == 0 {
        return Err(Error);
    }

    for p in &proc {
        let mut g = p.lock();
        if p.pid() == pid {
            g.killed = true;
            if g.state == ProcState::Sleeping {
                // Wake process from sleep().
                g.state = ProcState::Runnable;
            }
            return Ok(());
        }
    }
    Err(Error)
}

// Print a process listing to console.  For debugging.
// Runs when user types ^P on console.
// Doesn't wait for locks, to avoid wedging a stuck machine further.
pub fn procdump() {
    printk!("\n");
    for p in &proc {
        let Some(g) = p.inner.try_lock() else {
            printk!("{} (locked)\n", p.pid());
            continue;
        };
        let (state, name) = (g.state, g.name);
        drop(g);
        let state = match state {
            ProcState::Unused => continue,
            ProcState::Used => "used",
            ProcState::Sleeping => "sleep ",
            ProcState::Runnable => "runble",
            ProcState::Running => "run   ",
            ProcState::Zombie => "zombie",
        };
        printk!("{} {} {}\n", p.pid(), state, Cstr(name.as_ptr() as *const c_char));
    }
}
