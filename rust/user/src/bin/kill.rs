//! kill: kill processes by pid.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

entry!(main);

fn main(args: Args) -> i32 {
    if args.len() < 2 {
        eprintln!("usage: kill pid...");
        exit(1);
    }
    for a in args.iter().skip(1) {
        let _ = kill(atoi(a.to_bytes()));
    }
    0
}
