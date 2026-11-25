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

use core::ffi::{c_int, c_void};

use crate::ffi;
use crate::spinlock::SpinLock;
use crate::vm::UserAddr;
use crate::uart::{uartinit, uartputc_sync, uartwrite};

const BACKSPACE: c_int = 0x100; // erase the last output character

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
pub fn consputc(c: c_int) {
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
pub fn consolewrite(src: UserAddr, n: c_int) -> c_int {
    let mut buf = [0u8; 32]; // move batches from user space to uart.
    let mut i = 0;

    while i < n {
        let nn = (n - i).min(buf.len() as c_int);
        if ffi::current().data().copyin(&mut buf[..nn as usize], src + i as usize) < 0 {
            break;
        }
        uartwrite(&buf[..nn as usize]);
        i += nn;
    }

    i
}

//
// user read()s from the console go here.
// copy (up to) a whole input line to the user address dst.
//
pub fn consoleread(dst: UserAddr, n: c_int) -> c_int {
    let target = n;
    let (mut dst, mut n) = (dst, n);

    let mut cons = CONS.lock();
    while n > 0 {
        // wait until interrupt handler has put some
        // input into cons.buffer.
        while cons.r == cons.w {
            if ffi::current().killed() {
                return -1;
            }
            ffi::sleep_prepare(cons.read_chan());
            drop(cons);
            ffi::sleep();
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
        if ffi::current().data().copyout(dst, &[c]) < 0 {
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
pub fn consoleintr(c: c_int) {
    let mut cons = CONS.lock();

    const CTRL_P: c_int = ctrl(b'P');
    const CTRL_U: c_int = ctrl(b'U');
    const CTRL_H: c_int = ctrl(b'H');
    const DELETE: c_int = 0x7f;

    match c {
        CTRL_P => ffi::procdump(), // Print process list.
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
                    ffi::wakeup(cons.read_chan());
                }
            }
        }
    }
}

pub fn consoleinit() {
    // CONS's lock is initialized statically.

    uartinit();

    // The read and write system calls reach consoleread and
    // consolewrite through file.rs's DEVSW, which names them statically.
}
