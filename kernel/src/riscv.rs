//! RISC-V CSR helpers from kernel/riscv.h that the Rust code needs.
//!
//! Reading a CSR has no effect, so the r_* functions are safe; they are
//! made by read_csr!. Of the writes, those that can break memory safety
//! are unsafe fns: satp picks the page table, stvec where traps go, and
//! sepc and sstatus where (and in which mode) sret resumes. The others
//! (stimecmp, interrupt enable, fences) are safe, as in C.

use core::arch::asm;

pub const SSTATUS_SIE: u64 = 1 << 1; // Supervisor Interrupt Enable
pub const SSTATUS_SPP: u64 = 1 << 8; // Previous mode, 1=Supervisor, 0=User
pub const SSTATUS_SPIE: u64 = 1 << 5; // Supervisor Previous Interrupt Enable

/// Define `pub fn $name() -> u64`, which reads a register with $insn.
macro_rules! read_csr {
    ($(#[$doc:meta])* $name:ident, $insn:literal) => {
        $(#[$doc])*
        #[inline(always)]
        pub fn $name() -> u64 {
            let x: u64;
            // Reading the register changes nothing.
            unsafe { asm!($insn, out(reg) x, options(nomem, nostack)) };
            x
        }
    };
}

/// Define `pub unsafe fn $name(x: u64)`, which writes a CSR.
macro_rules! write_csr {
    ($(#[$doc:meta])* $name:ident, $csr:literal) => {
        $(#[$doc])*
        #[inline(always)]
        pub unsafe fn $name(x: u64) {
            unsafe { asm!(concat!("csrw ", $csr, ", {}"), in(reg) x, options(nostack)) };
        }
    };
}

read_csr!(r_sstatus, "csrr {}, sstatus");

read_csr!(
    /// read tp, the thread pointer, which xv6 uses to hold
    /// this core's hartid (core number), the index into cpus[].
    /// Not `pure`: the value can change across a context switch.
    r_tp,
    "mv {}, tp"
);

read_csr!(
    /// supervisor exception program counter, holds the
    /// instruction address to which a return from
    /// exception will go.
    r_sepc,
    "csrr {}, sepc"
);

read_csr!(r_satp, "csrr {}, satp");

read_csr!(
    /// Supervisor Trap Cause
    r_scause,
    "csrr {}, scause"
);

read_csr!(
    /// Supervisor Trap Value
    r_stval,
    "csrr {}, stval"
);

read_csr!(
    /// read the real-time clock
    r_time,
    "csrr {}, time"
);

write_csr!(
    /// supervisor address translation and protection;
    /// holds the address of the page table.
    ///
    /// # Safety
    /// x must select a page table that maps the running kernel code,
    /// its stack and its data as they are now, and that stays so for
    /// as long as it is installed (or be 0, before paging, in start()).
    w_satp,
    "satp"
);

write_csr!(
    /// Supervisor Trap-Vector Base Address
    /// low two bits are mode.
    ///
    /// # Safety
    /// x must be the address of trap-handling code that is mapped
    /// whenever a trap can come.
    w_stvec,
    "stvec"
);

write_csr!(
    /// Set sepc, where sret resumes.
    ///
    /// # Safety
    /// Before the next sret, sepc must be where the mode it returns to
    /// (sstatus.SPP) may resume: saved user pc for user mode, or the
    /// interrupted kernel code.
    w_sepc,
    "sepc"
);

write_csr!(
    /// # Safety
    /// As for w_sepc: SPP, the mode sret returns to, must match sepc.
    w_sstatus,
    "sstatus"
);

/// Supervisor Timer Comparison Register (stimecmp, CSR 0x14d)
#[inline(always)]
pub fn w_stimecmp(x: u64) {
    // Only sets when the next timer interrupt comes.
    unsafe { asm!("csrw 0x14d, {}", in(reg) x, options(nostack)) };
}

/// enable device interrupts
#[inline(always)]
pub fn intr_on() {
    unsafe { asm!("csrs sstatus, {}", in(reg) SSTATUS_SIE, options(nostack)) };
}

/// disable device interrupts
#[inline(always)]
pub fn intr_off() {
    unsafe { asm!("csrc sstatus, {}", in(reg) SSTATUS_SIE, options(nostack)) };
}

/// disable device interrupts, and return whether they were enabled.
#[inline(always)]
pub fn intr_off_was_on() -> bool {
    let old: u64;
    unsafe { asm!("csrrc {}, sstatus, {}", out(reg) old, in(reg) SSTATUS_SIE, options(nostack)) };
    old & SSTATUS_SIE != 0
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

/// wait for an interrupt.
#[inline(always)]
pub fn wfi() {
    unsafe { asm!("wfi", options(nomem, nostack)) };
}
