//! The heap: umalloc.c (Kernighan and Ritchie's allocator, The C
//! Programming Language, 2nd ed., section 8.7) as the global allocator,
//! so programs can use Box, Vec and CString.
//!
//! A circular list of free blocks, sorted by address. Each block starts
//! with a Header; sizes count Headers (16 bytes), which is also the
//! largest alignment it hands out.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr;

use crate::sys::{brk, sbrk_grow};

#[repr(C, align(16))]
struct Header {
    next: *mut Header,
    size: usize, // in Headers, this one included
}

const UNIT: usize = size_of::<Header>();
const _: () = assert!(UNIT == 16);

struct State {
    base: Header,
    freep: *mut Header,
}

struct Heap(UnsafeCell<State>);

// Processes have one thread, and nothing allocates from a signal
// handler (xv6 has none), so there is never concurrent access.
unsafe impl Sync for Heap {}

#[global_allocator]
static HEAP: Heap = Heap(UnsafeCell::new(State {
    base: Header { next: ptr::null_mut(), size: 0 },
    freep: ptr::null_mut(),
}));

impl Heap {
    /// Put block bp (its header) back on the free list, merging it with
    /// its neighbors. (free() in umalloc.c.)
    ///
    /// # Safety
    /// bp must be a block from the free list's memory that is not on it.
    unsafe fn free(st: &mut State, bp: *mut Header) {
        unsafe {
            let mut p = st.freep;
            while !(bp > p && bp < (*p).next) {
                if p >= (*p).next && (bp > p || bp < (*p).next) {
                    break; // bp at the start or the end of the arena
                }
                p = (*p).next;
            }
            if bp.add((*bp).size) == (*p).next {
                (*bp).size += (*(*p).next).size;
                (*bp).next = (*(*p).next).next;
            } else {
                (*bp).next = (*p).next;
            }
            if p.add((*p).size) == bp {
                (*p).size += (*bp).size;
                (*p).next = (*bp).next;
            } else {
                (*p).next = bp;
            }
            st.freep = p;
        }
    }

    /// Ask the kernel for at least nu more units. (morecore().)
    unsafe fn morecore(st: &mut State, nu: usize) -> *mut Header {
        let nu = nu.max(4096);
        // The end of memory need not be aligned (a program may sbrk an
        // odd size): take the bytes up to the next unit too.
        let pad = brk().wrapping_neg() % UNIT;
        let Some(bytes) = nu.checked_mul(UNIT).and_then(|b| u32::try_from(b + pad).ok()) else {
            return ptr::null_mut();
        };
        let Ok(p) = sbrk_grow(bytes) else {
            return ptr::null_mut();
        };
        // SAFETY: sbrk returned pad + nu units of fresh memory, and
        // p + pad is aligned to a unit.
        let hp = unsafe { p.add(pad) } as *mut Header;
        unsafe {
            (*hp).size = nu;
            Heap::free(st, hp);
        }
        st.freep
    }
}

unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.align() > UNIT {
            return ptr::null_mut();
        }
        // SAFETY: one thread (see Sync above), and alloc does not
        // re-enter itself.
        let st = unsafe { &mut *self.0.get() };
        let nunits = layout.size().div_ceil(UNIT) + 1;
        unsafe {
            let mut prevp = st.freep;
            if prevp.is_null() {
                let base = &raw mut st.base;
                st.base.next = base;
                st.base.size = 0;
                st.freep = base;
                prevp = base;
            }
            let mut p = (*prevp).next;
            loop {
                if (*p).size >= nunits {
                    if (*p).size == nunits {
                        (*prevp).next = (*p).next;
                    } else {
                        // hand out the tail end
                        (*p).size -= nunits;
                        p = p.add((*p).size);
                        (*p).size = nunits;
                    }
                    st.freep = prevp;
                    return p.add(1) as *mut u8;
                }
                if p == st.freep {
                    p = Heap::morecore(st, nunits);
                    if p.is_null() {
                        return ptr::null_mut();
                    }
                }
                prevp = p;
                p = (*p).next;
            }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        // SAFETY: as in alloc; ptr came from alloc, one unit after its
        // header.
        unsafe {
            let st = &mut *self.0.get();
            Heap::free(st, (ptr as *mut Header).sub(1));
        }
    }
}
