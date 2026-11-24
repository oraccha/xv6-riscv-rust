//! Declarations of C kernel functions and data used from Rust, plus
//! re-exports of the Rust replacements for C functions that the other
//! modules used to declare here. Keep these in sync with kernel/defs.h
//! and the C headers.


/// struct superblock (kernel/fs.h): the on-disk superblock.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Superblock {
    pub magic: u32,      // Must be FSMAGIC
    pub size: u32,       // Size of file system image (blocks)
    pub nblocks: u32,    // Number of data blocks
    pub ninodes: u32,    // Number of inodes.
    pub nlog: u32,       // Number of log blocks
    pub logstart: u32,   // Block number of first log block
    pub inodestart: u32, // Block number of first inode block
    pub bmapstart: u32,  // Block number of first free map block
}

pub use crate::exec::kexec;
pub use crate::printk::kpanic;
pub use crate::file::File;
// Formerly in proc.c.
pub use crate::proc::{
    Cpu, NOFILE, Proc, cpuid, either_copyin, either_copyout, killed, mycpu, myproc, proc_mapstacks, procdump, sleep,
    sleep_prepare, wakeup,
};

unsafe extern "C" {
    // kernel.ld: first address after the kernel image.
    pub static mut end: [u8; 0];
    // kernel.ld: end of kernel code.
    pub static mut etext: [u8; 0];
    // trampoline.S
    pub static mut trampoline: [u8; 0];
}
