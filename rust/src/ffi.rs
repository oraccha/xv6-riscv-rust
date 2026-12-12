//! Linker-script and assembly symbols, the on-disk superblock, and
//! re-exports of functions that modules used to declare here as C
//! functions while the port was in progress.


/// struct superblock: the on-disk superblock (see fs_layout).
pub use fs_layout::Superblock;

// Plain data: u32s only.
unsafe impl crate::bio::Pod for Superblock {}

pub use crate::exec::kexec;
pub use crate::printk::kpanic;
pub use crate::file::File;
// Formerly in proc.c.
pub use crate::proc::{
    Chan, Cpu, NOFILE, Proc, cpuid, current, mycpu, myproc, proc_mapstacks, procdump,
    sleep_on, wakeup,
};

unsafe extern "C" {
    // kernel.ld: first address after the kernel image.
    pub static mut end: [u8; 0];
    // kernel.ld: end of kernel code.
    pub static mut etext: [u8; 0];
    // trampoline.S
    pub static mut trampoline: [u8; 0];
}
