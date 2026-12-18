//! Virtual memory: the kernel page table and user page tables.
//!
//! Rust port of kernel/vm.c. A page-table page is a `PageTable`, whose
//! operations are methods; PTEs are a small typed wrapper instead of
//! raw bit operations. A user address space is a `UserPageTable`,
//! which owns its pages and frees them when dropped.
//!
//! Two rules make it sound to reach pages through their physical
//! addresses (the kernel maps all of RAM at the same addresses):
//! * A valid non-leaf PTE points to a page-table page that belongs to
//!   the table holding the PTE, and to nothing else. So `&mut` to a
//!   top-level PageTable is `&mut` to the whole tree.
//! * In a UserPageTable, a leaf PTE below TRAPFRAME maps a kalloc()ed
//!   page that belongs to the table, and to nothing else. The pages it
//!   maps at TRAPFRAME and TRAMPOLINE belong to others. Only the unsafe
//!   map() can add a mapping that does not follow this rule.

use core::ops::{Add, AddAssign};
use core::ptr::{NonNull, addr_of_mut};
use core::sync::atomic::{AtomicU64, Ordering};

use crate::error::{Error, Result};
use crate::ffi::{self, kpanic};
use crate::kalloc::{Page, PageBox, kalloc_zeroed, kfree};
use crate::param::{
    KERNBASE, MAXVA, PGSHIFT, PGSIZE, PHYSTOP, PLIC, TRAMPOLINE, TRAPFRAME, UART0, VIRTIO0, pg_round_down,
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
/// A physical address. The kernel maps RAM and the devices at the same
/// virtual addresses (see kvmmake()), so a pointer to kernel memory is
/// also the physical address of that memory.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PhysAddr(pub usize);

impl PhysAddr {
    /// The physical address of the kernel memory at p.
    pub fn of<T>(p: NonNull<T>) -> PhysAddr {
        PhysAddr(p.as_ptr() as usize)
    }

    /// The kernel's pointer to the memory at this address.
    fn as_ptr<T>(self) -> *mut T {
        self.0 as *mut T
    }
}

#[derive(Clone, Copy)]
pub struct Pte(u64);

impl Pte {
    pub const EMPTY: Pte = Pte(0);

    /// A PTE that maps physical address `pa` with `flags` (PA2PTE).
    pub const fn new(pa: PhysAddr, flags: u64) -> Pte {
        Pte(((pa.0 as u64 >> 12) << 10) | flags)
    }

    pub const fn is_valid(self) -> bool {
        self.0 & PTE_V != 0
    }

    pub const fn has(self, flag: u64) -> bool {
        self.0 & flag != 0
    }

    /// The physical address this PTE points to (PTE2PA).
    pub const fn pa(self) -> PhysAddr {
        PhysAddr(((self.0 >> 10) << 12) as usize)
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

/// A user virtual address. The kernel never dereferences one; it goes
/// through the process's page table (copyin, copyout, ...).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct UserAddr(pub usize);

impl UserAddr {
    pub const fn get(self) -> usize {
        self.0
    }

    /// Whether this is the null pointer.
    pub const fn is_null(self) -> bool {
        self.0 == 0
    }
}

impl Add<usize> for UserAddr {
    type Output = UserAddr;
    fn add(self, n: usize) -> UserAddr {
        UserAddr(self.0.wrapping_add(n))
    }
}

impl AddAssign<usize> for UserAddr {
    fn add_assign(&mut self, n: usize) {
        *self = *self + n;
    }
}

/// A page-table page: 512 PTEs (pagetable_t points to one of these).
#[repr(C, align(4096))]
pub struct PageTable {
    entries: [Pte; 512],
}

const _: () = assert!(core::mem::size_of::<PageTable>() == PGSIZE);

/// Extract one of the three 9-bit page table indices from a virtual address (PX).
const fn px(level: usize, va: usize) -> usize {
    (va >> (PGSHIFT + 9 * level)) & 0x1FF
}

impl PageTable {
    // Return the PTE in this page table that corresponds to virtual
    // address va.  If alloc, create any required page-table pages.
    // (walk)
    //
    // The risc-v Sv39 scheme has three levels of page-table
    // pages. A page-table page contains 512 64-bit PTEs.
    // A 64-bit virtual address is split into five fields:
    //   39..63 -- must be zero.
    //   30..38 -- 9 bits of level-2 index.
    //   21..29 -- 9 bits of level-1 index.
    //   12..20 -- 9 bits of level-0 index.
    //    0..11 -- 12 bits of byte offset within the page.
    fn walk(&mut self, va: usize, alloc: bool) -> Option<&mut Pte> {
        if va >= MAXVA {
            kpanic(c"walk");
        }

        let mut pt = self;
        for level in [2, 1] {
            let pte = &mut pt.entries[px(level, va)];
            if !pte.is_valid() {
                if !alloc {
                    return None;
                }
                let page = kalloc_zeroed()?;
                *pte = Pte::new(PhysAddr::of(page), PTE_V);
            }
            // The next level belongs to pt (see the top of the file).
            pt = unsafe { &mut *pte.pa().as_ptr::<PageTable>() };
        }
        Some(&mut pt.entries[px(0, va)])
    }

    /// The PTE for va, if its page-table pages exist. (walk without alloc)
    fn lookup(&self, va: usize) -> Option<Pte> {
        if va >= MAXVA {
            kpanic(c"walk");
        }

        let mut pt = self;
        for level in [2, 1] {
            let pte = pt.entries[px(level, va)];
            if !pte.is_valid() {
                return None;
            }
            // As in walk().
            pt = unsafe { &*pte.pa().as_ptr::<PageTable>() };
        }
        Some(pt.entries[px(0, va)])
    }

    // Create PTEs for virtual addresses starting at va that refer to
    // physical addresses starting at pa.
    // va and size MUST be page-aligned.
    // Returns false if walk() couldn't
    // allocate a needed page-table page. (mappages)
    //
    // # Safety
    // The memory mapped must stay allocated for as long as the mapping
    // can be used. In a UserPageTable, pages mapped below TRAPFRAME must
    // be kalloc()ed pages given to the table.
    pub unsafe fn map(&mut self, va: usize, size: usize, pa: PhysAddr, perm: u64) -> bool {
        if va % PGSIZE != 0 {
            kpanic(c"mappages: va not aligned");
        }
        if size % PGSIZE != 0 {
            kpanic(c"mappages: size not aligned");
        }
        if size == 0 {
            kpanic(c"mappages: size");
        }

        let last = va + size - PGSIZE;
        let (mut a, mut pa) = (va, pa);
        loop {
            let Some(pte) = self.walk(a, true) else { return false };
            if pte.is_valid() {
                kpanic(c"mappages: remap");
            }
            *pte = Pte::new(pa, perm | PTE_V);
            if a == last {
                return true;
            }
            a += PGSIZE;
            pa = PhysAddr(pa.0 + PGSIZE);
        }
    }
}

/// The page a leaf PTE maps.
///
/// # Safety
/// The page must belong to a page table that the caller has borrowed
/// for 'a (mutably, for page_mut).
unsafe fn page<'a>(pte: Pte) -> &'a Page {
    unsafe { &*pte.pa().as_ptr::<Page>() }
}

unsafe fn page_mut<'a>(pte: Pte) -> &'a mut Page {
    unsafe { &mut *pte.pa().as_ptr::<Page>() }
}

/*
 * the kernel's page table.
 */

// The satp value that selects the kernel page table, set once by kvminit().
static KERNEL_SATP: AtomicU64 = AtomicU64::new(0);

// Make a direct-map page table for the kernel.
fn kvmmake() -> &'static mut PageTable {
    let Some(page) = kalloc_zeroed() else { kpanic(c"kvmmake") };
    // A fresh page, never freed.
    let kpgtbl = unsafe { &mut *page.cast::<PageTable>().as_ptr() };
    let rw = PTE_R | PTE_W;
    let rx = PTE_R | PTE_X;
    let etext = addr_of_mut!(ffi::etext) as usize;
    let trampoline = addr_of_mut!(ffi::trampoline) as usize;

    // Device registers, the kernel image and RAM are there forever.
    unsafe {
        // uart registers
        kvmmap(kpgtbl, UART0, PhysAddr(UART0), PGSIZE, rw);

        // virtio mmio disk interface
        kvmmap(kpgtbl, VIRTIO0, PhysAddr(VIRTIO0), PGSIZE, rw);

        // PLIC
        kvmmap(kpgtbl, PLIC, PhysAddr(PLIC), 0x400_0000, rw);

        // map kernel text executable and read-only.
        kvmmap(kpgtbl, KERNBASE, PhysAddr(KERNBASE), etext - KERNBASE, rx);

        // map kernel data and the physical RAM we'll make use of.
        kvmmap(kpgtbl, etext, PhysAddr(etext), PHYSTOP - etext, rw);

        // map the trampoline for trap entry/exit to
        // the highest virtual address in the kernel.
        kvmmap(kpgtbl, TRAMPOLINE, PhysAddr(trampoline), PGSIZE, rx);
    }

    // allocate and map a kernel stack for each process.
    ffi::proc_mapstacks(kpgtbl);

    kpgtbl
}

// add a mapping to the kernel page table.
// only used when booting.
// does not flush TLB or enable paging.
//
// # Safety
// As for PageTable::map: the memory must stay allocated forever.
pub unsafe fn kvmmap(kpgtbl: &mut PageTable, va: usize, pa: PhysAddr, sz: usize, perm: u64) {
    if !unsafe { kpgtbl.map(va, sz, pa, perm) } {
        kpanic(c"kvmmap");
    }
}

// Initialize the kernel page table, shared by all CPUs.
pub fn kvminit() {
    let kpgtbl = kvmmake();
    // (Other harts read it after main()'s `started` handshake.)
    KERNEL_SATP.store(make_satp(kpgtbl as *mut PageTable as usize), Ordering::Relaxed);
}

// Switch the current CPU's h/w page table register to
// the kernel's page table, and enable paging.
pub fn kvminithart() {
    // wait for any previous writes to the page table memory to finish.
    sfence_vma();

    // The kernel page table maps the kernel as it runs, forever.
    unsafe { w_satp(KERNEL_SATP.load(Ordering::Relaxed)) };

    // flush stale entries from the TLB.
    sfence_vma();
}

/// A user page table and the user memory it maps (pagetable_t of a
/// process). Freed, with that memory, when dropped.
pub struct UserPageTable {
    root: NonNull<PageTable>,
}

impl UserPageTable {
    // Create a user page table with no user memory,
    // but with trampoline and trapframe pages. (proc_pagetable)
    //
    // # Safety
    // trapframe must be the physical address of a page that stays
    // allocated while the page table can be in use (installed in satp).
    pub unsafe fn new(trapframe: PhysAddr) -> Option<UserPageTable> {
        // An empty page table. If a mapping below fails, dropping pt
        // frees it.
        let mut pt = UserPageTable {
            root: kalloc_zeroed()?.cast(),
        };
        let trampoline = PhysAddr(addr_of_mut!(ffi::trampoline) as usize);

        // Neither page is below TRAPFRAME, and the trampoline is part of
        // the kernel image.
        unsafe {
            // map the trampoline code (for system call return)
            // at the highest user virtual address.
            // only the supervisor uses it, on the way
            // to/from user space, so not PTE_U.
            if !pt.table().map(TRAMPOLINE, PGSIZE, trampoline, PTE_R | PTE_X) {
                return None;
            }

            // map the trapframe page just below the trampoline page, for
            // trampoline.S.
            if !pt.table().map(TRAPFRAME, PGSIZE, trapframe, PTE_R | PTE_W) {
                return None;
            }
        }

        Some(pt)
    }

    fn table(&mut self) -> &mut PageTable {
        // root is a page-table page that belongs to self.
        unsafe { self.root.as_mut() }
    }

    fn table_ref(&self) -> &PageTable {
        unsafe { self.root.as_ref() }
    }

    /// The satp value that selects this page table.
    pub fn satp(&self) -> u64 {
        make_satp(self.root.as_ptr() as usize)
    }

    /// Map a kalloc()ed page of user memory at va.
    fn map_page(&mut self, va: usize, page: PageBox, perm: u64) -> bool {
        if va >= TRAPFRAME {
            kpanic(c"map_page");
        }
        let pa = PhysAddr(page.addr());
        // The page is given to the table, below TRAPFRAME.
        if unsafe { self.table().map(va, PGSIZE, pa, perm) } {
            page.into_raw();
            true
        } else {
            false // dropping page frees it
        }
    }

    // Allocate PTEs and physical memory to grow a process from oldsz to
    // newsz, which need not be page aligned.  Returns new size or None
    // on error. (uvmalloc)
    pub fn grow(&mut self, oldsz: usize, newsz: usize, xperm: u64) -> Option<usize> {
        if newsz < oldsz {
            return Some(oldsz);
        }
        if newsz > TRAPFRAME {
            return None;
        }

        let oldsz = pg_round_up(oldsz);
        let mut a = oldsz;
        while a < newsz {
            let mapped = match PageBox::zeroed() {
                Some(mem) => self.map_page(a, mem, PTE_R | PTE_U | xperm),
                None => false,
            };
            if !mapped {
                self.shrink(a, oldsz);
                return None;
            }
            a += PGSIZE;
        }
        Some(newsz)
    }

    // Deallocate user pages to bring the process size from oldsz to
    // newsz.  oldsz and newsz need not be page-aligned, nor does newsz
    // need to be less than oldsz.  oldsz can be larger than the actual
    // process size.  Returns the new process size. (uvmdealloc)
    pub fn shrink(&mut self, oldsz: usize, newsz: usize) -> usize {
        if newsz >= oldsz {
            return oldsz;
        }

        // Remove the mappings from pg_round_up(newsz) to
        // pg_round_up(oldsz), and free their pages. It's OK if the
        // mappings don't exist. (uvmunmap)
        let mut a = pg_round_up(newsz);
        while a < pg_round_up(oldsz) && a < TRAPFRAME {
            if let Some(pte) = self.table().walk(a, false)
                && pte.is_valid()
            {
                let pa = pte.pa();
                *pte = Pte::EMPTY;
                // A page below TRAPFRAME, which belonged to the table.
                unsafe { kfree(NonNull::new_unchecked(pa.as_ptr())) };
            }
            a += PGSIZE;
        }

        newsz
    }

    // Given a parent process's page table, copy
    // its memory into this (new) page table.
    // Copies both the page table and the
    // physical memory.
    // returns false on failure; the pages copied so far stay in this
    // table, and are freed with it. (uvmcopy)
    pub fn copy_from(&mut self, old: &UserPageTable, sz: usize) -> bool {
        let mut i = 0;
        while i < sz.min(TRAPFRAME) {
            // skip if the page table entry or the physical page
            // hasn't been allocated
            if let Some(pte) = old.table_ref().lookup(i)
                && pte.is_valid()
            {
                let Some(mut mem) = PageBox::new() else { return false };
                // A page below TRAPFRAME belongs to old, which we borrow.
                mem.0.copy_from_slice(&unsafe { page(pte) }.0);
                if !self.map_page(i, mem, pte.flags()) {
                    return false;
                }
            }
            i += PGSIZE;
        }
        true
    }

    // mark a PTE invalid for user access.
    // used by exec for the user stack guard page. (uvmclear)
    pub fn clear_user(&mut self, va: usize) {
        let Some(pte) = self.table().walk(va, false) else { kpanic(c"uvmclear") };
        *pte = pte.without(PTE_U);
    }

    // Look up a virtual address, return the PTE of its page,
    // if it is a mapped user page. (walkaddr)
    fn user_pte(&self, va: usize) -> Option<Pte> {
        if va >= MAXVA {
            return None;
        }
        let pte = self.table_ref().lookup(va)?;
        if !pte.is_valid() || !pte.has(PTE_U) {
            return None;
        }
        Some(pte)
    }

    /// The user page at page-aligned va, for exec to fill in.
    pub fn user_page_mut(&mut self, va: UserAddr) -> Option<&mut Page> {
        let pte = self.user_pte(va.get())?;
        // User pages are below TRAPFRAME, so they belong to the table.
        Some(unsafe { page_mut(pte) })
    }

    // allocate and map user memory if process is referencing a page
    // that was lazily allocated in sys_sbrk().
    // returns false if va is invalid or already mapped, or if
    // out of physical memory. (vmfault)
    pub fn fault(&mut self, sz: usize, va: UserAddr) -> bool {
        if va.get() >= sz || va.get() >= TRAPFRAME {
            return false;
        }
        let va = pg_round_down(va.get());
        if self.table_ref().lookup(va).is_some_and(Pte::is_valid) {
            return false;
        }
        match PageBox::zeroed() {
            Some(mem) => self.map_page(va, mem, PTE_W | PTE_U | PTE_R),
            None => false,
        }
    }

    /// The PTE of the user page containing va0, mapping it on demand if
    /// it was lazily allocated by sbrk.
    fn user_page_or_fault(&mut self, sz: usize, va0: usize) -> Option<Pte> {
        if let Some(pte) = self.user_pte(va0) {
            return Some(pte);
        }
        if !self.fault(sz, UserAddr(va0)) {
            return None;
        }
        self.user_pte(va0)
    }

    // Copy from kernel to user.
    // Copy src to virtual address dstva.
    // (copyout)
    pub fn copyout(&mut self, sz: usize, dstva: UserAddr, src: &[u8]) -> Result<()> {
        let (mut dstva, mut src) = (dstva.get(), src);

        while !src.is_empty() {
            let va0 = pg_round_down(dstva);
            if va0 >= MAXVA {
                return Err(Error);
            }

            let pte = self.user_page_or_fault(sz, va0).ok_or(Error)?;

            // forbid copyout over read-only user text pages.
            if !pte.has(PTE_W) {
                return Err(Error);
            }

            let off = dstva - va0;
            let n = (PGSIZE - off).min(src.len());
            // A user page, so it belongs to self, which we borrow mutably.
            let page = unsafe { page_mut(pte) };
            page.0[off..off + n].copy_from_slice(&src[..n]);

            src = &src[n..];
            dstva = va0 + PGSIZE;
        }
        Ok(())
    }

    // Copy from user to kernel.
    // Copy dst.len() bytes to dst from virtual address srcva.
    // (copyin)
    pub fn copyin(&mut self, sz: usize, dst: &mut [u8], srcva: UserAddr) -> Result<()> {
        let (mut dst, mut srcva) = (dst, srcva.get());

        while !dst.is_empty() {
            let va0 = pg_round_down(srcva);
            let pte = self.user_page_or_fault(sz, va0).ok_or(Error)?;

            let off = srcva - va0;
            let n = (PGSIZE - off).min(dst.len());
            // As in copyout.
            let page = unsafe { page(pte) };
            let (head, rest) = dst.split_at_mut(n);
            head.copy_from_slice(&page.0[off..off + n]);

            dst = rest;
            srcva = va0 + PGSIZE;
        }
        Ok(())
    }

    // Copy a null-terminated string from user to kernel.
    // Copy bytes to dst from virtual address srcva,
    // until a '\0', or dst is full.
    // Returns the string's length, not including the nul. (copyinstr)
    pub fn copyinstr(&mut self, sz: usize, dst: &mut [u8], srcva: UserAddr) -> Result<usize> {
        let mut srcva = srcva.get();
        let mut got = 0;

        while got < dst.len() {
            let va0 = pg_round_down(srcva);
            let pte = self.user_page_or_fault(sz, va0).ok_or(Error)?;

            let off = srcva - va0;
            let n = (PGSIZE - off).min(dst.len() - got);
            // As in copyout.
            let src = &unsafe { page(pte) }.0[off..off + n];
            for &c in src {
                dst[got] = c;
                if c == 0 {
                    return Ok(got);
                }
                got += 1;
            }

            srcva = va0 + PGSIZE;
        }
        Err(Error) // no nul in dst.len() bytes
    }
}

// Free user memory pages,
// then free page-table pages. (uvmfree, freewalk)
impl Drop for UserPageTable {
    fn drop(&mut self) {
        // The tree and the pages it maps below TRAPFRAME belong to self.
        unsafe { free_tree(self.root, 2, 0) };
    }
}

/// Free the page-table page pt, which maps virtual addresses from base
/// at the given level, the page-table pages under it, and the pages
/// they map below TRAPFRAME.
///
/// # Safety
/// pt and everything it maps below TRAPFRAME must belong to the caller,
/// and nothing may use them afterwards.
unsafe fn free_tree(pt: NonNull<PageTable>, level: usize, base: usize) {
    // there are 2^9 = 512 PTEs in a page table.
    for (i, &pte) in unsafe { pt.as_ref() }.entries.iter().enumerate() {
        if !pte.is_valid() {
            continue;
        }
        let va = base + (i << (PGSHIFT + 9 * level));
        let pa = unsafe { NonNull::new_unchecked(pte.pa().as_ptr::<Page>()) };
        if level > 0 {
            if pte.is_leaf() {
                kpanic(c"freewalk: leaf");
            }
            // this PTE points to a lower-level page table.
            unsafe { free_tree(pa.cast(), level - 1, va) };
        } else if va < TRAPFRAME {
            unsafe { kfree(pa) };
        }
    }
    unsafe { kfree(pt.cast()) };
}
