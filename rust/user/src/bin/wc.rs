//! wc: count lines, words and bytes.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

entry!(main);

fn wc(fd: Fd, name: &[u8]) {
    let mut buf = [0u8; 512];
    let (mut l, mut w, mut c) = (0, 0, 0);
    let mut inword = false;
    loop {
        let n = match read(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => {
                println!("wc: read error");
                exit(1);
            }
        };
        for &b in &buf[..n] {
            c += 1;
            if b == b'\n' {
                l += 1;
            }
            // as strchr(" \r\t\n\v", b) in C: NUL is not a separator
            if b" \r\t\n\x0b".contains(&b) {
                inword = false;
            } else if !inword {
                w += 1;
                inword = true;
            }
        }
    }
    println!("{} {} {} {}", l, w, c, io::Bytes(name));
}

fn main(args: Args) -> i32 {
    if args.len() <= 1 {
        wc(STDIN, b"");
        return 0;
    }
    for a in args.iter().skip(1) {
        let Ok(fd) = open(a, O_RDONLY) else {
            println!("wc: cannot open {}", io::show(a));
            exit(1);
        };
        wc(fd, a.to_bytes());
        let _ = close(fd);
    }
    0
}
