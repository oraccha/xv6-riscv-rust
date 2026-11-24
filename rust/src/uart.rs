//! low-level driver for 16550a UART.
//!
//! Rust port of kernel/uart.c. The transmit state lives in a
//! `SpinLock<Tx>`, so it can only be touched with the lock held.

use core::ffi::{c_char, c_int, c_void};
use core::ptr;

use crate::ffi;
use crate::param::UART0;
use crate::printk::{PANICKED, PANICKING};
use crate::spinlock::{SpinLock, pop_off, push_off};
use core::sync::atomic::Ordering;

// the UART control registers.
// some have different meanings for read vs write.
// see http://byterunner.com/16550.html
const RHR: usize = 0; // receive holding register (for input bytes)
const THR: usize = 0; // transmit holding register (for output bytes)
const IER: usize = 1; // interrupt enable register
const IER_RX_ENABLE: u8 = 1 << 0; // receiver interrupts
const IER_TX_ENABLE: u8 = 1 << 1; // transmit interrupts
const FCR: usize = 2; // FIFO control register
const FCR_FIFO_ENABLE: u8 = 1 << 0;
const FCR_FIFO_CLEAR: u8 = 3 << 1; // clear the content of the two FIFOs
const ISR: usize = 2; // interrupt status register
const LCR: usize = 3; // line control register
const LCR_EIGHT_BITS: u8 = 3 << 0;
const LCR_BAUD_LATCH: u8 = 1 << 7; // special mode to set baud rate
const LSR: usize = 5; // line status register
const LSR_RX_READY: u8 = 1 << 0; // input is waiting to be read from RHR
const LSR_TX_IDLE: u8 = 1 << 5; // THR can accept another character to send

// the UART control registers are memory-mapped
// at address UART0.
fn read_reg(reg: usize) -> u8 {
    unsafe { ptr::read_volatile((UART0 + reg) as *const u8) }
}

fn write_reg(reg: usize, v: u8) {
    unsafe { ptr::write_volatile((UART0 + reg) as *mut u8, v) }
}

// for transmission.
struct Tx {
    busy: bool, // is the UART busy sending?
}

static TX: SpinLock<Tx> = SpinLock::new(c"uart", Tx { busy: false });

// &TX_CHAN is the "wait channel"
static TX_CHAN: u8 = 0;

fn tx_chan() -> *mut c_void {
    &raw const TX_CHAN as *mut c_void
}

fn panicking() -> bool {
    PANICKING.load(Ordering::Relaxed)
}

fn panicked() -> bool {
    PANICKED.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn uartinit() {
    // disable interrupts.
    write_reg(IER, 0x00);

    // special mode to set baud rate.
    write_reg(LCR, LCR_BAUD_LATCH);

    // LSB for baud rate of 38.4K.
    write_reg(0, 0x03);

    // MSB for baud rate of 38.4K.
    write_reg(1, 0x00);

    // leave set-baud mode,
    // and set word length to 8 bits, no parity.
    write_reg(LCR, LCR_EIGHT_BITS);

    // reset and enable FIFOs.
    write_reg(FCR, FCR_FIFO_ENABLE | FCR_FIFO_CLEAR);

    // enable transmit and receive interrupts.
    write_reg(IER, IER_TX_ENABLE | IER_RX_ENABLE);

    // TX's lock is initialized statically; no initlock() needed.
}

// transmit buf[] to the uart. it blocks if the
// uart is busy, so it cannot be called from
// interrupts, only from write() system calls.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uartwrite(buf: *const c_char, n: c_int) {
    let buf = unsafe { core::slice::from_raw_parts(buf as *const u8, n.max(0) as usize) };

    let mut tx = TX.lock();
    for &c in buf {
        while tx.busy {
            // wait for a UART interrupt to set busy to false.
            // sleep_prepare() runs with the lock held, so a wakeup
            // between release and sleep() is not lost.
            unsafe { ffi::sleep_prepare(tx_chan()) };
            drop(tx);
            unsafe { ffi::sleep() };
            tx = TX.lock();
        }
        write_reg(THR, c);
        tx.busy = true;
    }
}

// write a byte to the uart without using
// interrupts, for use by kernel printk() and
// to echo characters. it spins waiting for the uart's
// output register to be empty.
#[unsafe(no_mangle)]
pub extern "C" fn uartputc_sync(c: c_int) {
    if !panicking() {
        push_off();
    }

    if panicked() {
        loop {
            core::hint::spin_loop();
        }
    }

    // wait for UART to set Transmit Holding Empty in LSR.
    while read_reg(LSR) & LSR_TX_IDLE == 0 {}
    write_reg(THR, c as u8);

    if !panicking() {
        pop_off();
    }
}

// try to read one input character from the UART.
// return None if none is waiting.
fn uartgetc() -> Option<u8> {
    // is input ready?
    if read_reg(LSR) & LSR_RX_READY != 0 {
        Some(read_reg(RHR))
    } else {
        None
    }
}

// handle a uart interrupt, raised because input has
// arrived, or the uart is ready for more output, or
// both. called from devintr().
#[unsafe(no_mangle)]
pub extern "C" fn uartintr() {
    read_reg(ISR); // acknowledge the interrupt

    {
        let mut tx = TX.lock();
        if read_reg(LSR) & LSR_TX_IDLE != 0 {
            // UART finished transmitting; wake up sending thread.
            tx.busy = false;
            unsafe { ffi::wakeup(tx_chan()) };
        }
    }

    // read and process incoming characters, if any.
    while let Some(c) = uartgetc() {
        crate::console::consoleintr(c as c_int);
    }
}
