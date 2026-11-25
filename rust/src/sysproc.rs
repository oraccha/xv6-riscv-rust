//! Process-related system calls.
//!
//! Rust port of kernel/sysproc.c.

use core::ffi::c_int;

use crate::ffi;
use crate::proc::{TRAPFRAME, growproc, kexit, kfork, kkill, kwait};
use crate::trap::{TICKS, ticks_chan};
use crate::syscall::{ERR, arg_addr, arg_int};

const SBRK_EAGER: c_int = 1; // vm.h

pub fn sys_exit() -> u64 {
    kexit(arg_int(0)) // not reached
}

pub fn sys_getpid() -> u64 {
    ffi::current().pid() as u64
}

pub fn sys_fork() -> u64 {
    kfork() as i64 as u64
}

pub fn sys_wait() -> u64 {
    kwait(arg_addr(0)) as i64 as u64
}

pub fn sys_sbrk() -> u64 {
    let n = arg_int(0);
    let t = arg_int(1);
    let d = ffi::current().data();
    let addr = d.sz();

    if t == SBRK_EAGER || n < 0 {
        if growproc(n) < 0 {
            return ERR;
        }
    } else {
        // Lazily allocate memory for this process: increase its memory
        // size but don't allocate memory. If the processes uses the
        // memory, vmfault() will allocate it.
        match addr.checked_add(n as usize) {
            Some(end) if end <= TRAPFRAME => d.set_sz(end),
            _ => return ERR,
        }
    }
    addr as u64
}

pub fn sys_pause() -> u64 {
    let n = arg_int(0).max(0) as u32;

    let mut ticks = TICKS.lock();
    let ticks0 = *ticks;
    while ticks.wrapping_sub(ticks0) < n {
        if ffi::current().killed() {
            return ERR;
        }
        ffi::sleep_prepare(ticks_chan(&ticks));
        drop(ticks);
        ffi::sleep();
        ticks = TICKS.lock();
    }
    0
}

pub fn sys_kill() -> u64 {
    kkill(arg_int(0)) as i64 as u64
}

// return how many clock tick interrupts have occurred
// since start.
pub fn sys_uptime() -> u64 {
    *TICKS.lock() as u64
}
