//! Physical memory allocator, for user processes,
//! kernel stacks, page-table pages,
//! and pipe buffers. Allocates whole 4096-byte pages.
//!
//! Rust port of kernel/kalloc.c. kalloc() returns a `NonNull<Page>`
//! (None when out of memory) and kfree() is an unsafe fn, since the
//! caller promises that nothing uses the page afterwards. A `PageBox`
//! owns a page and frees it when dropped.

use core::mem::ManuallyDrop;
use core::ops::{Deref, DerefMut};
use core::ptr::{self, NonNull, addr_of_mut};

use crate::ffi::{self, kpanic};
use crate::param::{PGSIZE, PHYSTOP, pg_round_up};
use crate::spinlock::SpinLock;

/// A page of physical memory.
#[repr(C, align(4096))]
pub struct Page(pub [u8; PGSIZE]);

const _: () = assert!(core::mem::size_of::<Page>() == PGSIZE);

/// A free page; the first word links to the next free page.
struct Run {
    next: Option<NonNull<Run>>,
}

/// The free pages.
struct FreeList(Option<NonNull<Run>>);

// The pages on the list belong to it, and are touched only by the
// holder of KMEM.
unsafe impl Send for FreeList {}

static KMEM: SpinLock<FreeList> = SpinLock::new(c"kmem", FreeList(None));

fn kernel_end() -> usize {
    addr_of_mut!(ffi::end) as usize
}

pub fn kinit() {
    // KMEM is initialized statically; free the memory after the kernel.
    let mut p = pg_round_up(kernel_end());
    while p + PGSIZE <= PHYSTOP {
        // Nothing uses the RAM between the end of the kernel and PHYSTOP yet.
        unsafe { kfree(NonNull::new_unchecked(p as *mut Page)) };
        p += PGSIZE;
    }
}

/// Free the page of physical memory pointed at by pa.
///
/// # Safety
/// pa must have been returned by kalloc() (or, from kinit(), be unused
/// RAM), and nothing may use the page afterwards.
#[inline(never)] // (called from many places)
pub unsafe fn kfree(pa: NonNull<Page>) {
    let addr = pa.as_ptr() as usize;
    if addr % PGSIZE != 0 || addr < kernel_end() || addr >= PHYSTOP {
        kpanic(c"kfree");
    }

    // The page is ours now (see above).
    unsafe {
        // Fill with junk to catch dangling refs.
        ptr::write_bytes(pa.as_ptr(), 1, 1);

        let r = pa.cast::<Run>();
        let mut list = KMEM.lock();
        r.write(Run { next: list.0 });
        list.0 = Some(r);
    }
}

/// Allocate one 4096-byte page of physical memory, filled with `fill`.
#[inline(never)]
fn alloc(fill: u8) -> Option<NonNull<Page>> {
    let r = {
        let mut list = KMEM.lock();
        let r = list.0?;
        // r is on the list, so it is a free page that only the list uses.
        list.0 = unsafe { r.as_ref().next };
        r
    };
    let page = r.cast::<Page>();
    // The page is off the list, so it is ours.
    unsafe { ptr::write_bytes(page.as_ptr(), fill, 1) };
    Some(page)
}

/// Allocate one 4096-byte page of physical memory, filled with junk.
/// Returns None if the memory cannot be allocated.
pub fn kalloc() -> Option<NonNull<Page>> {
    alloc(5)
}

/// Allocate a page filled with zeros.
pub fn kalloc_zeroed() -> Option<NonNull<Page>> {
    alloc(0)
}

/// An allocated page, freed when dropped.
pub struct PageBox {
    page: NonNull<Page>,
}

impl PageBox {
    pub fn new() -> Option<PageBox> {
        kalloc().map(|page| PageBox { page })
    }

    pub fn zeroed() -> Option<PageBox> {
        kalloc_zeroed().map(|page| PageBox { page })
    }

    /// The page's physical address.
    pub fn addr(&self) -> usize {
        self.page.as_ptr() as usize
    }

    /// Give up ownership without freeing the page.
    pub fn into_raw(self) -> NonNull<Page> {
        ManuallyDrop::new(self).page
    }
}

// A PageBox is the only reference to its page.
impl Deref for PageBox {
    type Target = Page;
    fn deref(&self) -> &Page {
        unsafe { self.page.as_ref() }
    }
}

impl DerefMut for PageBox {
    fn deref_mut(&mut self) -> &mut Page {
        unsafe { self.page.as_mut() }
    }
}

impl Drop for PageBox {
    fn drop(&mut self) {
        // The page came from kalloc() and this was its only reference.
        unsafe { kfree(self.page) };
    }
}
