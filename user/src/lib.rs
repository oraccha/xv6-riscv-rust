//! The xv6 user library in Rust: what user/ulib.c, usys.pl, printf.c and
//! umalloc.c are for the C programs.
//!
//! - `sys`: the system calls, as safe functions over `&CStr`, slices and
//!   `Result`.
//! - `print!` and friends: formatted output to a file descriptor.
//! - the heap (a port of umalloc.c), so programs can use `alloc`.
//! - `entry!`: the program's entry point, with its arguments as `Args`.
//!
//! All of the unsafe code is here; the programs need none, except grind,
//! which shrinks its own memory with sbrk.

#![no_std]

extern crate alloc;

mod heap;
pub mod io;
pub mod sys;

pub use sys::*;

use core::ffi::{CStr, c_char};

/// The program's arguments, as exec() passed them.
#[derive(Clone, Copy)]
pub struct Args {
    argc: usize,
    argv: *const *const c_char,
}

impl Args {
    /// # Safety
    /// argv must point to argc valid C strings that live as long as
    /// the process, as exec() leaves them on the user stack.
    pub unsafe fn new(argc: i32, argv: *const *const c_char) -> Args {
        Args { argc: argc.max(0) as usize, argv }
    }

    pub fn len(&self) -> usize {
        self.argc
    }

    pub fn is_empty(&self) -> bool {
        self.argc == 0
    }

    pub fn get(&self, i: usize) -> Option<&'static CStr> {
        if i >= self.argc {
            return None;
        }
        // SAFETY: i < argc, and the strings live as long as the process
        // (see new()).
        Some(unsafe { CStr::from_ptr(*self.argv.add(i)) })
    }

    pub fn iter(&self) -> impl Iterator<Item = &'static CStr> + '_ {
        (0..self.argc).filter_map(|i| self.get(i))
    }
}

impl core::ops::Index<usize> for Args {
    type Output = CStr;
    fn index(&self, i: usize) -> &CStr {
        self.get(i).expect("argument index out of range")
    }
}

/// Define the program's entry point: `entry!(main)` with
/// `fn main(args: Args) -> i32`. Returning from main exits with its
/// value, as ulib.c's start() does.
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        #[unsafe(no_mangle)]
        extern "C" fn _start(argc: i32, argv: *const *const core::ffi::c_char) -> ! {
            // SAFETY: the kernel's exec() passes argc and argv like this.
            let args = unsafe { $crate::Args::new(argc, argv) };
            let status: i32 = $main(args);
            $crate::exit(status)
        }
    };
}

/// C's atoi(): the leading decimal digits as a number (no sign).
pub fn atoi(s: &[u8]) -> i32 {
    let mut n: i32 = 0;
    for &c in s.iter().take_while(|c| c.is_ascii_digit()) {
        n = n.wrapping_mul(10).wrapping_add((c - b'0') as i32);
    }
    n
}

/// Read a line from fd 0 into buf, up to and including '\n' or '\r', at
/// most buf.len() - 1 bytes, like ulib.c's gets(). Returns the bytes
/// read; none at end of file.
pub fn gets(buf: &mut [u8]) -> &[u8] {
    let mut i = 0;
    while i + 1 < buf.len() {
        let mut c = [0u8];
        match read(STDIN, &mut c) {
            Ok(1) => {}
            _ => break,
        }
        buf[i] = c[0];
        i += 1;
        if c[0] == b'\n' || c[0] == b'\r' {
            break;
        }
    }
    &buf[..i]
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    eprintln!("panic: {}", info);
    exit(1)
}
