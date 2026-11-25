//! File system implementation.  Five layers:
//!   + Blocks: allocator for raw disk blocks.
//!   + Log: crash recovery for multi-step updates.
//!   + Files: inode allocator, reading, writing, metadata.
//!   + Directories: inode with special contents (list of other inodes!)
//!   + Names: paths like /usr/rtm/xv6/fs.c for convenient naming.
//!
//! This file contains the low-level file system manipulation
//! routines.  The (higher-level) system call implementations
//! are in sysfile.c.
//!
//! Rust port of kernel/fs.c. As in bio.rs, the inode table's
//! bookkeeping is in a `SpinLock<Table>` and each inode's data is in a
//! `SleepLock`. An inode reference is an `IRef`, which iput()s when
//! dropped, and a locked inode is an `IGuard`, which iunlock()s.
//! Block buffers are held through `BufGuard`, which brelse()s on drop.

use core::borrow::Borrow;
use core::ffi::{CStr, c_char, c_int, c_short};
use core::mem::size_of;
use core::ops::{Deref, DerefMut};

use crate::bio::{BSIZE, BufGuard, Pod, bytes_of, bytes_of_mut};
use crate::ffi::{self, Superblock, kpanic};
use crate::log::{begin_op, end_op, initlog, log_write};
use crate::sleeplock::{SleepLock, SleepLockGuard};
use crate::spinlock::SpinLock;
use crate::vm::UserAddr;

// fs.h / param.h / stat.h
const ROOTINO: u32 = 1; // root i-number
const ROOTDEV: u32 = 1; // device number of file system root disk
const FSMAGIC: u32 = 0x1020_3040;
const NDIRECT: usize = 12;
const NINDIRECT: usize = BSIZE / size_of::<u32>();
const MAXFILE: usize = NDIRECT + NINDIRECT;
const NINODE: usize = 50; // maximum number of active i-nodes
pub const DIRSIZ: usize = 14;
pub const T_DIR: c_short = 1; // Directory
pub const T_FILE: c_short = 2; // File
pub const T_DEVICE: c_short = 3; // Device
pub const NLINK_MAX: c_short = 32767; // nlink is a short; refuse links past its maximum

/// On-disk inode structure (struct dinode)
#[repr(C)]
#[derive(Clone, Copy)]
struct Dinode {
    ty: c_short,              // File type
    major: c_short,           // Major device number (T_DEVICE only)
    minor: c_short,           // Minor device number (T_DEVICE only)
    nlink: c_short,           // Number of links to inode in file system
    size: u32,                // Size of file (bytes)
    addrs: [u32; NDIRECT + 1], // Data block addresses
}

const _: () = assert!(size_of::<Dinode>() == 64);

// Plain data with no padding (checked by the size above).
unsafe impl Pod for Dinode {}

// Inodes per block.
const IPB: usize = BSIZE / size_of::<Dinode>();

// Bitmap bits per block
const BPB: u32 = (BSIZE * 8) as u32;

/// Directory is a file containing a sequence of dirent structures.
/// The name field may have DIRSIZ characters and not end in a NUL
/// character.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Dirent {
    pub inum: u16,
    pub name: [c_char; DIRSIZ],
}

impl Dirent {
    pub const EMPTY: Dirent = Dirent {
        inum: 0,
        name: [0; DIRSIZ],
    };
}

// u16 and bytes, with no padding (checked by the size below).
unsafe impl Pod for Dirent {}

pub const DIRENT_SIZE: u32 = size_of::<Dirent>() as u32;
const _: () = assert!(DIRENT_SIZE == 16);

/// struct stat (kernel/stat.h)
#[repr(C)]
pub struct Stat {
    pub dev: c_int,     // File system's disk device
    pub ino: u32,       // Inode number
    pub ty: c_short,    // Type of file
    pub nlink: c_short, // Number of links to file
    pub size: u64,      // Size of file in bytes
}

