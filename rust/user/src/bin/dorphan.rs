//! dorphan: sit in a directory that has been unlinked, for test-xv6.py
//! to check that the file system reclaims it after a crash.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

entry!(main);

fn main(args: Args) -> i32 {
    let s = io::show(&args[0]);
    if mkdir(c"dd").is_err() {
        println!("{}: mkdir dd failed", s);
        exit(1);
    }
    if chdir(c"dd").is_err() {
        println!("{}: chdir dd failed", s);
        exit(1);
    }
    if unlink(c"../dd").is_err() {
        println!("{}: unlink failed", s);
        exit(1);
    }
    println!("wait for kill and reclaim");
    // sit around until killed
    loop {
        let _ = pause(1000);
    }
}
