//! Console input and output, to the uart.
//! Reads are line at a time.
//! Implements special input characters:
//!   newline -- end of line
//!   control-h -- backspace
//!   control-u -- kill line
//!   control-d -- end of file
//!   control-p -- print process list
//!
//! Rust port of kernel/console.c. The input line buffer lives in a
//! `SpinLock<Cons>`.

use core::ffi::{c_char, c_int, c_void};

use crate::ffi;
use crate::file::devsw;
use crate::spinlock::SpinLock;
use crate::uart::{uartinit, uartputc_sync, uartwrite};

const BACKSPACE: c_int = 0x100; // erase the last output character
const CONSOLE: usize = 1; // major device number of the console (file.h)

// Control-x
const fn ctrl(x: u8) -> c_int {
    (x - b'@') as c_int
}

//
// send one character to the uart, but don't use
// interrupts or sleep(). safe to be called from
// interrupts, e.g. by printk and to echo input
// characters.
//
#[unsafe(no_mangle)]
pub extern "C" fn consputc(c: c_int) {
    if c == BACKSPACE {
        // if the user typed backspace, overwrite with a space.
        uartputc_sync(b'\x08' as c_int);
        uartputc_sync(b' ' as c_int);
        uartputc_sync(b'\x08' as c_int);
    } else {
        uartputc_sync(c);
    }
}

const INPUT_BUF_SIZE: u32 = 128;

/// input circular buffer
struct Cons {
    buf: [u8; INPUT_BUF_SIZE as usize],
    r: u32, // Read index
    w: u32, // Write index
    e: u32, // Edit index
}

impl Cons {
    fn at(&self, i: u32) -> u8 {
        self.buf[(i % INPUT_BUF_SIZE) as usize]
    }

    // consoleread() sleeps on &cons.r.
    fn read_chan(&self) -> *mut c_void {
        &raw const self.r as *mut c_void
    }
}

static CONS: SpinLock<Cons> = SpinLock::new(
    c"cons",
    Cons {
        buf: [0; INPUT_BUF_SIZE as usize],
        r: 0,
        w: 0,
        e: 0,
    },
);

//
// user write() system calls to the console go here.
// uses sleep() and UART interrupts.
//
unsafe extern "C" fn consolewrite(user_src: c_int, src: usize, n: c_int) -> c_int {
    let mut buf = [0u8; 32]; // move batches from user space to uart.
    let mut i = 0;

    while i < n {
        let nn = (n - i).min(buf.len() as c_int);
        let r = unsafe { ffi::either_copyin(buf.as_mut_ptr() as *mut c_void, user_src, src + i as usize, nn as usize) };
        if r == -1 {
            break;
        }
        unsafe { uartwrite(buf.as_ptr() as *const c_char, nn) };
        i += nn;
    }

    i
}

//
// user read()s from the console go here.
// copy (up to) a whole input line to dst.
// user_dst indicates whether dst is a user
// or kernel address.
//
unsafe extern "C" fn consoleread(user_dst: c_int, dst: usize, n: c_int) -> c_int {
    let target = n;
    let (mut dst, mut n) = (dst, n);

    let mut cons = CONS.lock();
    while n > 0 {
        // wait until interrupt handler has put some
        // input into cons.buffer.
        while cons.r == cons.w {
            if unsafe { ffi::killed(ffi::myproc()) } != 0 {
                return -1;
            }
            unsafe { ffi::sleep_prepare(cons.read_chan()) };
            drop(cons);
            unsafe { ffi::sleep() };
            cons = CONS.lock();
        }

        let c = cons.at(cons.r);
        cons.r = cons.r.wrapping_add(1);

        if c as c_int == ctrl(b'D') {
            // end-of-file
            if n < target {
                // Save ^D for next time, to make sure
                // caller gets a 0-byte result.
                cons.r = cons.r.wrapping_sub(1);
            }
            break;
        }

        // copy the input byte to the user-space buffer.
        if unsafe { ffi::either_copyout(user_dst, dst, &raw const c as *const c_void, 1) } == -1 {
            break;
        }

        dst += 1;
        n -= 1;

        if c == b'\n' {
            // a whole line has arrived, return to
            // the user-level read().
            break;
        }
    }

    target - n
}

//
// the console input interrupt handler.
// uartintr() calls this for each input character.
// do erase/kill processing, append to cons.buf,
// wake up consoleread() if a whole line has arrived.
//
#[unsafe(no_mangle)]
pub extern "C" fn consoleintr(c: c_int) {
    let mut cons = CONS.lock();

    const CTRL_P: c_int = ctrl(b'P');
    const CTRL_U: c_int = ctrl(b'U');
    const CTRL_H: c_int = ctrl(b'H');
    const DELETE: c_int = 0x7f;

    match c {
        CTRL_P => unsafe { ffi::procdump() }, // Print process list.
        CTRL_U => {
            // Kill line.
            while cons.e != cons.w && cons.at(cons.e.wrapping_sub(1)) != b'\n' {
                cons.e = cons.e.wrapping_sub(1);
                consputc(BACKSPACE);
            }
        }
        CTRL_H | DELETE => {
            // Backspace
            if cons.e != cons.w {
                cons.e = cons.e.wrapping_sub(1);
                consputc(BACKSPACE);
            }
        }
        _ => {
            if c != 0 && cons.e.wrapping_sub(cons.r) < INPUT_BUF_SIZE {
                let c = if c == b'\r' as c_int { b'\n' as c_int } else { c };

                // echo back to the user.
                consputc(c);

                // store for consumption by consoleread().
                let e = (cons.e % INPUT_BUF_SIZE) as usize;
                cons.buf[e] = c as u8;
                cons.e = cons.e.wrapping_add(1);

                if c == b'\n' as c_int || c == ctrl(b'D') || cons.e.wrapping_sub(cons.r) == INPUT_BUF_SIZE {
                    // wake up consoleread() if a whole line (or end-of-file)
                    // has arrived.
                    cons.w = cons.e;
                    unsafe { ffi::wakeup(cons.read_chan()) };
                }
            }
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn consoleinit() {
    // CONS's lock is initialized statically.

    uartinit();

    // connect read and write system calls
    // to consoleread and consolewrite.
    unsafe {
        let console = (&raw mut devsw as *mut crate::file::Devsw).add(CONSOLE);
        (*console).read = Some(consoleread);
        (*console).write = Some(consolewrite);
    }
}
