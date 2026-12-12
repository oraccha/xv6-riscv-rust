//! System calls (usys.pl, and the wrappers in ulib.c).
//!
//! Each call is one `ecall`, with the number from kernel/syscall.h. A
//! negative result is `Err(Error)`. Strings are `&CStr`, so they are
//! always NUL-terminated, and buffers are slices, so the kernel is never
//! given a length longer than the memory behind it.

use core::arch::asm;
use core::ffi::{CStr, c_char};
use core::ptr;

// kernel/syscall.h
const SYS_FORK: usize = 1;
const SYS_EXIT: usize = 2;
const SYS_WAIT: usize = 3;
const SYS_PIPE: usize = 4;
const SYS_READ: usize = 5;
const SYS_KILL: usize = 6;
const SYS_EXEC: usize = 7;
const SYS_FSTAT: usize = 8;
const SYS_CHDIR: usize = 9;
const SYS_DUP: usize = 10;
const SYS_GETPID: usize = 11;
const SYS_SBRK: usize = 12;
const SYS_PAUSE: usize = 13;
const SYS_UPTIME: usize = 14;
const SYS_OPEN: usize = 15;
const SYS_WRITE: usize = 16;
const SYS_MKNOD: usize = 17;
const SYS_UNLINK: usize = 18;
const SYS_LINK: usize = 19;
const SYS_MKDIR: usize = 20;
const SYS_CLOSE: usize = 21;
const SYS_SYNC: usize = 22;

// kernel/fcntl.h
pub const O_RDONLY: i32 = 0x000;
pub const O_WRONLY: i32 = 0x001;
pub const O_RDWR: i32 = 0x002;
pub const O_CREATE: i32 = 0x200;
pub const O_TRUNC: i32 = 0x400;

// kernel/stat.h
pub const T_DIR: i16 = 1;
pub const T_FILE: i16 = 2;
pub const T_DEVICE: i16 = 3;

// kernel/file.h, kernel/fs.h, kernel/param.h, kernel/vm.h
pub const CONSOLE: i16 = 1;
pub const DIRSIZ: usize = 14;
pub const MAXARG: usize = 32;
const SBRK_EAGER: usize = 1;
const SBRK_LAZY: usize = 2;

/// A system call failed (it returned -1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error;

pub type Result<T> = core::result::Result<T, Error>;

/// A file descriptor. Plain data: it is closed only by close(), as in
/// C, since programs like sh rely on exactly when an fd is closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fd(pub i32);

pub const STDIN: Fd = Fd(0);
pub const STDOUT: Fd = Fd(1);
pub const STDERR: Fd = Fd(2);

/// struct stat (kernel/stat.h)
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Stat {
    pub dev: i32,
    pub ino: u32,
    pub ty: i16,
    pub nlink: i16,
    _pad: [u8; 4],
    pub size: u64,
}

const _: () = assert!(size_of::<Stat>() == 24);

/// A directory entry (struct dirent, kernel/fs.h), as read from a
/// directory.
#[derive(Clone, Copy)]
pub struct Dirent {
    pub inum: u16,
    pub name: [u8; DIRSIZ],
}

impl Dirent {
    pub const SIZE: usize = 2 + DIRSIZ;

    pub fn from_bytes(b: &[u8; Dirent::SIZE]) -> Dirent {
        let mut name = [0; DIRSIZ];
        name.copy_from_slice(&b[2..]);
        Dirent { inum: u16::from_le_bytes([b[0], b[1]]), name }
    }

    /// The name, up to its first NUL.
    pub fn name(&self) -> &[u8] {
        let n = self.name.iter().position(|&c| c == 0).unwrap_or(DIRSIZ);
        &self.name[..n]
    }
}

