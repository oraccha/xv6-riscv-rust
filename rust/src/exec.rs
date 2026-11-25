//! The implementation of the exec() system call: load an ELF executable
//! into a new user address space and switch the process to it.
//!
//! Rust port of kernel/exec.c (with the definitions from kernel/elf.h).
//! The new address space is held in a NewImage, whose UserPageTable
//! frees it when dropped unless it is handed to the process, replacing
//! the C version's `goto bad` cleanup.

use core::ffi::{CStr, c_int};
use core::mem::size_of;

use crate::ffi::{self, kpanic};
use crate::bio::{Pod, bytes_of, zeroed};
use crate::fs::{LockedInode, namei};
use crate::log::{begin_op, end_op};
use crate::param::{PGSIZE, pg_round_up};
use crate::vm::{PTE_W, PTE_X, UserAddr, UserPageTable};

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

// Plain data with no padding (checked by the sizes above).
unsafe impl Pod for ElfHdr {}
unsafe impl Pod for ProgHdr {}

// Values for Proghdr type
const ELF_PROG_LOAD: u32 = 1;

// Flag bits for Proghdr flags
const ELF_PROG_FLAG_EXEC: u32 = 1;
const ELF_PROG_FLAG_WRITE: u32 = 2;

// map ELF permissions to PTE permission bits.
fn flags2perm(flags: u32) -> u64 {
    let mut perm = 0;
    if flags & ELF_PROG_FLAG_EXEC != 0 {
        perm = PTE_X;
    }
    if flags & ELF_PROG_FLAG_WRITE != 0 {
        perm |= PTE_W;
    }
    perm
}

/// A user address space being built for exec, freed on drop.
struct NewImage {
    pt: UserPageTable,
    sz: usize,
}

impl NewImage {
    /// Grow the image to `newsz` with the given PTE permissions.
    fn grow(&mut self, newsz: usize, perm: u64) -> bool {
        match self.pt.grow(self.sz, newsz, perm) {
            Some(sz) => {
                self.sz = sz;
                true
            }
            None => false,
        }
    }

    // Load an ELF program segment at virtual address va.
    // va must be page-aligned
    // and the pages from va to va+sz must already be mapped.
    // Returns false on failure. (loadseg)
    fn loadseg(&mut self, va: usize, ip: &mut LockedInode, offset: u32, sz: u32) -> bool {
        let mut i: u32 = 0;
        while i < sz {
            let Some(page) = self.pt.user_page_mut(UserAddr(va + i as usize)) else {
                kpanic(c"loadseg: address should exist");
            };
            let n = (sz - i).min(PGSIZE as u32);
            if ip.read(&mut page.0[..n as usize], offset + i) != n as usize {
                return false;
            }
            i += PGSIZE as u32;
        }
        true
    }

    /// Copy src to user address va of the image.
    fn copyout(&mut self, va: usize, src: &[u8]) -> bool {
        self.pt.copyout(self.sz, UserAddr(va), src) == 0
    }
}

/// Read the ELF executable from the locked inode ip into a new address
/// space using the trapframe at physical address trapframe. Returns the
/// image and the entry point.
fn load(ip: &mut LockedInode, trapframe: usize) -> Option<(NewImage, u64)> {
    // Read the ELF header.
    let mut elf: ElfHdr = zeroed();
    if !ip.read_pod(0, &mut elf) {
        return None;
    }

    // Is this really an ELF file?
    if elf.magic != ELF_MAGIC {
        return None;
    }

    // The trapframe belongs to the current process, which installs the
    // image (or drops it) before the trapframe can be freed.
    let pt = unsafe { UserPageTable::new(trapframe) }?;
    let mut img = NewImage { pt, sz: 0 };

    // Load program into memory.
    for i in 0..elf.phnum as u32 {
        let off = elf.phoff as u32 + i * size_of::<ProgHdr>() as u32;
        let mut ph: ProgHdr = zeroed();
        if !ip.read_pod(off, &mut ph) {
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
        if !img.loadseg(ph.vaddr as usize, ip, ph.off as u32, ph.filesz as u32) {
            return None;
        }
    }

    Some((img, elf.entry))
}

/// Copy argument strings into the new stack, then the array of their
/// addresses. Returns argc and the final stack pointer.
fn push_args(img: &mut NewImage, argv: &[&CStr]) -> Option<(usize, usize)> {
    let mut sp = img.sz;
    let stackbase = sp - USERSTACK * PGSIZE;
    let mut ustack = [0u64; MAXARG];

    // Copy argument strings into new stack, remember their
    // addresses in ustack[].
    if argv.len() >= MAXARG {
        return None; // no room for the terminating null in ustack
    }
    let argc = argv.len();
    for (u, arg) in ustack.iter_mut().zip(argv) {
        let arg = arg.to_bytes_with_nul();
        sp = sp.checked_sub(arg.len())?;
        sp -= sp % 16; // riscv sp must be 16-byte aligned
        if sp < stackbase {
            return None;
        }
        if !img.copyout(sp, arg) {
            return None;
        }
        *u = sp as u64;
    }
    ustack[argc] = 0;

    // push a copy of ustack[], the array of argv[] pointers.
    let len = (argc + 1) * size_of::<u64>();
    sp = sp.checked_sub(len)?;
    sp -= sp % 16;
    if sp < stackbase {
        return None;
    }
    if !img.copyout(sp, &bytes_of(&ustack)[..len]) {
        return None;
    }

    Some((argc, sp))
}

//
// the implementation of the exec() system call
//
pub fn kexec(path: &CStr, argv: &[&CStr]) -> c_int {
    let p = ffi::current();
    let d = p.data();

    begin_op();

    // Open the executable file.
    let Some(ip) = namei(path.to_bytes()) else {
        end_op();
        return -1;
    };
    let loaded = load(&mut ip.lock(), d.trapframe_ptr() as usize);
    drop(ip); // iput
    end_op();

    // From here on, any `return -1` drops img, freeing the new image.
    let Some((mut img, entry)) = loaded else {
        return -1;
    };

    // Allocate some pages at the next page boundary.
    // Make the first inaccessible as a stack guard.
    // Use the rest as the user stack.
    img.sz = pg_round_up(img.sz);
    if !img.grow(img.sz + (USERSTACK + 1) * PGSIZE, PTE_W) {
        return -1;
    }
    img.pt.clear_user(img.sz - (USERSTACK + 1) * PGSIZE);

    let Some((argc, sp)) = push_args(&mut img, argv) else {
        return -1;
    };

    let tf = d.trapframe();

    // a0 and a1 contain arguments to user main(argc, argv)
    // argc is returned via the system call return
    // value, which goes in a0.
    tf.a1.set(sp as u64);

    // Save program name for debugging.
    // (the last component of the path)
    let path = path.to_bytes();
    p.set_name(path.rsplit(|&c| c == b'/').next().unwrap_or(path));

    // Commit to the user image.
    let old = d.set_image(img.pt, img.sz);
    tf.epc.set(entry); // initial program counter = ulib.c:start()
    tf.sp.set(sp as u64); // initial stack pointer
    drop(old); // frees the old image

    argc as c_int // this ends up in a0, the first argument to main(argc, argv)
}
