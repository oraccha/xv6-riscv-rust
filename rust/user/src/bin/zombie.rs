//! zombie: create a zombie process that must be reparented at exit.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

entry!(main);

fn main(_args: Args) -> i32 {
    if matches!(fork(), Ok(pid) if pid > 0) {
        let _ = pause(5); // let the child exit before the parent
    }
    0
}
