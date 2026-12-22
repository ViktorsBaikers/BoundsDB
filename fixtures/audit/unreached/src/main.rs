//! One call of each class, behind an argument that no journey passes.

use std::ffi::{c_char, c_int, c_void};

fn main() {
    if std::env::args().any(|a| a == "--never-passed") {
        process();
        load(c"libsqlite3.so");
        foreign();
    }
}

fn process() {
    let _ = std::process::Command::new("sqlite3").status();
}

fn load(library: &std::ffi::CStr) {
    unsafe extern "C" {
        fn dlopen(file: *const c_char, mode: c_int) -> *mut c_void;
    }
    // SAFETY: a NUL-terminated name; the handle is not used.
    unsafe { dlopen(library.as_ptr(), 2) };
}

fn foreign() {
    unsafe extern "C" {
        fn getppid() -> c_int;
    }
    // SAFETY: the call has no preconditions.
    unsafe { getppid() };
}
