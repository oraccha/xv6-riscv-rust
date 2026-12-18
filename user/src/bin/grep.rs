//! grep: print the lines that match a pattern. Only ^ . * $ are
//! special.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

entry!(main);

fn grep(pattern: &[u8], fd: Fd) {
    let mut buf = [0u8; 1024];
    let mut m = 0;
    loop {
        let n = match read(fd, &mut buf[m..1023]) {
            Ok(n) if n > 0 => n,
            _ => break,
        };
        m += n;
        let mut p = 0;
        while let Some(q) = buf[p..m].iter().position(|&c| c == b'\n') {
            let line = &buf[p..p + q];
            if matches(pattern, line) {
                let _ = write(STDOUT, &buf[p..p + q + 1]);
            }
            p += q + 1;
        }
        buf.copy_within(p..m, 0);
        m -= p;
    }
}

fn main(args: Args) -> i32 {
    if args.len() <= 1 {
        eprintln!("usage: grep pattern [file ...]");
        exit(1);
    }
    let pattern = args[1].to_bytes();
    if args.len() <= 2 {
        grep(pattern, STDIN);
        return 0;
    }
    for a in args.iter().skip(2) {
        let Ok(fd) = open(a, O_RDONLY) else {
            println!("grep: cannot open {}", io::show(a));
            exit(1);
        };
        grep(pattern, fd);
        let _ = close(fd);
    }
    0
}

// The regexp matcher from Kernighan and Pike, The Practice of
// Programming, chapter 9. A line ends at its first NUL, as in C.

fn matches(re: &[u8], text: &[u8]) -> bool {
    let text = match text.iter().position(|&c| c == 0) {
        Some(n) => &text[..n],
        None => text,
    };
    if let [b'^', rest @ ..] = re {
        return matchhere(rest, text);
    }
    // must look at the empty string too
    (0..=text.len()).any(|i| matchhere(re, &text[i..]))
}

/// Does re match at the beginning of text?
fn matchhere(re: &[u8], text: &[u8]) -> bool {
    match re {
        [] => true,
        [c, b'*', rest @ ..] => matchstar(*c, rest, text),
        [b'$'] => text.is_empty(),
        [c, rest @ ..] => match text {
            [t, trest @ ..] if *c == b'.' || c == t => matchhere(rest, trest),
            _ => false,
        },
    }
}

/// Does c*re match at the beginning of text? (* matches zero or more.)
fn matchstar(c: u8, re: &[u8], text: &[u8]) -> bool {
    let mut t = text;
    loop {
        if matchhere(re, t) {
            return true;
        }
        match t {
            [x, rest @ ..] if *x == c || c == b'.' => t = rest,
            _ => return false,
        }
    }
}
