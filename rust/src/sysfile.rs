//! File-system system calls.
//! Mostly argument checking, since we don't trust
//! user code, and calls into file.rs and fs.rs.
//!
//! Rust port of kernel/sysfile.c. The C version's `goto bad` / `goto fail`
//! cleanup paths become helper functions that return whether the
//! operation succeeded, with the cleanup in the caller.

use core::cell::Cell;
use core::ffi::{CStr, c_char, c_int, c_short};
use core::mem::size_of;
use core::sync::atomic::AtomicU32;

use crate::ffi::{self, kpanic};
use crate::file::{File, FileRef, Kind, filealloc, fileread, filestat, filewrite};
use crate::fs::{
    DIRENT_SIZE, DIRSIZ, Dirent, IGuard, IRef, LockedInode, NLINK_MAX, Name, T_DEVICE, T_DIR, T_FILE, ialloc, name as name_of,
    namecmp, namei, nameiparent,
};
use crate::kalloc::PageBox;
use crate::log::{begin_op, end_op};
use crate::pipe::pipealloc;
use crate::proc::NOFILE;
use crate::syscall::{ERR, arg_addr, arg_int, arg_str, fetchaddr, fetchstr};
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

/// Fetch the nth word-sized system call argument as a file descriptor
/// of an open file.
fn arg_fd(n: c_int) -> Option<usize> {
    let fd = usize::try_from(arg_int(n)).ok().filter(|&fd| fd < NOFILE)?;
    let f = ofile()[fd].take();
    let open = f.is_some();
    ofile()[fd].set(f);
    open.then_some(fd)
}

