//! System call dispatch and argument fetching.
//!
//! Rust port of kernel/syscall.c. A system call reads its arguments
//! with arg::<T>(n), where T says what the argument is (an int, a
//! count, a user pointer, and in sysfile.rs a path, a descriptor or its
//! file), in place of argint/argaddr/argstr/argfd and their
//! out-parameters. Each type's Arg impl checks the user's value.

use core::ffi::{c_char, c_int};
use core::mem::size_of;

use crate::error::{Error, Result};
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

/// Fetch the uint64 at addr from the current process.
pub fn fetchaddr(addr: UserAddr) -> Result<u64> {
    let d = ffi::current().data();
    // both tests needed, in case of overflow
    if addr.get() >= d.sz() || addr.get() + size_of::<u64>() > d.sz() {
        return Err(Error);
    }
    let mut v = [0u8; size_of::<u64>()];
    d.copyin(&mut v, addr)?;
    Ok(u64::from_ne_bytes(v))
}

/// Fetch the nul-terminated string at addr from the current process
/// into buf. Returns the length of the string, not including nul.
pub fn fetchstr(addr: UserAddr, buf: &mut [c_char]) -> Result<usize> {
    ffi::current().data().copyinstr(buf, addr)
}

fn argraw(n: usize) -> u64 {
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

/// What a system call argument can be read as. The raw register value
/// comes from the user, so from_raw() checks it.
pub trait Arg: Sized {
    fn from_raw(raw: u64) -> Result<Self>;
}

/// The nth system call argument, as a T.
pub fn arg<T: Arg>(n: usize) -> Result<T> {
    T::from_raw(argraw(n))
}

/// A 32-bit int. (argint)
impl Arg for c_int {
    fn from_raw(raw: u64) -> Result<c_int> {
        Ok(raw as c_int)
    }
}

/// A byte count: an int, which must not be negative.
impl Arg for usize {
    fn from_raw(raw: u64) -> Result<usize> {
        usize::try_from(raw as c_int).map_err(|_| Error)
    }
}

/// A pointer. Doesn't check for legality, since
/// copyin/copyout will do that. (argaddr)
impl Arg for UserAddr {
    fn from_raw(raw: u64) -> Result<UserAddr> {
        Ok(UserAddr(raw as usize))
    }
}

/// A system call: it returns the value for the user's a0, or fails,
/// which the user sees as -1.
type Syscall = fn() -> Result<u64>;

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
            Err(Error)
        }
    };
    tf.a0.set(r.unwrap_or(u64::MAX)); // (-1)
}
