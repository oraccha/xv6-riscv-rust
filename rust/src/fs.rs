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
//! Rust port of kernel/fs.c. `struct inode` keeps its C layout because
//! sysfile.c, file.c and exec.c read its fields, but the inode table's
//! reference counts live in a `SpinLock<Table>` here (as in bio.rs).
//! Block buffers are held through `BufGuard`, which brelse()s on drop.

use core::ffi::{c_char, c_int, c_short, c_void};
use core::mem::size_of;
use core::ptr;

use crate::bio::{BSIZE, BufGuard};
use crate::ffi::{self, Superblock, kpanic};
use crate::log::{begin_op, end_op, initlog, log_write};
use crate::sleeplock::{Sleeplock, acquiresleep, holdingsleep, initsleeplock, releasesleep};
use crate::spinlock::SpinLock;
use crate::string::{strncmp, strncpy};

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

pub const DIRENT_SIZE: u32 = size_of::<Dirent>() as u32;
const _: () = assert!(DIRENT_SIZE == 16);

/// in-memory copy of an inode (struct inode, kernel/file.h)
#[repr(C)]
pub struct Inode {
    pub dev: u32,       // Device number
    pub inum: u32,      // Inode number
    pub lock: Sleeplock, // protects everything below here
    pub valid: c_int,   // inode has been read from disk?

    pub ty: c_short, // copy of disk inode
    pub major: c_short,
    pub minor: c_short,
    pub nlink: c_short,
    pub size: u32,
    pub addrs: [u32; NDIRECT + 1],
}

const _: () = {
    use core::mem::offset_of;
    assert!(size_of::<Inode>() == 128);
    assert!(offset_of!(Inode, inum) == 4);
    assert!(offset_of!(Inode, lock) == 8);
    assert!(offset_of!(Inode, valid) == 56);
    assert!(offset_of!(Inode, ty) == 60);
    assert!(offset_of!(Inode, major) == 62);
    assert!(offset_of!(Inode, minor) == 64);
    assert!(offset_of!(Inode, nlink) == 66);
    assert!(offset_of!(Inode, size) == 68);
    assert!(offset_of!(Inode, addrs) == 72);
};

impl Inode {
    const fn zeroed() -> Self {
        Inode {
            dev: 0,
            inum: 0,
            lock: Sleeplock::zeroed(),
            valid: 0,
            ty: 0,
            major: 0,
            minor: 0,
            nlink: 0,
            size: 0,
            addrs: [0; NDIRECT + 1],
        }
    }
}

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
    &mut bp.view::<Dinode, IPB>()[inum as usize % IPB]
}

// Read the super block.
fn readsb(dev: u32) -> Superblock {
    let bp = BufGuard::read(dev, 1);
    unsafe { ptr::read((&raw const bp.data) as *const Superblock) }
}

// Init fs
#[unsafe(no_mangle)]
pub extern "C" fn fsinit(dev: c_int) {
    let sb = readsb(dev as u32);
    if sb.magic != FSMAGIC {
        kpanic(c"invalid file system");
    }
    unsafe { SB = sb };
    unsafe { initlog(dev, &raw mut SB) };
    ireclaim(dev);
}

