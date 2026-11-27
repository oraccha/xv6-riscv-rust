//! Support functions for system calls that involve file descriptors.
//!
//! Rust port of kernel/file.c. An open file is a `File`, made whole
//! before it enters the file table and not changed afterwards (except
//! for the offset of an inode file, under the inode's lock). A
//! reference to a table entry is a `FileRef`: `Clone` is filedup() and
//! dropping the last one is fileclose(), which closes the pipe end or
//! puts the inode. As in bio.rs and fs.rs, the reference counts are in
//! a `SpinLock<Table>`.

use core::cell::UnsafeCell;
use core::ffi::c_short;
use core::ops::Deref;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::error::{Error, Result};
use crate::bio::{BSIZE, bytes_of};
use crate::console::{consoleread, consolewrite};
use crate::ffi::{self, kpanic};
use crate::fs::IRef;
use crate::log::begin_op;
use crate::pipe::PipeEnd;
use crate::spinlock::SpinLock;
use crate::vm::UserAddr;

const NFILE: usize = 100; // open files per system (param.h)
const NDEV: usize = 10; // maximum major device number (param.h)
const MAXOPBLOCKS: usize = 10; // max # of blocks any FS op writes (param.h)
pub const CONSOLE: usize = 1; // major device number of the console (file.h)

/// What an open file reads and writes (FD_PIPE, FD_INODE, FD_DEVICE).
pub enum Kind {
    Pipe(PipeEnd),
    Inode {
        ip: IRef,
        // Changed only while holding ip's lock; atomic only so that
        // the File can be shared.
        off: AtomicU32,
    },
    Device {
        ip: IRef,
        major: c_short,
    },
}

/// struct file (kernel/file.h)
pub struct File {
    pub readable: bool,
    pub writable: bool,
    pub kind: Kind,
}

impl File {
    /// The inode of an FD_INODE or FD_DEVICE file.
    fn inode(&self) -> Option<&IRef> {
        match &self.kind {
            Kind::Inode { ip, .. } | Kind::Device { ip, .. } => Some(ip),
            Kind::Pipe(_) => None,
        }
    }
}

/// A device's read or write function: (user_addr, n) -> bytes.
pub type DevFn = fn(UserAddr, usize) -> Result<usize>;

/// map major device number to device functions (struct devsw).
pub struct Devsw {
    pub read: Option<DevFn>,
    pub write: Option<DevFn>,
}

static DEVSW: [Devsw; NDEV] = {
    let mut devsw = [const {
        Devsw {
            read: None,
            write: None,
        }
    }; NDEV];
    devsw[CONSOLE] = Devsw {
        read: Some(consoleread),
        write: Some(consolewrite),
    };
    devsw
};

/// The devsw entry for a major device number, if it is valid.
fn devsw(major: c_short) -> Option<&'static Devsw> {
    DEVSW.get(usize::try_from(major).ok()?)
}

/// An entry of the file table. The File is Some exactly while the
/// entry's reference count is nonzero.
struct Slot(UnsafeCell<Option<File>>);

// The File in a slot is written only by filealloc(), when its count
// goes from 0 to 1, and taken only by the drop of the last FileRef,
// when it goes from 1 to 0, both while holding FTABLE; in between it is
// only read, through FileRefs.
unsafe impl Sync for Slot {}

// The open files.
static FILES: [Slot; NFILE] = [const { Slot(UnsafeCell::new(None)) }; NFILE];

/// File table bookkeeping, protected by the ftable lock.
struct Table {
    refs: [i32; NFILE], // reference count of each FILES entry; 0 means free
}

static FTABLE: SpinLock<Table> = SpinLock::new(c"ftable", Table { refs: [0; NFILE] });

pub fn fileinit() {
    // FTABLE and FILES are initialized statically.
}

/// A counted reference to an open file. Dereferences to the File.
pub struct FileRef {
    i: u32, // (u32, so an ofile slot stays 8 bytes)
}

// Allocate a file structure holding f. If the table is full, f is
// dropped, which closes what it holds: the caller of a filealloc() for
// an inode file must be in a transaction.
pub fn filealloc(f: File) -> Option<FileRef> {
    let mut table = FTABLE.lock();
    let i = table.refs.iter().position(|&r| r == 0)?;
    table.refs[i] = 1;
    // The count was 0, so no FileRef to entry i exists (see Slot).
    unsafe { *FILES[i].0.get() = Some(f) };
    Some(FileRef { i: i as u32 })
}