/// # Safety
/// The arguments must be what system call n expects: any pointer must
/// point to memory of the size the call reads or writes.
#[inline(always)]
unsafe fn syscall(n: usize, a0: usize, a1: usize, a2: usize) -> isize {
    let r: isize;
    // SAFETY: ecall traps into the kernel, which checks every user
    // address; it changes only a0 and the memory the caller passed.
    unsafe {
        asm!("ecall", inlateout("a0") a0 as isize => r, in("a1") a1, in("a2") a2, in("a7") n,
             options(nostack));
    }
    r
}

fn check(r: isize) -> Result<usize> {
    if r < 0 { Err(Error) } else { Ok(r as usize) }
}

fn cstr(s: &CStr) -> usize {
    s.as_ptr() as usize
}

// The kernel reads lengths as an int.
fn len(b: &[u8]) -> usize {
    b.len().min(i32::MAX as usize)
}

/// fork(): Ok(0) in the child, Ok(pid) in the parent.
pub fn fork() -> Result<i32> {
    // SAFETY: no pointers.
    check(unsafe { syscall(SYS_FORK, 0, 0, 0) }).map(|p| p as i32)
}

pub fn exit(status: i32) -> ! {
    // SAFETY: no pointers; exit does not return.
    unsafe {
        syscall(SYS_EXIT, status as usize, 0, 0);
    }
    unreachable!()
}

/// wait(): the pid of a child that exited, and its exit status.
pub fn wait() -> Result<(i32, i32)> {
    let mut status: i32 = 0;
    // SAFETY: the kernel writes one int to &status.
    let pid = check(unsafe { syscall(SYS_WAIT, &mut status as *mut i32 as usize, 0, 0) })?;
    Ok((pid as i32, status))
}

/// pipe(): (read end, write end).
pub fn pipe() -> Result<(Fd, Fd)> {
    let mut fds = [0i32; 2];
    // SAFETY: the kernel writes two ints to fds.
    check(unsafe { syscall(SYS_PIPE, fds.as_mut_ptr() as usize, 0, 0) })?;
    Ok((Fd(fds[0]), Fd(fds[1])))
}

pub fn read(fd: Fd, buf: &mut [u8]) -> Result<usize> {
    // SAFETY: the kernel writes at most len(buf) bytes to buf.
    check(unsafe { syscall(SYS_READ, fd.0 as usize, buf.as_mut_ptr() as usize, len(buf)) })
}

pub fn write(fd: Fd, buf: &[u8]) -> Result<usize> {
    // SAFETY: the kernel reads at most len(buf) bytes from buf.
    check(unsafe { syscall(SYS_WRITE, fd.0 as usize, buf.as_ptr() as usize, len(buf)) })
}

pub fn close(fd: Fd) -> Result<()> {
    // SAFETY: no pointers.
    check(unsafe { syscall(SYS_CLOSE, fd.0 as usize, 0, 0) }).map(|_| ())
}

pub fn kill(pid: i32) -> Result<()> {
    // SAFETY: no pointers.
    check(unsafe { syscall(SYS_KILL, pid as usize, 0, 0) }).map(|_| ())
}

/// exec(): returns only if it fails.
pub fn exec(path: &CStr, argv: &[&CStr]) -> Error {
    if argv.len() > MAXARG {
        return Error;
    }
    let mut v: [*const c_char; MAXARG + 1] = [ptr::null(); MAXARG + 1];
    for (p, a) in v.iter_mut().zip(argv) {
        *p = a.as_ptr();
    }
    // SAFETY: path and every argv[i] are NUL-terminated, and v ends with
    // a null pointer.
    unsafe { syscall(SYS_EXEC, cstr(path), v.as_ptr() as usize, 0) };
    Error
}

pub fn open(path: &CStr, mode: i32) -> Result<Fd> {
    // SAFETY: path is NUL-terminated.
    check(unsafe { syscall(SYS_OPEN, cstr(path), mode as usize, 0) }).map(|fd| Fd(fd as i32))
}

pub fn mknod(path: &CStr, major: i16, minor: i16) -> Result<()> {
    // SAFETY: path is NUL-terminated.
    check(unsafe { syscall(SYS_MKNOD, cstr(path), major as usize, minor as usize) }).map(|_| ())
}

