//! Signals. An interrupt exits with 130, and a write past the file size limit
//! fails as an error instead of killing the process.
#![allow(unsafe_code, reason = "signal handlers are set through the C library")]

#[cfg(unix)]
pub fn install() {
    use std::ffi::c_int;

    const SIGINT: c_int = 2;
    // The same number on Linux and macOS.
    const SIGXFSZ: c_int = 25;
    const IGNORE: usize = 1;

    unsafe extern "C" {
        fn signal(signal: c_int, handler: usize) -> usize;
        fn _exit(status: c_int) -> !;
    }

    extern "C" fn stop(_: c_int) {
        // SAFETY: `_exit` is async-signal-safe and runs no other code.
        unsafe { _exit(130) }
    }

    // SAFETY: `stop` lives as long as the process and only calls `_exit`.
    unsafe {
        signal(SIGINT, stop as *const () as usize);
        signal(SIGXFSZ, IGNORE);
    }
}

#[cfg(not(unix))]
pub fn install() {}
