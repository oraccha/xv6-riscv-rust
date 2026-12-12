//! ln: make a hard link.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

entry!(main);

fn main(args: Args) -> i32 {
    if args.len() != 3 {
        eprintln!("Usage: ln old new");
        exit(1);
    }
    if link(&args[1], &args[2]).is_err() {
        eprintln!("link {} {}: failed", io::show(&args[1]), io::show(&args[2]));
    }
    0
}
