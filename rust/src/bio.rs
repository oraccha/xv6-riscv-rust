//! Buffer cache.
//!
//! The buffer cache holds cached copies of disk block contents.  Caching
//! disk blocks in memory reduces the number of disk reads and also
//! provides a synchronization point for disk blocks used by multiple
//! processes.
//!
//! Interface:
//! * To get a buffer for a particular disk block, call bread.
//! * After changing buffer data, call bwrite to write it to disk.
//! * When done with the buffer, call brelse.
//! * Do not use the buffer after calling brelse.
//! * Only one process at a time can use a buffer,
//!     so do not keep them longer than necessary.
//!
//! Rust port of kernel/bio.c. The buffers themselves keep the C layout of
//! `struct buf` (fs.c, log.c and virtio_disk.c read their fields), but
//! the cache bookkeeping, reference counts and LRU order, lives in a
//! `SpinLock<Cache>` here instead of an intrusive linked list in each buf.

use core::ffi::c_int;

use crate::ffi::kpanic;
use crate::sleeplock::{Sleeplock, acquiresleep, holdingsleep, initsleeplock, releasesleep};
use crate::spinlock::SpinLock;
use crate::virtio_disk::virtio_disk_rw;

pub const BSIZE: usize = 1024; // block size (fs.h)
const MAXOPBLOCKS: usize = 10; // max # of blocks any FS op writes (param.h)
pub const NBUF: usize = MAXOPBLOCKS * 3; // size of disk block cache (param.h)

/// struct buf (kernel/buf.h)
#[repr(C)]
pub struct Buf {
    pub valid: c_int, // has data been read from disk?
    pub disk: c_int,  // does disk "own" buf?
    pub dev: u32,
    pub blockno: u32,
    pub lock: Sleeplock,
    pub data: [u8; BSIZE],
}

const _: () = {
    use core::mem::{offset_of, size_of};
    assert!(size_of::<Buf>() == 1088);
    assert!(offset_of!(Buf, dev) == 8);
    assert!(offset_of!(Buf, blockno) == 12);
    assert!(offset_of!(Buf, lock) == 16);
    assert!(offset_of!(Buf, data) == 64);
};

impl Buf {
    const fn zeroed() -> Self {
        Buf {
            valid: 0,
            disk: 0,
            dev: 0,
            blockno: 0,
            lock: Sleeplock::zeroed(),
            data: [0; BSIZE],
        }
    }
}

// The buffers. C code gets `struct buf *` pointers into this array.
// dev and blockno are changed only by bget() with CACHE held and the
// buffer unreferenced; everything else belongs to the sleep-lock holder.
static mut BUFS: [Buf; NBUF] = [const { Buf::zeroed() }; NBUF];

/// Cache bookkeeping, protected by the bcache lock.
struct Cache {
    // Number of references to each buffer (bread()s not yet brelse()d,
    // plus bpin()s).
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
        refcnt: [0; NBUF],
        lru: initial_lru(),
    },
);

fn buf_ptr(i: usize) -> *mut Buf {
    unsafe { (&raw mut BUFS as *mut Buf).add(i) }
}

fn buf_index(b: *mut Buf) -> usize {
    let i = (b as usize - buf_ptr(0) as usize) / core::mem::size_of::<Buf>();
    if i >= NBUF || buf_ptr(i) != b {
        kpanic(c"bio: not a buffer");
    }
    i
}

#[unsafe(no_mangle)]
pub extern "C" fn binit() {
    // CACHE is initialized statically; only the sleep locks need names.
    for i in 0..NBUF {
        unsafe { initsleeplock(&raw mut (*buf_ptr(i)).lock, c"buffer".as_ptr()) };
    }
}

// Look through buffer cache for block on device dev.
// If not found, allocate a buffer.
// In either case, return locked buffer.
fn bget(dev: u32, blockno: u32) -> *mut Buf {
    let mut cache = CACHE.lock();

    // Is the block already cached?
    let cached = cache.lru.iter().map(|&i| i as usize).find(|&i| {
        let b = buf_ptr(i);
        unsafe { (*b).dev == dev && (*b).blockno == blockno }
    });

    let i = match cached {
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
            let b = buf_ptr(i);
            unsafe {
                (*b).dev = dev;
                (*b).blockno = blockno;
                (*b).valid = 0;
            }
            cache.refcnt[i] = 1;
            i
        }
    };
    drop(cache);

    let b = buf_ptr(i);
    unsafe { acquiresleep(&raw mut (*b).lock) };
    b
}

// Return a locked buf with the contents of the indicated block.
#[unsafe(no_mangle)]
pub extern "C" fn bread(dev: u32, blockno: u32) -> *mut Buf {
    let b = bget(dev, blockno);
    unsafe {
        if (*b).valid == 0 {
            virtio_disk_rw(b, 0);
            (*b).valid = 1;
        }
    }
    b
}

// Write b's contents to disk.  Must be locked.
// Only the log calls bwrite.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bwrite(b: *mut Buf) {
    unsafe {
        if holdingsleep(&raw mut (*b).lock) == 0 {
            kpanic(c"bwrite");
        }
        virtio_disk_rw(b, 1);
    }
}

// Release a locked buffer.
// Move to the head of the most-recently-used list.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn brelse(b: *mut Buf) {
    unsafe {
        if holdingsleep(&raw mut (*b).lock) == 0 {
            kpanic(c"brelse");
        }
        releasesleep(&raw mut (*b).lock);
    }

    let i = buf_index(b);
    let mut cache = CACHE.lock();
    cache.refcnt[i] -= 1;
    if cache.refcnt[i] == 0 {
        // no one is waiting for it.
        cache.touch(i);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bpin(b: *mut Buf) {
    let i = buf_index(b);
    CACHE.lock().refcnt[i] += 1;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bunpin(b: *mut Buf) {
    let i = buf_index(b);
    CACHE.lock().refcnt[i] -= 1;
}

/// A buffer returned by bread() that is brelse()d when dropped, for
/// Rust callers. Dereferences to the locked `Buf`.
pub struct BufGuard(*mut Buf);

impl BufGuard {
    // Return a locked buf with the contents of the indicated block.
    pub fn read(dev: u32, blockno: u32) -> BufGuard {
        BufGuard(bread(dev, blockno))
    }

    pub fn as_ptr(&self) -> *mut Buf {
        self.0
    }

    /// View the block's data as an array of `T` (on-disk records such as
    /// dinodes or block numbers).
    pub fn view<T, const N: usize>(&mut self) -> &mut [T; N] {
        const { assert!(core::mem::size_of::<[T; N]>() <= BSIZE) };
        const { assert!(core::mem::align_of::<T>() <= 8) }; // data is 8-aligned in Buf
        unsafe { &mut *((&raw mut (*self.0).data) as *mut [T; N]) }
    }
}

impl core::ops::Deref for BufGuard {
    type Target = Buf;
    fn deref(&self) -> &Buf {
        unsafe { &*self.0 }
    }
}

impl core::ops::DerefMut for BufGuard {
    fn deref_mut(&mut self) -> &mut Buf {
        unsafe { &mut *self.0 }
    }
}

impl Drop for BufGuard {
    fn drop(&mut self) {
        unsafe { brelse(self.0) };
    }
}
