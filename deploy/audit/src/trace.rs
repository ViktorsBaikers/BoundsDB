//! Runs one command of the artifact: isolated under bubblewrap, or as a child
//! that this process traces, to record the programs, sockets and files it asks
//! the kernel for. It covers the executed paths only.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct Trace {
    pub programs: BTreeSet<String>,
    pub sockets: BTreeSet<String>,
    pub files: BTreeSet<String>,
    pub findings: BTreeSet<String>,
    /// Program, socket and file calls seen.
    pub calls: u64,
    /// The path calls among them that named the database.
    pub database: u64,
}

pub struct Output {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Standard streams go to files, so that a full pipe cannot stop the child.
fn streams(command: &mut Command, scratch: &Path) -> Result<(), String> {
    let file = |name| File::create(scratch.join(name)).map_err(|e| format!("{name}: {e}"));
    command
        .stdin(Stdio::null())
        .stdout(file("stdout")?)
        .stderr(file("stderr")?);
    Ok(())
}

fn output(scratch: &Path, success: bool) -> Output {
    let read = |name| {
        let bytes = fs::read(scratch.join(name)).unwrap_or_default();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    Output {
        success,
        stdout: read("stdout"),
        stderr: read("stderr"),
    }
}

/// No network, and a root that holds the artifact and the data directory only.
pub fn isolated(
    artifact: &Path,
    data: &Path,
    scratch: &Path,
    args: &[&str],
) -> Result<Output, String> {
    let mut command = Command::new("bwrap");
    command
        .args([
            "--unshare-all",
            "--die-with-parent",
            "--clearenv",
            "--ro-bind",
        ])
        .arg(artifact)
        .arg("/artifact")
        .arg("--bind")
        .arg(data)
        .args([
            "/data",
            "--remount-ro",
            "/",
            "--chdir",
            "/data",
            "/artifact",
        ])
        .args(args);
    streams(&mut command, scratch)?;
    let mut child = command
        .spawn()
        .map_err(|e| format!("bwrap did not start: {e}"))?;
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return Ok(output(scratch, status.success()));
        }
        if started.elapsed() > DEADLINE {
            let _ = child.kill();
            let _ = child.wait();
            return Err("the command did not finish in time".into());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub fn traced(
    _: &Path,
    _: &Path,
    _: &Path,
    _: &[&str],
    _: &BTreeSet<PathBuf>,
    _: &mut Trace,
) -> Result<Output, String> {
    Err("child tracing is implemented on Linux x86-64 only".into())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use linux::traced;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[expect(
    unsafe_code,
    reason = "a child is traced through `ptrace`, `waitpid` and `kill`"
)]
mod linux {
    use super::*;
    use std::ffi::{c_int, c_long, c_uint, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileExt;
    use std::os::unix::process::CommandExt;
    use std::path::Component;

    unsafe extern "C" {
        fn ptrace(request: c_uint, ...) -> c_long;
        fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
        fn kill(pid: c_int, signal: c_int) -> c_int;
    }

    const TRACEME: c_uint = 0;
    const SYSCALL: c_uint = 24;
    const SETOPTIONS: c_uint = 0x4200;
    const GET_SYSCALL_INFO: c_uint = 0x420e;
    // TRACESYSGOOD, TRACEFORK, TRACEVFORK, TRACECLONE, TRACEEXEC, EXITKILL
    const OPTIONS: usize = 1 | 2 | 4 | 8 | 0x10 | 0x10_0000;
    const ECHILD: i32 = 10;
    const CLONE_UNTRACED: u64 = 0x0080_0000;
    const WNOHANG: c_int = 1;
    const WALL: c_int = 0x4000_0000;
    const SIGTRAP: c_int = 5;
    const SIGKILL: c_int = 9;
    const SIGSTOP: c_int = 19;
    const X86_64: u32 = 0xc000_003e;
    const AT_FDCWD: i32 = -100;

    #[repr(C)]
    #[derive(Default)]
    struct SyscallInfo {
        op: u8,
        pad: [u8; 3],
        arch: u32,
        instruction: u64,
        stack: u64,
        nr: u64,
        args: [u64; 6],
        rest: [u64; 2],
    }

    fn resume(pid: c_int, signal: c_int) {
        // SAFETY: no memory is passed. A tracee that has just died is reported
        // by the next wait, so the result is not needed.
        unsafe { ptrace(SYSCALL, pid, 0usize, signal as usize) };
    }

    pub fn traced(
        artifact: &Path,
        data: &Path,
        scratch: &Path,
        args: &[&str],
        allowed: &BTreeSet<PathBuf>,
        trace: &mut Trace,
    ) -> Result<Output, String> {
        let mut command = Command::new(artifact);
        command.args(args).current_dir(data).env_clear();
        streams(&mut command, scratch)?;
        // SAFETY: the closure makes one system call between fork and exec.
        unsafe {
            command.pre_exec(|| match ptrace(TRACEME, 0, 0usize, 0usize) {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        let child = command
            .spawn()
            .map_err(|e| format!("the artifact did not start under the tracer: {e}"))?;
        let main = child.id() as c_int;
        let mut status = 0;
        // SAFETY: `status` is a live integer for every wait below.
        let stopped = unsafe { waitpid(main, &mut status, 0) };
        // SAFETY: no memory is passed.
        if stopped != main || unsafe { ptrace(SETOPTIONS, main, 0usize, OPTIONS) } == -1 {
            // SAFETY: the child is not reaped yet, so its number is still its own.
            unsafe { kill(main, SIGKILL) };
            return Err("child tracing is not allowed here".into());
        }
        trace.calls += 1;
        trace.programs.insert(artifact.display().to_string());
        resume(main, 0);

        let mut live = BTreeSet::from([main]);
        let mut success = false;
        let started = Instant::now();
        let mut expired = false;
        // Until the kernel has nothing left to report: a child can be attached and
        // not yet seen when its parent exits.
        loop {
            // SAFETY: as above.
            let pid = unsafe { waitpid(-1, &mut status, WALL | WNOHANG) };
            if pid < 0 {
                match std::io::Error::last_os_error().raw_os_error() {
                    Some(ECHILD) => break,
                    _ => return Err("waiting for the traced artifact failed".into()),
                }
            }
            if !expired && started.elapsed() > DEADLINE {
                expired = true;
                trace
                    .findings
                    .insert("traced: the command did not finish in time".into());
                for &pid in &live {
                    // SAFETY: a tracee stays ours until it is reaped here.
                    unsafe { kill(pid, SIGKILL) };
                }
            }
            if pid == 0 {
                std::thread::sleep(Duration::from_micros(50));
                continue;
            }
            if status & 0xff != 0x7f {
                live.remove(&pid);
                if pid == main {
                    success = status == 0;
                }
                continue;
            }
            let signal = (status >> 8) & 0xff;
            // The first stop of a new child is the tracer's, not the program's.
            let first = live.insert(pid);
            if expired {
                // SAFETY: it is stopped, so it is still ours.
                unsafe { kill(pid, SIGKILL) };
            }
            let mut deliver = 0;
            if signal == SIGTRAP | 0x80 {
                inspect(pid, data, allowed, trace);
            } else if !(signal == SIGTRAP && status >> 16 != 0 || signal == SIGSTOP && first) {
                deliver = signal;
            }
            resume(pid, deliver);
        }
        Ok(output(scratch, success))
    }

    fn memory(pid: c_int, address: u64, length: usize) -> Vec<u8> {
        let mut bytes = vec![0; length];
        let read = File::open(format!("/proc/{pid}/mem"))
            .and_then(|memory| memory.read_at(&mut bytes, address))
            .unwrap_or(0);
        bytes.truncate(read);
        bytes
    }

    fn string(pid: c_int, address: u64) -> Option<Vec<u8>> {
        let mut text = Vec::new();
        while text.len() < 4096 {
            let at = address.checked_add(text.len() as u64)?;
            // Up to the end of the page, so that one bad page does not fail the read.
            let chunk = memory(pid, at, 4096 - (at % 4096) as usize);
            if chunk.is_empty() {
                return None;
            }
            match chunk.iter().position(|&b| b == 0) {
                Some(end) => {
                    text.extend_from_slice(&chunk[..end]);
                    return Some(text);
                }
                None => text.extend(chunk),
            }
        }
        None
    }

    fn descriptor(pid: c_int, fd: i32) -> PathBuf {
        let link = match fd {
            AT_FDCWD => format!("/proc/{pid}/cwd"),
            _ => format!("/proc/{pid}/fd/{fd}"),
        };
        fs::read_link(&link).unwrap_or_else(|_| PathBuf::from(format!("descriptor {fd}")))
    }

    /// The path argument, made absolute. `None` when the call has none: it works
    /// on a descriptor that an earlier call opened.
    fn path(pid: c_int, fd: u64, address: u64) -> Option<PathBuf> {
        if address == 0 {
            return None;
        }
        let Some(text) = string(pid, address) else {
            return Some(PathBuf::from("unreadable path"));
        };
        if text.is_empty() {
            return None;
        }
        let joined = descriptor(pid, fd as i32).join(std::ffi::OsStr::from_bytes(&text));
        let mut whole = PathBuf::new();
        for part in joined.components() {
            match part {
                Component::ParentDir => drop(whole.pop()),
                Component::CurDir => {}
                part => whole.push(part),
            }
        }
        Some(whole)
    }

    fn address(pid: c_int, address: u64, length: u64) -> String {
        let bytes = memory(pid, address, length.min(128) as usize);
        match bytes.as_slice() {
            [1, 0, name @ ..] => {
                let text = String::from_utf8_lossy(name);
                match text.strip_prefix('\0') {
                    Some(hidden) => format!("unix @{}", hidden.trim_end_matches('\0')),
                    None => format!("unix {}", text.split('\0').next().unwrap_or_default()),
                }
            }
            [2, 0, high, low, a, b, c, d, ..] => {
                format!("{a}.{b}.{c}.{d}:{}", u16::from_be_bytes([*high, *low]))
            }
            [family, ..] => format!("address family {family}"),
            [] => "unreadable address".into(),
        }
    }

    fn inspect(pid: c_int, data: &Path, allowed: &BTreeSet<PathBuf>, trace: &mut Trace) {
        let mut info = SyscallInfo::default();
        // SAFETY: the kernel writes at most the given size into `info`.
        let read = unsafe {
            ptrace(
                GET_SYSCALL_INFO,
                pid,
                size_of::<SyscallInfo>(),
                (&raw mut info).cast::<c_void>(),
            )
        };
        if read < 0 {
            let gone = std::io::Error::last_os_error().raw_os_error() == Some(3);
            if !gone {
                trace
                    .findings
                    .insert("traced: a system call could not be read".into());
            }
            return;
        }
        if info.op != 1 {
            return;
        }
        if info.arch != X86_64 || info.nr >= 0x4000_0000 {
            trace
                .findings
                .insert("traced: system call of another processor convention".into());
            return;
        }
        let a = info.args;
        let cwd = AT_FDCWD as u64;
        let (name, paths): (&str, Vec<(u64, u64)>) = match info.nr {
            59 => return program(path(pid, cwd, a[0]), trace),
            322 => {
                let target = path(pid, a[0], a[1]).or_else(|| Some(descriptor(pid, a[0] as i32)));
                return program(target, trace);
            }
            41 | 53 => {
                trace.calls += 1;
                let socket = format!("domain {} type {}", a[0], a[1] & 0xf);
                trace
                    .findings
                    .insert(format!("traced: socket opened: {socket}"));
                trace.sockets.insert(socket);
                return;
            }
            42 | 49 => {
                trace.calls += 1;
                let target = address(pid, a[1], a[2]);
                let what = if info.nr == 42 { "connect" } else { "bind" };
                trace
                    .findings
                    .insert(format!("traced: socket {what}: {target}"));
                trace.sockets.insert(format!("{what} {target}"));
                return;
            }
            // Executable memory is how a library or generated code gets in.
            9 | 10 | 329 if a[2] & 4 != 0 => {
                let what = match info.nr {
                    9 if (a[4] as i32) >= 0 => descriptor(pid, a[4] as i32).display().to_string(),
                    _ => "anonymous memory".into(),
                };
                trace
                    .findings
                    .insert(format!("traced: code loaded at run time: {what}"));
                return;
            }
            // A child that asks not to be traced would be invisible from here on.
            56 | 435 => {
                let flags = if info.nr == 56 {
                    Some(a[0])
                } else {
                    let bytes = memory(pid, a[0], 8).try_into();
                    bytes.ok().map(u64::from_le_bytes)
                };
                if flags.is_none_or(|flags| flags & CLONE_UNTRACED != 0) {
                    trace
                        .findings
                        .insert("traced: a child that cannot be traced".into());
                }
                return;
            }
            29 | 64 | 68 | 240 => {
                trace
                    .findings
                    .insert("traced: shared memory or queue call".into());
                return;
            }
            // These reach files or other processes without the calls above.
            101 | 165 | 304 | 310 | 311 | 425 | 438 => {
                trace
                    .findings
                    .insert(format!("traced: system call {} is not allowed", info.nr));
                return;
            }
            2 => ("open", vec![(cwd, a[0])]),
            4 | 6 => ("stat", vec![(cwd, a[0])]),
            21 => ("access", vec![(cwd, a[0])]),
            76 => ("truncate", vec![(cwd, a[0])]),
            80 => ("chdir", vec![(cwd, a[0])]),
            82 => ("rename", vec![(cwd, a[0]), (cwd, a[1])]),
            83 => ("mkdir", vec![(cwd, a[0])]),
            84 => ("rmdir", vec![(cwd, a[0])]),
            85 => ("creat", vec![(cwd, a[0])]),
            86 => ("link", vec![(cwd, a[0]), (cwd, a[1])]),
            87 => ("unlink", vec![(cwd, a[0])]),
            88 => ("symlink", vec![(cwd, a[0]), (cwd, a[1])]),
            89 => ("readlink", vec![(cwd, a[0])]),
            90 | 92 | 94 => ("change mode or owner", vec![(cwd, a[0])]),
            133 => ("mknod", vec![(cwd, a[0])]),
            137 => ("statfs", vec![(cwd, a[0])]),
            161 => ("chroot", vec![(cwd, a[0])]),
            257 | 437 => ("open", vec![(a[0], a[1])]),
            258 => ("mkdir", vec![(a[0], a[1])]),
            259 => ("mknod", vec![(a[0], a[1])]),
            260 | 268 => ("change mode or owner", vec![(a[0], a[1])]),
            262 | 332 => ("stat", vec![(a[0], a[1])]),
            263 => ("unlink", vec![(a[0], a[1])]),
            264 | 316 => ("rename", vec![(a[0], a[1]), (a[2], a[3])]),
            265 => ("link", vec![(a[0], a[1]), (a[2], a[3])]),
            266 => ("symlink", vec![(cwd, a[0]), (a[1], a[2])]),
            267 => ("readlink", vec![(a[0], a[1])]),
            269 | 439 => ("access", vec![(a[0], a[1])]),
            280 => ("set times", vec![(a[0], a[1])]),
            _ => return,
        };
        for (fd, pointer) in paths {
            let Some(target) = path(pid, fd, pointer) else {
                continue;
            };
            trace.calls += 1;
            trace.database += u64::from(target.starts_with(data.join("db")));
            // Resolving a path reads each directory above the database.
            let above = matches!(name, "stat" | "readlink") && data.starts_with(&target);
            let shown = match target.strip_prefix(data) {
                Ok(inside) if inside.as_os_str().is_empty() => "DATA".into(),
                Ok(inside) => format!("DATA/{}", inside.display()),
                Err(_) => {
                    if !above && !allowed.contains(&target) {
                        trace.findings.insert(format!(
                            "traced: file outside the database: {} ({name})",
                            target.display()
                        ));
                    }
                    target.display().to_string()
                }
            };
            trace.files.insert(shown);
        }
    }

    /// Any program but the artifact itself, started or only tried.
    fn program(target: Option<PathBuf>, trace: &mut Trace) {
        let target = target.map_or("unreadable path".into(), |p| p.display().to_string());
        trace.calls += 1;
        trace
            .findings
            .insert(format!("traced: program started: {target}"));
        trace.programs.insert(target);
    }
}