const _: () = assert!(size_of::<Stat>() == 24);

// Plain data with no padding (checked by the size above).
unsafe impl Pod for Stat {}

// there should be one superblock per disk device, but we run with
// only one device. Written once by fsinit() before any other FS use,
// read-only afterwards.
static mut SB: Superblock = Superblock {
    magic: 0,
    size: 0,
    nblocks: 0,
    ninodes: 0,
    nlog: 0,
    logstart: 0,
    inodestart: 0,
    bmapstart: 0,
};

fn sb() -> &'static Superblock {
    unsafe { &*(&raw const SB) }
}

// Block containing inode i
fn iblock(inum: u32) -> u32 {
    inum / IPB as u32 + sb().inodestart
}

// Block of free map containing bit for block b
fn bblock(b: u32) -> u32 {
    b / BPB + sb().bmapstart
}

/// The on-disk inode `inum` inside its (already read) inode block.
fn dinode(bp: &mut BufGuard, inum: u32) -> &mut Dinode {
    &mut bp.view_mut::<[Dinode; IPB]>()[inum as usize % IPB]
}

// Read the super block.
fn readsb(dev: u32) -> Superblock {
    let bp = BufGuard::read(dev, 1);
    *bp.view::<Superblock>()
}

// Init fs
pub fn fsinit(dev: c_int) {
    let sb = readsb(dev as u32);
    if sb.magic != FSMAGIC {
        kpanic(c"invalid file system");
    }
    unsafe { SB = sb };
    initlog(dev, &sb);
    ireclaim(dev);
}

// Zero a block.
fn bzero(dev: u32, bno: u32) {
    let mut bp = BufGuard::read(dev, bno);
    bp.data.fill(0);
    log_write(&bp);
}

// Blocks.

// Allocate a zeroed disk block.
// returns 0 if out of disk space.
fn balloc(dev: u32) -> u32 {
    let size = sb().size;
    let mut b = 0;
    while b < size {
        let mut bp = BufGuard::read(dev, bblock(b));
        let mut bi = 0;
        while bi < BPB && b + bi < size {
            let byte = (bi / 8) as usize;
            let m = 1u8 << (bi % 8);
            if bp.data[byte] & m == 0 {
                // Is block free?
                bp.data[byte] |= m; // Mark block in use.
                log_write(&bp);
                drop(bp);
                bzero(dev, b + bi);
                return b + bi;
            }
            bi += 1;
        }
        b += BPB;
    }
    printk!("balloc: out of blocks\n");
    0
}

// Free a disk block.
fn bfree(dev: u32, b: u32) {
    let mut bp = BufGuard::read(dev, bblock(b));
    let bi = b % BPB;
    let byte = (bi / 8) as usize;
    let m = 1u8 << (bi % 8);
    if bp.data[byte] & m == 0 {
        kpanic(c"freeing free block");
    }
    bp.data[byte] &= !m;
    log_write(&bp);
}

