//! logstress: stress the file system's log, with several processes
//! each writing its own file at the same time (logstress f1 f2 f3 f4).

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

extern crate alloc;
use alloc::vec;

entry!(main);

const N: usize = 250;
const SZ: usize = 2000;

fn main(args: Args) -> i32 {
    let me = io::show(&args[0]);
    for (i, a) in args.iter().enumerate().skip(1) {
        match fork() {
            Err(_) => {
                println!("{}: fork failed", me);
                exit(1);
            }
            Ok(0) => {
                let Ok(fd) = open(a, O_CREATE | O_RDWR) else {
                    println!("{}: create {} failed", me, io::show(a));
                    exit(1);
                };
                let buf = vec![b'0' + i as u8; SZ];
                for _ in 0..N {
                    match write(fd, &buf) {
                        Ok(SZ) => {}
                        r => {
                            println!("write failed {}", r.map_or(-1, |n| n as i32));
                            exit(1);
                        }
                    }
                }
                exit(0);
            }
            Ok(_) => {}
        }
    }
    for _ in 1..args.len() {
        let status = wait().map_or(0, |(_, s)| s);
        if status != 0 {
            exit(status);
        }
    }
    0
}