// Zero a block.
fn bzero(dev: u32, bno: u32) {
    let mut bp = BufGuard::read(dev, bno);
    bp.data.fill(0);
    unsafe { log_write(bp.as_ptr()) };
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
                unsafe { log_write(bp.as_ptr()) };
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
    unsafe { log_write(bp.as_ptr()) };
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

// The inodes. C code gets `struct inode *` pointers into this array.
static mut INODES: [Inode; NINODE] = [const { Inode::zeroed() }; NINODE];

/// Inode table bookkeeping, protected by the itable lock.
struct Table {
    refs: [i32; NINODE], // reference count of each INODES entry
}

static ITABLE: SpinLock<Table> = SpinLock::new(c"itable", Table { refs: [0; NINODE] });

fn inode_ptr(i: usize) -> *mut Inode {
    unsafe { (&raw mut INODES as *mut Inode).add(i) }
}

fn inode_index(ip: *mut Inode) -> usize {
    let i = (ip as usize).wrapping_sub(inode_ptr(0) as usize) / size_of::<Inode>();
    if i >= NINODE || inode_ptr(i) != ip {
        kpanic(c"fs: not an inode");
    }
    i
}

fn refcount(ip: *mut Inode) -> i32 {
    ITABLE.lock().refs[inode_index(ip)]
}

#[unsafe(no_mangle)]
pub extern "C" fn iinit() {
    // ITABLE is initialized statically; only the sleep locks need names.
    for i in 0..NINODE {
        unsafe { initsleeplock(&raw mut (*inode_ptr(i)).lock, c"inode".as_ptr()) };
    }
}

// Allocate an inode on device dev.
// Mark it as allocated by  giving it type type.
// Returns an unlocked but allocated and referenced inode,
// or NULL if there is no free inode.
#[unsafe(no_mangle)]
pub extern "C" fn ialloc(dev: u32, ty: c_short) -> *mut Inode {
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
            unsafe { log_write(bp.as_ptr()) }; // mark it allocated on the disk
            drop(bp);
            return iget(dev, inum);
        }
    }
    printk!("ialloc: no inodes\n");
    ptr::null_mut()
}

// Copy a modified in-memory inode to disk.
// Must be called after every change to an ip->xxx field
// that lives on disk.
// Caller must hold ip->lock.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn iupdate(ip: *mut Inode) {
    let ip = unsafe { &*ip };
    let mut bp = BufGuard::read(ip.dev, iblock(ip.inum));
    *dinode(&mut bp, ip.inum) = Dinode {
        ty: ip.ty,
        major: ip.major,
        minor: ip.minor,
        nlink: ip.nlink,
        size: ip.size,
        addrs: ip.addrs,
    };
    unsafe { log_write(bp.as_ptr()) };
}

// Find the inode with number inum on device dev
// and return the in-memory copy. Does not lock
// the inode and does not read it from disk.
fn iget(dev: u32, inum: u32) -> *mut Inode {
    let mut table = ITABLE.lock();

    // Is the inode already in the table?
    let mut empty = None;
    for i in 0..NINODE {
        let ip = inode_ptr(i);
        if table.refs[i] > 0 && unsafe { (*ip).dev == dev && (*ip).inum == inum } {
            table.refs[i] += 1;
            return ip;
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
    let ip = inode_ptr(i);
    unsafe {
        (*ip).dev = dev;
        (*ip).inum = inum;
        (*ip).valid = 0;
    }
    table.refs[i] = 1;
    ip
}

// Increment reference count for ip.
// Returns ip to enable ip = idup(ip1) idiom.
#[unsafe(no_mangle)]
pub extern "C" fn idup(ip: *mut Inode) -> *mut Inode {
    let i = inode_index(ip);
    ITABLE.lock().refs[i] += 1;
    ip
}

// Lock the given inode.
// Reads the inode from disk if necessary.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ilock(ip: *mut Inode) {
    if ip.is_null() || refcount(ip) < 1 {
        kpanic(c"ilock");
    }

    unsafe { acquiresleep(&raw mut (*ip).lock) };
    let ip = unsafe { &mut *ip };

    if ip.valid == 0 {
        let mut bp = BufGuard::read(ip.dev, iblock(ip.inum));
        let dip = *dinode(&mut bp, ip.inum);
        drop(bp);
        ip.ty = dip.ty;
        ip.major = dip.major;
        ip.minor = dip.minor;
        ip.nlink = dip.nlink;
        ip.size = dip.size;
        ip.addrs = dip.addrs;
        ip.valid = 1;
        if ip.ty == 0 {
            kpanic(c"ilock: no type");
        }
    }
}

// Unlock the given inode.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn iunlock(ip: *mut Inode) {
    if ip.is_null() || unsafe { holdingsleep(&raw mut (*ip).lock) } == 0 || refcount(ip) < 1 {
        kpanic(c"iunlock");
    }

    unsafe { releasesleep(&raw mut (*ip).lock) };
}

// Mark the on-disk inode free.
fn ifree(dev: u32, inum: u32) {
    let mut bp = BufGuard::read(dev, iblock(inum));
    dinode(&mut bp, inum).ty = 0;
    unsafe { log_write(bp.as_ptr()) };
}