/// Fetch the nth word-sized system call argument as a file descriptor
/// and return a new reference to its file.
fn argfd(n: c_int) -> Option<FileRef> {
    let of = &ofile()[arg_fd(n)?];
    let f = of.take();
    let r = f.clone();
    of.set(f);
    r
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
fn fdalloc(f: FileRef) -> Option<usize> {
    let fd = free_fd()?;
    ofile()[fd].set(Some(f));
    Some(fd)
}

/// A path argument, copied into a MAXPATH buffer.
fn arg_path(n: c_int) -> Option<[c_char; MAXPATH]> {
    let mut path = [0; MAXPATH];
    arg_str(n, &mut path)?;
    Some(path)
}

fn ret(r: c_int) -> u64 {
    r as i64 as u64
}

pub fn sys_dup() -> u64 {
    let Some(f) = argfd(0) else { return ERR }; // filedup
    let Some(fd) = fdalloc(f) else { return ERR };
    fd as u64
}

pub fn sys_read() -> u64 {
    let p = arg_addr(1);
    let n = arg_int(2);
    let Some(f) = argfd(0) else { return ERR };
    ret(fileread(&f, p, n))
}

pub fn sys_write() -> u64 {
    let p = arg_addr(1);
    let n = arg_int(2);
    let Some(f) = argfd(0) else { return ERR };
    ret(filewrite(&f, p, n))
}

pub fn sys_close() -> u64 {
    let Some(fd) = arg_fd(0) else { return ERR };
    drop(ofile()[fd].take()); // fileclose
    0
}

pub fn sys_fstat() -> u64 {
    let st = arg_addr(1); // user pointer to struct stat
    let Some(f) = argfd(0) else { return ERR };
    ret(filestat(&f, st))
}

/// Enter ip (already counted in its nlink) as `new`. Returns false if
/// the link could not be made; the caller then undoes the nlink++.
fn link_into(new: &[c_char; MAXPATH], ip: &IRef) -> bool {
    let mut name = [0; DIRSIZ];
    let Some(dp) = nameiparent(new, &mut name) else {
        return false;
    };
    let mut dp = dp.into_locked();
    // dp may have been unlinked while we resolved it; linking into an
    // orphaned directory leaks ip (itrunc discards the record without
    // dropping ip->nlink).  create() has the same guard.
    dp.nlink != 0 && dp.dev() == ip.dev() && dp.dirlink(&name, ip.inum())
}

// Create the path new as a link to the same inode as old.
pub fn sys_link() -> u64 {
    let (Some(old), Some(new)) = (arg_path(0), arg_path(1)) else {
        return ERR;
    };

    begin_op();
    let r = (|| {
        let ip = namei(&old)?;

        let mut g = ip.lock();
        if g.ty == T_DIR || g.nlink >= NLINK_MAX {
            return None;
        }
        g.nlink += 1;
        g.update();
        drop(g);

        if link_into(&new, &ip) {
            return Some(());
        }

        // bad: undo the link count.
        let mut g = ip.lock();
        g.nlink -= 1;
        g.update();
        None
    })();
    end_op();
    if r.is_some() { 0 } else { ERR }
}

// Is the directory dp empty except for "." and ".." ?
fn isdirempty(dp: &mut LockedInode) -> bool {
    let mut off = 2 * DIRENT_SIZE;
    while off < dp.size {
        let mut de = Dirent::EMPTY;
        if !dp.read_pod(off, &mut de) {
            kpanic(c"isdirempty: readi");
        }
        if de.inum != 0 {
            return false;
        }
        off += DIRENT_SIZE;
    }
    true
}

/// Remove the entry `name` from the locked directory dp.
fn unlink_entry(mut dp: IGuard<IRef>, name: &Name) -> bool {
    // Cannot unlink "." or "..".
    if namecmp(name, &name_of(c".")) || namecmp(name, &name_of(c"..")) {
        return false;
    }

    let Some((ip, off)) = dp.dirlookup(name) else {
        return false;
    };
    let mut ip = ip.into_locked();

    if ip.nlink < 1 {
        kpanic(c"unlink: nlink < 1");
    }
    if ip.ty == T_DIR && !isdirempty(&mut ip) {
        return false;
    }

    if !dp.write_pod(off, &Dirent::EMPTY) {
        kpanic(c"unlink: writei");
    }
    if ip.ty == T_DIR {
        dp.nlink -= 1;
        dp.update();
    }
    drop(dp); // iunlockput

    ip.nlink -= 1;
    ip.update();
    true
}

pub fn sys_unlink() -> u64 {
    let Some(path) = arg_path(0) else { return ERR };
    let mut name = [0; DIRSIZ];

    begin_op();
    let ok = match nameiparent(&path, &mut name) {
        Some(dp) => unlink_entry(dp.into_locked(), &name),
        None => false,
    };
    end_op();
    if ok { 0 } else { ERR }
}

/// Fill in the new, locked inode ip (and its "." and ".." if it is a
/// directory) and enter it as `name` in dp. Returns false on failure.
fn link_new(dp: &mut LockedInode, ip: &mut LockedInode, name: &Name, ty: c_short) -> bool {
    if ty == T_DIR {
        // Create . and .. entries.
        // No ip->nlink++ for ".": avoid cyclic ref count.
        let inum = ip.inum();
        if !ip.dirlink(&name_of(c"."), inum) || !ip.dirlink(&name_of(c".."), dp.inum()) {
            return false;
        }
    }
    dp.dirlink(name, ip.inum())
}

/// Create (or for T_FILE, open if it exists) the inode for path,
/// returning it locked.
fn create(path: &[c_char], ty: c_short, major: c_short, minor: c_short) -> Option<IGuard<IRef>> {
    let mut name = [0; DIRSIZ];

    let mut dp = nameiparent(path, &mut name)?.into_locked();

    // a new directory's ".." would push dp->nlink past its maximum
    if dp.nlink == 0 || (ty == T_DIR && dp.nlink >= NLINK_MAX) {
        return None;
    }

    if let Some((ip, _)) = dp.dirlookup(&name) {
        drop(dp); // iunlockput
        let ip = ip.into_locked();
        if ty == T_FILE && (ip.ty == T_FILE || ip.ty == T_DEVICE) {
            return Some(ip);
        }
        return None;
    }

    let mut ip = ialloc(dp.dev(), ty)?.into_locked();
    ip.major = major;
    ip.minor = minor;
    ip.nlink = 1;
    ip.update();

    if !link_new(&mut dp, &mut ip, &name, ty) {
        // fail: something went wrong. de-allocate ip.
        ip.nlink = 0;
        ip.update();
        return None; // iunlockput(ip) frees it, then iunlockput(dp)
    }

    if ty == T_DIR {
        // now that success is guaranteed:
        dp.nlink += 1; // for ".."
        dp.update();
    }

    Some(ip)
}

/// Open the inode for `path` per omode, returning it locked.
fn open_inode(path: &[c_char; MAXPATH], omode: c_int) -> Option<IGuard<IRef>> {
    let ip = if omode & O_CREATE != 0 {
        create(path, T_FILE, 0, 0)?
    } else {
        let ip = namei(path)?.into_locked();
        if ip.ty == T_DIR && omode != O_RDONLY {
            return None;
        }
        ip
    };

    if ip.ty == T_DEVICE && !(0..NDEV).contains(&ip.major) {
        return None;
    }
    Some(ip)
}

pub fn sys_open() -> u64 {
    let omode = arg_int(1);
    let Some(path) = arg_path(0) else { return ERR };

    begin_op();

    let Some(mut ip) = open_inode(&path, omode) else {
        end_op();
        return ERR;
    };

    // Find the descriptor first: once the file is made, nothing may
    // fail, since dropping its last reference here would start a
    // transaction inside this one.
    let Some(fd) = free_fd() else {
        drop(ip); // iunlockput
        end_op();
        return ERR;
    };

    let iref = ip.iref().clone(); // idup, for the file
    let kind = if ip.ty == T_DEVICE {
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
    let Some(f) = filealloc(file) else {
        drop(ip); // iunlockput
        end_op();
        return ERR;
    };
    ofile()[fd].set(Some(f));

    if omode & O_TRUNC != 0 && ip.ty == T_FILE {
        ip.trunc();
    }

    drop(ip); // iunlockput: the file keeps its own reference
    end_op();

    fd as u64
}

/// create() for mkdir and mknod: make the inode and drop it.
fn create_and_put(ty: c_short, major: c_short, minor: c_short) -> u64 {
    begin_op();
    let ip = arg_path(0).and_then(|path| create(&path, ty, major, minor));
    let ok = ip.is_some();
    drop(ip); // iunlockput
    end_op();
    if ok { 0 } else { ERR }
}

pub fn sys_mkdir() -> u64 {
    create_and_put(T_DIR, 0, 0)
}

pub fn sys_mknod() -> u64 {
    let major = arg_int(1) as c_short;
    let minor = arg_int(2) as c_short;
    create_and_put(T_DEVICE, major, minor)
}

pub fn sys_chdir() -> u64 {
    let cwd = &ffi::current().data().cwd;

    begin_op();
    let ip = arg_path(0).and_then(|path| namei(&path));
    let ok = match ip {
        Some(ip) if ip.lock().ty == T_DIR => {
            drop(cwd.replace(Some(ip))); // iput the old one
            true
        }
        _ => false, // iput
    };
    end_op();
    if ok { 0 } else { ERR }
}

/// Copy the user's argv (at uargv) into kalloc()ed pages, one for each
/// argument. Returns the number of arguments, or None on error; pages
/// may be partly filled either way, and are freed when dropped.
fn fetch_argv(uargv: UserAddr, pages: &mut [Option<PageBox>; MAXARG]) -> Option<usize> {
    for (i, slot) in pages.iter_mut().enumerate() {
        let uarg = fetchaddr(uargv + size_of::<u64>() * i)?;
        if uarg == 0 {
            return Some(i);
        }
        let page = slot.insert(PageBox::new()?);
        fetchstr(UserAddr(uarg as usize), &mut page.0)?;
    }
    None // too many arguments
}

pub fn sys_exec() -> u64 {
    let uargv = arg_addr(1);
    let Some(path) = arg_path(0) else { return ERR };
    let Ok(path) = CStr::from_bytes_until_nul(&path) else { return ERR };

    let mut pages = [const { None }; MAXARG];
    let Some(argc) = fetch_argv(uargv, &mut pages) else { return ERR };

    let mut argv = [c""; MAXARG];
    for (a, page) in argv.iter_mut().zip(&pages[..argc]) {
        // fetchstr() found a nul in each page.
        let Some(Ok(arg)) = page.as_ref().map(|p| CStr::from_bytes_until_nul(&p.0)) else { return ERR };
        *a = arg;
    }

    ret(ffi::kexec(path, &argv[..argc])) // pages are freed after
}

pub fn sys_pipe() -> u64 {
    let fdarray = arg_addr(0); // user pointer to array of two integers
    let Some((r, w)) = pipealloc() else { return ERR };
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
    let (Some(rf), Some(wf)) = (rf, wf) else { return ERR };

    let Some(fd0) = fdalloc(rf) else { return ERR };
    let Some(fd1) = fdalloc(wf) else {
        drop(ofile()[fd0].take());
        return ERR;
    };

    let d = ffi::current().data();
    let copy = |i: usize, fd: usize| d.copyout(fdarray + i * size_of::<c_int>(), &(fd as c_int).to_ne_bytes());
    if copy(0, fd0) < 0 || copy(1, fd1) < 0 {
        drop(ofile()[fd0].take());
        drop(ofile()[fd1].take());
        return ERR;
    }
    0
}
