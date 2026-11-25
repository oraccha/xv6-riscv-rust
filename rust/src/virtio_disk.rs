//! driver for qemu's virtio disk device.
//! uses qemu's mmio interface to virtio.
//!
//! qemu ... -drive file=fs.img,if=none,format=raw,id=x0 -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0
//!
//! Rust port of kernel/virtio_disk.c (with the definitions from
//! kernel/virtio.h). The driver state lives in a `SpinLock<Disk>`.
//! Memory the device also reads or writes (the queues, request headers
//! and status bytes) is accessed with volatile operations and ordered
//! with io_fence(), since the device works on it outside Rust's view.

use core::ffi::c_void;
use core::mem::size_of;
use core::ptr::{self, read_volatile, write_volatile};

use crate::bio::BSIZE;
use crate::ffi::{self, kpanic};
use crate::kalloc::kalloc_zeroed;
use crate::param::{PGSIZE, VIRTIO0};
use crate::riscv::io_fence;
use crate::spinlock::SpinLock;

// virtio mmio control registers, mapped starting at 0x10001000.
// from qemu virtio_mmio.h
const VIRTIO_MMIO_MAGIC_VALUE: usize = 0x000; // 0x74726976
const VIRTIO_MMIO_VERSION: usize = 0x004; // version; should be 2
const VIRTIO_MMIO_DEVICE_ID: usize = 0x008; // device type; 1 is net, 2 is disk
const VIRTIO_MMIO_VENDOR_ID: usize = 0x00c; // 0x554d4551
const VIRTIO_MMIO_DEVICE_FEATURES: usize = 0x010;
const VIRTIO_MMIO_DRIVER_FEATURES: usize = 0x020;
const VIRTIO_MMIO_QUEUE_SEL: usize = 0x030; // select queue, write-only
const VIRTIO_MMIO_QUEUE_NUM_MAX: usize = 0x034; // max size of current queue, read-only
const VIRTIO_MMIO_QUEUE_NUM: usize = 0x038; // size of current queue, write-only
const VIRTIO_MMIO_QUEUE_READY: usize = 0x044; // ready bit
const VIRTIO_MMIO_QUEUE_NOTIFY: usize = 0x050; // write-only
const VIRTIO_MMIO_INTERRUPT_STATUS: usize = 0x060; // read-only
const VIRTIO_MMIO_INTERRUPT_ACK: usize = 0x064; // write-only
const VIRTIO_MMIO_STATUS: usize = 0x070; // read/write
const VIRTIO_MMIO_QUEUE_DESC_LOW: usize = 0x080; // physical address for descriptor table, write-only
const VIRTIO_MMIO_QUEUE_DESC_HIGH: usize = 0x084;
const VIRTIO_MMIO_DRIVER_DESC_LOW: usize = 0x090; // physical address for available ring, write-only
const VIRTIO_MMIO_DRIVER_DESC_HIGH: usize = 0x094;
const VIRTIO_MMIO_DEVICE_DESC_LOW: usize = 0x0a0; // physical address for used ring, write-only
const VIRTIO_MMIO_DEVICE_DESC_HIGH: usize = 0x0a4;

// status register bits, from qemu virtio_config.h
const VIRTIO_CONFIG_S_ACKNOWLEDGE: u32 = 1;
const VIRTIO_CONFIG_S_DRIVER: u32 = 2;
const VIRTIO_CONFIG_S_DRIVER_OK: u32 = 4;
const VIRTIO_CONFIG_S_FEATURES_OK: u32 = 8;

// device feature bits
const VIRTIO_BLK_F_RO: u32 = 5; /* Disk is read-only */
const VIRTIO_BLK_F_SCSI: u32 = 7; /* Supports scsi command passthru */
const VIRTIO_BLK_F_FLUSH: u32 = 9; /* Cache flush command supported */
const VIRTIO_BLK_F_CONFIG_WCE: u32 = 11; /* Writeback mode available in config */
const VIRTIO_BLK_F_MQ: u32 = 12; /* support more than one vq */
const VIRTIO_F_ANY_LAYOUT: u32 = 27;
const VIRTIO_RING_F_INDIRECT_DESC: u32 = 28;
const VIRTIO_RING_F_EVENT_IDX: u32 = 29;

// this many virtio descriptors.
// must be a power of two.
const NUM: usize = 8;

/// a single descriptor, from the spec. (struct virtq_desc)
#[repr(C)]
struct VirtqDesc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}
const VRING_DESC_F_NEXT: u16 = 1; // chained with another descriptor
const VRING_DESC_F_WRITE: u16 = 2; // device writes (vs read)

/// the (entire) avail ring, from the spec. (struct virtq_avail)
#[repr(C)]
struct VirtqAvail {
    flags: u16,       // always zero
    idx: u16,         // driver will write ring[idx] next
    ring: [u16; NUM], // descriptor numbers of chain heads
    unused: u16,
}

