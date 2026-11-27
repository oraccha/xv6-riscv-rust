//! Machine-mode start-up: entry.S jumps to start() on each hart, which
//! configures the hart and drops to supervisor mode in main().
//!
//! Rust port of kernel/start.c. The machine-mode CSR helpers from
//! riscv.h live here, since only this code runs in machine mode.

use core::arch::asm;

use crate::kmain::main;
use crate::proc::NCPU;
use crate::riscv::{r_time, w_satp, w_stimecmp};

const MSTATUS_MPP_MASK: u64 = 3 << 11; // previous mode.
const MSTATUS_MPP_S: u64 = 1 << 11;
const SIE_SEIE: u64 = 1 << 9; // external
const SIE_STIE: u64 = 1 << 5; // timer
const MENVCFG_STCE: u64 = 1 << 63; // enable stimecmp (sstc extension)
const MENVCFG_ADUE: u64 = 1 << 61; // hardware updates of PTE A and D bits

macro_rules! csr_read {
    ($csr:literal) => {{
        let x: u64;
        unsafe { asm!(concat!("csrr {}, ", $csr), out(reg) x, options(nomem, nostack)) };
        x
    }};
}

macro_rules! csr_write {
    ($csr:literal, $x:expr) => {{
        let x: u64 = $x;
        unsafe { asm!(concat!("csrw ", $csr, ", {}"), in(reg) x, options(nostack)) }
    }};
}

/// entry.S needs one 4096-byte stack per CPU, 16-byte aligned.
#[repr(C, align(16))]
pub struct Stacks([u8; 4096 * NCPU]);

#[unsafe(no_mangle)]
pub static mut stack0: Stacks = Stacks([0; 4096 * NCPU]);

// entry.S jumps here in machine mode on stack0.
#[unsafe(no_mangle)]
pub extern "C" fn start() -> ! {
    // set M Previous Privilege mode to Supervisor, for mret.
    let mut x = csr_read!("mstatus");
    x &= !MSTATUS_MPP_MASK;
    x |= MSTATUS_MPP_S;
    csr_write!("mstatus", x);

    // set M Exception Program Counter to main, for mret.
    csr_write!("mepc", main as *const () as u64);

    // disable paging for now.
    unsafe { w_satp(0) };

    // delegate all interrupts and exceptions to supervisor mode.
    csr_write!("medeleg", 0xffff_u64);
    csr_write!("mideleg", 0xffff_u64);
    csr_write!("sie", csr_read!("sie") | SIE_SEIE | SIE_STIE);

    // configure Physical Memory Protection to give supervisor mode
    // access to all of physical memory.
    csr_write!("pmpaddr0", 0x3f_ffff_ffff_ffff_u64);
    csr_write!("pmpcfg0", 0xf_u64);

    // enable hardware updates of page table A and D bits
    csr_write!("0x30a", csr_read!("0x30a") | MENVCFG_ADUE); // menvcfg

    // ask for clock interrupts.
    timerinit();

    // keep each CPU's hartid in its tp register, for cpuid().
    let id = csr_read!("mhartid");
    unsafe { asm!("mv tp, {}", in(reg) id, options(nomem, nostack)) };

    // switch to supervisor mode and jump to main().
    unsafe { asm!("mret", options(noreturn)) }
}

// ask each hart to generate timer interrupts.
fn timerinit() {
    // enable the sstc extension (i.e. stimecmp).
    csr_write!("0x30a", csr_read!("0x30a") | MENVCFG_STCE); // menvcfg

    // allow supervisor to use stimecmp and time.
    csr_write!("mcounteren", csr_read!("mcounteren") | 2);

    // ask for the very first timer interrupt.
    w_stimecmp(r_time() + 1_000_000);
}
