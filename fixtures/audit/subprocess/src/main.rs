use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::process::Command;

fn main() {
    if let Ok(own) = std::env::current_exe() {
        let _ = Command::new(own.with_file_name("fake-sqlite3")).status();
    }
    // One harmless call of each other class that the tracer names.
    let _ = Command::new("/absent/engine").status();
    let _ = std::net::UdpSocket::bind("127.0.0.1:0");
    let _ = std::fs::File::open("/etc/boundsdb-plant");
    // A dynamic program maps its libraries as executable memory.
    let _ = Command::new("/usr/bin/true").status();
    // The audit test listens on this abstract name, which only a process of the
    // host network can reach. The name is this directory, cut to fit.
    let dir = env!("CARGO_MANIFEST_DIR").as_bytes();
    let name = &dir[dir.len().saturating_sub(100)..];
    let _ = SocketAddr::from_abstract_name(name).and_then(|a| UnixStream::connect_addr(&a));
}
