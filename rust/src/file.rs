//! Support functions for system calls that involve file descriptors.
//!
//! Rust port of kernel/file.c. `struct file` keeps its C layout because
//! sysfile.c fills in and reads its fields, but the reference counts of
//! the file table live in a `SpinLock<Table>` here (as in bio.rs and
//! fs.rs). The device switch table `devsw` is exported under its C name
//! so that console.c can register itself.

use core::ffi::{c_char, c_int, c_short, c_void};
use core::mem::size_of;
use core::ptr;

use crate::bio::BSIZE;
use crate::ffi::{self, kpanic};
use crate::fs::{Inode, Stat, ilock, iput, iunlock, readi, stati, writei};
use crate::log::{begin_op, end_op};
use crate::pipe::{pipeclose, piperead, pipewrite};
use crate::spinlock::SpinLock;
use crate::vm::copyout;

const NFILE: usize = 100; // open files per system (param.h)
const NDEV: usize = 10; // maximum major device number (param.h)
const MAXOPBLOCKS: usize = 10; // max # of blocks any FS op writes (param.h)

// enum { FD_NONE, FD_PIPE, FD_INODE, FD_DEVICE } (file.h)
pub const FD_NONE: c_int = 0;
pub const FD_PIPE: c_int = 1;
pub const FD_INODE: c_int = 2;
pub const FD_DEVICE: c_int = 3;

/// struct file (kernel/file.h)
#[repr(C)]
#[derive(Clone, Copy)]
pub struct File {
    pub ty: c_int, // FD_NONE, FD_PIPE, ...
    pub readable: c_char,
    pub writable: c_char,
    pub pipe: *mut c_void, // struct pipe * (opaque; see pipe.rs): FD_PIPE
    pub ip: *mut Inode,    // FD_INODE and FD_DEVICE
    pub off: u32,          // FD_INODE
    pub major: c_short,    // FD_DEVICE
}

const _: () = {
    use core::mem::offset_of;
    assert!(size_of::<File>() == 32);
    assert!(offset_of!(File, readable) == 4);
    assert!(offset_of!(File, writable) == 5);
    assert!(offset_of!(File, pipe) == 8);
    assert!(offset_of!(File, ip) == 16);
    assert!(offset_of!(File, off) == 24);
    assert!(offset_of!(File, major) == 28);
};

impl File {
    const fn zeroed() -> Self {
        File {
            ty: FD_NONE,
            readable: 0,
            writable: 0,
            pipe: ptr::null_mut(),
            ip: ptr::null_mut(),
            off: 0,
            major: 0,
        }
    }

    /// The devsw entry for this device file, if the major number is valid.
    fn dev(&self) -> Option<&'static Devsw> {
        let major = usize::try_from(self.major).ok().filter(|&m| m < NDEV)?;
        Some(unsafe { &*(&raw const devsw as *const Devsw).add(major) })
    }
}

/// map major device number to device functions (struct devsw).
#[repr(C)]
pub struct Devsw {
    pub read: Option<unsafe extern "C" fn(c_int, usize, c_int) -> c_int>,
    pub write: Option<unsafe extern "C" fn(c_int, usize, c_int) -> c_int>,
}

#[unsafe(no_mangle)]
pub static mut devsw: [Devsw; NDEV] = [const {
    Devsw {
        read: None,
        write: None,
    }
}; NDEV];

// The open files. C code gets `struct file *` pointers into this array.
static mut FILES: [File; NFILE] = [const { File::zeroed() }; NFILE];

/// File table bookkeeping, protected by the ftable lock.
struct Table {
    refs: [i32; NFILE], // reference count of each FILES entry; 0 means free
}

static FTABLE: SpinLock<Table> = SpinLock::new(c"ftable", Table { refs: [0; NFILE] });

fn file_ptr(i: usize) -> *mut File {
    unsafe { (&raw mut FILES as *mut File).add(i) }
}

fn file_index(f: *mut File) -> usize {
    let i = (f as usize).wrapping_sub(file_ptr(0) as usize) / size_of::<File>();
    if i >= NFILE || file_ptr(i) != f {
        kpanic(c"file: not a file");
    }
    i
}

#[unsafe(no_mangle)]
pub extern "C" fn fileinit() {
    // FTABLE is initialized statically.
}

