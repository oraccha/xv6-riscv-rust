//! Virtual memory: the kernel page table and user page tables.
//!
//! Rust port of kernel/vm.c. The exported functions keep the defs.h
//! signatures (`pagetable_t` is `*mut PageTable`, `pte_t *` is
//! `*mut Pte`, `uint64` is `usize`), so C callers are unchanged.
//! Inside, PTEs are a small typed wrapper instead of raw bit operations.

use core::ffi::{c_char, c_int, c_void};
use core::ptr::{self, addr_of_mut};

use crate::ffi::{self, kpanic};
use crate::kalloc::{kalloc, kfree};
use crate::param::{
    KERNBASE, MAXVA, PGSHIFT, PGSIZE, PHYSTOP, PLIC, TRAMPOLINE, UART0, VIRTIO0, pg_round_down,
    pg_round_up,
};
use crate::riscv::{make_satp, sfence_vma, w_satp};

// PTE flag bits (riscv.h)
pub const PTE_V: u64 = 1 << 0; // valid
pub const PTE_R: u64 = 1 << 1;
pub const PTE_W: u64 = 1 << 2;
pub const PTE_X: u64 = 1 << 3;
pub const PTE_U: u64 = 1 << 4; // user can access

/// A page table entry (pte_t).
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct Pte(u64);

impl Pte {
    pub const EMPTY: Pte = Pte(0);

    /// A PTE that maps physical address `pa` with `flags` (PA2PTE).
    pub const fn new(pa: usize, flags: u64) -> Pte {
        Pte(((pa as u64 >> 12) << 10) | flags)
    }

    pub const fn is_valid(self) -> bool {
        self.0 & PTE_V != 0
    }

    pub const fn has(self, flag: u64) -> bool {
        self.0 & flag != 0
    }

    /// The physical address this PTE points to (PTE2PA).
    pub const fn pa(self) -> usize {
        ((self.0 >> 10) << 12) as usize
    }

    /// The low 10 flag bits (PTE_FLAGS).
    pub const fn flags(self) -> u64 {
        self.0 & 0x3FF
    }

    /// A valid PTE with none of R/W/X points to a lower-level page table.
    pub const fn is_leaf(self) -> bool {
        self.0 & (PTE_R | PTE_W | PTE_X) != 0
    }

    pub const fn without(self, flag: u64) -> Pte {
        Pte(self.0 & !flag)
    }
}

/// A page-table page: 512 PTEs (pagetable_t points to one of these).
#[repr(C, align(4096))]
pub struct PageTable {
    pub entries: [Pte; 512],
}

const _: () = assert!(core::mem::size_of::<PageTable>() == PGSIZE);

/// Extract one of the three 9-bit page table indices from a virtual address (PX).
const fn px(level: usize, va: usize) -> usize {
    (va >> (PGSHIFT + 9 * level)) & 0x1FF
}

/// kalloc() a page and zero it. Returns null if out of memory.
fn kalloc_zeroed() -> *mut u8 {
    let mem = kalloc() as *mut u8;
    if !mem.is_null() {
        unsafe { ptr::write_bytes(mem, 0, PGSIZE) };
    }
    mem
}

/*
 * the kernel's page table.
 */
#[unsafe(no_mangle)]
pub static mut kernel_pagetable: *mut PageTable = ptr::null_mut();

// Make a direct-map page table for the kernel.
unsafe fn kvmmake() -> *mut PageTable {
    let kpgtbl = kalloc_zeroed() as *mut PageTable;
    let rw = (PTE_R | PTE_W) as c_int;
    let rx = (PTE_R | PTE_X) as c_int;

    unsafe {
        // uart registers
        kvmmap(kpgtbl, UART0, UART0, PGSIZE, rw);

        // virtio mmio disk interface
        kvmmap(kpgtbl, VIRTIO0, VIRTIO0, PGSIZE, rw);

        // PLIC
        kvmmap(kpgtbl, PLIC, PLIC, 0x400_0000, rw);

        let etext = addr_of_mut!(ffi::etext) as usize;

        // map kernel text executable and read-only.
        kvmmap(kpgtbl, KERNBASE, KERNBASE, etext - KERNBASE, rx);

        // map kernel data and the physical RAM we'll make use of.
        kvmmap(kpgtbl, etext, etext, PHYSTOP - etext, rw);

        // map the trampoline for trap entry/exit to
        // the highest virtual address in the kernel.
        let trampoline = addr_of_mut!(ffi::trampoline) as usize;
        kvmmap(kpgtbl, TRAMPOLINE, trampoline, PGSIZE, rx);

        // allocate and map a kernel stack for each process.
        ffi::proc_mapstacks(kpgtbl);
    }

    kpgtbl
}

