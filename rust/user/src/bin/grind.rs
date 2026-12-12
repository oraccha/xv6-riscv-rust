//! grind: run random system calls in parallel, forever.

#![no_std]
#![no_main]
#![deny(unsafe_code)] // but one: shrinking memory with sbrk (see what 16)

extern crate alloc;

use alloc::vec;

use xv6_user::*;

entry!(main);

/// The Park-Miller generator, as in FreeBSD's rand():
/// x = (7^5 * x) mod (2^31 - 1), without overflowing 31 bits, from
/// "Random number generators: good ones are hard to find", CACM 31(10),
/// 1988.
#[derive(Clone, Copy)]
struct Rand(u64);

impl Rand {
    fn next(&mut self) -> i32 {
        // to [1, 0x7ffffffe]
        let x = (self.0 % 0x7ffffffe) as i64 + 1;
        let hi = x / 127773;
        let lo = x % 127773;
        let mut x = 16807 * lo - 2836 * hi;
        if x < 0 {
            x += 0x7fffffff;
        }
        // to [0, 0x7ffffffd]
        x -= 1;
        self.0 = x as u64;
        x as i32
    }
}

fn fork_or_die() -> i32 {
    match fork() {
        Ok(pid) => pid,
        Err(_) => {
            println!("grind: fork failed");
            exit(1);
        }
    }
}

fn go(which_child: i32, mut rand: Rand) -> ! {
    let mut fd = Fd(-1);
    // Allocated before break0: nothing allocates after it, so shrinking
    // back to break0 frees only what this loop grew.
    let mut buf = vec![0u8; 999];
    let break0 = brk();
    let mut iters: u64 = 0;

    let _ = mkdir(c"grindir");
    if chdir(c"grindir").is_err() {
        println!("grind: chdir grindir failed");
        exit(1);
    }
    let _ = chdir(c"/");

    loop {
        iters += 1;
        if iters % 500 == 0 {
            let _ = write(STDOUT, if which_child != 0 { b"B" } else { b"A" });
        }
        match rand.next() % 23 {
            1 => {
                let _ = close(open(c"grindir/../a", O_CREATE | O_RDWR).unwrap_or(Fd(-1)));
            }
            2 => {
                let _ = close(open(c"grindir/../grindir/../b", O_CREATE | O_RDWR).unwrap_or(Fd(-1)));
            }
            3 => {
                let _ = unlink(c"grindir/../a");
            }
            4 => {
                if chdir(c"grindir").is_err() {
                    println!("grind: chdir grindir failed");
                    exit(1);
                }
                let _ = unlink(c"../b");
                let _ = chdir(c"/");
            }
            5 => {
                let _ = close(fd);
                fd = open(c"/grindir/../a", O_CREATE | O_RDWR).unwrap_or(Fd(-1));
            }
            6 => {
                let _ = close(fd);
                fd = open(c"/./grindir/./../b", O_CREATE | O_RDWR).unwrap_or(Fd(-1));
            }
            7 => {
                let _ = write(fd, &buf);
            }
            8 => {
                let _ = read(fd, &mut buf);
            }
            9 => {
                let _ = mkdir(c"grindir/../a");
                let _ = close(open(c"a/../a/./a", O_CREATE | O_RDWR).unwrap_or(Fd(-1)));
                let _ = unlink(c"a/a");
            }
            10 => {
                let _ = mkdir(c"/../b");
                let _ = close(open(c"grindir/../b/b", O_CREATE | O_RDWR).unwrap_or(Fd(-1)));
                let _ = unlink(c"b/b");
            }
            11 => {
                let _ = unlink(c"b");
                let _ = link(c"../grindir/./../a", c"../b");
            }
            12 => {
                let _ = unlink(c"../grindir/../a");
                let _ = link(c".././b", c"/grindir/../a");
            }
            13 => {
                if fork_or_die() == 0 {
                    exit(0);
                }
                let _ = wait();
            }
            14 => {
                if fork_or_die() == 0 {
                    let _ = fork();
                    let _ = fork();
                    exit(0);
                }
                let _ = wait();
            }
            15 => {
                let _ = sbrk_grow(6011);
            }
            16 => {
                let now = brk();
                if now > break0 {
                    // SAFETY: nothing uses the memory above break0: this
                    // loop allocates nothing (println! does not
                    // allocate), so it is only what `what 15` grew.
                    #[allow(unsafe_code)]
                    let _ = unsafe { sbrk(-((now - break0) as i32)) };
                }
            }
            17 => {
                let pid = fork_or_die();
                if pid == 0 {
                    let _ = close(open(c"a", O_CREATE | O_RDWR).unwrap_or(Fd(-1)));
                    exit(0);
                }
                if chdir(c"../grindir/..").is_err() {
                    println!("grind: chdir failed");
                    exit(1);
                }
                let _ = kill(pid);
                let _ = wait();
            }
            18 => {
                if fork_or_die() == 0 {
                    let _ = kill(getpid());
                    exit(0);
                }
                let _ = wait();
            }
            19 => {
                let Ok((r, w)) = pipe() else {
                    println!("grind: pipe failed");
                    exit(1);
                };
                if fork_or_die() == 0 {
                    let _ = fork();
                    let _ = fork();
                    if write(w, b"x") != Ok(1) {
                        println!("grind: pipe write failed");
                    }
                    let mut c = [0u8];
                    if read(r, &mut c) != Ok(1) {
                        println!("grind: pipe read failed");
                    }
                    exit(0);
                }
                let _ = close(r);
                let _ = close(w);
                let _ = wait();
            }
            20 => {
                if fork_or_die() == 0 {
                    let _ = unlink(c"a");
                    let _ = mkdir(c"a");
                    let _ = chdir(c"a");
                    let _ = unlink(c"../a");
                    let _ = open(c"x", O_CREATE | O_RDWR); // left open: the file is unlinked while open
                    let _ = unlink(c"x");
                    exit(0);
                }
                let _ = wait();
            }
            21 => {
                let _ = unlink(c"c");
                // should always succeed. check that there are free
                // i-nodes, file descriptors, blocks.
                let Ok(fd1) = open(c"c", O_CREATE | O_RDWR) else {
                    println!("grind: create c failed");
                    exit(1);
                };
                if write(fd1, b"x") != Ok(1) {
                    println!("grind: write c failed");
                    exit(1);
                }
                let Ok(st) = fstat(fd1) else {
                    println!("grind: fstat failed");
                    exit(1);
                };
                if st.size != 1 {
                    println!("grind: fstat reports wrong size {}", st.size as i32);
                    exit(1);
                }
                if st.ino > 200 {
                    println!("grind: fstat reports crazy i-number {}", st.ino);
                    exit(1);
                }
                let _ = close(fd1);
                let _ = unlink(c"c");
            }
            22 => pipeline(),
            _ => {}
        }
    }
}