// Allocate a file structure.
#[unsafe(no_mangle)]
pub extern "C" fn filealloc() -> *mut File {
    let mut table = FTABLE.lock();
    match table.refs.iter().position(|&r| r == 0) {
        Some(i) => {
            table.refs[i] = 1;
            file_ptr(i)
        }
        None => ptr::null_mut(),
    }
}

// Increment ref count for file f.
#[unsafe(no_mangle)]
pub extern "C" fn filedup(f: *mut File) -> *mut File {
    let i = file_index(f);
    let mut table = FTABLE.lock();
    if table.refs[i] < 1 {
        kpanic(c"filedup");
    }
    table.refs[i] += 1;
    f
}

// Close file f.  (Decrement ref count, close when reaches 0.)
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fileclose(f: *mut File) {
    let i = file_index(f);
    let ff = {
        let mut table = FTABLE.lock();
        if table.refs[i] < 1 {
            kpanic(c"fileclose");
        }
        table.refs[i] -= 1;
        if table.refs[i] > 0 {
            return;
        }
        // Last reference: take a copy and free the slot before doing
        // anything that might sleep.
        unsafe {
            let ff = *f;
            (*f).ty = FD_NONE;
            ff
        }
    };

    match ff.ty {
        FD_PIPE => unsafe { pipeclose(ff.pipe as *mut crate::pipe::Pipe, ff.writable as c_int) },
        FD_INODE | FD_DEVICE => {
            begin_op();
            unsafe { iput(ff.ip) };
            end_op();
        }
        _ => {}
    }
}

// Get metadata about file f.
// addr is a user virtual address, pointing to a struct stat.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn filestat(f: *mut File, addr: usize) -> c_int {
    let f = unsafe { &*f };
    if f.ty != FD_INODE && f.ty != FD_DEVICE {
        return -1;
    }

    let mut st = Stat {
        dev: 0,
        ino: 0,
        ty: 0,
        nlink: 0,
        size: 0,
    };
    unsafe {
        ilock(f.ip);
        stati(f.ip, &mut st);
        iunlock(f.ip);
        let p = ffi::myproc();
        if copyout((*p).pagetable, (*p).sz, addr, &raw const st as *const c_char, size_of::<Stat>()) < 0 {
            return -1;
        }
    }
    0
}

// Read from file f.
// addr is a user virtual address.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fileread(f: *mut File, addr: usize, n: c_int) -> c_int {
    let f = unsafe { &mut *f };
    if f.readable == 0 || n < 0 {
        return -1;
    }

    match f.ty {
        FD_PIPE => unsafe { piperead(f.pipe as *mut crate::pipe::Pipe, addr, n) },
        FD_DEVICE => match f.dev().and_then(|d| d.read) {
            Some(read) => unsafe { read(1, addr, n) },
            None => -1,
        },
        FD_INODE => unsafe {
            ilock(f.ip);
            let r = readi(f.ip, 1, addr, f.off, n as u32);
            if r > 0 {
                f.off += r as u32;
            }
            iunlock(f.ip);
            r
        },
        _ => kpanic(c"fileread"),
    }
}

// Write to file f.
// addr is a user virtual address.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn filewrite(f: *mut File, addr: usize, n: c_int) -> c_int {
    let f = unsafe { &mut *f };
    if f.writable == 0 || n < 0 {
        return -1;
    }

    match f.ty {
        FD_PIPE => unsafe { pipewrite(f.pipe as *mut crate::pipe::Pipe, addr, n) },
        FD_DEVICE => match f.dev().and_then(|d| d.write) {
            Some(write) => unsafe { write(1, addr, n) },
            None => -1,
        },
        FD_INODE => {
            // write a few blocks at a time to avoid exceeding
            // the maximum log transaction size, including
            // i-node, indirect block, allocation blocks,
            // and 2 blocks of slop for non-aligned writes.
            let max = (((MAXOPBLOCKS - 1 - 1 - 2) / 2) * BSIZE) as c_int;
            let mut i = 0;
            while i < n {
                let n1 = (n - i).min(max);

                begin_op();
                let r = unsafe {
                    ilock(f.ip);
                    let r = writei(f.ip, 1, addr + i as usize, f.off, n1 as u32);
                    if r > 0 {
                        f.off += r as u32;
                    }
                    iunlock(f.ip);
                    r
                };
                end_op();

                if r != n1 {
                    // error from writei
                    break;
                }
                i += r;
            }
            if i == n { n } else { -1 }
        }
        _ => kpanic(c"filewrite"),
    }
}
