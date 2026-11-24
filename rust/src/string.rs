//! Rust port of kernel/string.c.
//!
//! These are the kernel's own mem*/str* routines. memset, memcpy,
//! memmove and memcmp are also the runtime symbols that rustc and gcc
//! emit calls to, so the crate is built with `#![no_builtins]` (see
//! lib.rs) to stop LLVM from turning these loops back into calls to
//! themselves.
//!
//! Length arguments: defs.h declares them as `uint`. The mem* functions
//! take `usize` here because Rust's core library calls them with a
//! 64-bit size_t. On RV64 a C `uint` argument arrives sign-extended in a
//! 64-bit register, which is the same value for every length below 2^31,
//! and xv6 never passes anything near that.

use core::ffi::{c_char, c_int, c_void};

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memset(dst: *mut c_void, c: c_int, n: usize) -> *mut c_void {
    let cdst = dst as *mut u8;
    let mut i = 0;
    while i < n {
        unsafe { *cdst.add(i) = c as u8 };
        i += 1;
    }
    dst
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcmp(v1: *const c_void, v2: *const c_void, n: usize) -> c_int {
    let mut s1 = v1 as *const u8;
    let mut s2 = v2 as *const u8;
    let mut n = n;
    while n > 0 {
        unsafe {
            if *s1 != *s2 {
                return *s1 as c_int - *s2 as c_int;
            }
            s1 = s1.add(1);
            s2 = s2.add(1);
        }
        n -= 1;
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memmove(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    if n == 0 {
        return dst;
    }

    let mut s = src as *const u8;
    let mut d = dst as *mut u8;
    let mut n = n;
    unsafe {
        if s < d as *const u8 && s.add(n) > d as *const u8 {
            // Overlapping with dst after src: copy backwards.
            s = s.add(n);
            d = d.add(n);
            while n > 0 {
                d = d.sub(1);
                s = s.sub(1);
                *d = *s;
                n -= 1;
            }
        } else {
            while n > 0 {
                *d = *s;
                d = d.add(1);
                s = s.add(1);
                n -= 1;
            }
        }
    }
    dst
}

// memcpy exists to placate GCC.  Use memmove.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcpy(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    unsafe { memmove(dst, src, n) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strncmp(p: *const c_char, q: *const c_char, n: u32) -> c_int {
    let (mut p, mut q, mut n) = (p as *const u8, q as *const u8, n);
    unsafe {
        while n > 0 && *p != 0 && *p == *q {
            n -= 1;
            p = p.add(1);
            q = q.add(1);
        }
        if n == 0 {
            return 0;
        }
        *p as c_int - *q as c_int
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strncpy(s: *mut c_char, t: *const c_char, n: c_int) -> *mut c_char {
    let os = s;
    let (mut s, mut t, mut n) = (s, t, n);
    unsafe {
        // while (n-- > 0 && (*s++ = *t++) != 0) ;
        loop {
            let more = n > 0;
            n -= 1;
            if !more {
                break;
            }
            let ch = *t;
            *s = ch;
            s = s.add(1);
            t = t.add(1);
            if ch == 0 {
                break;
            }
        }
        // while (n-- > 0) *s++ = 0;
        while n > 0 {
            n -= 1;
            *s = 0;
            s = s.add(1);
        }
    }
    os
}

// Like strncpy but guaranteed to NUL-terminate.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn safestrcpy(s: *mut c_char, t: *const c_char, n: c_int) -> *mut c_char {
    let os = s;
    if n <= 0 {
        return os;
    }
    let (mut s, mut t, mut n) = (s, t, n);
    unsafe {
        // while (--n > 0 && (*s++ = *t++) != 0) ;
        loop {
            n -= 1;
            if n <= 0 {
                break;
            }
            let ch = *t;
            *s = ch;
            s = s.add(1);
            t = t.add(1);
            if ch == 0 {
                break;
            }
        }
        *s = 0;
    }
    os
}

// defs.h returns int; Rust's runtime expects size_t. On RV64 the int is
// sign-extended into a 64-bit register, the same value for any string
// shorter than 2^31 bytes, so the two are compatible in practice.
#[allow(suspicious_runtime_symbol_definitions)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn strlen(s: *const c_char) -> c_int {
    let mut n = 0;
    unsafe {
        while *s.add(n as usize) != 0 {
            n += 1;
        }
    }
    n
}