/// echo hi | cat
fn pipeline() {
    let (Ok(aa), Ok(bb)) = (pipe(), pipe()) else {
        eprintln!("grind: pipe failed");
        exit(1);
    };
    let pid1 = fork();
    if pid1 == Ok(0) {
        let _ = close(bb.0);
        let _ = close(bb.1);
        let _ = close(aa.0);
        let _ = close(STDOUT);
        if dup(aa.1) != Ok(STDOUT) {
            eprintln!("grind: dup failed");
            exit(1);
        }
        let _ = close(aa.1);
        let _ = exec(c"grindir/../echo", &[c"echo", c"hi"]);
        eprintln!("grind: echo: not found");
        exit(2);
    } else if pid1.is_err() {
        eprintln!("grind: fork failed");
        exit(3);
    }
    let pid2 = fork();
    if pid2 == Ok(0) {
        let _ = close(aa.1);
        let _ = close(bb.0);
        let _ = close(STDIN);
        if dup(aa.0) != Ok(STDIN) {
            eprintln!("grind: dup failed");
            exit(4);
        }
        let _ = close(aa.0);
        let _ = close(STDOUT);
        if dup(bb.1) != Ok(STDOUT) {
            eprintln!("grind: dup failed");
            exit(5);
        }
        let _ = close(bb.1);
        let _ = exec(c"/cat", &[c"cat"]);
        eprintln!("grind: cat: not found");
        exit(6);
    } else if pid2.is_err() {
        eprintln!("grind: fork failed");
        exit(7);
    }
    let _ = close(aa.0);
    let _ = close(aa.1);
    let _ = close(bb.1);
    let mut buf = [0u8; 4];
    for i in 0..3 {
        let _ = read(bb.0, &mut buf[i..i + 1]);
    }
    let _ = close(bb.0);
    let st1 = wait().map_or(-1, |(_, s)| s);
    let st2 = wait().map_or(-1, |(_, s)| s);
    let got = &buf[..buf.iter().position(|&c| c == 0).unwrap_or(4)];
    if st1 != 0 || st2 != 0 || got != b"hi\n" {
        println!("grind: exec pipeline failed {} {} \"{}\"", st1, st2, io::Bytes(got));
        exit(1);
    }
}

fn iter(rand: Rand) -> ! {
    let _ = unlink(c"a");
    let _ = unlink(c"b");

    let pid1 = fork_or_die();
    if pid1 == 0 {
        go(0, Rand(rand.0 ^ 31));
    }
    let pid2 = fork_or_die();
    if pid2 == 0 {
        go(1, Rand(rand.0 ^ 7177));
    }

    let st1 = wait().map_or(-1, |(_, s)| s);
    if st1 != 0 {
        let _ = kill(pid1);
        let _ = kill(pid2);
    }
    let _ = wait();
    exit(0)
}

fn main(_args: Args) -> i32 {
    let mut rand = Rand(1);
    loop {
        match fork() {
            Ok(0) => iter(rand),
            Ok(_) => {
                let _ = wait();
            }
            Err(_) => {}
        }
        let _ = pause(20);
        rand.0 += 1;
    }
}
