//! Mutual exclusion spin locks.
//!
//! Rust port of kernel/spinlock.c. The lock keeps the C layout of
//! `struct spinlock` because C code embeds it in its own structs and
//! passes pointers to it; the functions keep the defs.h signatures.

use core::cell::UnsafeCell;
use core::ffi::{CStr, c_char, c_int};
use core::ops::{Deref, DerefMut};
use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::ffi::{self, Cpu};
use crate::riscv::{SSTATUS_SIE, intr_get, intr_on, rc_sstatus};

/// struct spinlock (kernel/spinlock.h)
#[repr(C)]
pub struct Spinlock {
    pub locked: u32, // Is the lock held?

    // For debugging:
    pub name: *const c_char, // Name of lock.
    pub cpu: *mut Cpu,       // The cpu holding the lock.
}

impl Spinlock {
    pub const fn zeroed() -> Self {
        Spinlock {
            locked: 0,
            name: ptr::null(),
            cpu: ptr::null_mut(),
        }
    }

    /// An unlocked lock with its name already set, so a `static` needs
    /// no initlock() call at boot.
    pub const fn named(name: &'static CStr) -> Self {
        Spinlock {
            locked: 0,
            name: name.as_ptr(),
            cpu: ptr::null_mut(),
        }
    }
}

/// A spin lock that owns the data it protects, for use from Rust.
///
/// It is built on the same `Spinlock` and acquire()/release() as the C
/// code, so it disables interrupts while held and holding() works on it.
/// The data can only be reached through the guard returned by lock(),
/// and the lock is released when the guard is dropped.
pub struct SpinLock<T> {
    lock: UnsafeCell<Spinlock>,
    data: UnsafeCell<T>,
}

// The lock serializes all access to `data` across harts.
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl<T> SpinLock<T> {
    pub const fn new(name: &'static CStr, data: T) -> Self {
        SpinLock {
            lock: UnsafeCell::new(Spinlock::named(name)),
            data: UnsafeCell::new(data),
        }
    }

    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        unsafe { acquire(self.lock.get()) };
        SpinLockGuard { lock: self }
    }
}

pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
}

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
        unsafe { release(self.lock.lock.get()) };
    }
}

/// View `lk->locked` as an atomic. C code never touches it directly,
/// only through acquire/release/holding below.
unsafe fn locked(lk: *mut Spinlock) -> &'static AtomicU32 {
    unsafe { AtomicU32::from_ptr(&raw mut (*lk).locked) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn initlock(lk: *mut Spinlock, name: *const c_char) {
    unsafe {
        (*lk).name = name;
        (*lk).locked = 0;
        (*lk).cpu = ptr::null_mut();
    }
}

/// Acquire the lock.
/// Loops (spins) until the lock is acquired.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn acquire(lk: *mut Spinlock) {
    push_off(); // disable interrupts to avoid deadlock.
    unsafe {
        if holding(lk) != 0 {
            ffi::kpanic(c"acquire");
        }

        // An atomic swap with acquire ordering (amoswap.w.aq): loads and
        // stores of the critical section can't move before this point.
        while locked(lk).swap(1, Ordering::Acquire) != 0 {
            core::hint::spin_loop();
        }

        // Record info about lock acquisition for holding() and debugging.
        (*lk).cpu = ffi::mycpu();
    }
}

/// Release the lock.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn release(lk: *mut Spinlock) {
    unsafe {
        if holding(lk) == 0 {
            ffi::kpanic(c"release");
        }

        (*lk).cpu = ptr::null_mut();

        // A single store with release ordering (fence rw,w; sw zero): all
        // stores of the critical section are visible before the lock is
        // seen as free.
        locked(lk).store(0, Ordering::Release);
    }

    pop_off();
}

/// Check whether this cpu is holding the lock.
/// Interrupts must be off.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn holding(lk: *mut Spinlock) -> c_int {
    unsafe {
        // Plain (relaxed) read, like the C version's lk->locked.
        let held = locked(lk).load(Ordering::Relaxed) != 0 && (*lk).cpu == ffi::mycpu();
        held as c_int
    }
}

// push_off/pop_off are like intr_off()/intr_on() except that they are matched:
// it takes two pop_off()s to undo two push_off()s.  Also, if interrupts
// are initially off, then push_off, pop_off leaves them off.

#[unsafe(no_mangle)]
pub extern "C" fn push_off() {
    // disable interrupts to prevent an involuntary context
    // switch while using mycpu().
    let flags = rc_sstatus(SSTATUS_SIE);
    let old = (flags & SSTATUS_SIE != 0) as i32;

    unsafe {
        let c = ffi::mycpu();
        if (*c).noff == 0 {
            (*c).intena = old;
        }
        (*c).noff += 1;
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pop_off() {
    unsafe {
        let c = ffi::mycpu();
        if intr_get() {
            ffi::kpanic(c"pop_off - interruptible");
        }
        if (*c).noff < 1 {
            ffi::kpanic(c"pop_off");
        }
        (*c).noff -= 1;
        if (*c).noff == 0 && (*c).intena != 0 {
            intr_on();
        }
    }
}
