use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// One test at a time: a child holds a copy of each lock of this process between
/// fork and exec.
fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Temp {
        let path = std::env::temp_dir().join(format!("boundsdb-d-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Temp(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tool(command: &str, path: &Path) -> Command {
    let mut tool = Command::new(env!("CARGO_BIN_EXE_boundsdb"));
    tool.arg(command).arg(path);
    tool
}

/// A command that exits 0, with its output and its notices.
fn run(command: &str, path: &Path, more: &[&str]) -> (String, String) {
    let out = tool(command, path).args(more).output().unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{command} {more:?}: {err}");
    (String::from_utf8(out.stdout).unwrap(), err)
}

fn is_notice(line: &str, kind: &str) {
    let start = "{\"schema\":\"boundsdb.notice/1\",\"message\":";
    assert!(line.starts_with(start), "{line}");
    assert!(line.contains("\"action\":\""), "{line}");
    assert!(line.contains(&format!("\"kind\":\"{kind}\"")), "{line}");
}

fn tear(path: &Path) {
    let log = path.join("log-00000001");
    let mut log = fs::File::options().append(true).open(log).unwrap();
    log.write_all(b"torn").unwrap();
}

#[test]
fn sql_prints_open_notices_on_stderr() {
    let _alone = alone();
    let temp = Temp::new("notices");
    let path = temp.0.join("db");
    run("init", &path, &[]);
    run("sql", &path, &["-c", "CREATE TABLE t (a BIGINT)"]);
    let (answer, silent) = run("sql", &path, &["-c", "SELECT a FROM t ORDER BY a"]);
    assert_eq!(silent, "");

    tear(&path);
    let (out, err) = run("sql", &path, &["-c", "SELECT a FROM t ORDER BY a"]);
    assert_eq!(out, answer);
    assert_eq!(err.lines().count(), 1, "{err}");
    is_notice(err.trim_end(), "TAIL_DISCARDED");
    assert!(err.contains("\"length\":\"4\""), "{err}");

    // Stored: a later command lists it and does not warn again.
    let (health, err) = run("doctor", &path, &[]);
    assert_eq!(err, "");
    assert!(health.contains("\"kind\":\"TAIL_DISCARDED\""), "{health}");
    // And `doctor` warns when it is the command that opens.
    tear(&path);
    let (health, err) = run("doctor", &path, &[]);
    is_notice(err.trim_end(), "TAIL_DISCARDED");
    assert!(health.contains("\"kind\":\"TAIL_DISCARDED\""), "{health}");
}

#[test]
fn failed_closing_checkpoint_is_a_notice() {
    let _alone = alone();
    let temp = Temp::new("checkpoint");
    let path = temp.0.join("db");
    run("init", &path, &[]);
    let mut child = tool("sql", &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"CREATE TABLE t (a BIGINT);\n").unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut committed = String::new();
    out.read_line(&mut committed).unwrap();
    assert!(committed.ends_with('\n'), "{committed}");

    // The store is open now; nothing can write its checkpoint file.
    let blocked = path.join("tmp-checkpoint");
    fs::create_dir(&blocked).unwrap();
    drop(input);
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(0), "{err}");
    assert_eq!(err.lines().count(), 1, "{err}");
    is_notice(err.trim_end(), "CHECKPOINT_FAILED");
    assert!(
        err.contains("every commit reported so far is durable"),
        "{err}"
    );

    fs::remove_dir(blocked).unwrap();
    let (health, err) = run("doctor", &path, &[]);
    assert_eq!(err, "");
    assert!(
        health.contains("\"revision\":\"1\",\"checkpoint_revision\":\"0\""),
        "{health}"
    );
}
