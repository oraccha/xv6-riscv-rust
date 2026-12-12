//! init: the first user program. Opens the console and keeps a shell
//! running on it.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

entry!(main);

fn main(_args: Args) -> i32 {
    if open(c"console", O_RDWR).is_err() {
        let _ = mknod(c"console", CONSOLE, 0);
        let _ = open(c"console", O_RDWR);
    }
    let _ = dup(STDIN); // stdout
    let _ = dup(STDIN); // stderr

    loop {
        println!("init: starting sh");
        let pid = match fork() {
            Ok(0) => {
                let _ = exec(c"sh", &[c"sh"]);
                println!("init: exec sh failed");
                exit(1);
            }
            Ok(pid) => pid,
            Err(_) => {
                println!("init: fork failed");
                exit(1);
            }
        };
        loop {
            // wait() returns if the shell exits, or if a parentless
            // process exits.
            match wait() {
                Ok((wpid, _)) if wpid == pid => break, // the shell exited; restart it
                Ok(_) => {}                            // a parentless process; do nothing
                Err(_) => {
                    println!("init: wait returned an error");
                    exit(1);
                }
            }
        }
    }
}
