//! The implementation of the exec() system call: load an ELF executable
//! into a new user address space and switch the process to it.
//!
//! Rust port of kernel/exec.c (with the definitions from kernel/elf.h).
//! The new address space is held in a NewImage, which frees it when
//! dropped unless commit() hands it to the process, replacing the C
//! version's `goto bad` cleanup.

use core::ffi::{c_char, c_int};
use core::mem::size_of;

use crate::ffi::{self, kpanic};
use crate::fs::{Inode, ilock, iunlockput, namei, readi};
use crate::log::{begin_op, end_op};
use crate::param::{PGSIZE, pg_round_up};
use crate::proc::{Proc, proc_freepagetable, proc_pagetable};
use crate::string::{safestrcpy, strlen};
use crate::vm::{PTE_W, PTE_X, PageTable, copyout, uvmalloc, uvmclear, walkaddr};

const MAXARG: usize = 32; // max exec arguments (param.h)
const USERSTACK: usize = 1; // user stack pages (param.h)

const ELF_MAGIC: u32 = 0x464C_457F; // "\x7FELF" in little endian

/// File header (struct elfhdr)
#[repr(C)]
struct ElfHdr {
    magic: u32, // must equal ELF_MAGIC
    elf: [u8; 12],
    ty: u16,
    machine: u16,
    version: u32,
    entry: u64,
    phoff: u64,
    shoff: u64,
    flags: u32,
    ehsize: u16,
    phentsize: u16,
    phnum: u16,
    shentsize: u16,
    shnum: u16,
    shstrndx: u16,
}

/// Program section header (struct proghdr)
#[repr(C)]
struct ProgHdr {
    ty: u32,
    flags: u32,
    off: u64,
    vaddr: u64,
    paddr: u64,
    filesz: u64,
    memsz: u64,
    align: u64,
}

const _: () = {
    assert!(size_of::<ElfHdr>() == 64);
    assert!(size_of::<ProgHdr>() == 56);
};

// Values for Proghdr type
const ELF_PROG_LOAD: u32 = 1;

// Flag bits for Proghdr flags
const ELF_PROG_FLAG_EXEC: u32 = 1;
const ELF_PROG_FLAG_WRITE: u32 = 2;

// map ELF permissions to PTE permission bits.
fn flags2perm(flags: u32) -> c_int {
    let mut perm = 0;
    if flags & ELF_PROG_FLAG_EXEC != 0 {
        perm = PTE_X;
    }
    if flags & ELF_PROG_FLAG_WRITE != 0 {
        perm |= PTE_W;
    }
    perm as c_int
}

/// Read a plain-old-data struct at byte offset `off` of the locked inode.
unsafe fn read_struct<T>(ip: *mut Inode, off: u32, out: &mut T) -> bool {
    let n = size_of::<T>() as u32;
    unsafe { readi(ip, 0, out as *mut T as usize, off, n) == n as c_int }
}

/// A user address space being built for exec. Freed on drop unless
/// commit() is called.
struct NewImage {
    pagetable: *mut PageTable,
    sz: usize,
}

impl NewImage {
    fn commit(self) -> (*mut PageTable, usize) {
        let img = core::mem::ManuallyDrop::new(self);
        (img.pagetable, img.sz)
    }

    /// Grow the image to `newsz` with the given PTE permissions.
    fn grow(&mut self, newsz: usize, perm: c_int) -> bool {
        let sz = unsafe { uvmalloc(self.pagetable, self.sz, newsz, perm) };
        if sz == 0 {
            return false;
        }
        self.sz = sz;
        true
    }
}

impl Drop for NewImage {
    fn drop(&mut self) {
        unsafe { proc_freepagetable(self.pagetable, self.sz) };
    }
}

// Load an ELF program segment into pagetable at virtual address va.
// va must be page-aligned
// and the pages from va to va+sz must already be mapped.
// Returns false on failure.
unsafe fn loadseg(pagetable: *mut PageTable, va: usize, ip: *mut Inode, offset: u32, sz: u32) -> bool {
    let mut i: u32 = 0;
    while i < sz {
        let pa = unsafe { walkaddr(pagetable, va + i as usize) };
        if pa == 0 {
            kpanic(c"loadseg: address should exist");
        }
        let n = (sz - i).min(PGSIZE as u32);
        if unsafe { readi(ip, 0, pa, offset + i, n) } != n as c_int {
            return false;
        }
        i += PGSIZE as u32;
    }
    true
}

