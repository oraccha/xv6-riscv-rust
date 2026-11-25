//! System call dispatch and argument fetching.
//!
//! Rust port of kernel/syscall.c. The argument helpers return values
//! (Option for the ones that can fail) instead of filling in
//! out-parameters like the C argint/argaddr/argstr.

use core::ffi::{c_char, c_int};
use core::mem::size_of;

use crate::ffi::{self, kpanic};
use crate::printk::Cstr;
use crate::log::sys_sync;
use crate::sysfile::*;
use crate::sysproc::*;
use crate::vm::UserAddr;

// System call numbers (syscall.h)
pub const SYS_FORK: usize = 1;
pub const SYS_EXIT: usize = 2;
pub const SYS_WAIT: usize = 3;
pub const SYS_PIPE: usize = 4;
pub const SYS_READ: usize = 5;
pub const SYS_KILL: usize = 6;
pub const SYS_EXEC: usize = 7;
pub const SYS_FSTAT: usize = 8;
pub const SYS_CHDIR: usize = 9;
pub const SYS_DUP: usize = 10;
pub const SYS_GETPID: usize = 11;
pub const SYS_SBRK: usize = 12;
pub const SYS_PAUSE: usize = 13;
pub const SYS_UPTIME: usize = 14;
pub const SYS_OPEN: usize = 15;
pub const SYS_WRITE: usize = 16;
pub const SYS_MKNOD: usize = 17;
pub const SYS_UNLINK: usize = 18;
pub const SYS_LINK: usize = 19;
pub const SYS_MKDIR: usize = 20;
pub const SYS_CLOSE: usize = 21;
pub const SYS_SYNC: usize = 22;

/// A system call's return value for failure: -1 in the user's a0.
pub const ERR: u64 = u64::MAX;

/// Fetch the uint64 at addr from the current process.
pub fn fetchaddr(addr: UserAddr) -> Option<u64> {
    let d = ffi::current().data();
    // both tests needed, in case of overflow
    if addr.get() >= d.sz() || addr.get() + size_of::<u64>() > d.sz() {
        return None;
    }
    let mut v = [0u8; size_of::<u64>()];
    if d.copyin(&mut v, addr) != 0 {
        return None;
    }
    Some(u64::from_ne_bytes(v))
}

/// Fetch the nul-terminated string at addr from the current process
/// into buf. Returns the length of the string, not including nul.
pub fn fetchstr(addr: UserAddr, buf: &mut [c_char]) -> Option<usize> {
    if ffi::current().data().copyinstr(buf, addr) < 0 {
        return None;
    }
    buf.iter().position(|&c| c == 0)
}

fn argraw(n: c_int) -> u64 {
    let tf = ffi::current().data().trapframe();
    match n {
        0 => tf.a0.get(),
        1 => tf.a1.get(),
        2 => tf.a2.get(),
        3 => tf.a3.get(),
        4 => tf.a4.get(),
        5 => tf.a5.get(),
        _ => kpanic(c"argraw"),
    }
}

/// The nth 32-bit system call argument.
pub fn arg_int(n: c_int) -> c_int {
    argraw(n) as c_int
}

/// The nth system call argument as a pointer.
/// Doesn't check for legality, since
/// copyin/copyout will do that.
pub fn arg_addr(n: c_int) -> UserAddr {
    UserAddr(argraw(n) as usize)
}

/// The nth system call argument as a null-terminated string, copied
/// into buf. Returns the string length (not including nul), or None
/// on error.
pub fn arg_str(n: c_int, buf: &mut [c_char]) -> Option<usize> {
    fetchstr(arg_addr(n), buf)
}

type Syscall = fn() -> u64;

// An array mapping syscall numbers from syscall.h
// to the function that handles the system call.
static SYSCALLS: [Option<Syscall>; SYS_SYNC + 1] = {
    let mut t: [Option<Syscall>; SYS_SYNC + 1] = [None; SYS_SYNC + 1];
    t[SYS_FORK] = Some(sys_fork);
    t[SYS_EXIT] = Some(sys_exit);
    t[SYS_WAIT] = Some(sys_wait);
    t[SYS_PIPE] = Some(sys_pipe);
    t[SYS_READ] = Some(sys_read);
    t[SYS_KILL] = Some(sys_kill);
    t[SYS_EXEC] = Some(sys_exec);
    t[SYS_FSTAT] = Some(sys_fstat);
    t[SYS_CHDIR] = Some(sys_chdir);
    t[SYS_DUP] = Some(sys_dup);
    t[SYS_GETPID] = Some(sys_getpid);
    t[SYS_SBRK] = Some(sys_sbrk);
    t[SYS_PAUSE] = Some(sys_pause);
    t[SYS_UPTIME] = Some(sys_uptime);
    t[SYS_OPEN] = Some(sys_open);
    t[SYS_WRITE] = Some(sys_write);
    t[SYS_MKNOD] = Some(sys_mknod);
    t[SYS_UNLINK] = Some(sys_unlink);
    t[SYS_LINK] = Some(sys_link);
    t[SYS_MKDIR] = Some(sys_mkdir);
    t[SYS_CLOSE] = Some(sys_close);
    t[SYS_SYNC] = Some(sys_sync);
    t
};

pub fn syscall() {
    let p = ffi::current();
    let tf = p.data().trapframe();

    let num = tf.a7.get() as c_int;
    let r = match usize::try_from(num).ok().and_then(|n| SYSCALLS.get(n).copied().flatten()) {
        // Use num to lookup the system call function for num, call it,
        // and store its return value in p->trapframe->a0
        Some(f) if num > 0 => f(),
        _ => {
            let name = p.name();
            printk!("{} {}: unknown sys call {}\n", p.pid(), Cstr(name.as_ptr() as *const c_char), num);
            ERR
        }
    };
    tf.a0.set(r);
}