// Inodes.
//
// An inode describes a single unnamed file.
// The inode disk structure holds metadata: the file's type,
// its size, the number of links referring to it, and the
// list of blocks holding the file's content.
//
// The inodes are laid out sequentially on disk at block
// sb.inodestart. Each inode has a number, indicating its
// position on the disk.
//
// The kernel keeps a table of in-use inodes in memory
// to provide a place for synchronizing access
// to inodes used by multiple processes. The in-memory
// inodes include book-keeping information that is
// not stored on disk: the reference count and ip->valid.
//
// An inode and its in-memory representation go through a
// sequence of states before they can be used by the
// rest of the file system code.
//
// * Allocation: an inode is allocated if its type (on disk)
//   is non-zero. ialloc() allocates, and iput() frees if
//   the reference and link counts have fallen to zero.
//
// * Referencing in table: an entry in the inode table
//   is free if its reference count is zero. Otherwise it tracks
//   the number of in-memory pointers to the entry (open
//   files and current directories). iget() finds or
//   creates a table entry and increments its ref; iput()
//   decrements ref.
//
// * Valid: the information (type, size, &c) in an inode
//   table entry is only correct when ip->valid is 1.
//   ilock() reads the inode from
//   the disk and sets ip->valid, while iput() clears
//   ip->valid if the reference count has fallen to zero.
//
// * Locked: file system code may only examine and modify
//   the information in an inode and its content if it
//   has first locked the inode.
//
// Thus a typical sequence is:
//   ip = iget(dev, inum)
//   ilock(ip)
//   ... examine and modify ip->xxx ...
//   iunlock(ip)
//   iput(ip)
//
// ilock() is separate from iget() so that system calls can
// get a long-term reference to an inode (as for an open file)
// and only lock it for short periods (e.g., in read()).
// The separation also helps avoid deadlock and races during
// pathname lookup. iget() increments the reference count so that the
// inode stays in the table and pointers to it remain valid.
//
// Many internal file system functions expect the caller to
// have locked the inodes involved; this lets callers create
// multi-step atomic operations.
//
// The ITABLE spin-lock protects the allocation of table
// entries. Since the reference count indicates whether an entry is
// free, and ip->dev and ip->inum indicate which i-node an entry
// holds, one must hold ITABLE while changing any of those.
//
// An ip->lock sleep-lock protects all ip-> fields other than
// dev and inum.  One must hold ip->lock in order to
// read or write that inode's ip->valid, ip->size, ip->type, &c.

//
// In this port, ip->lock is the SleepLock around each InodeData, so
// those fields can only be reached through the IGuard that ilock()
// (IRef::lock) returns. A reference is an IRef, and dropping it is
// iput(). dev and inum are in the table, behind ITABLE, and every IRef
// keeps its own copy, since they don't change while it exists.

/// The part of an inode that belongs to its sleep-lock holder: a copy
/// of the disk inode.
pub struct InodeData {
    // The id of the assignment of this entry (see Table) that the copy
    // was read from disk for, or 0. The copy is valid iff this is the
    // entry's current id. (ip->valid in the C version, which iget()
    // clears when it recycles an entry; here iget() gives the entry a new
    // id instead, so it needs no access to the data.)
    valid_for: u64,

    pub ty: c_short,
    pub major: c_short,
    pub minor: c_short,
    pub nlink: c_short,
    pub size: u32,
    addrs: [u32; NDIRECT + 1],
}

// The inodes. iget() picks one of them by index.
static INODES: [SleepLock<InodeData>; NINODE] = [const {
    SleepLock::new(
        c"inode",
        InodeData {
            valid_for: 0,
            ty: 0,
            major: 0,
            minor: 0,
            nlink: 0,
            size: 0,
            addrs: [0; NDIRECT + 1],
        },
    )
}; NINODE];

/// Inode table bookkeeping, protected by the itable lock.
struct Table {
    // The inode each entry is assigned to. Changed only by iget(), and
    // only for an unreferenced entry.
    dev: [u32; NINODE],
    inum: [u32; NINODE],
    refs: [i32; NINODE], // reference count of each entry; 0 means free
    // A number for each assignment of an entry to an inode, unique
    // across the table: an IRef to the entry carries it.
    id: [u64; NINODE],
    last_id: u64,
}

static ITABLE: SpinLock<Table> = SpinLock::new(
    c"itable",
    Table {
        dev: [0; NINODE],
        inum: [0; NINODE],
        refs: [0; NINODE],
        id: [0; NINODE],
        last_id: 0,
    },
);

pub fn iinit() {
    // ITABLE and INODES are initialized statically.
}

/// A counted reference to an in-memory inode (what iget() and idup()
/// return in C). Dropping it is iput(), so, as in C, the last reference
/// to an inode must be dropped inside a transaction in case it has to
/// free the inode.
pub struct IRef {
    i: usize,
    id: u64,
    dev: u32,
    inum: u32,
}

