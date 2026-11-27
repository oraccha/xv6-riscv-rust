//! The xv6 kernel, in Rust.
//!
//! This crate is built as a static library and linked with the
//! remaining assembly (entry.S, swtch.S, trampoline.S, kernelvec.S).
//! Each module is a port of the C file of the same name. Only the
//! functions the assembly or the compiler call (start, main, usertrap,
//! kerneltrap, forkret, mem*) and stack0 keep C names and the C ABI.

#![no_std]
// string.rs defines memset/memcpy/memmove/memcmp themselves; keep LLVM
// from rewriting their loops into calls to those same functions.
#![no_builtins]

// First, so that the printk! macro is visible in every module below.
#[macro_use]
pub mod printk;

pub mod bio;
pub mod console;
pub mod error;
pub mod exec;
pub mod ffi;
pub mod file;
pub mod fs;
pub mod kalloc;
pub mod log;
pub mod once;
pub mod kmain; // main.c (a module named main would be taken for a binary)
pub mod param;
pub mod pipe;
pub mod plic;
pub mod proc;
pub mod riscv;
pub mod sleeplock;
pub mod spinlock;
pub mod start;
pub mod string;
pub mod syscall;
pub mod sysfile;
pub mod sysproc;
pub mod trap;
pub mod uart;
pub mod virtio_disk;
pub mod vm;
