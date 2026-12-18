//! A value set once and only read afterwards.
//!
//! For state that boot code fills in before anyone uses it, such as
//! the superblock, in place of a `static mut`: set() may be called once,
//! and get() returns None until it has been.

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU8, Ordering};

use crate::ffi::kpanic;

const EMPTY: u8 = 0;
const SETTING: u8 = 1;
const SET: u8 = 2;

pub struct Once<T> {
    state: AtomicU8,
    value: UnsafeCell<MaybeUninit<T>>,
}

// value is written once, by the set() that moved state from EMPTY to
// SETTING, and read only after state is SET (with acquire/release
// ordering), when it never changes again.
unsafe impl<T: Send + Sync> Sync for Once<T> {}

impl<T> Once<T> {
    pub const fn new() -> Once<T> {
        Once {
            state: AtomicU8::new(EMPTY),
            value: UnsafeCell::new(MaybeUninit::uninit()),
        }
    }

    /// Set the value. Panics if it was already set.
    pub fn set(&self, value: T) {
        if self.state.compare_exchange(EMPTY, SETTING, Ordering::Relaxed, Ordering::Relaxed).is_err() {
            kpanic(c"Once: set twice");
        }
        // Only this call got SETTING, and no one reads before SET.
        unsafe { (*self.value.get()).write(value) };
        self.state.store(SET, Ordering::Release);
    }

    /// The value, if it has been set.
    pub fn get(&self) -> Option<&T> {
        if self.state.load(Ordering::Acquire) != SET {
            return None;
        }
        // SET: written, and never written again.
        Some(unsafe { (*self.value.get()).assume_init_ref() })
    }
}
