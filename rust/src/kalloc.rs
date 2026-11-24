//! Physical memory allocator, for user processes,
//! kernel stacks, page-table pages,
//! and pipe buffers. Allocates whole 4096-byte pages.
//!
//! Rust port of kernel/kalloc.c. Exports kinit/kalloc/kfree with the
//! same C signatures, so the rest of the kernel is unchanged.

use core::ffi::c_void;
use core::ptr::{self, addr_of_mut};

use crate::ffi;
use crate::spinlock::{Spinlock, acquire, initlock, release};
use crate::param::{PGSIZE, PHYSTOP, pg_round_up};

/// A free page; the first word links to the next free page.
#[repr(C)]
struct Run {
    next: *mut Run,
}

struct Kmem {
    lock: Spinlock,
    freelist: *mut Run,
}

// Shared by all harts; every access to `freelist` happens with `lock` held.
static mut KMEM: Kmem = Kmem {
    lock: Spinlock::zeroed(),
    freelist: ptr::null_mut(),
};

fn kernel_end() -> usize {
    addr_of_mut!(ffi::end) as usize
}

#[unsafe(no_mangle)]
pub extern "C" fn kinit() {
    unsafe {
        initlock(addr_of_mut!(KMEM.lock), c"kmem".as_ptr());
    }
    freerange(kernel_end(), PHYSTOP);
}

fn freerange(pa_start: usize, pa_end: usize) {
    let mut p = pg_round_up(pa_start);
    while p + PGSIZE <= pa_end {
        kfree(p as *mut c_void);
        p += PGSIZE;
    }
}

/// Free the page of physical memory pointed at by pa,
/// which normally should have been returned by a
/// call to kalloc().  (The exception is when
/// initializing the allocator; see kinit above.)
#[unsafe(no_mangle)]
pub extern "C" fn kfree(pa: *mut c_void) {
    let addr = pa as usize;
    if addr % PGSIZE != 0 || addr < kernel_end() || addr >= PHYSTOP {
        ffi::kpanic(c"kfree");
    }

    unsafe {
        // Fill with junk to catch dangling refs.
        ptr::write_bytes(pa as *mut u8, 1, PGSIZE);

        let r = pa as *mut Run;
        acquire(addr_of_mut!(KMEM.lock));
        (*r).next = KMEM.freelist;
        KMEM.freelist = r;
        release(addr_of_mut!(KMEM.lock));
    }
}

/// Allocate one 4096-byte page of physical memory.
/// Returns a pointer that the kernel can use.
/// Returns 0 if the memory cannot be allocated.
#[unsafe(no_mangle)]
pub extern "C" fn kalloc() -> *mut c_void {
    unsafe {
        acquire(addr_of_mut!(KMEM.lock));
        let r = KMEM.freelist;
        if !r.is_null() {
            KMEM.freelist = (*r).next;
        }
        release(addr_of_mut!(KMEM.lock));

        if !r.is_null() {
            ptr::write_bytes(r as *mut u8, 5, PGSIZE); // fill with junk
        }
        r as *mut c_void
    }
}
