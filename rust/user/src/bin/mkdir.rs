//! mkdir: make directories.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

entry!(main);

fn main(args: Args) -> i32 {
    if args.len() < 2 {
        eprintln!("Usage: mkdir files...");
        exit(1);
    }
    for a in args.iter().skip(1) {
        if mkdir(a).is_err() {
            eprintln!("mkdir: {} failed to create", io::show(a));
            break;
        }
    }
    0
}
