//! sync: write the file system's cached blocks to the disk.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

entry!(main);

fn main(_args: Args) -> i32 {
    let _ = sync();
    0
}
