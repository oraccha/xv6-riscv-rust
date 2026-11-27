//! Pipes.
//!
//! Rust port of kernel/pipe.c. A pipe's state lives in a
//! `SpinLock<PipeState>` placed in a kalloc()ed page, which the two
//! ends share through a `PageRc`. The rest of the kernel holds the ends
//! as `PipeEnd`s, which close them when dropped; the page is freed with
//! the last one.

use crate::error::{Error, Result};
use crate::proc::Chan;
use crate::ffi;
use crate::kalloc::PageRc;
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
    fn read_chan(&self) -> Chan {
        Chan::of(&self.nread)
    }

    fn write_chan(&self) -> Chan {
        Chan::of(&self.nwrite)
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

/// One end of a pipe, which is closed when it is dropped (pipeclose).
/// The pipe's page is freed when both ends are closed.
pub struct PipeEnd {
    pi: PageRc<Pipe>,
    writable: bool,
}

/// Make a pipe, returning its read end and its write end.
pub fn pipealloc() -> Option<(PipeEnd, PipeEnd)> {
    let pi = PageRc::new(Pipe {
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
    })?;
    Some((PipeEnd { pi: pi.clone(), writable: false }, PipeEnd { pi, writable: true }))
}

impl PipeEnd {
    fn pipe(&self) -> &Pipe {
        &self.pi
    }
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        let mut st = self.pipe().state.lock();
        if self.writable {
            st.writeopen = false;
            ffi::wakeup(st.read_chan());
        } else {
            st.readopen = false;
            ffi::wakeup(st.write_chan());
        }
        // The lock is released here. Then self.pi is dropped, and with
        // the second end, the page is freed.
    }
}

impl PipeEnd {
    pub fn write(&self, addr: UserAddr, n: usize) -> Result<usize> {
        let pi = self.pipe();
        let pr = ffi::current();
        let mut i = 0;
        let mut bad = false; // a bad addr before anything was written

        let mut st = pi.state.lock();
        while i < n {
            if !st.readopen || pr.killed() {
                return Err(Error);
            }
            if st.is_full() {
                //DOC: pipewrite-full
                ffi::wakeup(st.read_chan());
                st = ffi::sleep_on(st.write_chan(), st);
            } else {
                let mut ch = [0u8];
                if pr.data().copyin(&mut ch, addr + i).is_err() {
                    bad = i == 0;
                    break;
                }
                let ch = ch[0];
                let w = st.nwrite as usize % PIPESIZE;
                st.data[w] = ch;
                st.nwrite = st.nwrite.wrapping_add(1);
                i += 1;
            }
        }
        ffi::wakeup(st.read_chan());
        if bad { Err(Error) } else { Ok(i) }
    }

    pub fn read(&self, addr: UserAddr, n: usize) -> Result<usize> {
        let pi = self.pipe();
        let pr = ffi::current();

        let mut st = pi.state.lock();
        while n > 0 && st.is_empty() && st.writeopen {
            //DOC: pipe-empty
            if pr.killed() {
                return Err(Error);
            }
            st = ffi::sleep_on(st.read_chan(), st); //DOC: piperead-sleep
        }

        let mut i = 0;
        let mut bad = false; // a bad addr before anything was read
        while i < n {
            //DOC: piperead-copy
            if st.is_empty() {
                break;
            }
            let ch = st.data[st.nread as usize % PIPESIZE];
            if pr.data().copyout(addr + i, &[ch]).is_err() {
                bad = i == 0;
                break;
            }
            st.nread = st.nread.wrapping_add(1);
            i += 1;
        }
        ffi::wakeup(st.write_chan()); //DOC: piperead-wakeup
        if bad { Err(Error) } else { Ok(i) }
    }
}
