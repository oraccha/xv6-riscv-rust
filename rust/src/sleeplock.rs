//! Sleeping locks: long-term locks for processes.
//!
//! Rust port of kernel/sleeplock.c. `struct sleeplock` is embedded in C
//! structs (inode, buf), so it keeps the C layout and the defs.h
//! functions take raw pointers.

use core::ffi::{c_char, c_int, c_void};
use core::ptr;

use crate::ffi;
use crate::spinlock::{Spinlock, acquire, initlock, release};

/// struct sleeplock (kernel/sleeplock.h)
#[repr(C)]
pub struct Sleeplock {
    pub locked: u32,  // Is the lock held?
    pub lk: Spinlock, // spinlock protecting this sleep lock

    // For debugging:
    pub name: *const c_char, // Name of lock.
    pub pid: c_int,          // Process holding lock
}

impl Sleeplock {
    /// An all-zero lock, for statics that are set up with
    /// initsleeplock() at boot (keeps them in .bss).
    pub const fn zeroed() -> Self {
        Sleeplock {
            locked: 0,
            lk: Spinlock::zeroed(),
            name: ptr::null(),
            pid: 0,
        }
    }
}

const _: () = {
    use core::mem::{offset_of, size_of};
    assert!(size_of::<Sleeplock>() == 48);
    assert!(offset_of!(Sleeplock, lk) == 8);
    assert!(offset_of!(Sleeplock, name) == 32);
    assert!(offset_of!(Sleeplock, pid) == 40);
};

/// Holds `lk->lk` and releases it when dropped.
struct Held(*mut Spinlock);

impl Held {
    unsafe fn new(lk: *mut Sleeplock) -> Held {
        let spin = unsafe { &raw mut (*lk).lk };
        unsafe { acquire(spin) };
        Held(spin)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        unsafe { release(self.0) };
    }
}

fn mypid() -> c_int {
    unsafe { (*ffi::myproc()).pid }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn initsleeplock(lk: *mut Sleeplock, name: *const c_char) {
    unsafe {
        initlock(&raw mut (*lk).lk, c"sleep lock".as_ptr());
        (*lk).name = name;
        (*lk).locked = 0;
        (*lk).pid = 0;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acquiresleep(lk: *mut Sleeplock) {
    unsafe {
        let mut held = Held::new(lk);
        while ptr::read_volatile(&raw const (*lk).locked) != 0 {
            ffi::sleep_prepare(lk as *mut c_void);
            drop(held);
            ffi::sleep();
            held = Held::new(lk);
        }
        (*lk).locked = 1;
        (*lk).pid = mypid();
        drop(held);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn releasesleep(lk: *mut Sleeplock) {
    unsafe {
        let _held = Held::new(lk);
        (*lk).locked = 0;
        (*lk).pid = 0;
        ffi::wakeup(lk as *mut c_void);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn holdingsleep(lk: *mut Sleeplock) -> c_int {
    unsafe {
        let _held = Held::new(lk);
        ((*lk).locked != 0 && (*lk).pid == mypid()) as c_int
    }
}