pub fn unlink(path: &CStr) -> Result<()> {
    // SAFETY: path is NUL-terminated.
    check(unsafe { syscall(SYS_UNLINK, cstr(path), 0, 0) }).map(|_| ())
}

pub fn fstat(fd: Fd) -> Result<Stat> {
    let mut st = Stat::default();
    // SAFETY: the kernel writes one struct stat to st.
    check(unsafe { syscall(SYS_FSTAT, fd.0 as usize, &mut st as *mut Stat as usize, 0) })?;
    Ok(st)
}

/// stat(), as in ulib.c: open, fstat, close.
pub fn stat(path: &CStr) -> Result<Stat> {
    let fd = open(path, O_RDONLY)?;
    let r = fstat(fd);
    let _ = close(fd);
    r
}

pub fn link(old: &CStr, new: &CStr) -> Result<()> {
    // SAFETY: both paths are NUL-terminated.
    check(unsafe { syscall(SYS_LINK, cstr(old), cstr(new), 0) }).map(|_| ())
}

pub fn mkdir(path: &CStr) -> Result<()> {
    // SAFETY: path is NUL-terminated.
    check(unsafe { syscall(SYS_MKDIR, cstr(path), 0, 0) }).map(|_| ())
}

pub fn chdir(path: &CStr) -> Result<()> {
    // SAFETY: path is NUL-terminated.
    check(unsafe { syscall(SYS_CHDIR, cstr(path), 0, 0) }).map(|_| ())
}

pub fn dup(fd: Fd) -> Result<Fd> {
    // SAFETY: no pointers.
    check(unsafe { syscall(SYS_DUP, fd.0 as usize, 0, 0) }).map(|fd| Fd(fd as i32))
}

pub fn getpid() -> i32 {
    // SAFETY: no pointers.
    unsafe { syscall(SYS_GETPID, 0, 0, 0) as i32 }
}

/// The current end of the process's memory (sbrk(0)).
pub fn brk() -> usize {
    // SAFETY: growing by 0 changes nothing.
    unsafe { syscall(SYS_SBRK, 0, SBRK_EAGER, 0) as usize }
}

/// Grow the process's memory by n bytes: the start of the new memory.
/// (Growing is safe: it never takes memory away.)
pub fn sbrk_grow(n: u32) -> Result<*mut u8> {
    let n = i32::try_from(n).map_err(|_| Error)?; // the kernel reads an int
    sbrk_raw(n as usize, SBRK_EAGER)
}

/// Like sbrk_grow, but the kernel allocates the pages on first use.
pub fn sbrk_grow_lazy(n: u32) -> Result<*mut u8> {
    let n = i32::try_from(n).map_err(|_| Error)?;
    sbrk_raw(n as usize, SBRK_LAZY)
}

/// sbrk(n) with any n, including a negative one.
///
/// # Safety
/// Shrinking frees the memory at the end of the process: nothing may use
/// it afterwards, the heap included.
pub unsafe fn sbrk(n: i32) -> Result<*mut u8> {
    sbrk_raw(n as isize as usize, SBRK_EAGER)
}

fn sbrk_raw(n: usize, how: usize) -> Result<*mut u8> {
    // SAFETY: no pointers. Shrinking is the caller's business (see sbrk).
    let r = unsafe { syscall(SYS_SBRK, n, how, 0) };
    if r == -1 { Err(Error) } else { Ok(r as usize as *mut u8) }
}

pub fn pause(ticks: i32) -> Result<()> {
    // SAFETY: no pointers.
    check(unsafe { syscall(SYS_PAUSE, ticks as usize, 0, 0) }).map(|_| ())
}

pub fn uptime() -> i32 {
    // SAFETY: no pointers.
    unsafe { syscall(SYS_UPTIME, 0, 0, 0) as i32 }
}

pub fn sync() -> Result<()> {
    // SAFETY: no pointers.
    check(unsafe { syscall(SYS_SYNC, 0, 0, 0) }).map(|_| ())
}
