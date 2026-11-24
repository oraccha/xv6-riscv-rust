//! Simple logging that allows concurrent FS system calls.
//!
//! A log transaction contains the updates of multiple FS system
//! calls. The logging system only commits when there are
//! no FS system calls active. Thus there is never
//! any reasoning required about whether a commit might
//! write an uncommitted system call's updates to disk.
//!
//! A system call should call begin_op()/end_op() to mark
//! its start and end. Usually begin_op() just increments
//! the count of in-progress FS system calls and returns.
//! But if it thinks the log is close to running out, it
//! sleeps until the last outstanding end_op() commits.
//!
//! The log is a physical re-do log containing disk blocks.
//! The on-disk log format:
//!   header block, containing block #s for block A, B, C, ...
//!   block A
//!   block B
//!   block C
//!   ...
//! Log appends are synchronous.
//!
//! Rust port of kernel/log.c. In the C version commit() reads and
//! writes log.lh without holding log.lock, relying on `committing` to
//! keep everyone else out. Here end_op() instead moves the header out
//! of the locked state, and the commit works on that owned copy.

use core::ffi::{c_int, c_void};
use core::mem;
use core::ptr;

use crate::bio::{BSIZE, Buf, bpin, bread, brelse, bunpin, bwrite};
use crate::ffi::{self, Superblock, kpanic};
use crate::spinlock::SpinLock;

const MAXOPBLOCKS: usize = 10; // max # of blocks any FS op writes (param.h)
const LOGBLOCKS: usize = MAXOPBLOCKS * 3; // max data blocks in on-disk log (param.h)

/// Contents of the header block, used for both the on-disk header block
/// and to keep track in memory of logged block# before commit.
#[repr(C)]
#[derive(Clone, Copy)]
struct LogHeader {
    n: c_int,
    block: [c_int; LOGBLOCKS],
}

// The header must fit in one block (checked at run time in the C version).
const _: () = assert!(mem::size_of::<LogHeader>() < BSIZE);

impl LogHeader {
    const EMPTY: LogHeader = LogHeader {
        n: 0,
        block: [0; LOGBLOCKS],
    };

    fn blocks(&self) -> &[c_int] {
        &self.block[..self.n as usize]
    }
}

impl Default for LogHeader {
    fn default() -> Self {
        LogHeader::EMPTY
    }
}

struct Log {
    start: u32,       // block number of the log header on disk
    dev: u32,
    outstanding: i32, // how many FS sys calls are executing.
    committing: bool, // in commit(), please wait.
    ncommit: i32,
    lh: LogHeader,
}

static LOG: SpinLock<Log> = SpinLock::new(
    c"log",
    Log {
        start: 0,
        dev: 0,
        outstanding: 0,
        committing: false,
        ncommit: 0,
        lh: LogHeader::EMPTY,
    },
);

// Everyone waiting on the log sleeps on &LOG.
fn log_chan() -> *mut c_void {
    &raw const LOG as *mut c_void
}

/// Where the log lives on disk; fixed after initlog().
#[derive(Clone, Copy)]
struct Disk {
    dev: u32,
    start: u32,
}

impl Disk {
    fn log_block(self, tail: usize) -> *mut Buf {
        bread(self.dev, self.start + tail as u32 + 1)
    }

    // Copy committed blocks from log to their home location
    fn install_trans(self, lh: &LogHeader, recovering: bool) {
        for (tail, &blockno) in lh.blocks().iter().enumerate() {
            if recovering {
                printk!("recovering tail {} dst {}\n", tail, blockno);
            }
            let lbuf = self.log_block(tail); // read log block
            let dbuf = bread(self.dev, blockno as u32); // read dst
            unsafe {
                ptr::copy(&raw const (*lbuf).data, &raw mut (*dbuf).data, 1); // copy block to dst
                bwrite(dbuf); // write dst to disk
                if !recovering {
                    bunpin(dbuf);
                }
                brelse(lbuf);
                brelse(dbuf);
            }
        }
    }

    // Read the log header from disk into the in-memory log header
    fn read_head(self) -> LogHeader {
        let buf = bread(self.dev, self.start);
        let mut lh = LogHeader::EMPTY;
        unsafe {
            let disk = &*((&raw const (*buf).data) as *const LogHeader);
            lh.n = disk.n;
            lh.block[..disk.n as usize].copy_from_slice(disk.blocks());
            brelse(buf);
        }
        lh
    }

    // Write in-memory log header to disk.
    // This is the true point at which the
    // current transaction commits.
    fn write_head(self, lh: &LogHeader) {
        let buf = bread(self.dev, self.start);
        unsafe {
            let hb = &mut *((&raw mut (*buf).data) as *mut LogHeader);
            hb.n = lh.n;
            hb.block[..lh.n as usize].copy_from_slice(lh.blocks());
            bwrite(buf);
            brelse(buf);
        }
    }

