//! Pipes.
//!
//! Rust port of kernel/pipe.c. A pipe's state lives in a
//! `SpinLock<PipeState>` placed in a kalloc()ed page. The rest of the
//! kernel holds its two ends as `PipeEnd`s, which close it when dropped.

use core::ffi::{c_int, c_void};
use core::ptr::{self, NonNull};

use crate::ffi;
use crate::kalloc::{kalloc, kfree};
use crate::param::PGSIZE;
use crate::spinlock::SpinLock;
use crate::vm::UserAddr;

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

/// One end of a pipe, which is closed when it is dropped (pipeclose).
/// The pipe's page is freed when both ends are closed.
pub struct PipeEnd {
    pi: NonNull<Pipe>,
    writable: bool,
}

// The pipe's state is behind its spin lock, and the page stays
// allocated while either end exists.
unsafe impl Send for PipeEnd {}
unsafe impl Sync for PipeEnd {}

/// Make a pipe, returning its read end and its write end.
pub fn pipealloc() -> Option<(PipeEnd, PipeEnd)> {
    let pi = kalloc()?.cast::<Pipe>();
    // pi is a fresh page, big enough for a Pipe (checked above).
    unsafe {
        ptr::write(
            pi.as_ptr(),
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
        )
    };
    Some((PipeEnd { pi, writable: false }, PipeEnd { pi, writable: true }))
}

impl PipeEnd {
    fn pipe(&self) -> &Pipe {
        // The page is freed only when both ends have been dropped.
        unsafe { self.pi.as_ref() }
    }
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        let free = {
            let mut st = self.pipe().state.lock();
            if self.writable {
                st.writeopen = false;
                ffi::wakeup(st.read_chan());
            } else {
                st.readopen = false;
                ffi::wakeup(st.write_chan());
            }
            !st.readopen && !st.writeopen
        }; // lock released here, before the page can be freed.

        if free {
            // Both ends are gone, so nothing uses the page.
            unsafe { kfree(self.pi.cast()) };
        }
    }
}

impl PipeEnd {
    pub fn write(&self, addr: UserAddr, n: c_int) -> c_int {
        let pi = self.pipe();
        let pr = ffi::current();
        let mut i: c_int = 0;

        let mut st = pi.state.lock();
        while i < n {
            if !st.readopen || pr.killed() {
                return -1;
            }
            if st.is_full() {
                //DOC: pipewrite-full
                ffi::wakeup(st.read_chan());
                ffi::sleep_prepare(st.write_chan());
                drop(st);
                ffi::sleep();
                st = pi.state.lock();
            } else {
                let mut ch = [0u8];
                let r = pr.data().copyin(&mut ch, addr + i as usize);
                let ch = ch[0];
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
        ffi::wakeup(st.read_chan());
        i
    }

    pub fn read(&self, addr: UserAddr, n: c_int) -> c_int {
        let pi = self.pipe();
        let pr = ffi::current();

        let mut st = pi.state.lock();
        while n > 0 && st.is_empty() && st.writeopen {
            //DOC: pipe-empty
            if pr.killed() {
                return -1;
            }
            ffi::sleep_prepare(st.read_chan()); //DOC: piperead-sleep
            drop(st);
            ffi::sleep();
            st = pi.state.lock();
        }

        let mut i: c_int = 0;
        while i < n {
            //DOC: piperead-copy
            if st.is_empty() {
                break;
            }
            let ch = st.data[st.nread as usize % PIPESIZE];
            let r = pr.data().copyout(addr + i as usize, &[ch]);
            if r == -1 {
                if i == 0 {
                    i = -1;
                }
                break;
            }
            st.nread = st.nread.wrapping_add(1);
            i += 1;
        }
        ffi::wakeup(st.write_chan()); //DOC: piperead-wakeup
        i
    }
}