/// Read the ELF executable from the locked inode ip into a new address
/// space for process p. Returns the image and the entry point.
unsafe fn load(ip: *mut Inode, p: *mut Proc) -> Option<(NewImage, u64)> {
    // Read the ELF header.
    let mut elf: ElfHdr = unsafe { core::mem::zeroed() };
    if !unsafe { read_struct(ip, 0, &mut elf) } {
        return None;
    }

    // Is this really an ELF file?
    if elf.magic != ELF_MAGIC {
        return None;
    }

    let pagetable = unsafe { proc_pagetable(p) };
    if pagetable.is_null() {
        return None;
    }
    let mut img = NewImage { pagetable, sz: 0 };

    // Load program into memory.
    for i in 0..elf.phnum as u32 {
        let off = elf.phoff as u32 + i * size_of::<ProgHdr>() as u32;
        let mut ph: ProgHdr = unsafe { core::mem::zeroed() };
        if !unsafe { read_struct(ip, off, &mut ph) } {
            return None;
        }
        if ph.ty != ELF_PROG_LOAD {
            continue;
        }
        if ph.memsz < ph.filesz || ph.vaddr % PGSIZE as u64 != 0 {
            return None;
        }
        let end = ph.vaddr.checked_add(ph.memsz)?;
        if !img.grow(end as usize, flags2perm(ph.flags)) {
            return None;
        }
        if !unsafe { loadseg(img.pagetable, ph.vaddr as usize, ip, ph.off as u32, ph.filesz as u32) } {
            return None;
        }
    }

    Some((img, elf.entry))
}

/// Copy argument strings into the new stack, then the array of their
/// addresses. Returns argc and the final stack pointer.
unsafe fn push_args(img: &NewImage, argv: *const *const c_char) -> Option<(usize, usize)> {
    let mut sp = img.sz;
    let stackbase = sp - USERSTACK * PGSIZE;
    let mut ustack = [0u64; MAXARG];

    // Copy argument strings into new stack, remember their
    // addresses in ustack[].
    let mut argc = 0;
    loop {
        let arg = unsafe { *argv.add(argc) };
        if arg.is_null() {
            break;
        }
        if argc + 1 >= MAXARG {
            return None; // no room for the terminating null in ustack
        }
        let len = unsafe { strlen(arg) } as usize + 1;
        sp = sp.checked_sub(len)?;
        sp -= sp % 16; // riscv sp must be 16-byte aligned
        if sp < stackbase {
            return None;
        }
        if unsafe { copyout(img.pagetable, img.sz, sp, arg, len) } < 0 {
            return None;
        }
        ustack[argc] = sp as u64;
        argc += 1;
    }
    ustack[argc] = 0;

    // push a copy of ustack[], the array of argv[] pointers.
    let len = (argc + 1) * size_of::<u64>();
    sp = sp.checked_sub(len)?;
    sp -= sp % 16;
    if sp < stackbase {
        return None;
    }
    if unsafe { copyout(img.pagetable, img.sz, sp, ustack.as_ptr() as *const c_char, len) } < 0 {
        return None;
    }

    Some((argc, sp))
}

/// The last component of a path, for the process name.
unsafe fn basename(path: *const c_char) -> *const c_char {
    let mut last = path;
    let mut s = path;
    unsafe {
        while *s != 0 {
            if *s == b'/' as c_char {
                last = s.add(1);
            }
            s = s.add(1);
        }
    }
    last
}

//
// the implementation of the exec() system call
//
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kexec(path: *const c_char, argv: *const *const c_char) -> c_int {
    let p = unsafe { ffi::myproc() };

    begin_op();

    // Open the executable file.
    let ip = unsafe { namei(path) };
    if ip.is_null() {
        end_op();
        return -1;
    }
    unsafe { ilock(ip) };
    let loaded = unsafe { load(ip, p) };
    unsafe { iunlockput(ip) };
    end_op();

    // From here on, any `return -1` drops img, freeing the new image.
    let Some((mut img, entry)) = loaded else {
        return -1;
    };

    let oldsz = unsafe { (*p).sz };

    // Allocate some pages at the next page boundary.
    // Make the first inaccessible as a stack guard.
    // Use the rest as the user stack.
    img.sz = pg_round_up(img.sz);
    if !img.grow(img.sz + (USERSTACK + 1) * PGSIZE, PTE_W as c_int) {
        return -1;
    }
    unsafe { uvmclear(img.pagetable, img.sz - (USERSTACK + 1) * PGSIZE) };

    let Some((argc, sp)) = (unsafe { push_args(&img, argv) }) else {
        return -1;
    };

    unsafe {
        let tf = (*p).trapframe;

        // a0 and a1 contain arguments to user main(argc, argv)
        // argc is returned via the system call return
        // value, which goes in a0.
        (*tf).a1 = sp as u64;

        // Save program name for debugging.
        safestrcpy((*p).name.as_mut_ptr(), basename(path), 16);

        // Commit to the user image.
        let oldpagetable = (*p).pagetable;
        let (pagetable, sz) = img.commit();
        (*p).pagetable = pagetable;
        (*p).sz = sz;
        (*tf).epc = entry; // initial program counter = ulib.c:start()
        (*tf).sp = sp as u64; // initial stack pointer
        proc_freepagetable(oldpagetable, oldsz);
    }

    argc as c_int // this ends up in a0, the first argument to main(argc, argv)
}
