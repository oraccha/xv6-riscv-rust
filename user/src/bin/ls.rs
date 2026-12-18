//! ls: list files and directories.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use xv6_user::*;

use core::ffi::CStr;
use core::fmt;

entry!(main);

/// The last element of a path, padded with blanks to DIRSIZ.
struct Name<'a>(&'a [u8]);

impl fmt::Display for Name<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let p = self.0;
        let name = match p.iter().rposition(|&c| c == b'/') {
            Some(i) => &p[i + 1..],
            None => p,
        };
        write!(f, "{}", io::Bytes(name))?;
        for _ in name.len()..DIRSIZ {
            f.write_str(" ")?;
        }
        Ok(())
    }
}

fn ls(path: &CStr) {
    let Ok(fd) = open(path, O_RDONLY) else {
        eprintln!("ls: cannot open {}", io::show(path));
        return;
    };
    let st = match fstat(fd) {
        Ok(st) => st,
        Err(_) => {
            eprintln!("ls: cannot stat {}", io::show(path));
            let _ = close(fd);
            return;
        }
    };
    match st.ty {
        T_DEVICE | T_FILE => {
            println!("{} {} {} {}", Name(path.to_bytes()), st.ty, st.ino, st.size as i32);
        }
        T_DIR => {
            let path = path.to_bytes();
            let mut buf = [0u8; 512];
            if path.len() + 1 + DIRSIZ + 1 > buf.len() {
                println!("ls: path too long");
            } else {
                buf[..path.len()].copy_from_slice(path);
                buf[path.len()] = b'/';
                let p = path.len() + 1;
                let mut de = [0u8; Dirent::SIZE];
                while read(fd, &mut de) == Ok(Dirent::SIZE) {
                    let de = Dirent::from_bytes(&de);
                    if de.inum == 0 {
                        continue;
                    }
                    buf[p..p + DIRSIZ].copy_from_slice(&de.name);
                    buf[p + DIRSIZ] = 0;
                    let name = CStr::from_bytes_until_nul(&buf).unwrap();
                    match stat(name) {
                        Ok(st) => println!("{} {} {} {}", Name(name.to_bytes()), st.ty, st.ino, st.size as i32),
                        Err(_) => println!("ls: cannot stat {}", io::show(name)),
                    }
                }
            }
        }
        _ => {}
    }
    let _ = close(fd);
}

fn main(args: Args) -> i32 {
    if args.len() < 2 {
        ls(c".");
        return 0;
    }
    for a in args.iter().skip(1) {
        ls(a);
    }
    0
}
