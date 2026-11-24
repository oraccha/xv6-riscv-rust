//! File-system system calls.
//! Mostly argument checking, since we don't trust
//! user code, and calls into file.rs and fs.rs.
//!
//! Rust port of kernel/sysfile.c. The C version's `goto bad` / `goto fail`
//! cleanup paths become helper functions that return whether the
//! operation succeeded, with the cleanup in the caller.

use core::ffi::{c_char, c_int, c_short, c_void};
use core::mem::size_of;
use core::ptr;

use crate::ffi::{self, kpanic};
use crate::file::{FD_DEVICE, FD_INODE, File, filealloc, fileclose, filedup, fileread, filestat, filewrite};
use crate::fs::{
    DIRENT_SIZE, DIRSIZ, Dirent, Inode, NLINK_MAX, T_DEVICE, T_DIR, T_FILE, dirlink, dirlookup, ialloc, ilock, iput,
    itrunc, iunlock, iunlockput, iupdate, namecmp, namei, nameiparent, readi, writei,
};
use crate::kalloc::{kalloc, kfree};
use crate::log::{begin_op, end_op};
use crate::param::PGSIZE;
use crate::pipe::pipealloc;
use crate::proc::{NOFILE, Proc};
use crate::syscall::{ERR, arg_addr, arg_int, arg_str, fetchaddr, fetchstr};
use crate::vm::copyout;

const MAXPATH: usize = 128; // maximum file path name (param.h)
const MAXARG: usize = 32; // max exec arguments (param.h)
const NDEV: c_short = 10; // maximum major device number (param.h)

// fcntl.h
const O_RDONLY: c_int = 0x000;
const O_WRONLY: c_int = 0x001;
const O_RDWR: c_int = 0x002;
const O_CREATE: c_int = 0x200;
const O_TRUNC: c_int = 0x400;

// A raw pointer, dereferenced at each use: several of these calls
// reach code (fdalloc, namei, ...) that reads or writes the proc too.
fn myproc() -> *mut Proc {
    unsafe { ffi::myproc() }
}

/// Fetch the nth word-sized system call argument as a file descriptor
/// and return both the descriptor and the corresponding struct file.
fn argfd(n: c_int) -> Option<(usize, *mut File)> {
    let fd = usize::try_from(arg_int(n)).ok().filter(|&fd| fd < NOFILE)?;
    let f = unsafe { (*myproc()).ofile[fd] };
    (!f.is_null()).then_some((fd, f))
}