/// A locked inode: its data (which it dereferences to), and the inode
/// operations that need the lock. Unlocked when dropped. Only found
/// inside an IGuard.
pub struct LockedInode {
    g: SleepLockGuard<'static, InodeData>,
    dev: u32,
    inum: u32,
}

/// A locked inode together with the reference it was locked through.
/// Dereferences to the LockedInode. `R` is `&IRef` for a lock taken on
/// a borrowed reference (ilock ... iunlock), or `IRef` when the guard
/// owns the reference too, so that dropping it is iunlockput().
pub struct IGuard<R: Borrow<IRef>> {
    // Unlock before dropping ip, as iunlockput() does.
    inode: LockedInode,
    ip: R,
}

// Allocate an inode on device dev.
// Mark it as allocated by  giving it type type.
// Returns an unlocked but allocated and referenced inode,
// or None if there is no free inode.
pub fn ialloc(dev: u32, ty: c_short) -> Option<IRef> {
    for inum in 1..sb().ninodes {
        let mut bp = BufGuard::read(dev, iblock(inum));
        let dip = dinode(&mut bp, inum);
        if dip.ty == 0 {
            // a free inode
            *dip = Dinode {
                ty,
                major: 0,
                minor: 0,
                nlink: 0,
                size: 0,
                addrs: [0; NDIRECT + 1],
            };
            log_write(&bp); // mark it allocated on the disk
            drop(bp);
            return Some(iget(dev, inum));
        }
    }
    printk!("ialloc: no inodes\n");
    None
}

// Find the inode with number inum on device dev
// and return the in-memory copy. Does not lock
// the inode and does not read it from disk.
fn iget(dev: u32, inum: u32) -> IRef {
    let mut table = ITABLE.lock();

    // Is the inode already in the table?
    let mut empty = None;
    for i in 0..NINODE {
        if table.refs[i] > 0 && table.dev[i] == dev && table.inum[i] == inum {
            table.refs[i] += 1;
            return IRef { i, id: table.id[i], dev, inum };
        }
        if empty.is_none() && table.refs[i] == 0 {
            // Remember empty slot.
            empty = Some(i);
        }
    }

    // Recycle an inode entry.
    let Some(i) = empty else {
        kpanic(c"iget: no inodes");
    };
    table.dev[i] = dev;
    table.inum[i] = inum;
    table.refs[i] = 1;
    table.last_id += 1;
    let id = table.last_id;
    table.id[i] = id;
    IRef { i, id, dev, inum }
}

impl IRef {
    pub fn dev(&self) -> u32 {
        self.dev
    }

    pub fn inum(&self) -> u32 {
        self.inum
    }

    // Lock the given inode.
    // Reads the inode from disk if necessary. (ilock)
    pub fn lock(&self) -> IGuard<&IRef> {
        IGuard {
            inode: self.lock_inode(),
            ip: self,
        }
    }

    /// Lock the inode, handing the reference to the guard.
    pub fn into_locked(self) -> IGuard<IRef> {
        IGuard {
            inode: self.lock_inode(),
            ip: self,
        }
    }

    fn lock_inode(&self) -> LockedInode {
        let mut g = INODES[self.i].lock();
        if g.valid_for != self.id {
            let mut bp = BufGuard::read(self.dev, iblock(self.inum));
            let dip = *dinode(&mut bp, self.inum);
            drop(bp);
            g.ty = dip.ty;
            g.major = dip.major;
            g.minor = dip.minor;
            g.nlink = dip.nlink;
            g.size = dip.size;
            g.addrs = dip.addrs;
            g.valid_for = self.id;
            if g.ty == 0 {
                kpanic(c"ilock: no type");
            }
        }
        LockedInode {
            g,
            dev: self.dev,
            inum: self.inum,
        }
    }
}

// Increment reference count for ip. (idup)
impl Clone for IRef {
    fn clone(&self) -> IRef {
        ITABLE.lock().refs[self.i] += 1;
        IRef { ..*self }
    }
}

