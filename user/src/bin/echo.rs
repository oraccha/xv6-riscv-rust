//! echo: print the arguments.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

entry!(main);

fn main(args: Args) -> i32 {
    for i in 1..args.len() {
        let _ = write(STDOUT, args[i].to_bytes());
        let _ = write(STDOUT, if i + 1 < args.len() { b" " } else { b"\n" });
    }
    0
}
