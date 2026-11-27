//! Process-related system calls.
//!
//! Rust port of kernel/sysproc.c.

use core::ffi::c_int;

use crate::error::{Error, Result};
use crate::ffi;
use crate::proc::{TRAPFRAME, growproc, kexit, kfork, kkill, kwait};
use crate::trap::{TICKS, ticks_chan};
use crate::syscall::arg;

const SBRK_EAGER: c_int = 1; // vm.h

pub fn sys_exit() -> Result<u64> {
    kexit(arg(0)?) // not reached
}

pub fn sys_getpid() -> Result<u64> {
    Ok(ffi::current().pid() as u64)
}

pub fn sys_fork() -> Result<u64> {
    Ok(kfork()? as u64)
}

pub fn sys_wait() -> Result<u64> {
    Ok(kwait(arg(0)?)? as u64)
}

pub fn sys_sbrk() -> Result<u64> {
    let n: c_int = arg(0)?;
    let t: c_int = arg(1)?;
    let d = ffi::current().data();
    let addr = d.sz();

    if t == SBRK_EAGER || n < 0 {
        growproc(n)?;
    } else {
        // Lazily allocate memory for this process: increase its memory
        // size but don't allocate memory. If the processes uses the
        // memory, vmfault() will allocate it.
        match addr.checked_add(n as usize) {
            Some(end) if end <= TRAPFRAME => d.set_sz(end),
            _ => return Err(Error),
        }
    }
    Ok(addr as u64)
}

pub fn sys_pause() -> Result<u64> {
    let n = arg::<c_int>(0)?.max(0) as u32;

    let mut ticks = TICKS.lock();
    let ticks0 = *ticks;
    while ticks.wrapping_sub(ticks0) < n {
        if ffi::current().killed() {
            return Err(Error);
        }
        ticks = ffi::sleep_on(ticks_chan(&ticks), ticks);
    }
    Ok(0)
}

pub fn sys_kill() -> Result<u64> {
    kkill(arg(0)?)?;
    Ok(0)
}

// return how many clock tick interrupts have occurred
// since start.
pub fn sys_uptime() -> Result<u64> {
    Ok(*TICKS.lock() as u64)
}