// Drop a reference to an in-memory inode.
// If that was the last reference, the inode table entry can
// be recycled.
// If that was the last reference and the inode has no links
// to it, free the inode (and its content) on disk.
// All calls to iput() must be inside a transaction in
// case it has to free the inode.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn iput(ip: *mut Inode) {
    let i = inode_index(ip);
    let mut table = ITABLE.lock();

    // Last reference of an unlinked inode?  Capture dev/inum before the
    // count drops, since once it hits 0, ip may be recycled by a
    // concurrent iget() for a different inum.
    let (last, dev, inum) = unsafe { (table.refs[i] == 1 && (*ip).valid != 0 && (*ip).nlink == 0, (*ip).dev, (*ip).inum) };

    if last {
        // a reference count of 1 means no other process can have ip locked.
        unsafe { acquiresleep(&raw mut (*ip).lock) };
        drop(table);

        unsafe {
            itrunc(ip); // free the data blocks (type stays nonzero on disk)
            (*ip).valid = 0;
            releasesleep(&raw mut (*ip).lock);
        }

        table = ITABLE.lock();
    }

    table.refs[i] -= 1;
    drop(table);

    if last {
        ifree(dev, inum); // now clear type on disk: inum becomes allocatable
    }
}

// Common idiom: unlock, then put.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn iunlockput(ip: *mut Inode) {
    unsafe {
        iunlock(ip);
        iput(ip);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ireclaim(dev: c_int) {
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
            unsafe {
                ilock(ip);
                iunlock(ip);
                iput(ip);
            }
            end_op();
        }
    }
}

// Inode content
//
// The content (data) associated with each inode is stored
// in blocks on the disk. The first NDIRECT block numbers
// are listed in ip->addrs[].  The next NINDIRECT blocks are
// listed in block ip->addrs[NDIRECT].

/// Return `*slot`, allocating a block for it first if it is 0.
/// Returns 0 if out of disk space.
fn block_or_alloc(dev: u32, slot: &mut u32) -> u32 {
    if *slot == 0 {
        *slot = balloc(dev);
    }
    *slot
}

// Return the disk block address of the nth block in inode ip.
// If there is no such block, bmap allocates one.
// returns 0 if out of disk space.
fn bmap(ip: &mut Inode, bn: u32) -> u32 {
    let bn = bn as usize;
    let dev = ip.dev;

    if bn < NDIRECT {
        return block_or_alloc(dev, &mut ip.addrs[bn]);
    }
    let bn = bn - NDIRECT;

    if bn < NINDIRECT {
        // Load indirect block, allocating if necessary.
        let indirect = block_or_alloc(dev, &mut ip.addrs[NDIRECT]);
        if indirect == 0 {
            return 0;
        }
        let mut bp = BufGuard::read(dev, indirect);
        let buf = bp.as_ptr();
        let a = &mut bp.view::<u32, NINDIRECT>()[bn];
        if *a == 0 {
            let addr = balloc(dev);
            if addr != 0 {
                *a = addr;
                unsafe { log_write(buf) };
            }
            return addr;
        }
        return *a;
    }

    kpanic(c"bmap: out of range");
}

// Truncate inode (discard contents).
// Caller must hold ip->lock.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn itrunc(ip: *mut Inode) {
    let ipr = unsafe { &mut *ip };
    let dev = ipr.dev;

    for addr in &mut ipr.addrs[..NDIRECT] {
        if *addr != 0 {
            bfree(dev, *addr);
            *addr = 0;
        }
    }

    if ipr.addrs[NDIRECT] != 0 {
        {
            let mut bp = BufGuard::read(dev, ipr.addrs[NDIRECT]);
            for &a in bp.view::<u32, NINDIRECT>().iter() {
                if a != 0 {
                    bfree(dev, a);
                }
            }
        }
        bfree(dev, ipr.addrs[NDIRECT]);
        ipr.addrs[NDIRECT] = 0;
    }

    ipr.size = 0;
    unsafe { iupdate(ip) };
}

