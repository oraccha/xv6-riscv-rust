//! Kernel initialization: start() jumps to main() in supervisor mode on
//! all CPUs. CPU 0 sets everything up; the others wait for it.
//!
//! Rust port of kernel/main.c. (The module is kmain because cargo treats
//! src/main.rs as a binary.)

use core::sync::atomic::{AtomicBool, Ordering};

use crate::bio::binit;
use crate::console::consoleinit;
use crate::file::fileinit;
use crate::fs::iinit;
use crate::kalloc::kinit;
use crate::plic::{plicinit, plicinithart};
use crate::printk::printkinit;
use crate::proc::{cpuid, procinit, scheduler, userinit};
use crate::trap::{trapinit, trapinithart};
use crate::virtio_disk::virtio_disk_init;
use crate::vm::{kvminit, kvminithart};

static STARTED: AtomicBool = AtomicBool::new(false);

// start() jumps here in supervisor mode on all CPUs.
#[unsafe(no_mangle)]
pub extern "C" fn main() -> ! {
    if unsafe { cpuid() } == 0 {
        consoleinit();
        printkinit();
        printk!("\n");
        printk!("xv6 kernel is booting\n");
        printk!("\n");
        kinit(); // physical page allocator
        kvminit(); // create kernel page table
        kvminithart(); // turn on paging
        procinit(); // process table
        trapinit(); // trap vectors
        trapinithart(); // install kernel trap vector
        plicinit(); // set up interrupt controller
        plicinithart(); // ask PLIC for device interrupts
        binit(); // buffer cache
        iinit(); // inode table
        fileinit(); // file table
        virtio_disk_init(); // emulated hard disk
        userinit(); // first user process

        STARTED.store(true, Ordering::Release);
    } else {
        while !STARTED.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }

        printk!("hart {} starting\n", unsafe { cpuid() });
        kvminithart(); // turn on paging
        trapinithart(); // install kernel trap vector
        plicinithart(); // ask PLIC for device interrupts
    }

    scheduler();
}