/// Allocate a file descriptor for the given file.
/// Takes over file reference from caller on success.
fn fdalloc(f: *mut File) -> Option<usize> {
    let ofile = unsafe { &mut (*myproc()).ofile };
    let fd = ofile.iter().position(|f| f.is_null())?;
    ofile[fd] = f;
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

#[unsafe(no_mangle)]
pub extern "C" fn sys_dup() -> u64 {
    let Some((_, f)) = argfd(0) else { return ERR };
    let Some(fd) = fdalloc(f) else { return ERR };
    filedup(f);
    fd as u64
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_read() -> u64 {
    let p = arg_addr(1);
    let n = arg_int(2);
    let Some((_, f)) = argfd(0) else { return ERR };
    ret(unsafe { fileread(f, p, n) })
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_write() -> u64 {
    let p = arg_addr(1);
    let n = arg_int(2);
    let Some((_, f)) = argfd(0) else { return ERR };
    ret(unsafe { filewrite(f, p, n) })
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_close() -> u64 {
    let Some((fd, f)) = argfd(0) else { return ERR };
    unsafe {
        (*myproc()).ofile[fd] = ptr::null_mut();
        fileclose(f);
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_fstat() -> u64 {
    let st = arg_addr(1); // user pointer to struct stat
    let Some((_, f)) = argfd(0) else { return ERR };
    ret(unsafe { filestat(f, st) })
}

/// Enter ip (already counted in its nlink) as `new`. Returns false if
/// the link could not be made; the caller then undoes the nlink++.
unsafe fn link_into(new: &[c_char; MAXPATH], ip: *mut Inode) -> bool {
    let mut name = [0 as c_char; DIRSIZ];
    unsafe {
        let dp = nameiparent(new.as_ptr(), name.as_mut_ptr());
        if dp.is_null() {
            return false;
        }
        ilock(dp);
        // dp may have been unlinked while we resolved it; linking into an
        // orphaned directory leaks ip (itrunc discards the record without
        // dropping ip->nlink).  create() has the same guard.
        let ok = (*dp).nlink != 0 && (*dp).dev == (*ip).dev && dirlink(dp, name.as_ptr(), (*ip).inum) >= 0;
        iunlockput(dp);
        ok
    }
}

// Create the path new as a link to the same inode as old.
#[unsafe(no_mangle)]
pub extern "C" fn sys_link() -> u64 {
    let (Some(old), Some(new)) = (arg_path(0), arg_path(1)) else {
        return ERR;
    };

    begin_op();
    unsafe {
        let ip = namei(old.as_ptr());
        if ip.is_null() {
            end_op();
            return ERR;
        }

        ilock(ip);
        if (*ip).ty == T_DIR || (*ip).nlink >= NLINK_MAX {
            iunlockput(ip);
            end_op();
            return ERR;
        }

        (*ip).nlink += 1;
        iupdate(ip);
        iunlock(ip);

        if link_into(&new, ip) {
            iput(ip);
            end_op();
            return 0;
        }

        // bad: undo the link count.
        ilock(ip);
        (*ip).nlink -= 1;
        iupdate(ip);
        iunlockput(ip);
    }
    end_op();
    ERR
}

// Is the directory dp empty except for "." and ".." ?
unsafe fn isdirempty(dp: *mut Inode) -> bool {
    let size = unsafe { (*dp).size };
    let mut off = 2 * DIRENT_SIZE;
    while off < size {
        let mut de = Dirent::EMPTY;
        if unsafe { readi(dp, 0, &raw mut de as usize, off, DIRENT_SIZE) } != DIRENT_SIZE as c_int {
            kpanic(c"isdirempty: readi");
        }
        if de.inum != 0 {
            return false;
        }
        off += DIRENT_SIZE;
    }
    true
}

/// Remove the entry `name` from the locked directory dp. On success dp
/// has been unlocked and put; on failure the caller still owns it.
unsafe fn unlink_entry(dp: *mut Inode, name: &[c_char; DIRSIZ]) -> bool {
    unsafe {
        // Cannot unlink "." or "..".
        if namecmp(name.as_ptr(), c".".as_ptr()) == 0 || namecmp(name.as_ptr(), c"..".as_ptr()) == 0 {
            return false;
        }

        let mut off = 0;
        let ip = dirlookup(dp, name.as_ptr(), &mut off);
        if ip.is_null() {
            return false;
        }
        ilock(ip);

        if (*ip).nlink < 1 {
            kpanic(c"unlink: nlink < 1");
        }
        if (*ip).ty == T_DIR && !isdirempty(ip) {
            iunlockput(ip);
            return false;
        }

        let de = Dirent::EMPTY;
        if writei(dp, 0, &raw const de as usize, off, DIRENT_SIZE) != DIRENT_SIZE as c_int {
            kpanic(c"unlink: writei");
        }
        if (*ip).ty == T_DIR {
            (*dp).nlink -= 1;
            iupdate(dp);
        }
        iunlockput(dp);

        (*ip).nlink -= 1;
        iupdate(ip);
        iunlockput(ip);
    }
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_unlink() -> u64 {
    let Some(path) = arg_path(0) else { return ERR };
    let mut name = [0 as c_char; DIRSIZ];

    begin_op();
    unsafe {
        let dp = nameiparent(path.as_ptr(), name.as_mut_ptr());
        if dp.is_null() {
            end_op();
            return ERR;
        }

        ilock(dp);
        if !unlink_entry(dp, &name) {
            // bad:
            iunlockput(dp);
            end_op();
            return ERR;
        }
    }
    end_op();
    0
}

/// Fill in the new, locked inode ip (and its "." and ".." if it is a
/// directory) and enter it as `name` in dp. Returns false on failure.
unsafe fn link_new(dp: *mut Inode, ip: *mut Inode, name: &[c_char; DIRSIZ], ty: c_short) -> bool {
    unsafe {
        if ty == T_DIR {
            // Create . and .. entries.
            // No ip->nlink++ for ".": avoid cyclic ref count.
            if dirlink(ip, c".".as_ptr(), (*ip).inum) < 0 || dirlink(ip, c"..".as_ptr(), (*dp).inum) < 0 {
                return false;
            }
        }
        dirlink(dp, name.as_ptr(), (*ip).inum) >= 0
    }
}

unsafe fn create(path: *const c_char, ty: c_short, major: c_short, minor: c_short) -> *mut Inode {
    let mut name = [0 as c_char; DIRSIZ];

    unsafe {
        let dp = nameiparent(path, name.as_mut_ptr());
        if dp.is_null() {
            return ptr::null_mut();
        }

        ilock(dp);

        // a new directory's ".." would push dp->nlink past its maximum
        if (*dp).nlink == 0 || (ty == T_DIR && (*dp).nlink >= NLINK_MAX) {
            iunlockput(dp);
            return ptr::null_mut();
        }

        let ip = dirlookup(dp, name.as_ptr(), ptr::null_mut());
        if !ip.is_null() {
            iunlockput(dp);
            ilock(ip);
            if ty == T_FILE && ((*ip).ty == T_FILE || (*ip).ty == T_DEVICE) {
                return ip;
            }
            iunlockput(ip);
            return ptr::null_mut();
        }

        let ip = ialloc((*dp).dev, ty);
        if ip.is_null() {
            iunlockput(dp);
            return ptr::null_mut();
        }

        ilock(ip);
        (*ip).major = major;
        (*ip).minor = minor;
        (*ip).nlink = 1;
        iupdate(ip);

        if !link_new(dp, ip, &name, ty) {
            // fail: something went wrong. de-allocate ip.
            (*ip).nlink = 0;
            iupdate(ip);
            iunlockput(ip);
            iunlockput(dp);
            return ptr::null_mut();
        }

        if ty == T_DIR {
            // now that success is guaranteed:
            (*dp).nlink += 1; // for ".."
            iupdate(dp);
        }

        iunlockput(dp);

        ip
    }
}

/// Open the inode for `path` per omode, returning it locked.
unsafe fn open_inode(path: &[c_char; MAXPATH], omode: c_int) -> Option<*mut Inode> {
    unsafe {
        let ip = if omode & O_CREATE != 0 {
            create(path.as_ptr(), T_FILE, 0, 0)
        } else {
            let ip = namei(path.as_ptr());
            if !ip.is_null() {
                ilock(ip);
                if (*ip).ty == T_DIR && omode != O_RDONLY {
                    iunlockput(ip);
                    return None;
                }
            }
            ip
        };
        if ip.is_null() {
            return None;
        }

        if (*ip).ty == T_DEVICE && !(0..NDEV).contains(&(*ip).major) {
            iunlockput(ip);
            return None;
        }
        Some(ip)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_open() -> u64 {
    let omode = arg_int(1);
    let Some(path) = arg_path(0) else { return ERR };

    begin_op();

    let Some(ip) = (unsafe { open_inode(&path, omode) }) else {
        end_op();
        return ERR;
    };

    unsafe {
        let f = filealloc();
        let fd = if f.is_null() { None } else { fdalloc(f) };
        let Some(fd) = fd else {
            if !f.is_null() {
                fileclose(f);
            }
            iunlockput(ip);
            end_op();
            return ERR;
        };

        let f = &mut *f;
        if (*ip).ty == T_DEVICE {
            f.ty = FD_DEVICE;
            f.major = (*ip).major;
        } else {
            f.ty = FD_INODE;
            f.off = 0;
        }
        f.ip = ip;
        f.readable = (omode & O_WRONLY == 0) as c_char;
        f.writable = (omode & (O_WRONLY | O_RDWR) != 0) as c_char;

        if omode & O_TRUNC != 0 && (*ip).ty == T_FILE {
            itrunc(ip);
        }

        iunlock(ip);
        end_op();

        fd as u64
    }
}

/// create() for mkdir and mknod: make the inode and drop it.
fn create_and_put(ty: c_short, major: c_short, minor: c_short) -> u64 {
    begin_op();
    let ip = match arg_path(0) {
        Some(path) => unsafe { create(path.as_ptr(), ty, major, minor) },
        None => ptr::null_mut(),
    };
    if ip.is_null() {
        end_op();
        return ERR;
    }
    unsafe { iunlockput(ip) };
    end_op();
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_mkdir() -> u64 {
    create_and_put(T_DIR, 0, 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_mknod() -> u64 {
    let major = arg_int(1) as c_short;
    let minor = arg_int(2) as c_short;
    create_and_put(T_DEVICE, major, minor)
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_chdir() -> u64 {
    let p = myproc();

    begin_op();
    let ip = match arg_path(0) {
        Some(path) => unsafe { namei(path.as_ptr()) },
        None => ptr::null_mut(),
    };
    if ip.is_null() {
        end_op();
        return ERR;
    }
    unsafe {
        ilock(ip);
        if (*ip).ty != T_DIR {
            iunlockput(ip);
            end_op();
            return ERR;
        }
        iunlock(ip);
        iput((*p).cwd);
    }
    end_op();
    unsafe { (*p).cwd = ip };
    0
}

/// Copy the user's argv (at uargv) into kalloc()ed pages, terminated by
/// a null entry. Returns false on error; argv may be partly filled
/// either way, and the caller frees it.
fn fetch_argv(uargv: usize, argv: &mut [*mut c_char; MAXARG]) -> bool {
    for i in 0..MAXARG {
        let mut uarg: u64 = 0;
        if unsafe { fetchaddr(uargv + size_of::<u64>() * i, &mut uarg) } < 0 {
            return false;
        }
        if uarg == 0 {
            argv[i] = ptr::null_mut();
            return true;
        }
        argv[i] = kalloc() as *mut c_char;
        if argv[i].is_null() {
            return false;
        }
        if unsafe { fetchstr(uarg as usize, argv[i], PGSIZE as c_int) } < 0 {
            return false;
        }
    }
    false // too many arguments
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_exec() -> u64 {
    let uargv = arg_addr(1);
    let Some(path) = arg_path(0) else { return ERR };

    let mut argv: [*mut c_char; MAXARG] = [ptr::null_mut(); MAXARG];
    let r = if fetch_argv(uargv, &mut argv) {
        unsafe { ffi::kexec(path.as_ptr(), argv.as_ptr() as *const *const c_char) }
    } else {
        -1
    };

    for &a in argv.iter().take_while(|a| !a.is_null()) {
        kfree(a as *mut c_void);
    }

    ret(r)
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_pipe() -> u64 {
    let fdarray = arg_addr(0); // user pointer to array of two integers
    let p = myproc();

    let mut rf: *mut File = ptr::null_mut();
    let mut wf: *mut File = ptr::null_mut();
    if unsafe { pipealloc(&mut rf, &mut wf) } < 0 {
        return ERR;
    }

    let fd0 = fdalloc(rf);
    let fd1 = fd0.and_then(|_| fdalloc(wf));
    let (Some(fd0), Some(fd1)) = (fd0, fd1) else {
        unsafe {
            if let Some(fd0) = fd0 {
                (*p).ofile[fd0] = ptr::null_mut();
            }
            fileclose(rf);
            fileclose(wf);
        }
        return ERR;
    };

    let fds = [fd0 as c_int, fd1 as c_int];
    let copy = |i: usize| unsafe {
        copyout((*p).pagetable, (*p).sz, fdarray + i * size_of::<c_int>(), &raw const fds[i] as *const c_char, size_of::<c_int>())
    };
    if copy(0) < 0 || copy(1) < 0 {
        unsafe {
            (*p).ofile[fd0] = ptr::null_mut();
            (*p).ofile[fd1] = ptr::null_mut();
            fileclose(rf);
            fileclose(wf);
        }
        return ERR;
    }
    0
}
