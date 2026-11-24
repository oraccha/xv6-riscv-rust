//! the riscv Platform Level Interrupt Controller (PLIC).
//!
//! Rust port of kernel/plic.c.

use core::ffi::c_int;
use core::ptr::{read_volatile, write_volatile};

use crate::ffi;
use crate::param::PLIC;

// Device interrupt numbers (memlayout.h)
const UART0_IRQ: usize = 10;
const VIRTIO0_IRQ: usize = 1;

// Per-hart S-mode registers (memlayout.h)
fn plic_senable(hart: usize) -> usize {
    PLIC + 0x2080 + hart * 0x100
}

fn plic_spriority(hart: usize) -> usize {
    PLIC + 0x20_1000 + hart * 0x2000
}

fn plic_sclaim(hart: usize) -> usize {
    PLIC + 0x20_1004 + hart * 0x2000
}

fn write_reg(addr: usize, v: u32) {
    unsafe { write_volatile(addr as *mut u32, v) }
}

fn read_reg(addr: usize) -> u32 {
    unsafe { read_volatile(addr as *const u32) }
}

fn cpuid() -> usize {
    unsafe { ffi::cpuid() as usize }
}

#[unsafe(no_mangle)]
pub extern "C" fn plicinit() {
    // set desired IRQ priorities non-zero (otherwise disabled).
    write_reg(PLIC + UART0_IRQ * 4, 1);
    write_reg(PLIC + VIRTIO0_IRQ * 4, 1);
}

#[unsafe(no_mangle)]
pub extern "C" fn plicinithart() {
    let hart = cpuid();

    // set enable bits for this hart's S-mode
    // for the uart and virtio disk.
    write_reg(plic_senable(hart), (1 << UART0_IRQ) | (1 << VIRTIO0_IRQ));

    // set this hart's S-mode priority threshold to 0.
    write_reg(plic_spriority(hart), 0);
}

// ask the PLIC what interrupt we should serve.
#[unsafe(no_mangle)]
pub extern "C" fn plic_claim() -> c_int {
    read_reg(plic_sclaim(cpuid())) as c_int
}

// tell the PLIC we've served this IRQ.
#[unsafe(no_mangle)]
pub extern "C" fn plic_complete(irq: c_int) {
    write_reg(plic_sclaim(cpuid()), irq as u32);
}