// Drop a reference to an in-memory inode.
// If that was the last reference, the inode table entry can
// be recycled.
// If that was the last reference and the inode has no links
// to it, free the inode (and its content) on disk.
// All calls to iput() must be inside a transaction in
// case it has to free the inode.
impl Drop for IRef {
    fn drop(&mut self) {
        let i = self.i;
        let mut table = ITABLE.lock();

        // a reference count of 1 means no other process can have ip
        // locked (and we don't: every IGuard borrows or owns a
        // reference, and has been dropped). So look at it without
        // taking the sleep lock: releasing one calls wakeup(), which
        // takes process locks, and fork() takes the table lock while
        // holding one.
        if table.refs[i] == 1
            && INODES[i].peek(|ip| ip.valid_for == self.id && ip.nlink == 0) == Some(true)
        {
            // inode has no links and no other references: truncate
            // and free. The count stays 1 until the data blocks are
            // freed, so the entry can't be recycled meanwhile.
            let g = INODES[i].lock(); // doesn't sleep: nobody holds it
            drop(table);

            let mut ip = LockedInode {
                g,
                dev: self.dev,
                inum: self.inum,
            };
            ip.trunc(); // free the data blocks (type stays nonzero on disk)
            ip.valid_for = 0;
            drop(ip);

            ITABLE.lock().refs[i] -= 1;
            ifree(self.dev, self.inum); // now clear type on disk: inum becomes allocatable
            return;
        }

        table.refs[i] -= 1;
    }
}

// Mark the on-disk inode free.
fn ifree(dev: u32, inum: u32) {
    let mut bp = BufGuard::read(dev, iblock(inum));
    dinode(&mut bp, inum).ty = 0;
    log_write(&bp);
}

pub fn ireclaim(dev: c_int) {
    let dev = dev as u32;
    for inum in 1..sb().ninodes {
        let orphan = {
            let mut bp = BufGuard::read(dev, iblock(inum));
            let dip = dinode(&mut bp, inum);
            dip.ty != 0 && dip.nlink == 0 // is an orphaned inode
        };
        if orphan {
            printk!("ireclaim: orphaned inode {}\n", inum);
            let ip = iget(dev, inum);
            begin_op();
            drop(ip.lock());
            drop(ip); // frees it
            end_op();
        }
    }
}

/// Where readi() puts the data, or where writei() gets it.
enum Mem<'a> {
    User(UserAddr),       // a user virtual address
    Kernel(&'a mut [u8]), // (writei only reads from it)
}

impl<R: Borrow<IRef>> IGuard<R> {
    /// The reference the inode was locked through.
    pub fn iref(&self) -> &IRef {
        self.ip.borrow()
    }

    /// Unlock the inode, keeping the reference.
    pub fn unlock(self) -> R {
        let IGuard { inode, ip } = self;
        drop(inode);
        ip
    }
}

impl<R: Borrow<IRef>> Deref for IGuard<R> {
    type Target = LockedInode;
    fn deref(&self) -> &LockedInode {
        &self.inode
    }
}

impl<R: Borrow<IRef>> DerefMut for IGuard<R> {
    fn deref_mut(&mut self) -> &mut LockedInode {
        &mut self.inode
    }
}

impl LockedInode {
    pub fn dev(&self) -> u32 {
        self.dev
    }

    pub fn inum(&self) -> u32 {
        self.inum
    }

    // Copy a modified in-memory inode to disk.
    // Must be called after every change to an ip->xxx field
    // that lives on disk. (iupdate)
    pub fn update(&self) {
        let (dev, inum) = (self.dev(), self.inum());
        let mut bp = BufGuard::read(dev, iblock(inum));
        *dinode(&mut bp, inum) = Dinode {
            ty: self.ty,
            major: self.major,
            minor: self.minor,
            nlink: self.nlink,
            size: self.size,
            addrs: self.addrs,
        };
        log_write(&bp);
    }

