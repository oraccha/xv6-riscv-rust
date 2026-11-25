//! Sleeping locks: long-term locks for processes.
//!
//! Rust port of kernel/sleeplock.c. `SleepLock<T>` owns the data it
//! protects, like `SpinLock<T>`.

use core::cell::UnsafeCell;
use core::ffi::{CStr, c_int, c_void};
use core::ops::{Deref, DerefMut};

use crate::ffi;
use crate::spinlock::SpinLock;

/// A sleeping lock that owns the data it protects. Waiters sleep
/// instead of spinning, so it may be held across disk I/O, and only
/// by a process.
pub struct SleepLock<T> {
    state: SpinLock<SleepState>, // protects locked and pid
    data: UnsafeCell<T>,
}

struct SleepState {
    locked: bool, // Is the lock held?
    pid: c_int,   // Process holding lock (for debugging)
}

// The lock serializes all access to `data` across processes.
unsafe impl<T: Send> Sync for SleepLock<T> {}

impl<T> SleepLock<T> {
    pub const fn new(name: &'static CStr, data: T) -> Self {
        SleepLock {
            state: SpinLock::new(name, SleepState { locked: false, pid: 0 }),
            data: UnsafeCell::new(data),
        }
    }

    // Waiters sleep on the lock's address.
    fn chan(&self) -> *mut c_void {
        self as *const Self as *mut c_void
    }

    pub fn lock(&self) -> SleepLockGuard<'_, T> {
        let mut st = self.state.lock();
        while st.locked {
            ffi::sleep_prepare(self.chan());
            drop(st);
            ffi::sleep();
            st = self.state.lock();
        }
        st.locked = true;
        st.pid = mypid();
        SleepLockGuard { lock: self }
    }

    /// Read the data if no one holds the lock, without taking it (so
    /// there is no wakeup() on the way out). The state spinlock is held
    /// meanwhile, so no one can take the lock during f.
    pub fn peek<R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
        let st = self.state.lock();
        if st.locked {
            return None;
        }
        Some(f(unsafe { &*self.data.get() }))
    }
}

pub struct SleepLockGuard<'a, T> {
    lock: &'a SleepLock<T>,
}

impl<T> Deref for SleepLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for SleepLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for SleepLockGuard<'_, T> {
    fn drop(&mut self) {
        let mut st = self.lock.state.lock();
        st.locked = false;
        st.pid = 0;
        ffi::wakeup(self.lock.chan());
    }
}

fn mypid() -> c_int {
    ffi::current().pid()
}