// add a mapping to the kernel page table.
// only used when booting.
// does not flush TLB or enable paging.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kvmmap(kpgtbl: *mut PageTable, va: usize, pa: usize, sz: usize, perm: c_int) {
    if unsafe { mappages(kpgtbl, va, sz, pa, perm) } != 0 {
        kpanic(c"kvmmap");
    }
}

// Initialize the kernel_pagetable, shared by all CPUs.
#[unsafe(no_mangle)]
pub extern "C" fn kvminit() {
    unsafe { kernel_pagetable = kvmmake() };
}

// Switch the current CPU's h/w page table register to
// the kernel's page table, and enable paging.
#[unsafe(no_mangle)]
pub extern "C" fn kvminithart() {
    // wait for any previous writes to the page table memory to finish.
    sfence_vma();

    w_satp(make_satp(unsafe { kernel_pagetable } as usize));

    // flush stale entries from the TLB.
    sfence_vma();
}

// Return the address of the PTE in page table pagetable
// that corresponds to virtual address va.  If alloc!=0,
// create any required page-table pages.
//
// The risc-v Sv39 scheme has three levels of page-table
// pages. A page-table page contains 512 64-bit PTEs.
// A 64-bit virtual address is split into five fields:
//   39..63 -- must be zero.
//   30..38 -- 9 bits of level-2 index.
//   21..29 -- 9 bits of level-1 index.
//   12..20 -- 9 bits of level-0 index.
//    0..11 -- 12 bits of byte offset within the page.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn walk(pagetable: *mut PageTable, va: usize, alloc: c_int) -> *mut Pte {
    if va >= MAXVA {
        kpanic(c"walk");
    }

    let mut pagetable = pagetable;
    for level in [2, 1] {
        unsafe {
            let pte = &raw mut (*pagetable).entries[px(level, va)];
            if (*pte).is_valid() {
                pagetable = (*pte).pa() as *mut PageTable;
            } else {
                if alloc == 0 {
                    return ptr::null_mut();
                }
                let page = kalloc_zeroed() as *mut PageTable;
                if page.is_null() {
                    return ptr::null_mut();
                }
                pagetable = page;
                *pte = Pte::new(page as usize, PTE_V);
            }
        }
    }
    unsafe { &raw mut (*pagetable).entries[px(0, va)] }
}

// Look up a virtual address, return the physical address,
// or 0 if not mapped.
// Can only be used to look up user pages.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn walkaddr(pagetable: *mut PageTable, va: usize) -> usize {
    if va >= MAXVA {
        return 0;
    }

    let pte = unsafe { walk(pagetable, va, 0) };
    if pte.is_null() {
        return 0;
    }
    let pte = unsafe { *pte };
    if !pte.is_valid() || !pte.has(PTE_U) {
        return 0;
    }
    pte.pa()
}

// Create PTEs for virtual addresses starting at va that refer to
// physical addresses starting at pa.
// va and size MUST be page-aligned.
// Returns 0 on success, -1 if walk() couldn't
// allocate a needed page-table page.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mappages(
    pagetable: *mut PageTable,
    va: usize,
    size: usize,
    pa: usize,
    perm: c_int,
) -> c_int {
    if va % PGSIZE != 0 {
        kpanic(c"mappages: va not aligned");
    }
    if size % PGSIZE != 0 {
        kpanic(c"mappages: size not aligned");
    }
    if size == 0 {
        kpanic(c"mappages: size");
    }

    let mut a = va;
    let mut pa = pa;
    let last = va + size - PGSIZE;
    loop {
        let pte = unsafe { walk(pagetable, a, 1) };
        if pte.is_null() {
            return -1;
        }
        unsafe {
            if (*pte).is_valid() {
                kpanic(c"mappages: remap");
            }
            *pte = Pte::new(pa, perm as u64 | PTE_V);
        }
        if a == last {
            break;
        }
        a += PGSIZE;
        pa += PGSIZE;
    }
    0
}

// create an empty user page table.
// returns 0 if out of memory.
#[unsafe(no_mangle)]
pub extern "C" fn uvmcreate() -> *mut PageTable {
    kalloc_zeroed() as *mut PageTable
}

