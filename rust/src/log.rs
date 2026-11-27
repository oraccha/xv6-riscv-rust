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
//!
//! begin_op() returns an `Op`, and dropping it is end_op(), so every
//! return path of a system call ends its operation. Locals declared
//! after the `Op` (inodes, buffers) are dropped before it, inside the
//! operation, as end_op() must come after the last iput().

use core::ffi::c_int;
use core::mem;

use crate::proc::Chan;
use crate::bio::{BSIZE, BlockNo, BufGuard, Pod};
use crate::error::Result;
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

// Plain data: c_ints only, so no padding.
unsafe impl Pod for LogHeader {}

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
fn log_chan() -> Chan {
    Chan::of(&LOG)
}

/// Where the log lives on disk; fixed after initlog().
#[derive(Clone, Copy)]
struct Disk {
    dev: u32,
    start: u32,
}

impl Disk {
    fn log_block(self, tail: usize) -> BufGuard {
        BufGuard::read(self.dev, BlockNo(self.start + tail as u32 + 1))
    }

    // Copy committed blocks from log to their home location
    fn install_trans(self, lh: &LogHeader, recovering: bool) {
        for (tail, &blockno) in lh.blocks().iter().enumerate() {
            if recovering {
                printk!("recovering tail {} dst {}\n", tail, blockno);
            }
            let lbuf = self.log_block(tail); // read log block
            let mut dbuf = BufGuard::read(self.dev, BlockNo(blockno as u32)); // read dst
            dbuf.data = lbuf.data; // copy block to dst
            dbuf.write(); // write dst to disk
            if !recovering {
                dbuf.unpin();
            }
        }
    }

    // Read the log header from disk into the in-memory log header
    fn read_head(self) -> LogHeader {
        let buf = BufGuard::read(self.dev, BlockNo(self.start));
        let disk: &LogHeader = buf.view();
        let mut lh = LogHeader::EMPTY;
        lh.n = disk.n;
        lh.block[..disk.n as usize].copy_from_slice(disk.blocks());
        lh
    }

    // Write in-memory log header to disk.
    // This is the true point at which the
    // current transaction commits.
    fn write_head(self, lh: &LogHeader) {
        let mut buf = BufGuard::read(self.dev, BlockNo(self.start));
        let hb: &mut LogHeader = buf.view_mut();
        hb.n = lh.n;
        hb.block[..lh.n as usize].copy_from_slice(lh.blocks());
        buf.write();
    }

    // Copy modified blocks from cache to log.
    fn write_log(self, lh: &LogHeader) {
        for (tail, &blockno) in lh.blocks().iter().enumerate() {
            let mut to = self.log_block(tail); // log block
            let from = BufGuard::read(self.dev, BlockNo(blockno as u32)); // cache block
            to.data = from.data;
            to.write(); // write the log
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

pub fn initlog(dev: c_int, sb: &Superblock) {
    let disk = Disk {
        dev: dev as u32,
        start: sb.logstart,
    };
    {
        let mut log = LOG.lock();
        log.start = disk.start;
        log.dev = disk.dev;
    }
    // Runs before any FS system call, so nothing else touches the log yet.
    disk.recover_from_log();
}

/// An FS operation, from begin_op() until it is dropped (end_op).
#[must_use = "dropping the Op ends the operation"]
pub struct Op(());

impl Drop for Op {
    fn drop(&mut self) {
        end_op();
    }
}

// called at the start of each FS system call.
pub fn begin_op() -> Op {
    let mut log = LOG.lock();
    loop {
        // Wait while a commit is running, or if this op might exhaust
        // log space; wait for commit.
        let reserved = log.lh.n as usize + (log.outstanding as usize + 1) * MAXOPBLOCKS;
        if log.committing || reserved > LOGBLOCKS {
            log = ffi::sleep_on(log_chan(), log);
        } else {
            log.outstanding += 1;
            return Op(());
        }
    }
}

// called at the end of each FS system call (when its Op is dropped).
// commits if this was the last outstanding operation.
fn end_op() {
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
            ffi::wakeup(log_chan());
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
        ffi::wakeup(log_chan());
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
pub fn log_write(b: &BufGuard) {
    let mut log = LOG.lock();
    if log.lh.n as usize >= LOGBLOCKS {
        kpanic(c"too big a transaction");
    }
    if log.outstanding < 1 {
        kpanic(c"log_write outside of trans");
    }

    let blockno = b.blockno().0 as c_int;
    let n = log.lh.n as usize;
    // log absorption: a block already in this transaction keeps its slot.
    let i = log.lh.blocks().iter().position(|&x| x == blockno).unwrap_or(n);
    log.lh.block[i] = blockno;
    if i == n {
        // Add new block to log
        b.pin();
        log.lh.n += 1;
    }
}

pub fn sys_sync() -> Result<u64> {
    let mut log = LOG.lock();
    if log.committing || log.outstanding > 0 {
        let n = log.ncommit + 1;
        while log.ncommit < n {
            log = ffi::sleep_on(log_chan(), log);
        }
    }
    Ok(0)
}
