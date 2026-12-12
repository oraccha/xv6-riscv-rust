//! mkfs: make an xv6 file system image holding the given files.
//!
//!     mkfs fs.img files...
//!
//! A port of mkfs.c. It runs on the build machine, not on xv6, and uses
//! the kernel's own definitions of the on-disk format (the fs_layout
//! crate). The image is built in memory and written out at the end; it
//! is byte for byte the one mkfs.c makes.

#![forbid(unsafe_code)]

use std::fs::File;
use std::io::{Read, Write};
use std::process;

use fs_layout::{
    BPB, BSIZE, DINODE_SIZE, DIRSIZ, Dinode, Dirent, FSMAGIC, FSSIZE, IPB, LOGBLOCKS, MAXFILE,
    NDIRECT, NINDIRECT, ROOTINO, Superblock, T_DIR, T_FILE,
};

const NINODES: u32 = 200;

/// Print what failed and why, and exit, like mkfs.c's die().
fn die(what: &str, err: std::io::Error) -> ! {
    eprintln!("{what}: {err}");
    process::exit(1)
}

struct Image {
    disk: Vec<u8>,
    sb: Superblock,
    freeinode: u32,
    freeblock: u32,
}

impl Image {
    fn block(&self, b: u32) -> &[u8] {
        let start = b as usize * BSIZE;
        &self.disk[start..start + BSIZE]
    }

    fn block_mut(&mut self, b: u32) -> &mut [u8] {
        let start = b as usize * BSIZE;
        &mut self.disk[start..start + BSIZE]
    }

    /// Where inode inum is in the image.
    fn inode_at(&self, inum: u32) -> usize {
        self.sb.iblock(inum) as usize * BSIZE + (inum as usize % IPB) * DINODE_SIZE
    }

    fn rinode(&self, inum: u32) -> Dinode {
        let at = self.inode_at(inum);
        Dinode::from_bytes(self.disk[at..at + DINODE_SIZE].try_into().unwrap())
    }

    fn winode(&mut self, inum: u32, din: &Dinode) {
        let at = self.inode_at(inum);
        self.disk[at..at + DINODE_SIZE].copy_from_slice(&din.to_bytes());
    }

    fn ialloc(&mut self, ty: i16) -> u32 {
        let inum = self.freeinode;
        self.freeinode += 1;
        let din = Dinode { ty, nlink: 1, ..Dinode::default() };
        self.winode(inum, &din);
        inum
    }

    fn alloc_block(&mut self) -> u32 {
        let b = self.freeblock;
        self.freeblock += 1;
        b
    }

    /// Append data to inode inum, allocating blocks as it grows.
    fn iappend(&mut self, inum: u32, mut data: &[u8]) {
        let mut din = self.rinode(inum);
        let mut off = din.size as usize;
        while !data.is_empty() {
            let fbn = off / BSIZE;
            assert!(fbn < MAXFILE, "file too large");
            let x = if fbn < NDIRECT {
                if din.addrs[fbn] == 0 {
                    din.addrs[fbn] = self.alloc_block();
                }
                din.addrs[fbn]
            } else {
                if din.addrs[NDIRECT] == 0 {
                    din.addrs[NDIRECT] = self.alloc_block();
                }
                let ind = din.addrs[NDIRECT];
                let at = (fbn - NDIRECT) * 4;
                debug_assert!(fbn - NDIRECT < NINDIRECT);
                let entry = |img: &Image| {
                    u32::from_le_bytes(img.block(ind)[at..at + 4].try_into().unwrap())
                };
                if entry(self) == 0 {
                    let b = self.alloc_block();
                    self.block_mut(ind)[at..at + 4].copy_from_slice(&b.to_le_bytes());
                }
                entry(self)
            };
            let n1 = data.len().min((fbn + 1) * BSIZE - off);
            let start = off - fbn * BSIZE;
            self.block_mut(x)[start..start + n1].copy_from_slice(&data[..n1]);
            data = &data[n1..];
            off += n1;
        }
        din.size = off as u32;
        self.winode(inum, &din);
    }

    fn append_dirent(&mut self, dir: u32, inum: u32, name: &[u8]) {
        let mut de = Dirent { inum: inum as u16, ..Dirent::EMPTY };
        de.name[..name.len()].copy_from_slice(name);
        self.iappend(dir, &de.to_bytes());
    }

    /// Mark the first `used` blocks as in use in the bitmap.
    fn balloc(&mut self, used: u32) {
        println!("balloc: first {used} blocks have been allocated");
        assert!(used < BPB);
        let bmap = self.sb.bmapstart;
        let buf = self.block_mut(bmap);
        for i in 0..used as usize {
            buf[i / 8] |= 1 << (i % 8);
        }
        println!("balloc: write bitmap block at sector {bmap}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: mkfs fs.img files...");
        process::exit(1);
    }

    // Disk layout:
    // [ boot block | sb block | log | inode blocks | free bit map | data blocks ]
    let nbitmap = FSSIZE / BPB + 1;
    let ninodeblocks = NINODES / IPB as u32 + 1;
    let nlog = LOGBLOCKS as u32 + 1; // Header followed by LOGBLOCKS data blocks.
    let nmeta = 2 + nlog + ninodeblocks + nbitmap; // boot, sb, log, inode, bitmap
    let nblocks = FSSIZE - nmeta; // data blocks

    let mut out = File::create(&args[1]).unwrap_or_else(|e| die(&args[1], e));

    let sb = Superblock {
        magic: FSMAGIC,
        size: FSSIZE,
        nblocks,
        ninodes: NINODES,
        nlog,
        logstart: 2,
        inodestart: 2 + nlog,
        bmapstart: 2 + nlog + ninodeblocks,
    };

    println!(
        "nmeta {nmeta} (boot, super, log blocks {nlog}, inode blocks {ninodeblocks}, bitmap blocks {nbitmap}) blocks {nblocks} total {FSSIZE}"
    );

    let mut img = Image {
        disk: vec![0; FSSIZE as usize * BSIZE],
        sb,
        freeinode: 1,
        freeblock: nmeta, // the first free block that we can allocate
    };
    img.block_mut(1)[..sb.to_bytes().len()].copy_from_slice(&sb.to_bytes());

    let rootino = img.ialloc(T_DIR);
    assert_eq!(rootino, ROOTINO);
    img.append_dirent(rootino, rootino, b".");
    img.append_dirent(rootino, rootino, b"..");

    for path in &args[2..] {
        // get rid of "user/"
        let short = path.strip_prefix("user/").unwrap_or(path);
        assert!(!short.contains('/'), "{path}: not in the top directory");

        let mut data = Vec::new();
        File::open(path)
            .and_then(|mut f| f.read_to_end(&mut data))
            .unwrap_or_else(|e| die(path, e));

        // Skip leading _ in name when writing to file system.
        // The binaries are named _rm, _cat, etc. to keep the
        // build operating system from trying to execute them
        // in place of system binaries like rm and cat.
        let name = short.strip_prefix('_').unwrap_or(short).as_bytes();
        assert!(name.len() <= DIRSIZ, "{path}: name longer than {DIRSIZ} bytes");

        let inum = img.ialloc(T_FILE);
        img.append_dirent(rootino, inum, name);
        // mkfs.c appends a block at a time; the result is the same.
        img.iappend(inum, &data);
    }

    // fix size of root inode dir
    let mut din = img.rinode(rootino);
    din.size = (din.size / BSIZE as u32 + 1) * BSIZE as u32;
    img.winode(rootino, &din);

    let used = img.freeblock;
    img.balloc(used);

    out.write_all(&img.disk).unwrap_or_else(|e| die("write", e));
}
