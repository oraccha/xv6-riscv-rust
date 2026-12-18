//! The on-disk file system format (kernel/fs.h and the file-system
//! sizes of kernel/param.h), in one place for both the kernel and mkfs,
//! so that the image mkfs writes is the one the kernel reads.
//!
//! Disk layout:
//! [ boot block | super block | log | inode blocks |
//!                                          free bit map | data blocks ]
//!
//! The structs are `#[repr(C)]` with no padding (checked below), so the
//! kernel reads them straight out of a block buffer. mkfs runs on the
//! build machine, whose byte order may differ, so it goes through
//! `to_bytes()` and `from_bytes()`, which use RISC-V's little-endian
//! order.

#![no_std]

use core::mem::size_of;

pub const BSIZE: usize = 1024; // block size
pub const ROOTINO: u32 = 1; // root i-number
pub const FSMAGIC: u32 = 0x1020_3040;

pub const MAXOPBLOCKS: usize = 10; // max # of blocks any FS op writes
pub const LOGBLOCKS: usize = MAXOPBLOCKS * 3; // max data blocks in on-disk log
pub const FSSIZE: u32 = 2000; // size of file system in blocks

pub const NDIRECT: usize = 12;
pub const NINDIRECT: usize = BSIZE / size_of::<u32>();
pub const MAXFILE: usize = NDIRECT + NINDIRECT;

// File types (stat.h), as stored in Dinode::ty; 0 is a free inode.
pub const T_DIR: i16 = 1; // Directory
pub const T_FILE: i16 = 2; // File
pub const T_DEVICE: i16 = 3; // Device

/// The super block describes the disk layout. mkfs computes it and
/// writes it to block 1.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Superblock {
    pub magic: u32,      // Must be FSMAGIC
    pub size: u32,       // Size of file system image (blocks)
    pub nblocks: u32,    // Number of data blocks
    pub ninodes: u32,    // Number of inodes.
    pub nlog: u32,       // Number of log blocks
    pub logstart: u32,   // Block number of first log block
    pub inodestart: u32, // Block number of first inode block
    pub bmapstart: u32,  // Block number of first free map block
}

/// On-disk inode structure
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dinode {
    pub ty: i16,                   // File type
    pub major: i16,                // Major device number (T_DEVICE only)
    pub minor: i16,                // Minor device number (T_DEVICE only)
    pub nlink: i16,                // Number of links to inode in file system
    pub size: u32,                 // Size of file (bytes)
    pub addrs: [u32; NDIRECT + 1], // Data block addresses
}

/// Directory is a file containing a sequence of dirent structures.
pub const DIRSIZ: usize = 14;

/// The name field may have DIRSIZ characters and not end in a NUL
/// character.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dirent {
    pub inum: u16,
    pub name: [u8; DIRSIZ],
}

impl Dirent {
    pub const EMPTY: Dirent = Dirent { inum: 0, name: [0; DIRSIZ] };
}

pub const SUPERBLOCK_SIZE: usize = size_of::<Superblock>();
pub const DINODE_SIZE: usize = size_of::<Dinode>();
pub const DIRENT_SIZE: usize = size_of::<Dirent>();

// The sizes the C definitions have: no padding in any of the structs,
// and whole numbers of inodes and dirents per block.
const _: () = {
    assert!(SUPERBLOCK_SIZE == 8 * 4);
    assert!(DINODE_SIZE == 4 * 2 + 4 + (NDIRECT + 1) * 4);
    assert!(DIRENT_SIZE == 2 + DIRSIZ);
    assert!(BSIZE % DINODE_SIZE == 0);
    assert!(BSIZE % DIRENT_SIZE == 0);
};

/// Inodes per block.
pub const IPB: usize = BSIZE / DINODE_SIZE;

/// Bitmap bits per block
pub const BPB: u32 = (BSIZE * 8) as u32;

impl Superblock {
    /// Block containing inode i
    pub fn iblock(&self, inum: u32) -> u32 {
        inum / IPB as u32 + self.inodestart
    }

    /// Block of free map containing bit for block b
    pub fn bblock(&self, b: u32) -> u32 {
        b / BPB + self.bmapstart
    }

    pub fn to_bytes(&self) -> [u8; SUPERBLOCK_SIZE] {
        let mut b = [0; SUPERBLOCK_SIZE];
        let fields = [
            self.magic, self.size, self.nblocks, self.ninodes,
            self.nlog, self.logstart, self.inodestart, self.bmapstart,
        ];
        for (out, f) in b.chunks_exact_mut(4).zip(fields) {
            out.copy_from_slice(&f.to_le_bytes());
        }
        b
    }
}

impl Dinode {
    pub fn to_bytes(&self) -> [u8; DINODE_SIZE] {
        let mut b = [0; DINODE_SIZE];
        b[0..2].copy_from_slice(&self.ty.to_le_bytes());
        b[2..4].copy_from_slice(&self.major.to_le_bytes());
        b[4..6].copy_from_slice(&self.minor.to_le_bytes());
        b[6..8].copy_from_slice(&self.nlink.to_le_bytes());
        b[8..12].copy_from_slice(&self.size.to_le_bytes());
        for (out, a) in b[12..].chunks_exact_mut(4).zip(self.addrs) {
            out.copy_from_slice(&a.to_le_bytes());
        }
        b
    }

    pub fn from_bytes(b: &[u8; DINODE_SIZE]) -> Dinode {
        let short = |i: usize| i16::from_le_bytes([b[i], b[i + 1]]);
        let int = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        Dinode {
            ty: short(0),
            major: short(2),
            minor: short(4),
            nlink: short(6),
            size: int(8),
            addrs: core::array::from_fn(|k| int(12 + 4 * k)),
        }
    }
}

impl Dirent {
    pub fn to_bytes(&self) -> [u8; DIRENT_SIZE] {
        let mut b = [0; DIRENT_SIZE];
        b[0..2].copy_from_slice(&self.inum.to_le_bytes());
        b[2..].copy_from_slice(&self.name);
        b
    }
}
