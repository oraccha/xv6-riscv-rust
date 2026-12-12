//! Formatted output (printf.c): `print!`, `println!`, `eprint!`,
//! `eprintln!` and `fprint!(fd, ...)`.
//!
//! printf.c writes one byte per write(); these collect each call's
//! output in a small buffer on the stack and write it in as few calls
//! as fit. They never allocate, so a program may print while it manages
//! its own memory (grind).

use core::fmt;

use crate::sys::{Fd, write};

struct FdWriter {
    fd: Fd,
    buf: [u8; 128],
    n: usize,
}

impl FdWriter {
    fn flush(&mut self) {
        if self.n > 0 {
            let _ = write(self.fd, &self.buf[..self.n]);
            self.n = 0;
        }
    }
}

impl fmt::Write for FdWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &c in s.as_bytes() {
            if self.n == self.buf.len() {
                self.flush();
            }
            self.buf[self.n] = c;
            self.n += 1;
        }
        Ok(())
    }
}

#[doc(hidden)]
pub fn _print(fd: Fd, args: fmt::Arguments) {
    let mut w = FdWriter { fd, buf: [0; 128], n: 0 };
    let _ = fmt::Write::write_fmt(&mut w, args);
    w.flush();
}

/// Bytes shown as text, for names and arguments, which need not be
/// UTF-8 (invalid bytes show as U+FFFD).
pub struct Bytes<'a>(pub &'a [u8]);

impl fmt::Display for Bytes<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for chunk in self.0.utf8_chunks() {
            f.write_str(chunk.valid())?;
            if !chunk.invalid().is_empty() {
                f.write_str("\u{FFFD}")?;
            }
        }
        Ok(())
    }
}

/// A C string shown as text: `show(arg)`.
pub fn show(s: &core::ffi::CStr) -> Bytes<'_> {
    Bytes(s.to_bytes())
}

#[macro_export]
macro_rules! fprint {
    ($fd:expr, $($arg:tt)*) => { $crate::io::_print($fd, format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => { $crate::io::_print($crate::STDOUT, format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($arg:tt)*) => { $crate::io::_print($crate::STDOUT, format_args!("{}\n", format_args!($($arg)*))) };
}

#[macro_export]
macro_rules! eprint {
    ($($arg:tt)*) => { $crate::io::_print($crate::STDERR, format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! eprintln {
    () => { $crate::eprint!("\n") };
    ($($arg:tt)*) => { $crate::io::_print($crate::STDERR, format_args!("{}\n", format_args!($($arg)*))) };
}