    // Copy modified blocks from cache to log.
    fn write_log(self, lh: &LogHeader) {
        for (tail, &blockno) in lh.blocks().iter().enumerate() {
            let to = self.log_block(tail); // log block
            let from = bread(self.dev, blockno as u32); // cache block
            unsafe {
                ptr::copy(&raw const (*from).data, &raw mut (*to).data, 1);
                bwrite(to); // write the log
                brelse(from);
                brelse(to);
            }
        }
    }

    fn commit(self, lh: &LogHeader) {
        if lh.n > 0 {
            self.write_log(lh); // Write modified blocks from cache to log
            self.write_head(lh); // Write header to disk -- the real commit
            self.install_trans(lh, false); // Now install writes to home locations
            self.write_head(&LogHeader::EMPTY); // Erase the transaction from the log
        }
    }

    fn recover_from_log(self) {
        let lh = self.read_head();
        self.install_trans(&lh, true); // if committed, copy from log to disk
        self.write_head(&LogHeader::EMPTY); // clear the log
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn initlog(dev: c_int, sb: *mut Superblock) {
    let disk = Disk {
        dev: dev as u32,
        start: unsafe { (*sb).logstart },
    };
    {
        let mut log = LOG.lock();
        log.start = disk.start;
        log.dev = disk.dev;
    }
    // Runs before any FS system call, so nothing else touches the log yet.
    disk.recover_from_log();
}

// called at the start of each FS system call.
#[unsafe(no_mangle)]
pub extern "C" fn begin_op() {
    let mut log = LOG.lock();
    loop {
        // Wait while a commit is running, or if this op might exhaust
        // log space; wait for commit.
        let reserved = log.lh.n as usize + (log.outstanding as usize + 1) * MAXOPBLOCKS;
        if log.committing || reserved > LOGBLOCKS {
            unsafe { ffi::sleep_prepare(log_chan()) };
            drop(log);
            unsafe { ffi::sleep() };
            log = LOG.lock();
        } else {
            log.outstanding += 1;
            break;
        }
    }
}

// called at the end of each FS system call.
// commits if this was the last outstanding operation.
#[unsafe(no_mangle)]
pub extern "C" fn end_op() {
    let to_commit = {
        let mut log = LOG.lock();
        log.outstanding -= 1;
        if log.committing {
            kpanic(c"log.committing");
        }
        if log.outstanding == 0 {
            log.committing = true;
            // Take the header: while committing, no one else may look at it.
            let disk = Disk {
                dev: log.dev,
                start: log.start,
            };
            Some((disk, mem::take(&mut log.lh)))
        } else {
            // begin_op() may be waiting for log space,
            // and decrementing log.outstanding has decreased
            // the amount of reserved space.
            unsafe { ffi::wakeup(log_chan()) };
            None
        }
    };

    if let Some((disk, lh)) = to_commit {
        // call commit w/o holding locks, since not allowed
        // to sleep with locks.
        disk.commit(&lh);
        let mut log = LOG.lock();
        log.committing = false;
        log.ncommit += 1;
        unsafe { ffi::wakeup(log_chan()) };
    }
}

// Caller has modified b->data and is done with the buffer.
// Record the block number and pin in the cache by increasing refcnt.
// commit()/write_log() will do the disk write.
//
// log_write() replaces bwrite(); a typical use is:
//   bp = bread(...)
//   modify bp->data[]
//   log_write(bp)
//   brelse(bp)
#[unsafe(no_mangle)]
pub unsafe extern "C" fn log_write(b: *mut Buf) {
    let mut log = LOG.lock();
    if log.lh.n as usize >= LOGBLOCKS {
        kpanic(c"too big a transaction");
    }
    if log.outstanding < 1 {
        kpanic(c"log_write outside of trans");
    }

    let blockno = unsafe { (*b).blockno } as c_int;
    let n = log.lh.n as usize;
    // log absorption: a block already in this transaction keeps its slot.
    let i = log.lh.blocks().iter().position(|&x| x == blockno).unwrap_or(n);
    log.lh.block[i] = blockno;
    if i == n {
        // Add new block to log
        unsafe { bpin(b) };
        log.lh.n += 1;
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sys_sync() -> u64 {
    let mut log = LOG.lock();
    if log.committing || log.outstanding > 0 {
        let n = log.ncommit + 1;
        while log.ncommit < n {
            unsafe { ffi::sleep_prepare(log_chan()) };
            drop(log);
            unsafe { ffi::sleep() };
            log = LOG.lock();
        }
    }
    0
}
