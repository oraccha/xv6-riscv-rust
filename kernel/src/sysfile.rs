//! File-system system calls.
//! Mostly argument checking, since we don't trust
//! user code, and calls into file.rs and fs.rs.
//!
//! Rust port of kernel/sysfile.c. The C version's `goto bad` / `goto fail`
//! cleanup paths become early returns (mostly `?`), with the cleanup
//! done by dropping what was taken (inodes, files, the FS operation),
//! or, where something must be undone, in the caller.

use core::cell::Cell;
use core::ffi::{CStr, c_char, c_int, c_short};
use core::mem::size_of;
use core::sync::atomic::AtomicU32;

use crate::error::{Error, Result, check};
use crate::ffi::{self, kpanic};
use crate::file::{File, FileRef, Kind, filealloc, fileread, filestat, filewrite};
use crate::fs::{
    DIRSIZ, Dirent, IGuard, IRef, LockedInode, NLINK_MAX, Name, FileType, ialloc, name as name_of,
    namecmp, namei, nameiparent,
};
use crate::kalloc::PageBox;
use crate::log::begin_op;
use crate::pipe::pipealloc;
use crate::proc::NOFILE;
use crate::syscall::{Arg, arg, fetchaddr, fetchstr};
use crate::vm::UserAddr;

const MAXPATH: usize = 128; // maximum file path name (param.h)
const MAXARG: usize = 32; // max exec arguments (param.h)
const NDEV: c_short = 10; // maximum major device number (param.h)

// fcntl.h
const O_RDONLY: c_int = 0x000;
const O_WRONLY: c_int = 0x001;
const O_RDWR: c_int = 0x002;
const O_CREATE: c_int = 0x200;
const O_TRUNC: c_int = 0x400;

/// The current process's open-file table.
fn ofile() -> &'static [Cell<Option<FileRef>>; NOFILE] {
    &ffi::current().data().ofile
}

/// A file descriptor of an open file. (argfd's fd)
struct Fd(usize);

impl Arg for Fd {
    fn from_raw(raw: u64) -> Result<Fd> {
        let fd = usize::try_from(raw as c_int).ok().filter(|&fd| fd < NOFILE).ok_or(Error)?;
        let f = ofile()[fd].take();
        let open = f.is_some();
        ofile()[fd].set(f);
        check(open)?;
        Ok(Fd(fd))
    }
}

/// The open file that a descriptor names: a new reference to it.
/// (argfd's f)
impl Arg for FileRef {
    fn from_raw(raw: u64) -> Result<FileRef> {
        let Fd(fd) = Fd::from_raw(raw)?;
        let of = &ofile()[fd];
        let f = of.take();
        let r = f.clone();
        of.set(f);
        r.ok_or(Error)
    }
}

/// A free file descriptor.
fn free_fd() -> Option<usize> {
    ofile().iter().position(|of| {
        let f = of.take();
        let free = f.is_none();
        of.set(f);
        free
    })
}

/// Allocate a file descriptor for the given file.
/// Takes over file reference from caller; it is dropped if there is no
/// free descriptor.
fn fdalloc(f: FileRef) -> Result<usize> {
    let fd = free_fd().ok_or(Error)?;
    ofile()[fd].set(Some(f));
    Ok(fd)
}

/// A path, a nul-terminated string copied into a MAXPATH buffer.
type Path = [c_char; MAXPATH];

/// (argstr)
impl Arg for Path {
    fn from_raw(raw: u64) -> Result<Path> {
        let mut path = [0; MAXPATH];
        fetchstr(UserAddr(raw as usize), &mut path)?;
        Ok(path)
    }
}

pub fn sys_dup() -> Result<u64> {
    let f: FileRef = arg(0)?; // filedup
    Ok(fdalloc(f)? as u64)
}

pub fn sys_read() -> Result<u64> {
    let p: UserAddr = arg(1)?;
    let n: usize = arg(2)?;
    let f: FileRef = arg(0)?;
    Ok(fileread(&f, p, n)? as u64)
}

pub fn sys_write() -> Result<u64> {
    let p: UserAddr = arg(1)?;
    let n: usize = arg(2)?;
    let f: FileRef = arg(0)?;
    Ok(filewrite(&f, p, n)? as u64)
}

pub fn sys_close() -> Result<u64> {
    let Fd(fd) = arg(0)?;
    drop(ofile()[fd].take()); // fileclose
    Ok(0)
}

pub fn sys_fstat() -> Result<u64> {
    let st: UserAddr = arg(1)?; // user pointer to struct stat
    let f: FileRef = arg(0)?;
    filestat(&f, st)?;
    Ok(0)
}

/// Enter ip (already counted in its nlink) as `new`. If the link could
/// not be made, the caller undoes the nlink++.
fn link_into(new: &Path, ip: &IRef) -> Result<()> {
    let mut name = [0; DIRSIZ];
    let mut dp = nameiparent(new, &mut name).ok_or(Error)?.into_locked();
    // dp may have been unlinked while we resolved it; linking into an
    // orphaned directory leaks ip (itrunc discards the record without
    // dropping ip->nlink).  create() has the same guard.
    check(dp.nlink != 0 && dp.dev() == ip.dev() && dp.dirlink(&name, ip.inum()))
}