/// one entry in the "used" ring, with which the
/// device tells the driver about completed requests.
#[repr(C)]
struct VirtqUsedElem {
    id: u32, // index of start of completed descriptor chain
    len: u32,
}

#[repr(C)]
struct VirtqUsed {
    flags: u16, // always zero
    idx: u16,   // device increments when it adds a ring[] entry
    ring: [VirtqUsedElem; NUM],
}

// these are specific to virtio block devices, e.g. disks,
// described in Section 5.2 of the spec.

const VIRTIO_BLK_T_IN: u32 = 0; // read the disk
const VIRTIO_BLK_T_OUT: u32 = 1; // write the disk

/// the format of the first descriptor in a disk request.
/// to be followed by two more descriptors containing
/// the block, and a one-byte status. (struct virtio_blk_req)
#[repr(C)]
struct VirtioBlkReq {
    ty: u32, // VIRTIO_BLK_T_IN or ..._OUT
    reserved: u32,
    sector: u64,
}

const _: () = {
    assert!(size_of::<VirtqDesc>() == 16);
    assert!(size_of::<VirtqAvail>() == 22);
    assert!(size_of::<VirtqUsed>() == 68);
    assert!(size_of::<VirtioBlkReq>() == 16);
    assert!(size_of::<[VirtqDesc; NUM]>() <= PGSIZE);
};

// the address of virtio mmio register r.
fn read_reg(r: usize) -> u32 {
    unsafe { read_volatile((VIRTIO0 + r) as *const u32) }
}

fn write_reg(r: usize, v: u32) {
    unsafe { write_volatile((VIRTIO0 + r) as *mut u32, v) }
}

/// track info about in-flight operations,
/// for use when completion interrupt arrives.
/// (The C version records the struct buf and waits for the interrupt
/// handler to clear b->disk; here the request's own `done` flag plays
/// that part.)
#[derive(Clone, Copy)]
struct Info {
    done: bool, // set by virtio_disk_intr() when the device has finished
    status: u8, // written by the device
}

struct Disk {
    // a set (not a ring) of DMA descriptors, with which the
    // driver tells the device where to read and write individual
    // disk operations. there are NUM descriptors.
    // most commands consist of a "chain" (a linked list) of a couple of
    // these descriptors.
    desc: *mut [VirtqDesc; NUM],

    // a ring in which the driver writes descriptor numbers
    // that the driver would like the device to process.  it only
    // includes the head descriptor of each chain. the ring has
    // NUM elements.
    avail: *mut VirtqAvail,

    // a ring in which the device writes descriptor numbers that
    // the device has finished processing (just the head of each chain).
    // there are NUM used ring entries.
    used: *mut VirtqUsed,

    // our own book-keeping.
    free: [bool; NUM], // is a descriptor free?
    used_idx: u16,     // we've looked this far in used[2..NUM].

    // indexed by first descriptor index of chain.
    info: [Info; NUM],

    // disk command headers.
    // one-for-one with descriptors, for convenience.
    ops: [VirtioBlkReq; NUM],
}

// The raw pointers refer to kalloc()ed queue pages owned by the driver;
// all access goes through DISK's lock.
unsafe impl Send for Disk {}

static DISK: SpinLock<Disk> = SpinLock::new(
    c"virtio_disk",
    Disk {
        desc: ptr::null_mut(),
        avail: ptr::null_mut(),
        used: ptr::null_mut(),
        free: [false; NUM],
        used_idx: 0,
        info: [Info { done: false, status: 0 }; NUM],
        ops: [const {
            VirtioBlkReq {
                ty: 0,
                reserved: 0,
                sector: 0,
            }
        }; NUM],
    },
);

impl Disk {
    fn desc(&mut self, i: usize) -> &mut VirtqDesc {
        unsafe { &mut (*self.desc)[i] }
    }

    // Processes waiting for a free descriptor sleep on &free[0].
    fn free_chan(&self) -> *mut c_void {
        &raw const self.free as *mut c_void
    }

    // A process waiting for request id to finish sleeps on &info[id].
    fn done_chan(&self, id: usize) -> *mut c_void {
        &raw const self.info[id] as *mut c_void
    }

    // find a free descriptor, mark it non-free, return its index.
    fn alloc_desc(&mut self) -> Option<usize> {
        let i = self.free.iter().position(|&f| f)?;
        self.free[i] = false;
        Some(i)
    }

    // mark a descriptor as free.
    fn free_desc(&mut self, i: usize) {
        if i >= NUM {
            kpanic(c"free_desc 1");
        }
        if self.free[i] {
            kpanic(c"free_desc 2");
        }
        *self.desc(i) = VirtqDesc {
            addr: 0,
            len: 0,
            flags: 0,
            next: 0,
        };
        self.free[i] = true;
        ffi::wakeup(self.free_chan());
    }