// Remove npages of mappings starting from va. va must be
// page-aligned. It's OK if the mappings don't exist.
// Optionally free the physical memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uvmunmap(pagetable: *mut PageTable, va: usize, npages: usize, do_free: c_int) {
    if va % PGSIZE != 0 {
        kpanic(c"uvmunmap: not aligned");
    }

    let mut a = va;
    while a < va + npages * PGSIZE {
        let pte = unsafe { walk(pagetable, a, 0) };
        // leaf page table entry allocated, and physical page allocated?
        if !pte.is_null() && unsafe { (*pte).is_valid() } {
            unsafe {
                if do_free != 0 {
                    kfree((*pte).pa() as *mut c_void);
                }
                *pte = Pte::EMPTY;
            }
        }
        a += PGSIZE;
    }
}

// Allocate PTEs and physical memory to grow a process from oldsz to
// newsz, which need not be page aligned.  Returns new size or 0 on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uvmalloc(pagetable: *mut PageTable, oldsz: usize, newsz: usize, xperm: c_int) -> usize {
    if newsz < oldsz {
        return oldsz;
    }

    let oldsz = pg_round_up(oldsz);
    let mut a = oldsz;
    while a < newsz {
        let mem = kalloc_zeroed();
        if mem.is_null() {
            unsafe { uvmdealloc(pagetable, a, oldsz) };
            return 0;
        }
        let perm = (PTE_R | PTE_U) as c_int | xperm;
        if unsafe { mappages(pagetable, a, PGSIZE, mem as usize, perm) } != 0 {
            kfree(mem as *mut c_void);
            unsafe { uvmdealloc(pagetable, a, oldsz) };
            return 0;
        }
        a += PGSIZE;
    }
    newsz
}

// Deallocate user pages to bring the process size from oldsz to
// newsz.  oldsz and newsz need not be page-aligned, nor does newsz
// need to be less than oldsz.  oldsz can be larger than the actual
// process size.  Returns the new process size.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uvmdealloc(pagetable: *mut PageTable, oldsz: usize, newsz: usize) -> usize {
    if newsz >= oldsz {
        return oldsz;
    }

    if pg_round_up(newsz) < pg_round_up(oldsz) {
        let npages = (pg_round_up(oldsz) - pg_round_up(newsz)) / PGSIZE;
        unsafe { uvmunmap(pagetable, pg_round_up(newsz), npages, 1) };
    }

    newsz
}

// Recursively free page-table pages.
// All leaf mappings must already have been removed.
unsafe fn freewalk(pagetable: *mut PageTable) {
    // there are 2^9 = 512 PTEs in a page table.
    for i in 0..512 {
        unsafe {
            let pte = (*pagetable).entries[i];
            if pte.is_valid() && !pte.is_leaf() {
                // this PTE points to a lower-level page table.
                freewalk(pte.pa() as *mut PageTable);
                (*pagetable).entries[i] = Pte::EMPTY;
            } else if pte.is_valid() {
                kpanic(c"freewalk: leaf");
            }
        }
    }
    kfree(pagetable as *mut c_void);
}

// Free user memory pages,
// then free page-table pages.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uvmfree(pagetable: *mut PageTable, sz: usize) {
    unsafe {
        if sz > 0 {
            uvmunmap(pagetable, 0, pg_round_up(sz) / PGSIZE, 1);
        }
        freewalk(pagetable);
    }
}

// Given a parent process's page table, copy
// its memory into a child's page table.
// Copies both the page table and the
// physical memory.
// returns 0 on success, -1 on failure.
// frees any allocated pages on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uvmcopy(old: *mut PageTable, new: *mut PageTable, sz: usize) -> c_int {
    let mut i = 0;
    while i < sz {
        let pte = unsafe { walk(old, i, 0) };
        // skip if the page table entry or the physical page
        // hasn't been allocated
        if !pte.is_null() && unsafe { (*pte).is_valid() } {
            let pte = unsafe { *pte };
            let mem = kalloc() as *mut u8;
            if mem.is_null() {
                break;
            }
            unsafe { ptr::copy(pte.pa() as *const u8, mem, PGSIZE) };
            if unsafe { mappages(new, i, PGSIZE, mem as usize, pte.flags() as c_int) } != 0 {
                kfree(mem as *mut c_void);
                break;
            }
        }
        i += PGSIZE;
    }

    if i < sz {
        // err: undo the pages copied so far.
        unsafe { uvmunmap(new, 0, i / PGSIZE, 1) };
        return -1;
    }
    0
}

// mark a PTE invalid for user access.
// used by exec for the user stack guard page.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uvmclear(pagetable: *mut PageTable, va: usize) {
    let pte = unsafe { walk(pagetable, va, 0) };
    if pte.is_null() {
        kpanic(c"uvmclear");
    }
    unsafe { *pte = (*pte).without(PTE_U) };
}