impl Deref for FileRef {
    type Target = File;
    fn deref(&self) -> &File {
        // While a FileRef exists the count is nonzero, so the File is
        // there and nothing changes it.
        match unsafe { &*FILES[self.i as usize].0.get() } {
            Some(f) => f,
            None => kpanic(c"file: empty slot"),
        }
    }
}

// Increment ref count for file f. (filedup)
impl Clone for FileRef {
    fn clone(&self) -> FileRef {
        let mut table = FTABLE.lock();
        if table.refs[self.i as usize] < 1 {
            kpanic(c"filedup");
        }
        table.refs[self.i as usize] += 1;
        FileRef { i: self.i }
    }
}

// Close file f.  (Decrement ref count, close when reaches 0.) (fileclose)
impl Drop for FileRef {
    fn drop(&mut self) {
        let f = {
            let mut table = FTABLE.lock();
            if table.refs[self.i as usize] < 1 {
                kpanic(c"fileclose");
            }
            table.refs[self.i as usize] -= 1;
            if table.refs[self.i as usize] > 0 {
                return;
            }
            // Last reference: take the File and free the slot before
            // doing anything that might sleep. This was the only
            // FileRef, and we still hold FTABLE.
            unsafe { (*FILES[self.i as usize].0.get()).take() }
        };
        let Some(f) = f else { kpanic(c"fileclose: empty slot") };

        match f.kind {
            Kind::Pipe(end) => drop(end), // pipeclose
            Kind::Inode { ip, .. } | Kind::Device { ip, .. } => {
                let _op = begin_op();
                drop(ip); // iput
            }
        }
    }
}

// Get metadata about file f.
// addr is a user virtual address, pointing to a struct stat.
pub fn filestat(f: &File, addr: UserAddr) -> Result<()> {
    let ip = f.inode().ok_or(Error)?;
    let st = ip.lock().stat();
    ffi::current().data().copyout(addr, bytes_of(&st))
}

// Read from file f.
// addr is a user virtual address.
pub fn fileread(f: &File, addr: UserAddr, n: usize) -> Result<usize> {
    if !f.readable {
        return Err(Error);
    }

    match &f.kind {
        Kind::Pipe(end) => end.read(addr, n),
        Kind::Device { major, .. } => {
            let read = devsw(*major).and_then(|d| d.read).ok_or(Error)?;
            read(addr, n)
        }
        Kind::Inode { ip, off } => {
            // off is shared with the other processes that have f open,
            // so update it while holding the inode lock.
            let mut ip = ip.lock();
            let o = off.load(Ordering::Relaxed);
            let r = ip.read_user(addr, o, n as u32)?;
            off.store(o + r, Ordering::Relaxed);
            Ok(r as usize)
        }
    }
}

// Write to file f.
// addr is a user virtual address.
pub fn filewrite(f: &File, addr: UserAddr, n: usize) -> Result<usize> {
    if !f.writable {
        return Err(Error);
    }

    match &f.kind {
        Kind::Pipe(end) => end.write(addr, n),
        Kind::Device { major, .. } => {
            let write = devsw(*major).and_then(|d| d.write).ok_or(Error)?;
            write(addr, n)
        }
        Kind::Inode { ip, off } => {
            // write a few blocks at a time to avoid exceeding
            // the maximum log transaction size, including
            // i-node, indirect block, allocation blocks,
            // and 2 blocks of slop for non-aligned writes.
            let max = ((MAXOPBLOCKS - 1 - 1 - 2) / 2) * BSIZE;
            let mut i = 0;
            while i < n {
                let n1 = (n - i).min(max);

                let r = {
                    let _op = begin_op();
                    // As in fileread, update off under the inode lock.
                    let mut g = ip.lock();
                    let o = off.load(Ordering::Relaxed);
                    let r = g.write_user(addr + i, o, n1 as u32);
                    if let Ok(r) = r {
                        off.store(o + r, Ordering::Relaxed);
                    }
                    r
                    // iunlock(ip), then end_op
                };

                if r != Ok(n1 as u32) {
                    // error from writei
                    break;
                }
                i += n1;
            }
            if i == n { Ok(n) } else { Err(Error) }
        }
    }
}