    // Inode content
    //
    // The content (data) associated with each inode is stored
    // in blocks on the disk. The first NDIRECT block numbers
    // are listed in ip->addrs[].  The next NINDIRECT blocks are
    // listed in block ip->addrs[NDIRECT].

    // Return the disk block address of the nth block in inode ip.
    // If there is no such block, bmap allocates one.
    // returns 0 if out of disk space.
    fn bmap(&mut self, bn: u32) -> u32 {
        let bn = bn as usize;
        let dev = self.dev();

        if bn < NDIRECT {
            return block_or_alloc(dev, &mut self.addrs[bn]);
        }
        let bn = bn - NDIRECT;

        if bn < NINDIRECT {
            // Load indirect block, allocating if necessary.
            let indirect = block_or_alloc(dev, &mut self.addrs[NDIRECT]);
            if indirect == 0 {
                return 0;
            }
            let mut bp = BufGuard::read(dev, indirect);
            let a = bp.view::<[u32; NINDIRECT]>()[bn];
            if a == 0 {
                let addr = balloc(dev);
                if addr != 0 {
                    bp.view_mut::<[u32; NINDIRECT]>()[bn] = addr;
                    log_write(&bp);
                }
                return addr;
            }
            return a;
        }

        kpanic(c"bmap: out of range");
    }

    // Truncate inode (discard contents). (itrunc)
    pub fn trunc(&mut self) {
        let dev = self.dev();

        for addr in &mut self.addrs[..NDIRECT] {
            if *addr != 0 {
                bfree(dev, *addr);
                *addr = 0;
            }
        }

        if self.addrs[NDIRECT] != 0 {
            {
                let bp = BufGuard::read(dev, self.addrs[NDIRECT]);
                for &a in bp.view::<[u32; NINDIRECT]>() {
                    if a != 0 {
                        bfree(dev, a);
                    }
                }
            }
            bfree(dev, self.addrs[NDIRECT]);
            self.addrs[NDIRECT] = 0;
        }

        self.size = 0;
        self.update();
    }

    // Copy stat information from inode. (stati)
    pub fn stat(&self) -> Stat {
        Stat {
            dev: self.dev() as c_int,
            ino: self.inum(),
            ty: self.ty,
            nlink: self.nlink,
            size: self.size as u64,
        }
    }

    // Read data from inode.
    fn readi(&mut self, mut dst: Mem, off: u32, n: u32) -> c_int {
        let mut off = off;

        let Some(end) = off.checked_add(n) else {
            return 0;
        };
        if off > self.size {
            return 0;
        }
        let n = if end > self.size { self.size - off } else { n };

        let mut tot: u32 = 0;
        while tot < n {
            let addr = self.bmap(off / BSIZE as u32);
            if addr == 0 {
                break;
            }
            let bp = BufGuard::read(self.dev(), addr);
            let start = off as usize % BSIZE;
            let m = (n - tot).min((BSIZE - start) as u32);
            let src = &bp.data[start..start + m as usize];
            match &mut dst {
                Mem::User(a) => {
                    if ffi::current().data().copyout(*a + tot as usize, src) < 0 {
                        return -1;
                    }
                }
                Mem::Kernel(buf) => buf[tot as usize..(tot + m) as usize].copy_from_slice(src),
            }
            tot += m;
            off += m;
        }
        tot as c_int
    }

    /// readi() to user address dst. Returns the number of bytes read, or
    /// -1 if dst is bad.
    pub fn read_user(&mut self, dst: UserAddr, off: u32, n: u32) -> c_int {
        self.readi(Mem::User(dst), off, n)
    }

    /// readi() into dst, which it fills unless the file ends first.
    /// Returns the number of bytes read.
    pub fn read(&mut self, dst: &mut [u8], off: u32) -> usize {
        let n = dst.len() as u32;
        self.readi(Mem::Kernel(dst), off, n) as usize
    }