    // free a chain of descriptors.
    fn free_chain(&mut self, mut i: usize) {
        loop {
            let (flags, next) = {
                let d = self.desc(i);
                (d.flags, d.next)
            };
            self.free_desc(i);
            if flags & VRING_DESC_F_NEXT == 0 {
                break;
            }
            i = next as usize;
        }
    }

    // allocate three descriptors (they need not be contiguous).
    // disk transfers always use three descriptors.
    fn alloc3_desc(&mut self) -> Option<[usize; 3]> {
        let mut idx = [0; 3];
        for i in 0..3 {
            match self.alloc_desc() {
                Some(d) => idx[i] = d,
                None => {
                    for &j in &idx[..i] {
                        self.free_desc(j);
                    }
                    return None;
                }
            }
        }
        Some(idx)
    }
}

/// kalloc() a zeroed page for a virtqueue structure.
fn queue_page<T>() -> *mut T {
    let Some(p) = kalloc_zeroed() else { kpanic(c"virtio disk kalloc") };
    p.cast::<T>().as_ptr()
}

pub fn virtio_disk_init() {
    let mut status: u32 = 0;

    if read_reg(VIRTIO_MMIO_MAGIC_VALUE) != 0x7472_6976
        || read_reg(VIRTIO_MMIO_VERSION) != 2
        || read_reg(VIRTIO_MMIO_DEVICE_ID) != 2
        || read_reg(VIRTIO_MMIO_VENDOR_ID) != 0x554d_4551
    {
        kpanic(c"could not find virtio disk");
    }

    // reset device
    write_reg(VIRTIO_MMIO_STATUS, status);

    // set ACKNOWLEDGE status bit
    status |= VIRTIO_CONFIG_S_ACKNOWLEDGE;
    write_reg(VIRTIO_MMIO_STATUS, status);

    // set DRIVER status bit
    status |= VIRTIO_CONFIG_S_DRIVER;
    write_reg(VIRTIO_MMIO_STATUS, status);

    // negotiate features
    let mut features = read_reg(VIRTIO_MMIO_DEVICE_FEATURES);
    for bit in [
        VIRTIO_BLK_F_RO,
        VIRTIO_BLK_F_SCSI,
        VIRTIO_BLK_F_FLUSH,
        VIRTIO_BLK_F_CONFIG_WCE,
        VIRTIO_BLK_F_MQ,
        VIRTIO_F_ANY_LAYOUT,
        VIRTIO_RING_F_EVENT_IDX,
        VIRTIO_RING_F_INDIRECT_DESC,
    ] {
        features &= !(1 << bit);
    }
    write_reg(VIRTIO_MMIO_DRIVER_FEATURES, features);

    // tell device that feature negotiation is complete.
    status |= VIRTIO_CONFIG_S_FEATURES_OK;
    write_reg(VIRTIO_MMIO_STATUS, status);

    // re-read status to ensure FEATURES_OK is set.
    status = read_reg(VIRTIO_MMIO_STATUS);
    if status & VIRTIO_CONFIG_S_FEATURES_OK == 0 {
        kpanic(c"virtio disk FEATURES_OK unset");
    }

    // initialize queue 0.
    write_reg(VIRTIO_MMIO_QUEUE_SEL, 0);

    // ensure queue 0 is not in use.
    if read_reg(VIRTIO_MMIO_QUEUE_READY) != 0 {
        kpanic(c"virtio disk should not be ready");
    }

    // check maximum queue size.
    let max = read_reg(VIRTIO_MMIO_QUEUE_NUM_MAX);
    if max == 0 {
        kpanic(c"virtio disk has no queue 0");
    }
    if (max as usize) < NUM {
        kpanic(c"virtio disk max queue too short");
    }

    let mut disk = DISK.lock();

    // allocate and zero queue memory.
    disk.desc = queue_page();
    disk.avail = queue_page();
    disk.used = queue_page();

    // set queue size.
    write_reg(VIRTIO_MMIO_QUEUE_NUM, NUM as u32);

    // write physical addresses.
    for (low, high, addr) in [
        (VIRTIO_MMIO_QUEUE_DESC_LOW, VIRTIO_MMIO_QUEUE_DESC_HIGH, disk.desc as u64),
        (VIRTIO_MMIO_DRIVER_DESC_LOW, VIRTIO_MMIO_DRIVER_DESC_HIGH, disk.avail as u64),
        (VIRTIO_MMIO_DEVICE_DESC_LOW, VIRTIO_MMIO_DEVICE_DESC_HIGH, disk.used as u64),
    ] {
        write_reg(low, addr as u32);
        write_reg(high, (addr >> 32) as u32);
    }

    // queue is ready.
    write_reg(VIRTIO_MMIO_QUEUE_READY, 0x1);

    // all NUM descriptors start out unused.
    disk.free = [true; NUM];

    // tell device we're completely ready.
    status |= VIRTIO_CONFIG_S_DRIVER_OK;
    write_reg(VIRTIO_MMIO_STATUS, status);

    // plic.c and trap.c arrange for interrupts from VIRTIO0_IRQ.
}