// Copy stat information from inode.
// Caller must hold ip->lock.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn stati(ip: *mut Inode, st: *mut Stat) {
    unsafe {
        let ip = &*ip;
        *st = Stat {
            dev: ip.dev as c_int,
            ino: ip.inum,
            ty: ip.ty,
            nlink: ip.nlink,
            size: ip.size as u64,
        };
    }
}

// Read data from inode.
// Caller must hold ip->lock.
// If user_dst==1, then dst is a user virtual address;
// otherwise, dst is a kernel address.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn readi(ip: *mut Inode, user_dst: c_int, dst: usize, off: u32, n: u32) -> c_int {
    let ip = unsafe { &mut *ip };
    let (mut dst, mut off) = (dst, off);

    let Some(end) = off.checked_add(n) else {
        return 0;
    };
    if off > ip.size {
        return 0;
    }
    let n = if end > ip.size { ip.size - off } else { n };

    let mut tot: u32 = 0;
    while tot < n {
        let addr = bmap(ip, off / BSIZE as u32);
        if addr == 0 {
            break;
        }
        let bp = BufGuard::read(ip.dev, addr);
        let start = off as usize % BSIZE;
        let m = (n - tot).min((BSIZE - start) as u32);
        let src = unsafe { (&raw const bp.data as *const u8).add(start) };
        if unsafe { ffi::either_copyout(user_dst, dst, src as *const c_void, m as usize) } == -1 {
            return -1;
        }
        tot += m;
        off += m;
        dst += m as usize;
    }
    tot as c_int
}

// Write data to inode.
// Caller must hold ip->lock.
// If user_src==1, then src is a user virtual address;
// otherwise, src is a kernel address.
// Returns the number of bytes successfully written.
// If the return value is less than the requested n,
// there was an error of some kind.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn writei(ipp: *mut Inode, user_src: c_int, src: usize, off: u32, n: u32) -> c_int {
    let ip = unsafe { &mut *ipp };
    let (mut src, mut off) = (src, off);

    let Some(end) = off.checked_add(n) else {
        return -1;
    };
    if off > ip.size || end as usize > MAXFILE * BSIZE {
        return -1;
    }

    let mut tot: u32 = 0;
    while tot < n {
        let addr = bmap(ip, off / BSIZE as u32);
        if addr == 0 {
            break;
        }
        let mut bp = BufGuard::read(ip.dev, addr);
        let start = off as usize % BSIZE;
        let m = (n - tot).min((BSIZE - start) as u32);
        let dst = unsafe { (&raw mut bp.data as *mut u8).add(start) };
        let r = unsafe { ffi::either_copyin(dst as *mut c_void, user_src, src, m as usize) };
        // Even on failure we might have partially updated the block,
        // so we need to log it.
        unsafe { log_write(bp.as_ptr()) };
        if r == -1 {
            break;
        }
        tot += m;
        off += m;
        src += m as usize;
    }

    if off > ip.size {
        ip.size = off;
    }

    // write the i-node back to disk even if the size didn't change
    // because the loop above might have called bmap() and added a new
    // block to ip->addrs[].
    unsafe { iupdate(ipp) };

    tot as c_int
}

// Directories

#[unsafe(no_mangle)]
pub unsafe extern "C" fn namecmp(s: *const c_char, t: *const c_char) -> c_int {
    unsafe { strncmp(s, t, DIRSIZ as u32) }
}

/// Read the directory entry at byte offset `off` of directory `dp`.
fn read_dirent(dp: *mut Inode, off: u32, what: &core::ffi::CStr) -> Dirent {
    let mut de = Dirent {
        inum: 0,
        name: [0; DIRSIZ],
    };
    if unsafe { readi(dp, 0, &raw mut de as usize, off, DIRENT_SIZE) } != DIRENT_SIZE as c_int {
        kpanic(what);
    }
    de
}

// Look for a directory entry in a directory.
// If found, set *poff to byte offset of entry.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dirlookup(dp: *mut Inode, name: *const c_char, poff: *mut u32) -> *mut Inode {
    let (ty, size, dev) = unsafe { ((*dp).ty, (*dp).size, (*dp).dev) };
    if ty != T_DIR {
        kpanic(c"dirlookup not DIR");
    }

    let mut off = 0;
    while off < size {
        let de = read_dirent(dp, off, c"dirlookup read");
        if de.inum != 0 && unsafe { namecmp(name, de.name.as_ptr()) } == 0 {
            // entry matches path element
            if !poff.is_null() {
                unsafe { *poff = off };
            }
            return iget(dev, de.inum as u32);
        }
        off += DIRENT_SIZE;
    }

    ptr::null_mut()
}