/// Physical address of the user page containing `va0`, mapping it on
/// demand if it was lazily allocated by sbrk. Returns 0 on failure.
unsafe fn user_page(pagetable: *mut PageTable, psz: usize, va0: usize, read: c_int) -> usize {
    let pa0 = unsafe { walkaddr(pagetable, va0) };
    if pa0 != 0 {
        return pa0;
    }
    unsafe { vmfault(pagetable, psz, va0, read) }
}

// Copy from kernel to user.
// Copy len bytes from src to virtual address dstva in a given page table.
// Return 0 on success, -1 on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn copyout(
    pagetable: *mut PageTable,
    psz: usize,
    dstva: usize,
    src: *const c_char,
    len: usize,
) -> c_int {
    let (mut dstva, mut src, mut len) = (dstva, src as *const u8, len);

    while len > 0 {
        let va0 = pg_round_down(dstva);
        if va0 >= MAXVA {
            return -1;
        }

        let pa0 = unsafe { user_page(pagetable, psz, va0, 0) };
        if pa0 == 0 {
            return -1;
        }

        // forbid copyout over read-only user text pages.
        let pte = unsafe { *walk(pagetable, va0, 0) };
        if !pte.has(PTE_W) {
            return -1;
        }

        let n = (PGSIZE - (dstva - va0)).min(len);
        unsafe {
            ptr::copy(src, (pa0 + (dstva - va0)) as *mut u8, n);
            src = src.add(n);
        }

        len -= n;
        dstva = va0 + PGSIZE;
    }
    0
}

// Copy from user to kernel.
// Copy len bytes to dst from virtual address srcva in a given page table.
// Return 0 on success, -1 on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn copyin(
    pagetable: *mut PageTable,
    psz: usize,
    dst: *mut c_char,
    srcva: usize,
    len: usize,
) -> c_int {
    let (mut dst, mut srcva, mut len) = (dst as *mut u8, srcva, len);

    while len > 0 {
        let va0 = pg_round_down(srcva);
        let pa0 = unsafe { user_page(pagetable, psz, va0, 1) };
        if pa0 == 0 {
            return -1;
        }

        let n = (PGSIZE - (srcva - va0)).min(len);
        unsafe {
            ptr::copy((pa0 + (srcva - va0)) as *const u8, dst, n);
            dst = dst.add(n);
        }

        len -= n;
        srcva = va0 + PGSIZE;
    }
    0
}

// Copy a null-terminated string from user to kernel.
// Copy bytes to dst from virtual address srcva in a given page table,
// until a '\0', or max.
// Return 0 on success, -1 on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn copyinstr(
    pagetable: *mut PageTable,
    psz: usize,
    dst: *mut c_char,
    srcva: usize,
    max: usize,
) -> c_int {
    let (mut dst, mut srcva, mut max) = (dst as *mut u8, srcva, max);
    let mut got_null = false;

    while !got_null && max > 0 {
        let va0 = pg_round_down(srcva);
        let pa0 = unsafe { user_page(pagetable, psz, va0, 1) };
        if pa0 == 0 {
            return -1;
        }

        let mut n = (PGSIZE - (srcva - va0)).min(max);
        let mut p = (pa0 + (srcva - va0)) as *const u8;
        while n > 0 {
            unsafe {
                if *p == 0 {
                    *dst = 0;
                    got_null = true;
                    break;
                }
                *dst = *p;
                p = p.add(1);
                dst = dst.add(1);
            }
            n -= 1;
            max -= 1;
        }

        srcva = va0 + PGSIZE;
    }

    if got_null { 0 } else { -1 }
}

// allocate and map user memory if process is referencing a page
// that was lazily allocated in sys_sbrk().
// returns 0 if va is invalid or already mapped, or if
// out of physical memory, and physical address if successful.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmfault(pagetable: *mut PageTable, psz: usize, va: usize, _read: c_int) -> usize {
    if va >= psz {
        return 0;
    }
    let va = pg_round_down(va);
    if unsafe { ismapped(pagetable, va) } != 0 {
        return 0;
    }
    let mem = kalloc_zeroed();
    if mem.is_null() {
        return 0;
    }
    let perm = (PTE_W | PTE_U | PTE_R) as c_int;
    if unsafe { mappages(pagetable, va, PGSIZE, mem as usize, perm) } != 0 {
        kfree(mem as *mut c_void);
        return 0;
    }
    mem as usize
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ismapped(pagetable: *mut PageTable, va: usize) -> c_int {
    let pte = unsafe { walk(pagetable, va, 0) };
    if pte.is_null() {
        return 0;
    }
    unsafe { (*pte).is_valid() as c_int }
}