    /// Read a `T` at byte offset off. Returns false if the file ends
    /// first.
    pub fn read_pod<T: Pod>(&mut self, off: u32, out: &mut T) -> bool {
        self.read(bytes_of_mut(out), off) == size_of::<T>()
    }

    // Write data to inode.
    // Returns the number of bytes successfully written.
    // If the return value is less than the requested n,
    // there was an error of some kind.
    fn writei(&mut self, src: Mem, off: u32, n: u32) -> c_int {
        let mut off = off;

        let Some(end) = off.checked_add(n) else {
            return -1;
        };
        if off > self.size || end as usize > MAXFILE * BSIZE {
            return -1;
        }

        let mut tot: u32 = 0;
        while tot < n {
            let addr = self.bmap(off / BSIZE as u32);
            if addr == 0 {
                break;
            }
            let mut bp = BufGuard::read(self.dev(), addr);
            let start = off as usize % BSIZE;
            let m = (n - tot).min((BSIZE - start) as u32);
            let dst = &mut bp.data[start..start + m as usize];
            let ok = match &src {
                Mem::User(a) => ffi::current().data().copyin(dst, *a + tot as usize) >= 0,
                Mem::Kernel(buf) => {
                    dst.copy_from_slice(&buf[tot as usize..(tot + m) as usize]);
                    true
                }
            };
            // Even on failure we might have partially updated the block,
            // so we need to log it.
            log_write(&bp);
            if !ok {
                break;
            }
            tot += m;
            off += m;
        }

        if off > self.size {
            self.size = off;
        }

        // write the i-node back to disk even if the size didn't change
        // because the loop above might have called bmap() and added a new
        // block to ip->addrs[].
        self.update();

        tot as c_int
    }

    /// writei() from user address src.
    pub fn write_user(&mut self, src: UserAddr, off: u32, n: u32) -> c_int {
        self.writei(Mem::User(src), off, n)
    }

    /// writei() of a `T` at byte offset off. Returns false on error.
    pub fn write_pod<T: Pod>(&mut self, off: u32, t: &T) -> bool {
        // writei only reads from a Kernel buffer; copy so it can be &mut.
        let mut buf = [0u8; BSIZE];
        let bytes = bytes_of(t);
        let buf = &mut buf[..bytes.len()];
        buf.copy_from_slice(bytes);
        self.writei(Mem::Kernel(buf), off, bytes.len() as u32) == bytes.len() as c_int
    }

    // Directories

    /// Read the directory entry at byte offset `off`.
    fn read_dirent(&mut self, off: u32, what: &CStr) -> Dirent {
        let mut de = Dirent::EMPTY;
        if !self.read_pod(off, &mut de) {
            kpanic(what);
        }
        de
    }

    // Look for a directory entry in a directory.
    // If found, return it and the byte offset of its entry.
    pub fn dirlookup(&mut self, name: &Name) -> Option<(IRef, u32)> {
        if self.ty != T_DIR {
            kpanic(c"dirlookup not DIR");
        }

        let mut off = 0;
        while off < self.size {
            let de = self.read_dirent(off, c"dirlookup read");
            if de.inum != 0 && namecmp(name, &de.name) {
                // entry matches path element
                return Some((iget(self.dev(), de.inum as u32), off));
            }
            off += DIRENT_SIZE;
        }

        None
    }

    // Write a new directory entry (name, inum) into the directory.
    // Returns false on failure (e.g. out of disk blocks).
    pub fn dirlink(&mut self, name: &Name, inum: u32) -> bool {
        // Check that name is not present.
        if self.dirlookup(name).is_some() {
            return false;
        }

        // Look for an empty dirent.
        let mut off = 0;
        while off < self.size {
            if self.read_dirent(off, c"dirlink read").inum == 0 {
                break;
            }
            off += DIRENT_SIZE;
        }

        let de = Dirent {
            inum: inum as u16,
            name: *name,
        };
        self.write_pod(off, &de)
    }
}

