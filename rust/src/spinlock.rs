//! Mutual exclusion spin locks.
//!
//! Rust port of kernel/spinlock.c. `RawLock` is struct spinlock, with
//! acquire()/release()/holding() as methods; `SpinLock<T>` wraps it
//! with the data it protects, reached only through the guard that
//! lock() returns.

use core::cell::UnsafeCell;
use core::ffi::{CStr, c_char};
use core::ops::{Deref, DerefMut};
use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

use crate::ffi::{self, Cpu};
use crate::proc::mycpu_intr_off;
use crate::riscv::{intr_get, intr_off_was_on, intr_on};

/// struct spinlock (kernel/spinlock.h)
///
/// (locked is a u32, not a bool: RISC-V has word-sized amoswap, but not
/// a byte-sized one.)
struct RawLock {
    locked: AtomicU32, // Is the lock held?

    // For debugging:
    #[allow(dead_code)]
    name: *const c_char, // Name of lock. (a &'static CStr, kept thin)
    cpu: AtomicPtr<Cpu>, // The cpu holding the lock.
}

impl RawLock {
    const fn new(name: &'static CStr) -> Self {
        RawLock {
            locked: AtomicU32::new(0),
            name: name.as_ptr(),
            cpu: AtomicPtr::new(ptr::null_mut()),
        }
    }

    /// Acquire the lock.
    /// Loops (spins) until the lock is acquired.
    fn acquire(&self) {
        let c = cpu_ptr(push_off_cpu()); // disable interrupts to avoid deadlock.
        if self.held_by(c) {
            ffi::kpanic(c"acquire");
        }

        // An atomic swap with acquire ordering (amoswap.w.aq): loads and
        // stores of the critical section can't move before this point.
        while self.locked.swap(1, Ordering::Acquire) != 0 {
            core::hint::spin_loop();
        }

        // Record info about lock acquisition for holding() and debugging.
        self.cpu.store(c, Ordering::Relaxed);
    }

    /// Acquire the lock if no one (this cpu included) holds it.
    fn try_acquire(&self) -> bool {
        let c = cpu_ptr(push_off_cpu());
        if self.locked.swap(1, Ordering::Acquire) != 0 {
            pop_off();
            return false;
        }
        self.cpu.store(c, Ordering::Relaxed);
        true
    }

    /// Release the lock.
    ///
    /// # Safety
    /// The caller must have the right to end the critical section: it
    /// is a guard's release, or the guard is in a kernel thread that will
    /// never use or drop it.
    #[inline(never)] // (inlined, it would be in every guard's drop)
    unsafe fn release(&self) {
        let c = ffi::mycpu();
        if !self.held_by(cpu_ptr(c)) {
            ffi::kpanic(c"release");
        }

        self.cpu.store(ptr::null_mut(), Ordering::Relaxed);

        // A single store with release ordering (fence rw,w; sw zero): all
        // stores of the critical section are visible before the lock is
        // seen as free.
        self.locked.store(0, Ordering::Release);

        pop_off_cpu(c);
    }

    /// Check whether cpu c (this cpu) is holding the lock. (holding)
    /// Interrupts must be off.
    fn held_by(&self, c: *mut Cpu) -> bool {
        // Plain (relaxed) reads, like the C version's.
        self.locked.load(Ordering::Relaxed) != 0 && self.cpu.load(Ordering::Relaxed) == c
    }
}

/// A cpu, as recorded in a lock (compared, never dereferenced).
fn cpu_ptr(c: &Cpu) -> *mut Cpu {
    c as *const Cpu as *mut Cpu
}

/// A spin lock that owns the data it protects.
///
/// It disables interrupts while held. The data can only be reached
/// through the guard returned by lock(), and the lock is released when
/// the guard is dropped.
pub struct SpinLock<T> {
    lock: RawLock,
    data: UnsafeCell<T>,
}

// The lock serializes all access to `data` across harts.
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl<T> SpinLock<T> {
    pub const fn new(name: &'static CStr, data: T) -> Self {
        SpinLock {
            lock: RawLock::new(name),
            data: UnsafeCell::new(data),
        }
    }

    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        self.lock.acquire();
        SpinLockGuard { lock: self }
    }

    /// Lock it if no one (this cpu included) holds it.
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        self.lock.try_acquire().then_some(SpinLockGuard { lock: self })
    }

    /// Release the lock, which this cpu holds through a guard in
    /// another kernel thread. (A process's first run, in forkret(),
    /// ends the critical section that the scheduler's guard began.)
    ///
    /// # Safety
    /// That guard must never be used or dropped.
    pub unsafe fn force_unlock(&self) {
        unsafe { self.lock.release() };
    }
}

pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
}

impl<'a, T> SpinLockGuard<'a, T> {
    /// The lock that g holds. (Not a method, so that it can't hide one
    /// of T's.)
    pub fn spinlock(g: &Self) -> &'a SpinLock<T> {
        g.lock
    }
}

// While the guard exists the lock is held, so no one else reaches data.
impl<T> Deref for SpinLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        // This is the guard's release.
        unsafe { self.lock.lock.release() };
    }
}

// push_off/pop_off are like intr_off()/intr_on() except that they are matched:
// it takes two pop_off()s to undo two push_off()s.  Also, if interrupts
// are initially off, then push_off, pop_off leaves them off.

pub fn push_off() {
    push_off_cpu();
}

/// push_off(), returning this cpu.
fn push_off_cpu() -> &'static Cpu {
    // disable interrupts to prevent an involuntary context
    // switch while using mycpu().
    let old = intr_off_was_on();

    let c = mycpu_intr_off();
    if c.noff.get() == 0 {
        c.intena.set(old);
    }
    c.noff.set(c.noff.get() + 1);
    c
}

pub fn pop_off() {
    if intr_get() {
        ffi::kpanic(c"pop_off - interruptible");
    }
    pop_off_cpu(mycpu_intr_off());
}

/// pop_off() for this cpu, c.
fn pop_off_cpu(c: &Cpu) {
    if c.noff.get() < 1 {
        ffi::kpanic(c"pop_off");
    }
    c.noff.set(c.noff.get() - 1);
    if c.noff.get() == 0 && c.intena.get() {
        intr_on();
    }
}
