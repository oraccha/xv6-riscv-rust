//! forktest: fork must fail gracefully when the process table is full.
//! It prints with write() alone, to stay small, as the C version does.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

entry!(main);

const N: i32 = 1000;

fn print(s: &str) {
    let _ = write(STDOUT, s.as_bytes());
}

fn forktest() {
    print("fork test\n");
    let mut n = 0;
    while n < N {
        match fork() {
            Err(_) => break,
            Ok(0) => exit(0),
            Ok(_) => n += 1,
        }
    }
    if n == N {
        print("fork claimed to work N times!\n");
        exit(1);
    }
    while n > 0 {
        if wait().is_err() {
            print("wait stopped early\n");
            exit(1);
        }
        n -= 1;
    }
    if wait().is_ok() {
        print("wait got too many\n");
        exit(1);
    }
    print("fork test OK\n");
}

fn main(_args: Args) -> i32 {
    forktest();
    0
}
