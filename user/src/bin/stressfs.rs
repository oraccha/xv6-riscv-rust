//! stressfs: five processes write and read files at the same time.
//!
//! (Written to show a race in an old IDE driver: moving the acquire in
//! iderw after the loop that appends to the queue.)

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

use core::ffi::CStr;

entry!(main);

fn main(_args: Args) -> i32 {
    let mut path = *b"stressfs0\0";
    let mut data = [b'a'; 512];

    println!("stressfs starting");

    let mut i = 0;
    while i < 4 {
        if matches!(fork(), Ok(pid) if pid > 0) {
            break;
        }
        i += 1;
    }

    println!("write {}", i);

    path[8] += i as u8;
    let path = CStr::from_bytes_with_nul(&path).unwrap();
    let fd = open(path, O_CREATE | O_RDWR).unwrap_or(Fd(-1));
    for _ in 0..20 {
        let _ = write(fd, &data);
    }
    let _ = close(fd);

    println!("read");

    let fd = open(path, O_RDONLY).unwrap_or(Fd(-1));
    for _ in 0..20 {
        let _ = read(fd, &mut data);
    }
    let _ = close(fd);

    let _ = wait();
    0
}