// Write a new directory entry (name, inum) into the directory dp.
// Returns 0 on success, -1 on failure (e.g. out of disk blocks).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dirlink(dp: *mut Inode, name: *const c_char, inum: u32) -> c_int {
    // Check that name is not present.
    let ip = unsafe { dirlookup(dp, name, ptr::null_mut()) };
    if !ip.is_null() {
        unsafe { iput(ip) };
        return -1;
    }

    // Look for an empty dirent.
    let size = unsafe { (*dp).size };
    let mut off = 0;
    let mut de = Dirent {
        inum: 0,
        name: [0; DIRSIZ],
    };
    while off < size {
        de = read_dirent(dp, off, c"dirlink read");
        if de.inum == 0 {
            break;
        }
        off += DIRENT_SIZE;
    }

    unsafe { strncpy(de.name.as_mut_ptr(), name, DIRSIZ as c_int) };
    de.inum = inum as u16;
    if unsafe { writei(dp, 0, &raw const de as usize, off, DIRENT_SIZE) } != DIRENT_SIZE as c_int {
        return -1;
    }

    0
}

// Paths

// Copy the next path element from path into name.
// Return a pointer to the element following the copied one.
// The returned path has no leading slashes,
// so the caller can check *path=='\0' to see if the name is the last one.
// If no name to remove, return None.
//
// Examples:
//   skipelem("a/bb/c", name) = "bb/c", setting name = "a"
//   skipelem("///a//bb", name) = "bb", setting name = "a"
//   skipelem("a", name) = "", setting name = "a"
//   skipelem("", name) = skipelem("////", name) = None
//
unsafe fn skipelem(path: *const c_char, name: *mut c_char) -> Option<*const c_char> {
    let mut path = path;
    unsafe {
        while *path == b'/' as c_char {
            path = path.add(1);
        }
        if *path == 0 {
            return None;
        }
        let s = path;
        while *path != b'/' as c_char && *path != 0 {
            path = path.add(1);
        }
        let len = path.offset_from(s) as usize;
        if len >= DIRSIZ {
            ptr::copy(s, name, DIRSIZ);
        } else {
            ptr::copy(s, name, len);
            *name.add(len) = 0;
        }
        while *path == b'/' as c_char {
            path = path.add(1);
        }
    }
    Some(path)
}

// Look up and return the inode for a path name.
// If parent != 0, return the inode for the parent and copy the final
// path element into name, which must have room for DIRSIZ bytes.
// Must be called inside a transaction since it calls iput().
unsafe fn namex(path: *const c_char, nameiparent: bool, name: *mut c_char) -> *mut Inode {
    let mut ip = if unsafe { *path } == b'/' as c_char {
        iget(ROOTDEV, ROOTINO)
    } else {
        idup(unsafe { (*ffi::myproc()).cwd })
    };

    let mut path = path;
    while let Some(rest) = unsafe { skipelem(path, name) } {
        path = rest;
        unsafe {
            ilock(ip);
            if (*ip).ty != T_DIR || (*ip).nlink == 0 {
                iunlockput(ip);
                return ptr::null_mut();
            }
            if nameiparent && *path == 0 {
                // Stop one level early.
                iunlock(ip);
                return ip;
            }
            let next = dirlookup(ip, name, ptr::null_mut());
            iunlockput(ip);
            if next.is_null() {
                return ptr::null_mut();
            }
            ip = next;
        }
    }
    if nameiparent {
        unsafe { iput(ip) };
        return ptr::null_mut();
    }
    ip
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn namei(path: *const c_char) -> *mut Inode {
    let mut name = [0 as c_char; DIRSIZ];
    unsafe { namex(path, false, name.as_mut_ptr()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nameiparent(path: *const c_char, name: *mut c_char) -> *mut Inode {
    unsafe { namex(path, true, name) }
}
