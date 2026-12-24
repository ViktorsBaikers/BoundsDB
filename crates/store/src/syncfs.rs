//! Saves the whole file system of an open file.
#![allow(unsafe_code, reason = "the standard library has no syncfs")]

use std::ffi::c_int;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

unsafe extern "C" {
    // Safe to call: it takes no pointer, and a wrong descriptor only gives EBADF.
    safe fn syncfs(fd: c_int) -> c_int;
}

pub(crate) fn save_all(file: &File) -> io::Result<()> {
    match syncfs(file.as_raw_fd()) {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}
