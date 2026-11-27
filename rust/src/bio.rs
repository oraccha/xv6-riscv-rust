//! Buffer cache.
//!
//! The buffer cache holds cached copies of disk block contents.  Caching
//! disk blocks in memory reduces the number of disk reads and also
//! provides a synchronization point for disk blocks used by multiple
//! processes.
//!
//! Interface:
//! * To get a buffer for a particular disk block, call BufGuard::read.
//! * After changing buffer data, call write() to write it to disk.
//! * The buffer is released when the BufGuard is dropped.
//! * Only one process at a time can use a buffer,
//!     so do not keep them longer than necessary.
//!
//! Rust port of kernel/bio.c. The pieces of the C struct buf are kept
//! where their lock is:
//! * which block each buffer holds, the reference counts, and the LRU
//!   order are in `Cache`, behind the bcache spin lock;
//! * the block's data is inside each buffer's `SleepLock`, together
//!   with the block it was last read for, which replaces b->valid;
//! * b->disk is gone: virtio_disk_rw() keeps its own completion flag.

use core::mem::{ManuallyDrop, size_of};
use core::ops::{Deref, DerefMut};

use crate::ffi::kpanic;
use crate::sleeplock::{SleepLock, SleepLockGuard};
use crate::spinlock::SpinLock;
use crate::virtio_disk::virtio_disk_rw;

pub const BSIZE: usize = 1024; // block size (fs.h)
const MAXOPBLOCKS: usize = 10; // max # of blocks any FS op writes (param.h)
pub const NBUF: usize = MAXOPBLOCKS * 3; // size of disk block cache (param.h)

/// Plain-old-data types that may be read from and written to a block's
/// bytes: every bit pattern is a valid value, there are no padding
/// bytes, and the alignment is at most 8.
///
/// # Safety
/// Only implement this for such types.
pub unsafe trait Pod {}

unsafe impl Pod for u32 {}
unsafe impl Pod for u64 {}
unsafe impl<T: Pod, const N: usize> Pod for [T; N] {}

/// A plain-old-data value with all bytes zero.
pub fn zeroed<T: Pod>() -> T {
    // Every bit pattern is a valid T.
    unsafe { core::mem::zeroed() }
}

/// The bytes of a plain-old-data value.
pub fn bytes_of<T: Pod>(t: &T) -> &[u8] {
    // T has no padding, so every byte is initialized.
    unsafe { core::slice::from_raw_parts(t as *const T as *const u8, size_of::<T>()) }
}

/// The bytes of a plain-old-data value, for filling it in.
pub fn bytes_of_mut<T: Pod>(t: &mut T) -> &mut [u8] {
    // Any bytes written make a valid T.
    unsafe { core::slice::from_raw_parts_mut(t as *mut T as *mut u8, size_of::<T>()) }
}

/// A disk block number.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BlockNo(pub u32);

impl core::fmt::Display for BlockNo {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}

/// The part of a buffer that belongs to its sleep-lock holder.
#[repr(C, align(8))]
pub struct BufData {
    pub data: [u8; BSIZE],
    // The (dev, blockno) that data was last read from disk for, or
    // None. data is valid for the buffer's current block iff this is
    // that block. (b->valid in the C version, which bget() clears when
    // it recycles a buffer; here bget() needs no access to the data.)
    holds: Option<(u32, BlockNo)>,
}

// The buffers. bget() picks one of them by index.
static BUFS: [SleepLock<BufData>; NBUF] = [const {
    SleepLock::new(
        c"buffer",
        BufData {
            data: [0; BSIZE],
            holds: None,
        },
    )
}; NBUF];

/// Cache bookkeeping, protected by the bcache lock.
struct Cache {
    // The block each buffer is assigned to. Changed only by bget(),
    // and only for an unreferenced buffer.
    dev: [u32; NBUF],
    blockno: [BlockNo; NBUF],
    // Number of references to each buffer (BufGuards not yet dropped,
    // plus pin()s).
    refcnt: [u32; NBUF],
    // Indices into BUFS, sorted by how recently the buffer was released:
    // lru[0] is most recent, lru[NBUF-1] is least.
    lru: [u8; NBUF],
}

impl Cache {
    /// Move buffer `i` to the most-recently-used end.
    fn touch(&mut self, i: usize) {
        // (kpanic rather than unwrap(), which would pull core's
        // panic-message formatting into the kernel.)
        let Some(pos) = self.lru.iter().position(|&j| j as usize == i) else {
            kpanic(c"bio: buffer not in lru");
        };
        self.lru.copy_within(0..pos, 1);
        self.lru[0] = i as u8;
    }
}

