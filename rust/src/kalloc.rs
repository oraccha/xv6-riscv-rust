//! Physical memory allocator, for user processes,
//! kernel stacks, page-table pages,
//! and pipe buffers. Allocates whole 4096-byte pages.
//!
//! Rust port of kernel/kalloc.c. kalloc() returns a `NonNull<Page>`
//! (None when out of memory) and kfree() is an unsafe fn, since the
//! caller promises that nothing uses the page afterwards. A
//! `PageBox<T>` owns a page holding a T, and a `PageRc<T>` shares one;
//! both free the page when the last owner is dropped, so code that
//! uses them frees nothing by hand.

use core::marker::PhantomData;
use core::mem::{ManuallyDrop, align_of, size_of};
use core::ops::{Deref, DerefMut};
use core::ptr::{self, NonNull, addr_of_mut};
use core::sync::atomic::{AtomicUsize, Ordering, fence};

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

/// An allocated page holding a T (by default, just the bytes of a
/// Page). When dropped, it drops the T and frees the page.
pub struct PageBox<T = Page> {
    page: NonNull<T>,
    _owns: PhantomData<T>,
}

// Like a Box<T>.
unsafe impl<T: Send> Send for PageBox<T> {}
unsafe impl<T: Sync> Sync for PageBox<T> {}

impl PageBox<Page> {
    /// A page filled with junk.
    pub fn new() -> Option<PageBox> {
        kalloc().map(|page| PageBox { page, _owns: PhantomData })
    }

    pub fn zeroed() -> Option<PageBox> {
        kalloc_zeroed().map(|page| PageBox { page, _owns: PhantomData })
    }
}

impl<T> PageBox<T> {
    const FITS: () = assert!(size_of::<T>() <= PGSIZE && align_of::<T>() <= PGSIZE);

    /// A page holding value.
    pub fn new_with(value: T) -> Option<PageBox<T>> {
        let () = Self::FITS;
        let page = kalloc()?.cast::<T>();
        // A fresh page, big and aligned enough for a T (checked above).
        unsafe { page.write(value) };
        Some(PageBox { page, _owns: PhantomData })
    }

    /// The page's physical address.
    pub fn addr(&self) -> usize {
        self.page.as_ptr() as usize
    }

    /// Give up ownership without dropping the T or freeing the page.
    pub fn into_raw(self) -> NonNull<T> {
        ManuallyDrop::new(self).page
    }

    /// Take back ownership of what into_raw() gave up.
    ///
    /// # Safety
    /// page must come from into_raw(), and nothing else may own it.
    pub unsafe fn from_raw(page: NonNull<T>) -> PageBox<T> {
        PageBox { page, _owns: PhantomData }
    }
}

// A PageBox is the only reference to its page.
impl<T> Deref for PageBox<T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { self.page.as_ref() }
    }
}

impl<T> DerefMut for PageBox<T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { self.page.as_mut() }
    }
}

impl<T> Drop for PageBox<T> {
    fn drop(&mut self) {
        // The page came from kalloc() and holds a T, and this was the
        // only reference to it.
        unsafe {
            ptr::drop_in_place(self.page.as_ptr());
            kfree(self.page.cast());
        }
    }
}

/// A page holding a T that several owners share (an Arc in a page).
/// Cloning adds an owner; when the last one is dropped, so are the T
/// and the page.
pub struct PageRc<T> {
    inner: NonNull<RcInner<T>>,
    _owns: PhantomData<RcInner<T>>,
}

struct RcInner<T> {
    owners: AtomicUsize,
    value: T,
}

// Like an Arc<T>.
unsafe impl<T: Send + Sync> Send for PageRc<T> {}
unsafe impl<T: Send + Sync> Sync for PageRc<T> {}

impl<T> PageRc<T> {
    pub fn new(value: T) -> Option<PageRc<T>> {
        let b = PageBox::new_with(RcInner { owners: AtomicUsize::new(1), value })?;
        Some(PageRc { inner: b.into_raw(), _owns: PhantomData })
    }

    fn inner(&self) -> &RcInner<T> {
        // The page stays allocated while it has an owner, such as self.
        unsafe { self.inner.as_ref() }
    }
}

impl<T> Clone for PageRc<T> {
    fn clone(&self) -> PageRc<T> {
        self.inner().owners.fetch_add(1, Ordering::Relaxed);
        PageRc { inner: self.inner, _owns: PhantomData }
    }
}

impl<T> Deref for PageRc<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.inner().value
    }
}

impl<T> Drop for PageRc<T> {
    fn drop(&mut self) {
        if self.inner().owners.fetch_sub(1, Ordering::Release) != 1 {
            return;
        }
        // The last owner: every other owner's use of the T comes before.
        fence(Ordering::Acquire);
        // The page came from PageBox::into_raw(), and no owner is left.
        drop(unsafe { PageBox::from_raw(self.inner) });
    }
}
