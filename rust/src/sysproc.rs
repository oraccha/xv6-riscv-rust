//! Process-related system calls.
//!
//! Rust port of kernel/sysproc.c.

use core::ffi::c_int;

use crate::ffi;
use crate::param::{PGSIZE, TRAMPOLINE};
use crate::proc::{growproc, kexit, kfork, kkill, kwait};
use crate::trap::{TICKS, ticks_chan};
use crate::syscall::{ERR, arg_addr, arg_int};

const TRAPFRAME: usize = TRAMPOLINE - PGSIZE; // memlayout.h
const SBRK_EAGER: c_int = 1; // vm.h

#[unsafe(no_mangle)]
pub extern "C" fn sys_exit() -> u64 {
    kexit(arg_int(0)) // not reached
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_getpid() -> u64 {
    unsafe { (*ffi::myproc()).pid as u64 }
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_fork() -> u64 {
    kfork() as i64 as u64
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_wait() -> u64 {
    kwait(arg_addr(0)) as i64 as u64
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_sbrk() -> u64 {
    let n = arg_int(0);
    let t = arg_int(1);
    let p = unsafe { ffi::myproc() };
    let addr = unsafe { (*p).sz };

    if t == SBRK_EAGER || n < 0 {
        if growproc(n) < 0 {
            return ERR;
        }
    } else {
        // Lazily allocate memory for this process: increase its memory
        // size but don't allocate memory. If the processes uses the
        // memory, vmfault() will allocate it.
        match addr.checked_add(n as usize) {
            Some(end) if end <= TRAPFRAME => unsafe { (*p).sz = end },
            _ => return ERR,
        }
    }
    addr as u64
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_pause() -> u64 {
    let n = arg_int(0).max(0) as u32;

    let mut ticks = TICKS.lock();
    let ticks0 = *ticks;
    while ticks.wrapping_sub(ticks0) < n {
        unsafe {
            if ffi::killed(ffi::myproc()) != 0 {
                return ERR;
            }
            ffi::sleep_prepare(ticks_chan(&ticks));
        }
        drop(ticks);
        unsafe { ffi::sleep() };
        ticks = TICKS.lock();
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_kill() -> u64 {
    kkill(arg_int(0)) as i64 as u64
}

// return how many clock tick interrupts have occurred
// since start.
#[unsafe(no_mangle)]
pub extern "C" fn sys_uptime() -> u64 {
    *TICKS.lock() as u64
}
