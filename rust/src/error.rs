//! Errors.
//!
//! An xv6 system call that fails returns -1, with no error code, so
//! there is just one error. Kernel functions that can fail return a
//! `Result`, and syscall() turns an `Err` into the user's -1.
//! (Lookups that just find nothing, like namei(), return an Option.)

/// A failed operation: -1 to the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error;

pub type Result<T> = core::result::Result<T, Error>;

/// Ok(()) if b, else Err(Error), for the checks that are bools (like
/// dirlink()'s).
pub fn check(b: bool) -> Result<()> {
    if b { Ok(()) } else { Err(Error) }
}