// Create the path new as a link to the same inode as old.
pub fn sys_link() -> Result<u64> {
    let old: Path = arg(0)?;
    let new: Path = arg(1)?;

    let _op = begin_op();
    let ip = namei(&old).ok_or(Error)?;

    let mut g = ip.lock();
    if g.ty == FileType::Dir || g.nlink >= NLINK_MAX {
        return Err(Error);
    }
    g.nlink += 1;
    g.update();
    drop(g);

    if link_into(&new, &ip).is_ok() {
        return Ok(0);
    }

    // bad: undo the link count.
    let mut g = ip.lock();
    g.nlink -= 1;
    g.update();
    Err(Error)
}

// Is the directory dp empty except for "." and ".." ?
fn isdirempty(dp: &mut LockedInode) -> bool {
    dp.dirents(c"isdirempty: readi").skip(2).all(|(_, de)| de.inum == 0)
}

/// Remove the entry `name` from the locked directory dp.
fn unlink_entry(mut dp: IGuard<IRef>, name: &Name) -> Result<()> {
    // Cannot unlink "." or "..".
    if namecmp(name, &name_of(c".")) || namecmp(name, &name_of(c"..")) {
        return Err(Error);
    }

    let (ip, off) = dp.dirlookup(name).ok_or(Error)?;
    let mut ip = ip.into_locked();

    if ip.nlink < 1 {
        kpanic(c"unlink: nlink < 1");
    }
    if ip.ty == FileType::Dir && !isdirempty(&mut ip) {
        return Err(Error);
    }

    if !dp.write_pod(off, &Dirent::EMPTY) {
        kpanic(c"unlink: writei");
    }
    if ip.ty == FileType::Dir {
        dp.nlink -= 1;
        dp.update();
    }
    drop(dp); // iunlockput

    ip.nlink -= 1;
    ip.update();
    Ok(())
}

pub fn sys_unlink() -> Result<u64> {
    let path: Path = arg(0)?;
    let mut name = [0; DIRSIZ];

    let _op = begin_op();
    let dp = nameiparent(&path, &mut name).ok_or(Error)?;
    unlink_entry(dp.into_locked(), &name)?;
    Ok(0)
}

/// Fill in the new, locked inode ip (and its "." and ".." if it is a
/// directory) and enter it as `name` in dp.
fn link_new(dp: &mut LockedInode, ip: &mut LockedInode, name: &Name, ty: FileType) -> Result<()> {
    if ty == FileType::Dir {
        // Create . and .. entries.
        // No ip->nlink++ for ".": avoid cyclic ref count.
        let inum = ip.inum();
        check(ip.dirlink(&name_of(c"."), inum) && ip.dirlink(&name_of(c".."), dp.inum()))?;
    }
    check(dp.dirlink(name, ip.inum()))
}

/// Create (or for FileType::File, open if it exists) the inode for path,
/// returning it locked.
fn create(path: &[c_char], ty: FileType, major: c_short, minor: c_short) -> Result<IGuard<IRef>> {
    let mut name = [0; DIRSIZ];

    let mut dp = nameiparent(path, &mut name).ok_or(Error)?.into_locked();

    // a new directory's ".." would push dp->nlink past its maximum
    if dp.nlink == 0 || (ty == FileType::Dir && dp.nlink >= NLINK_MAX) {
        return Err(Error);
    }

    if let Some((ip, _)) = dp.dirlookup(&name) {
        drop(dp); // iunlockput
        let ip = ip.into_locked();
        if ty == FileType::File && (ip.ty == FileType::File || ip.ty == FileType::Device) {
            return Ok(ip);
        }
        return Err(Error);
    }

    let mut ip = ialloc(dp.dev(), ty).ok_or(Error)?.into_locked();
    ip.major = major;
    ip.minor = minor;
    ip.nlink = 1;
    ip.update();

    if link_new(&mut dp, &mut ip, &name, ty).is_err() {
        // fail: something went wrong. de-allocate ip.
        ip.nlink = 0;
        ip.update();
        return Err(Error); // iunlockput(ip) frees it, then iunlockput(dp)
    }

    if ty == FileType::Dir {
        // now that success is guaranteed:
        dp.nlink += 1; // for ".."
        dp.update();
    }

    Ok(ip)
}

/// Open the inode for `path` per omode, returning it locked.
fn open_inode(path: &Path, omode: c_int) -> Result<IGuard<IRef>> {
    let ip = if omode & O_CREATE != 0 {
        create(path, FileType::File, 0, 0)?
    } else {
        let ip = namei(path).ok_or(Error)?.into_locked();
        if ip.ty == FileType::Dir && omode != O_RDONLY {
            return Err(Error);
        }
        ip
    };

    if ip.ty == FileType::Device && !(0..NDEV).contains(&ip.major) {
        return Err(Error);
    }
    Ok(ip)
}

