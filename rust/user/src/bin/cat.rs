//! cat: copy files, or the standard input, to the standard output.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

entry!(main);

fn cat(fd: Fd) {
    let mut buf = [0u8; 512];
    loop {
        match read(fd, &mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if write(STDOUT, &buf[..n]) != Ok(n) {
                    eprintln!("cat: write error");
                    exit(1);
                }
            }
            Err(_) => {
                eprintln!("cat: read error");
                exit(1);
            }
        }
    }
}

fn main(args: Args) -> i32 {
    if args.len() <= 1 {
        cat(STDIN);
        return 0;
    }
    for a in args.iter().skip(1) {
        let Ok(fd) = open(a, O_RDONLY) else {
            eprintln!("cat: cannot open {}", io::show(a));
            exit(1);
        };
        cat(fd);
        let _ = close(fd);
    }
    0
}