/// Read or write block blockno to or from data, and wait for the disk to
/// finish. data is borrowed exclusively for the whole transfer, so the
/// device's DMA cannot race with other uses of it.
pub fn virtio_disk_rw(blockno: u32, data: &mut [u8; BSIZE], write: bool) {
    let sector = blockno as u64 * (BSIZE / 512) as u64;

    let mut disk = DISK.lock();

    // the spec's Section 5.2 says that legacy block operations use
    // three descriptors: one for type/reserved/sector, one for the
    // data, one for a 1-byte status result.

    // allocate the three descriptors.
    let idx = loop {
        if let Some(idx) = disk.alloc3_desc() {
            break idx;
        }
        ffi::sleep_prepare(disk.free_chan());
        drop(disk);
        ffi::sleep();
        disk = DISK.lock();
    };

    // format the three descriptors.
    // qemu's virtio-blk.c reads them.

    disk.ops[idx[0]] = VirtioBlkReq {
        ty: if write { VIRTIO_BLK_T_OUT } else { VIRTIO_BLK_T_IN }, // write/read the disk
        reserved: 0,
        sector,
    };
    let buf0 = &raw const disk.ops[idx[0]] as u64;

    *disk.desc(idx[0]) = VirtqDesc {
        addr: buf0,
        len: size_of::<VirtioBlkReq>() as u32,
        flags: VRING_DESC_F_NEXT,
        next: idx[1] as u16,
    };

    *disk.desc(idx[1]) = VirtqDesc {
        addr: data.as_mut_ptr() as u64,
        len: BSIZE as u32,
        // device reads b->data for a write, writes it for a read
        flags: if write { 0 } else { VRING_DESC_F_WRITE } | VRING_DESC_F_NEXT,
        next: idx[2] as u16,
    };

    disk.info[idx[0]].status = 0xff; // device writes 0 on success
    let status = &raw const disk.info[idx[0]].status as u64;
    *disk.desc(idx[2]) = VirtqDesc {
        addr: status,
        len: 1,
        flags: VRING_DESC_F_WRITE, // device writes the status
        next: 0,
    };

    // virtio_disk_intr() sets done when the device has finished.
    disk.info[idx[0]].done = false;

    // tell the device the first index in our chain of descriptors.
    unsafe {
        let avail = disk.avail;
        let slot = read_volatile(&raw const (*avail).idx) as usize % NUM;
        write_volatile(&raw mut (*avail).ring[slot], idx[0] as u16);

        io_fence();

        // tell the device another avail ring entry is available.
        let next = read_volatile(&raw const (*avail).idx).wrapping_add(1); // not % NUM ...
        write_volatile(&raw mut (*avail).idx, next);
    }

    io_fence();

    write_reg(VIRTIO_MMIO_QUEUE_NOTIFY, 0); // value is queue number

    // Wait for virtio_disk_intr() to say request has finished.
    while !disk.info[idx[0]].done {
        ffi::sleep_prepare(disk.done_chan(idx[0]));
        drop(disk);
        ffi::sleep();
        disk = DISK.lock();
    }

    disk.free_chain(idx[0]);
}

pub fn virtio_disk_intr() {
    let mut disk = DISK.lock();

    // the device won't raise another interrupt until we tell it
    // we've seen this interrupt, which the following line does.
    // this may race with the device writing new entries to
    // the "used" ring, in which case we may process the new
    // completion entries in this interrupt, and have nothing to do
    // in the next interrupt, which is harmless.
    write_reg(VIRTIO_MMIO_INTERRUPT_ACK, read_reg(VIRTIO_MMIO_INTERRUPT_STATUS) & 0x3);

    io_fence();

    // the device increments disk.used->idx when it
    // adds an entry to the used ring.

    let used = disk.used;
    while disk.used_idx != unsafe { read_volatile(&raw const (*used).idx) } {
        io_fence();
        let slot = disk.used_idx as usize % NUM;
        let id = unsafe { read_volatile(&raw const (*used).ring[slot].id) } as usize;

        if unsafe { read_volatile(&raw const disk.info[id].status) } != 0 {
            kpanic(c"virtio_disk_intr status");
        }

        disk.info[id].done = true; // disk is done with the request
        ffi::wakeup(disk.done_chan(id));

        disk.used_idx = disk.used_idx.wrapping_add(1);
    }
}
