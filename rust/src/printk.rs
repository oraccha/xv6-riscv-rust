//! formatted console output -- printk!, panics.
//!
//! Rust port of kernel/printk.c. Instead of a C printf-style printk(),
//! kernel messages use the printk! macro with core::fmt formatting.

use core::ffi::{CStr, c_char, c_int};
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::console::consputc;
use crate::spinlock::SpinLock;

pub static PANICKING: AtomicBool = AtomicBool::new(false); // printing a panic message
pub static PANICKED: AtomicBool = AtomicBool::new(false); // spinning forever at end of a panic

// lock to avoid interleaving concurrent printk's.
static PR: SpinLock<()> = SpinLock::new(c"pr", ());

/// Sends formatted text to the console, one character at a time.
struct Console;

impl Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            consputc(b as c_int);
        }
        Ok(())
    }
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    // While panicking, don't take the lock: the panicking CPU may
    // already hold it.
    let _lock = (!PANICKING.load(Ordering::Relaxed)).then(|| PR.lock());
    let _ = Console.write_fmt(args);
}

/// Print to the console, like the C printk() but with Rust formatting.
#[macro_export]
macro_rules! printk {
    ($($arg:tt)*) => ($crate::printk::_print(format_args!($($arg)*)));
}

/// Displays a NUL-terminated C string (e.g. a process name) byte by byte.
pub struct Cstr(pub *const c_char);

impl fmt::Display for Cstr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_null() {
            return f.write_str("(null)");
        }
        for &b in unsafe { CStr::from_ptr(self.0) }.to_bytes() {
            f.write_char(b as char)?;
        }
        Ok(())
    }
}

/// Print the panic message, freeze console output from other CPUs, and
/// spin forever.
fn panic_with(msg: fmt::Arguments) -> ! {
    PANICKING.store(true, Ordering::Relaxed);
    printk!("panic: {}\n", msg);
    PANICKED.store(true, Ordering::Relaxed); // freeze uart output from other CPUs
    loop {
        core::hint::spin_loop();
    }
}

/// The kernel's panic(), for fatal errors detected by kernel code.
pub fn kpanic(msg: &CStr) -> ! {
    panic_with(format_args!("{}", Cstr(msg.as_ptr())))
}

/// Rust panics (failed bounds checks, unwrap, ...) report where they
/// happened.
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    match info.location() {
        Some(loc) => panic_with(format_args!("{} at {}:{}", info.message(), loc.file(), loc.line())),
        None => panic_with(format_args!("{}", info.message())),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn printkinit() {
    // PR is initialized statically.
}
