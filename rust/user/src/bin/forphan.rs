//! forphan: leave an open file that has been unlinked, for
//! test-xv6.py to check that the file system reclaims it after a crash.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

entry!(main);

fn main(args: Args) -> i32 {
    let s = io::show(&args[0]);
    let ff = c"file0";
    let Ok(fd) = open(ff, O_CREATE | O_WRONLY) else {
        println!("{}: open failed", s);
        exit(1);
    };
    let Ok(st) = fstat(fd) else {
        eprintln!("{}: cannot stat {}", s, "ff");
        exit(1);
    };
    if unlink(ff).is_err() {
        println!("{}: unlink failed", s);
        exit(1);
    }
    if open(ff, O_RDONLY).is_ok() {
        println!("{}: open successed", s);
        exit(1);
    }
    println!("wait for kill and reclaim {}", st.ino);
    // sit around until killed
    loop {
        let _ = pause(1000);
    }
}
