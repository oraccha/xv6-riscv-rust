//! rm: remove files.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

entry!(main);

fn main(args: Args) -> i32 {
    if args.len() < 2 {
        eprintln!("Usage: rm files...");
        exit(1);
    }
    for a in args.iter().skip(1) {
        if unlink(a).is_err() {
            eprintln!("rm: {} failed to delete", io::show(a));
            break;
        }
    }
    0
}