pub fn sys_open() -> Result<u64> {
    let omode: c_int = arg(1)?;
    let path: Path = arg(0)?;

    let _op = begin_op();

    let mut ip = open_inode(&path, omode)?;

    // Find the descriptor first: once the file is made, nothing may
    // fail, since dropping its last reference here would start a
    // transaction inside this one.
    // (On an error return, ip is iunlockput, then the op ends.)
    let fd = free_fd().ok_or(Error)?;

    let iref = ip.iref().clone(); // idup, for the file
    let kind = if ip.ty == FileType::Device {
        Kind::Device {
            ip: iref,
            major: ip.major,
        }
    } else {
        Kind::Inode {
            ip: iref,
            off: AtomicU32::new(0),
        }
    };
    let file = File {
        readable: omode & O_WRONLY == 0,
        writable: omode & (O_WRONLY | O_RDWR) != 0,
        kind,
    };
    // (If the table is full, the file and its reference are dropped,
    // but ip keeps the inode.)
    let f = filealloc(file).ok_or(Error)?;
    ofile()[fd].set(Some(f));

    if omode & O_TRUNC != 0 && ip.ty == FileType::File {
        ip.trunc();
    }

    // iunlockput(ip), then end_op: the file keeps its own reference.
    Ok(fd as u64)
}

/// create() for mkdir and mknod: make the inode and drop it.
fn create_and_put(ty: FileType, major: c_short, minor: c_short) -> Result<u64> {
    let _op = begin_op();
    let path: Path = arg(0)?;
    let ip = create(&path, ty, major, minor)?;
    drop(ip); // iunlockput
    Ok(0)
}

pub fn sys_mkdir() -> Result<u64> {
    create_and_put(FileType::Dir, 0, 0)
}

pub fn sys_mknod() -> Result<u64> {
    let major = arg::<c_int>(1)? as c_short;
    let minor = arg::<c_int>(2)? as c_short;
    create_and_put(FileType::Device, major, minor)
}

pub fn sys_chdir() -> Result<u64> {
    let cwd = &ffi::current().data().cwd;

    let _op = begin_op();
    let path: Path = arg(0)?;
    let ip = namei(&path).ok_or(Error)?;
    if ip.lock().ty != FileType::Dir {
        return Err(Error); // iput
    }
    drop(cwd.replace(Some(ip))); // iput the old one
    Ok(0)
}

/// Copy the user's argv (at uargv) into kalloc()ed pages, one for each
/// argument. Returns the number of arguments; pages may be partly
/// filled either way, and are freed when dropped.
fn fetch_argv(uargv: UserAddr, pages: &mut [Option<PageBox>; MAXARG]) -> Result<usize> {
    for (i, slot) in pages.iter_mut().enumerate() {
        let uarg = fetchaddr(uargv + size_of::<u64>() * i)?;
        if uarg == 0 {
            return Ok(i);
        }
        let page = slot.insert(PageBox::new().ok_or(Error)?);
        fetchstr(UserAddr(uarg as usize), &mut page.0)?;
    }
    Err(Error) // too many arguments
}

pub fn sys_exec() -> Result<u64> {
    let uargv: UserAddr = arg(1)?;
    let path: Path = arg(0)?;
    let path = CStr::from_bytes_until_nul(&path).map_err(|_| Error)?;

    let mut pages = [const { None }; MAXARG];
    let argc = fetch_argv(uargv, &mut pages)?;

    let mut argv = [c""; MAXARG];
    for (a, page) in argv.iter_mut().zip(&pages[..argc]) {
        // fetchstr() found a nul in each page.
        let page = page.as_ref().ok_or(Error)?;
        *a = CStr::from_bytes_until_nul(&page.0).map_err(|_| Error)?;
    }

    Ok(ffi::kexec(path, &argv[..argc])? as u64) // pages are freed after
}

pub fn sys_pipe() -> Result<u64> {
    let fdarray: UserAddr = arg(0)?; // user pointer to array of two integers
    let (r, w) = pipealloc().ok_or(Error)?;
    let rf = filealloc(File {
        readable: true,
        writable: false,
        kind: Kind::Pipe(r),
    });
    let wf = filealloc(File {
        readable: false,
        writable: true,
        kind: Kind::Pipe(w),
    });
    // On any error below, dropping the files closes them.
    let (Some(rf), Some(wf)) = (rf, wf) else { return Err(Error) };

    let fd0 = fdalloc(rf)?;
    let Ok(fd1) = fdalloc(wf) else {
        drop(ofile()[fd0].take());
        return Err(Error);
    };

    let d = ffi::current().data();
    let copy = |i: usize, fd: usize| d.copyout(fdarray + i * size_of::<c_int>(), &(fd as c_int).to_ne_bytes());
    if copy(0, fd0).is_err() || copy(1, fd1).is_err() {
        drop(ofile()[fd0].take());
        drop(ofile()[fd1].take());
        return Err(Error);
    }
    Ok(0)
}
