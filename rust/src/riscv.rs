//! RISC-V CSR helpers from kernel/riscv.h that the Rust code needs.

use core::arch::asm;

pub const SSTATUS_SIE: u64 = 1 << 1; // Supervisor Interrupt Enable

#[inline(always)]
pub fn r_sstatus() -> u64 {
    let x: u64;
    unsafe { asm!("csrr {}, sstatus", out(reg) x, options(nomem, nostack)) };
    x
}

/// Set bits in sstatus.
#[inline(always)]
pub fn s_sstatus(x: u64) {
    unsafe { asm!("csrs sstatus, {}", in(reg) x, options(nostack)) };
}

/// Clear bits in sstatus and return its previous value.
#[inline(always)]
pub fn rc_sstatus(x: u64) -> u64 {
    let old: u64;
    unsafe { asm!("csrrc {}, sstatus, {}", out(reg) old, in(reg) x, options(nostack)) };
    old
}

/// enable device interrupts
#[inline(always)]
pub fn intr_on() {
    s_sstatus(SSTATUS_SIE);
}

/// are device interrupts enabled?
#[inline(always)]
pub fn intr_get() -> bool {
    r_sstatus() & SSTATUS_SIE != 0
}

// use riscv's sv39 page table scheme.
pub const SATP_SV39: u64 = 8 << 60;

pub fn make_satp(pagetable: usize) -> u64 {
    SATP_SV39 | (pagetable as u64 >> 12)
}

/// supervisor address translation and protection;
/// holds the address of the page table.
#[inline(always)]
pub fn w_satp(x: u64) {
    unsafe { asm!("csrw satp, {}", in(reg) x, options(nostack)) };
}

/// flush the TLB.
#[inline(always)]
pub fn sfence_vma() {
    // the zero, zero means flush all TLB entries.
    unsafe { asm!("sfence.vma zero, zero", options(nostack)) };
}

/// fence for memory-mapped IO: order device-visible memory and MMIO
/// accesses on both sides (also a compiler barrier, since asm! without
/// `nomem` may touch memory).
#[inline(always)]
pub fn io_fence() {
    unsafe { asm!("fence iorw, iorw", options(nostack)) };
}

/// disable device interrupts
#[inline(always)]
pub fn intr_off() {
    unsafe { asm!("csrc sstatus, {}", in(reg) SSTATUS_SIE, options(nostack)) };
}

/// read tp, the thread pointer, which xv6 uses to hold
/// this core's hartid (core number), the index into cpus[].
/// Not `pure`: the value can change across a context switch.
#[inline(always)]
pub fn r_tp() -> u64 {
    let x: u64;
    unsafe { asm!("mv {}, tp", out(reg) x, options(nomem, nostack)) };
    x
}

/// wait for an interrupt.
#[inline(always)]
pub fn wfi() {
    unsafe { asm!("wfi", options(nomem, nostack)) };
}

pub const SSTATUS_SPP: u64 = 1 << 8; // Previous mode, 1=Supervisor, 0=User
pub const SSTATUS_SPIE: u64 = 1 << 5; // Supervisor Previous Interrupt Enable

#[inline(always)]
pub fn w_sstatus(x: u64) {
    unsafe { asm!("csrw sstatus, {}", in(reg) x, options(nostack)) };
}

/// supervisor exception program counter, holds the
/// instruction address to which a return from
/// exception will go.
#[inline(always)]
pub fn w_sepc(x: u64) {
    unsafe { asm!("csrw sepc, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub fn r_sepc() -> u64 {
    let x: u64;
    unsafe { asm!("csrr {}, sepc", out(reg) x, options(nomem, nostack)) };
    x
}

/// Supervisor Trap-Vector Base Address
/// low two bits are mode.
#[inline(always)]
pub fn w_stvec(x: u64) {
    unsafe { asm!("csrw stvec, {}", in(reg) x, options(nostack)) };
}

/// Supervisor Timer Comparison Register (stimecmp, CSR 0x14d)
#[inline(always)]
pub fn w_stimecmp(x: u64) {
    unsafe { asm!("csrw 0x14d, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub fn r_satp() -> u64 {
    let x: u64;
    unsafe { asm!("csrr {}, satp", out(reg) x, options(nomem, nostack)) };
    x
}

/// Supervisor Trap Cause
#[inline(always)]
pub fn r_scause() -> u64 {
    let x: u64;
    unsafe { asm!("csrr {}, scause", out(reg) x, options(nomem, nostack)) };
    x
}

/// Supervisor Trap Value
#[inline(always)]
pub fn r_stval() -> u64 {
    let x: u64;
    unsafe { asm!("csrr {}, stval", out(reg) x, options(nomem, nostack)) };
    x
}

/// read the real-time clock
#[inline(always)]
pub fn r_time() -> u64 {
    let x: u64;
    unsafe { asm!("csrr {}, time", out(reg) x, options(nomem, nostack)) };
    x
}
