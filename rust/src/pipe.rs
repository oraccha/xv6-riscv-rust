//! Pipes.
//!
//! Rust port of kernel/pipe.c. Only this file looks inside a pipe (the
//! rest of the kernel holds an opaque `struct pipe *`), so the pipe is a
//! Rust type: its state lives in a `SpinLock<PipeState>` placed in a
//! kalloc()ed page.

use core::ffi::{c_char, c_int, c_void};
use core::ptr;

use crate::ffi;
use crate::file::{FD_PIPE, File, fileclose, filealloc};
use crate::kalloc::{kalloc, kfree};
use crate::param::PGSIZE;
use crate::spinlock::SpinLock;
use crate::vm::{copyin, copyout};

const PIPESIZE: usize = 512;

struct PipeState {
    data: [u8; PIPESIZE],
    nread: u32,      // number of bytes read
    nwrite: u32,     // number of bytes written
    readopen: bool,  // read fd is still open
    writeopen: bool, // write fd is still open
}

impl PipeState {
    // Readers sleep on &nread, writers on &nwrite.
    fn read_chan(&self) -> *mut c_void {
        &raw const self.nread as *mut c_void
    }

    fn write_chan(&self) -> *mut c_void {
        &raw const self.nwrite as *mut c_void
    }

    fn is_full(&self) -> bool {
        self.nwrite == self.nread.wrapping_add(PIPESIZE as u32)
    }

    fn is_empty(&self) -> bool {
        self.nread == self.nwrite
    }
}

pub struct Pipe {
    state: SpinLock<PipeState>,
}

const _: () = assert!(core::mem::size_of::<Pipe>() <= PGSIZE);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pipealloc(f0: *mut *mut File, f1: *mut *mut File) -> c_int {
    unsafe {
        *f0 = filealloc();
        *f1 = if (*f0).is_null() { ptr::null_mut() } else { filealloc() };
        let pi = if (*f1).is_null() { ptr::null_mut() } else { kalloc() as *mut Pipe };

        if pi.is_null() {
            // bad: undo whatever was allocated.
            if !(*f0).is_null() {
                fileclose(*f0);
            }
            if !(*f1).is_null() {
                fileclose(*f1);
            }
            return -1;
        }

        ptr::write(
            pi,
            Pipe {
                state: SpinLock::new(
                    c"pipe",
                    PipeState {
                        data: [0; PIPESIZE],
                        nread: 0,
                        nwrite: 0,
                        readopen: true,
                        writeopen: true,
                    },
                ),
            },
        );

        for (f, readable) in [(*f0, true), (*f1, false)] {
            (*f).ty = FD_PIPE;
            (*f).readable = readable as c_char;
            (*f).writable = !readable as c_char;
            (*f).pipe = pi as *mut c_void;
        }
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pipeclose(pi: *mut Pipe, writable: c_int) {
    let free = {
        let mut st = unsafe { (*pi).state.lock() };
        if writable != 0 {
            st.writeopen = false;
            unsafe { ffi::wakeup(st.read_chan()) };
        } else {
            st.readopen = false;
            unsafe { ffi::wakeup(st.write_chan()) };
        }
        !st.readopen && !st.writeopen
    }; // lock released here, before the page can be freed.

    if free {
        kfree(pi as *mut c_void);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pipewrite(pi: *mut Pipe, addr: usize, n: c_int) -> c_int {
    let pi = unsafe { &*pi };
    let pr = unsafe { ffi::myproc() };
    let mut i: c_int = 0;

    let mut st = pi.state.lock();
    while i < n {
        if !st.readopen || unsafe { ffi::killed(pr) } != 0 {
            return -1;
        }
        if st.is_full() {
            //DOC: pipewrite-full
            unsafe {
                ffi::wakeup(st.read_chan());
                ffi::sleep_prepare(st.write_chan());
            }
            drop(st);
            unsafe { ffi::sleep() };
            st = pi.state.lock();
        } else {
            let mut ch: u8 = 0;
            let r = unsafe {
                copyin((*pr).pagetable, (*pr).sz, &raw mut ch as *mut c_char, addr + i as usize, 1)
            };
            if r == -1 {
                if i == 0 {
                    i = -1;
                }
                break;
            }
            let w = st.nwrite as usize % PIPESIZE;
            st.data[w] = ch;
            st.nwrite = st.nwrite.wrapping_add(1);
            i += 1;
        }
    }
    unsafe { ffi::wakeup(st.read_chan()) };
    i
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn piperead(pi: *mut Pipe, addr: usize, n: c_int) -> c_int {
    let pi = unsafe { &*pi };
    let pr = unsafe { ffi::myproc() };

    let mut st = pi.state.lock();
    while n > 0 && st.is_empty() && st.writeopen {
        //DOC: pipe-empty
        if unsafe { ffi::killed(pr) } != 0 {
            return -1;
        }
        unsafe { ffi::sleep_prepare(st.read_chan()) }; //DOC: piperead-sleep
        drop(st);
        unsafe { ffi::sleep() };
        st = pi.state.lock();
    }

    let mut i: c_int = 0;
    while i < n {
        //DOC: piperead-copy
        if st.is_empty() {
            break;
        }
        let ch = st.data[st.nread as usize % PIPESIZE];
        let r = unsafe { copyout((*pr).pagetable, (*pr).sz, addr + i as usize, &raw const ch as *const c_char, 1) };
        if r == -1 {
            if i == 0 {
                i = -1;
            }
            break;
        }
        st.nread = st.nread.wrapping_add(1);
        i += 1;
    }
    unsafe { ffi::wakeup(st.write_chan()) }; //DOC: piperead-wakeup
    i
}