// The C version builds its list by pushing buf[0], buf[1], ... at the
// head, so the initial order is buf[NBUF-1] first, buf[0] last.
const fn initial_lru() -> [u8; NBUF] {
    let mut lru = [0; NBUF];
    let mut k = 0;
    while k < NBUF {
        lru[k] = (NBUF - 1 - k) as u8;
        k += 1;
    }
    lru
}

static CACHE: SpinLock<Cache> = SpinLock::new(
    c"bcache",
    Cache {
        dev: [0; NBUF],
        blockno: [BlockNo(0); NBUF],
        refcnt: [0; NBUF],
        lru: initial_lru(),
    },
);

pub fn binit() {
    // CACHE and BUFS are initialized statically.
}

// Look through buffer cache for block on device dev.
// If not found, allocate a buffer.
// In either case, return the buffer's index, referenced but unlocked.
fn bget(dev: u32, blockno: BlockNo) -> usize {
    let mut cache = CACHE.lock();

    // Is the block already cached?
    let cached = cache
        .lru
        .iter()
        .map(|&i| i as usize)
        .find(|&i| cache.dev[i] == dev && cache.blockno[i] == blockno);

    match cached {
        Some(i) => {
            cache.refcnt[i] += 1;
            i
        }
        None => {
            // Not cached.
            // Recycle the least recently used (LRU) unused buffer.
            let Some(i) = cache.lru.iter().rev().map(|&i| i as usize).find(|&i| cache.refcnt[i] == 0)
            else {
                kpanic(c"bget: no buffers");
            };
            cache.dev[i] = dev;
            cache.blockno[i] = blockno;
            cache.refcnt[i] = 1;
            i
        }
    }
}

/// A locked buffer, released (brelse) when dropped. Dereferences to the
/// buffer's data.
pub struct BufGuard {
    i: usize,
    blockno: BlockNo,
    g: ManuallyDrop<SleepLockGuard<'static, BufData>>,
}

impl BufGuard {
    // Return a locked buf with the contents of the indicated block.
    // (bread)
    pub fn read(dev: u32, blockno: BlockNo) -> BufGuard {
        let i = bget(dev, blockno);
        let mut g = BUFS[i].lock();
        if g.holds != Some((dev, blockno)) {
            virtio_disk_rw(blockno, &mut g.data, false);
            g.holds = Some((dev, blockno));
        }
        BufGuard {
            i,
            blockno,
            g: ManuallyDrop::new(g),
        }
    }

    pub fn blockno(&self) -> BlockNo {
        self.blockno
    }

    // Write b's contents to disk. Only the log calls write. (bwrite)
    pub fn write(&mut self) {
        virtio_disk_rw(self.blockno, &mut self.g.data, true);
    }

    /// Keep the buffer in the cache after it is released, until unpin().
    pub fn pin(&self) {
        CACHE.lock().refcnt[self.i] += 1;
    }

    pub fn unpin(&self) {
        CACHE.lock().refcnt[self.i] -= 1;
    }

    /// The block's data as a `T` (an on-disk record such as a log
    /// header, or an array of dinodes or block numbers).
    pub fn view<T: Pod>(&self) -> &T {
        const { assert!(size_of::<T>() <= BSIZE) };
        // data is 8-aligned (BufData is) and T is plain data.
        unsafe { &*(self.g.data.as_ptr() as *const T) }
    }

    pub fn view_mut<T: Pod>(&mut self) -> &mut T {
        const { assert!(size_of::<T>() <= BSIZE) };
        unsafe { &mut *(self.g.data.as_mut_ptr() as *mut T) }
    }
}

impl Deref for BufGuard {
    type Target = BufData;
    fn deref(&self) -> &BufData {
        &self.g
    }
}

impl DerefMut for BufGuard {
    fn deref_mut(&mut self) -> &mut BufData {
        &mut self.g
    }
}

// Release a locked buffer.
// Move to the head of the most-recently-used list.
impl Drop for BufGuard {
    fn drop(&mut self) {
        // Unlock first, as the C brelse() does; self.g is not used again.
        unsafe { ManuallyDrop::drop(&mut self.g) };

        let mut cache = CACHE.lock();
        cache.refcnt[self.i] -= 1;
        if cache.refcnt[self.i] == 0 {
            // no one is waiting for it.
            cache.touch(self.i);
        }
    }
}