impl Deref for LockedInode {
    type Target = InodeData;
    fn deref(&self) -> &InodeData {
        &self.g
    }
}

impl DerefMut for LockedInode {
    fn deref_mut(&mut self) -> &mut InodeData {
        &mut self.g
    }
}

/// Return `*slot`, allocating a block for it first if it is 0.
/// Returns 0 if out of disk space.
fn block_or_alloc(dev: u32, slot: &mut u32) -> u32 {
    if *slot == 0 {
        *slot = balloc(dev);
    }
    *slot
}

/// A path element: DIRSIZ bytes, NUL-padded if shorter (as in a
/// dirent, where it need not end in a NUL).
pub type Name = [c_char; DIRSIZ];

pub const fn name(s: &CStr) -> Name {
    let s = s.to_bytes();
    let mut name = [0; DIRSIZ];
    let mut k = 0;
    while k < s.len() && k < DIRSIZ {
        name[k] = s[k] as c_char;
        k += 1;
    }
    name
}

/// Whether two names are the same (strncmp(s, t, DIRSIZ) == 0).
pub fn namecmp(s: &Name, t: &Name) -> bool {
    for k in 0..DIRSIZ {
        if s[k] != t[k] {
            return false;
        }
        if s[k] == 0 {
            break;
        }
    }
    true
}

// Paths

// Copy the next path element from path into name.
// Return the rest of the path following the copied element.
// The returned path has no leading slashes,
// so the caller can check if it is empty to see if the name is the last one.
// If no name to remove, return None.
//
// Examples:
//   skipelem("a/bb/c", name) = "bb/c", setting name = "a"
//   skipelem("///a//bb", name) = "bb", setting name = "a"
//   skipelem("a", name) = "", setting name = "a"
//   skipelem("", name) = skipelem("////", name) = None
//
fn skipelem<'a>(path: &'a [c_char], name: &mut Name) -> Option<&'a [c_char]> {
    let slash = |c: &c_char| *c == b'/' as c_char;
    let path = &path[path.iter().take_while(|c| slash(c)).count()..];
    if path.is_empty() {
        return None;
    }
    let len = path.iter().take_while(|c| !slash(c)).count();
    *name = [0; DIRSIZ];
    let n = len.min(DIRSIZ);
    name[..n].copy_from_slice(&path[..n]);
    let rest = &path[len..];
    Some(&rest[rest.iter().take_while(|c| slash(c)).count()..])
}

// Look up and return the inode for a path name.
// If parent, return the inode for the parent and copy the final
// path element into name.
// The path ends at its first NUL, if it has one.
// Must be called inside a transaction since it calls iput().
fn namex(path: &[c_char], parent: bool, name: &mut Name) -> Option<IRef> {
    let path = &path[..path.iter().position(|&c| c == 0).unwrap_or(path.len())];

    let mut ip = if path.first() == Some(&(b'/' as c_char)) {
        iget(ROOTDEV, ROOTINO)
    } else {
        let cwd = &ffi::current().data().cwd;
        let c = cwd.take();
        let ip = c.clone();
        cwd.set(c);
        let Some(ip) = ip else { kpanic(c"namex: no cwd") };
        ip
    };

    let mut path = path;
    while let Some(rest) = skipelem(path, name) {
        path = rest;
        let mut g = ip.lock();
        if g.ty != T_DIR || g.nlink == 0 {
            return None;
        }
        if parent && path.is_empty() {
            // Stop one level early.
            drop(g);
            return Some(ip);
        }
        let (next, _) = g.dirlookup(name)?;
        drop(g);
        ip = next;
    }
    if parent {
        return None;
    }
    Some(ip)
}

pub fn namei(path: &[c_char]) -> Option<IRef> {
    let mut name = [0; DIRSIZ];
    namex(path, false, &mut name)
}

pub fn nameiparent(path: &[c_char], name: &mut Name) -> Option<IRef> {
    namex(path, true, name)
}
