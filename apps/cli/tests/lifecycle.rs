mod common;

use common::Temp;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

const HOLD: &str = "BOUNDSDB_TEST_HOLD";

fn run(args: &[&str], path: Option<&Path>) -> (i32, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_boundsdb"));
    command.args(args);
    command.args(path);
    let out = command.output().unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn succeeds(command: &str, path: &Path) -> String {
    let (exit, out, err) = run(&[command], Some(path));
    assert_eq!((exit, err.as_str()), (0, ""), "{command}: {out}");
    out
}

/// Succeeds with one notice of `kind` on standard error.
fn warns(path: &Path, kind: &str) -> String {
    let (exit, out, err) = run(&["doctor"], Some(path));
    assert_eq!((exit, err.lines().count()), (0, 1), "{out}{err}");
    let start = "{\"schema\":\"boundsdb.notice/1\",";
    assert!(err.starts_with(start), "{err}");
    assert!(err.contains(&format!("\"kind\":\"{kind}\"")), "{err}");
    out
}

fn refuses(command: &str, path: &Path, exit: i32, code: &str) -> String {
    let (status, out, err) = run(&[command], Some(path));
    let start = format!("{{\"schema\":\"boundsdb.error/1\",\"code\":\"{code}\",\"message\":");
    assert!(err.starts_with(&start), "{command}: {err}");
    assert!(err.contains("\"action\":\""), "{err}");
    assert_eq!((status, out.as_str()), (exit, ""), "{err}");
    keeps_files(&err);
    err
}

/// No message or action advises removing or emptying a directory.
fn keeps_files(error: &str) {
    for advice in ["remov", "delet", "empty the"] {
        assert!(!error.to_lowercase().contains(advice), "{error}");
    }
}

fn snapshot(dir: &Path) -> BTreeMap<OsString, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .map(|entry| (entry.file_name(), fs::read(entry.path()).unwrap()))
        .collect()
}

fn store(temp: &Temp, name: &str) -> PathBuf {
    let path = temp.0.join(name);
    succeeds("init", &path);
    path
}

fn remove(dir: &Path, names: &[&str]) {
    for name in names {
        fs::remove_file(dir.join(name)).unwrap();
    }
}

fn corrupt(path: &Path, file: &str) {
    let before = snapshot(path);
    let error = refuses("doctor", path, 5, "CORRUPT");
    assert!(error.contains(&format!("\"file\":\"{file}\"")), "{error}");
    assert_eq!(snapshot(path), before);
}

fn patch(file: &Path, at: usize, value: u8) {
    let mut bytes = fs::read(file).unwrap();
    bytes[at] = value;
    fs::write(file, bytes).unwrap();
}

#[test]
fn holder() {
    let Some(path) = std::env::var_os(HOLD) else {
        return;
    };
    let _database = boundsdb::Database::open(Path::new(&path)).unwrap();
    println!("{HOLD}");
    std::io::stdout().flush().unwrap();
    let _ = std::io::stdin().read(&mut [0]);
}

fn hold(path: &Path) -> Child {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["holder", "--exact", "--nocapture"])
        .env(HOLD, path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.as_mut().unwrap()).lines();
    assert!(lines.any(|line| line.unwrap().contains(HOLD)));
    child
}

#[test]
fn init_doctor_reopen() {
    let temp = Temp::new("reopen");
    let empty = temp.0.join("empty");
    fs::create_dir(&empty).unwrap();
    for path in [temp.0.join("absent"), empty] {
        let init = succeeds("init", &path);
        let id = init
            .strip_prefix("{\"schema\":\"boundsdb.init/1\",\"database\":\"")
            .and_then(|rest| rest.strip_suffix("\",\"format\":\"1.0\",\"revision\":\"0\"}\n"))
            .unwrap();
        assert_eq!(id.len(), 32, "{init}");
        let names: Vec<_> = snapshot(&path).into_keys().collect();
        let expected = [
            "LOCK",
            "boot-0",
            "boot-1",
            "frontier-0",
            "frontier-1",
            "log-00000001",
            "notices",
            "settled",
        ];
        assert_eq!(names, expected.map(OsString::from));
        let before = snapshot(&path);
        let doctor = format!(
            "{{\"schema\":\"boundsdb.doctor/1\",\"status\":\"ok\",\"database\":\"{id}\",\
             \"format\":\"1.0\",\"revision\":\"0\",\"checkpoint_revision\":\"0\",\
             \"log_bytes\":\"96\",\"tables\":\"0\",\"notices\":[]}}\n"
        );
        assert_eq!(succeeds("doctor", &path), doctor);
        assert_eq!(succeeds("doctor", &path), doctor);
        assert_eq!(snapshot(&path), before);

        let log = path.join("log-00000001");
        let header = fs::read(&log).unwrap();
        fs::write(&log, [header.as_slice(), b"torn"].concat()).unwrap();
        assert!(warns(&path, "TAIL_DISCARDED").contains("\"log_bytes\":\"96\""));
        assert_eq!(fs::read(&log).unwrap(), header);
        fs::write(&log, [header.as_slice(), b"BNDSFRAM", &[0; 128]].concat()).unwrap();
        assert!(warns(&path, "TAIL_DISCARDED").contains("\"log_bytes\":\"96\""));
        assert_eq!(fs::read(&log).unwrap(), header);
        fs::write(&log, &header[..95]).unwrap();
        assert!(refuses("doctor", &path, 5, "CORRUPT").contains("log-00000001"));
        fs::write(&log, header).unwrap();

        patch(&path.join("notices"), 8, 1);
        let health = warns(&path, "NOTICES_DAMAGED");
        assert!(health.contains("\"kind\":\"NOTICES_DAMAGED\""), "{health}");
        for name in ["frontier-0", "frontier-1"] {
            let record = fs::read(path.join(name)).unwrap();
            patch(&path.join(name), 40, 1);
            corrupt(&path, name);
            fs::write(path.join(name), record).unwrap();
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;

        let path = temp.0.join("full db");
        let odd = temp.0.join(std::ffi::OsStr::from_bytes(b"full\xff"));
        let steps = [
            format!("run `boundsdb doctor '{}'` to see it", path.display()),
            "run `boundsdb doctor` on the directory given to init to see it".into(),
        ];
        for (path, step) in [path, odd].iter().zip(steps) {
            let full = fs::File::options().write(true).open("/dev/full").unwrap();
            let out = Command::new(env!("CARGO_BIN_EXE_boundsdb"))
                .arg("init")
                .arg(path)
                .stdout(full)
                .output()
                .unwrap();
            let error = String::from_utf8(out.stderr).unwrap();
            assert_eq!(out.status.code(), Some(5), "{error}");
            assert!(error.contains("the database was created"), "{error}");
            assert!(error.contains(&step), "{error}");
            keeps_files(&error);
            succeeds("doctor", path);
        }

        // The step names the resolved path, not the relative one as typed.
        let full = fs::File::options().write(true).open("/dev/full").unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_boundsdb"))
            .args(["init", "relative"])
            .current_dir(&temp.0)
            .stdout(full)
            .output()
            .unwrap();
        let error = String::from_utf8(out.stderr).unwrap();
        let resolved = temp.0.canonicalize().unwrap().join("relative");
        let step = format!("run `boundsdb doctor '{}'` to see it", resolved.display());
        assert!(error.contains(&step), "{error}");
    }
    let out = Command::new(env!("CARGO_BIN_EXE_boundsdb"))
        .args(["init", "bare"])
        .current_dir(&temp.0)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    succeeds("doctor", &temp.0.join("bare"));
    assert_eq!(
        run(&["--version"], None),
        (0, "boundsdb 0.1.0\n".into(), "".into())
    );
    assert_eq!(run(&["init", "--help"], None).0, 2);
}

#[test]
fn init_refuses_nonempty_directory() {
    let temp = Temp::new("nonempty");
    fs::write(temp.0.join("notes.txt"), "keep").unwrap();
    let before = snapshot(&temp.0);
    refuses("init", &temp.0, 2, "NOT_EMPTY");
    assert_eq!(snapshot(&temp.0), before);

    let store = Temp::new("existing");
    succeeds("init", &store.0);
    let before = snapshot(&store.0);
    refuses("init", &store.0, 2, "NOT_EMPTY");
    assert_eq!(snapshot(&store.0), before);
    refuses("init", &store.0.join("LOCK"), 2, "INVALID_ARGUMENT");
    for (name, is_dir) in [(".env", false), ("sub", true)] {
        let temp = Temp::new(name);
        let entry = temp.0.join(name);
        if is_dir {
            fs::create_dir(&entry).unwrap();
        } else {
            fs::write(&entry, "keep").unwrap();
        }
        refuses("init", &temp.0, 2, "NOT_EMPTY");
        let names: Vec<_> = fs::read_dir(&temp.0).unwrap().collect();
        assert_eq!(names.len(), 1);
        assert!(entry.exists());
    }
    #[cfg(unix)]
    {
        let link = temp.0.join("dangling");
        std::os::unix::fs::symlink(temp.0.join("nowhere"), &link).unwrap();
        let error = refuses("init", &link, 2, "INVALID_ARGUMENT");
        assert!(error.contains("dangling"), "{error}");
        assert!(!temp.0.join("nowhere").exists());
    }
}

#[test]
fn second_process_gets_db_busy_and_changes_nothing() {
    let temp = Temp::new("busy");
    succeeds("init", &temp.0);
    let before = snapshot(&temp.0);
    let mut holder = hold(&temp.0);
    refuses("doctor", &temp.0, 5, "DB_BUSY");
    assert_eq!(snapshot(&temp.0), before);
    drop(holder.stdin.take());
    assert!(holder.wait().unwrap().success());
    succeeds("doctor", &temp.0);

    let held = temp.0.join("held");
    let database = boundsdb::Database::init(&held).unwrap();
    let linked = "a hard-link copy";
    let error = refuses("doctor", &held, 5, "DB_BUSY");
    assert!(!error.contains(linked), "{error}");
    // A copy shares `LOCK`, so the database that is open can be that one.
    #[cfg(unix)]
    {
        fs::hard_link(held.join("LOCK"), temp.0.join("second")).unwrap();
        let error = refuses("doctor", &held, 5, "DB_BUSY");
        assert!(error.contains(linked), "{error}");
    }
    drop(database);

    // The lock is taken before any judgement of the files.
    let partial = temp.0.join("partial");
    fs::create_dir(&partial).unwrap();
    fs::write(partial.join("LOCK"), "").unwrap();
    let damaged = store(&temp, "damaged");
    patch(&damaged.join("boot-1"), 0, 0);
    let newer = store(&temp, "newer");
    patch(&newer.join("boot-1"), 8, 2);
    for path in [partial, damaged, newer] {
        let lock = fs::File::options()
            .read(true)
            .write(true)
            .open(path.join("LOCK"))
            .unwrap();
        lock.try_lock().unwrap();
        refuses("doctor", &path, 5, "DB_BUSY");
    }
}

#[test]
fn killed_holder_leaves_no_lock() {
    let temp = Temp::new("killed");
    succeeds("init", &temp.0);
    let mut holder = hold(&temp.0);
    refuses("doctor", &temp.0, 5, "DB_BUSY");
    holder.kill().unwrap();
    holder.wait().unwrap();
    succeeds("doctor", &temp.0);
}

#[test]
fn newer_format_and_unknown_feature_are_named() {
    let temp = Temp::new("format");
    succeeds("init", &temp.0);
    let boot = temp.0.join("boot-1");
    let original = fs::read(&boot).unwrap();
    for (at, value, found) in [
        (8, 2, "2.0"),
        (10, 2, "1.2"),
        (12, 2, "1.0 with required features 0x00000002"),
    ] {
        patch(&boot, at, value);
        let before = snapshot(&temp.0);
        let error = refuses("doctor", &temp.0, 5, "UNSUPPORTED_FORMAT");
        assert!(error.contains(&format!("\"found\":\"{found}\"")), "{error}");
        assert!(error.contains("\"supported\":\"1.1\""), "{error}");
        assert_eq!(snapshot(&temp.0), before);
        fs::write(&boot, &original).unwrap();
    }
    // Minor 1 and feature bit 1 occur only together.
    for at in [10, 12] {
        patch(&boot, at, 1);
        assert!(refuses("doctor", &temp.0, 5, "CORRUPT").contains("boot-1"));
        fs::write(&boot, &original).unwrap();
    }
    patch(&boot, 15, 0x80);
    let error = refuses("doctor", &temp.0, 5, "UNSUPPORTED_FORMAT");
    assert!(error.contains("0x80000000"), "{error}");
    let mut newer = original.clone();
    newer[8] = 2;
    fs::write(&boot, &newer[..16]).unwrap();
    refuses("doctor", &temp.0, 5, "UNSUPPORTED_FORMAT");
    fs::write(&boot, &newer).unwrap();
    let frontier = temp.0.join("frontier-0");
    let record = fs::read(&frontier).unwrap();
    fs::remove_file(&frontier).unwrap();
    refuses("doctor", &temp.0, 5, "UNSUPPORTED_FORMAT");
    fs::write(&frontier, record).unwrap();
    fs::write(&boot, &original).unwrap();
    for at in [0, 40, 56, 127] {
        patch(&boot, at, original[at] ^ 1);
        assert!(refuses("doctor", &temp.0, 5, "CORRUPT").contains("boot-1"));
        fs::write(&boot, &original).unwrap();
    }
    fs::write(&boot, &original[..100]).unwrap();
    refuses("doctor", &temp.0, 5, "CORRUPT");
    fs::write(&boot, fs::read(temp.0.join("boot-0")).unwrap()).unwrap();
    refuses("doctor", &temp.0, 5, "CORRUPT");
}

#[test]
fn unfinished_init_is_named() {
    let temp = Temp::new("unfinished");
    let unfinished = |path: &Path| {
        let before = snapshot(path);
        let error = refuses("doctor", path, 2, "NOT_A_DATABASE");
        // The action has its own advice, so only the message is searched.
        let (message, _) = error.split_once("\"action\":").unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        let said = format!(
            "{name}: init did not finish or is still running; run `boundsdb doctor` again when \
             it may be running, otherwise use a path outside this directory that does not exist yet\""
        );
        assert!(message.contains(&said), "{error}");
        assert_eq!(snapshot(path), before);
    };
    let unrelated = |path: &Path| {
        let error = refuses("doctor", path, 2, "NOT_A_DATABASE");
        assert!(error.contains("not a BoundsDB database"), "{error}");
    };

    unrelated(&temp.0.join("absent"));
    let other = temp.0.join("other");
    fs::create_dir(&other).unwrap();
    unrelated(&other);
    fs::write(other.join("notes.txt"), "keep").unwrap();
    unrelated(&other);
    unrelated(&other.join("notes.txt"));
    for lock in ["", "pid 7"] {
        fs::write(other.join("LOCK"), lock).unwrap();
        unrelated(&other);
    }
    let only_lock = temp.0.join("only-lock");
    fs::create_dir(&only_lock).unwrap();
    fs::write(only_lock.join("LOCK"), "pid 7").unwrap();
    unrelated(&only_lock);
    fs::create_dir(other.join("boot-0")).unwrap();
    refuses("doctor", &other, 2, "NOT_A_DATABASE");

    // Its own files under store names, without our magic.
    let named = temp.0.join("named-alike");
    fs::create_dir(&named).unwrap();
    for name in ["boot-0", "log-00000001", "notes.txt"] {
        fs::write(named.join(name), "keep").unwrap();
    }
    unrelated(&named);

    let partial = temp.0.join("partial");
    fs::create_dir(&partial).unwrap();
    fs::write(partial.join("LOCK"), "").unwrap();
    unfinished(&partial);

    let store = temp.0.join("store");
    succeeds("init", &store);
    // Init writes the note last, so an unfinished one has none.
    fs::remove_file(store.join("settled")).unwrap();
    fs::remove_file(store.join("boot-1")).unwrap();
    unfinished(&store);
    fs::remove_file(store.join("boot-0")).unwrap();
    unfinished(&store);
    let again = refuses("init", &store, 2, "NOT_EMPTY");
    let (_, action) = again.split_once("\"action\":").unwrap();
    assert!(action.contains("a path that does not exist yet"), "{again}");
    assert!(action.contains("`boundsdb doctor`"), "{again}");

    let log = store.join("log-00000001");
    let header = fs::read(&log).unwrap();
    fs::write(&log, [header.as_slice(), b"x"].concat()).unwrap();
    let before = snapshot(&store);
    let error = refuses("doctor", &store, 5, "CORRUPT");
    assert!(error.contains("boot-0"), "{error}");
    assert_eq!(snapshot(&store), before);

    fs::write(&log, header).unwrap();
    fs::remove_file(store.join("LOCK")).unwrap();
    assert!(refuses("doctor", &store, 5, "CORRUPT").contains("LOCK"));

    for missing in ["boot-0", "boot-1"] {
        let dir = self::store(&temp, &format!("one-{missing}"));
        remove(&dir, &["settled", missing]);
        unfinished(&dir);
    }
    // One slot left: it, the log header and both records must be as init left them.
    for (name, file) in [
        ("boot-0", "boot-1"),
        ("log-00000001", "boot-1"),
        ("frontier-0", "boot-1"),
        ("frontier-1", "boot-1"),
    ] {
        let dir = self::store(&temp, &format!("damaged-{name}"));
        remove(&dir, &["settled", "boot-1"]);
        // Byte 20 is part of a random identity, so it is flipped, not set.
        let byte = fs::read(dir.join(name)).unwrap()[20];
        patch(&dir.join(name), 20, byte ^ 1);
        corrupt(&dir, file);
        if name != "boot-0" {
            fs::remove_file(dir.join(name)).unwrap();
            corrupt(&dir, "boot-1");
        }
    }

    let dir = self::store(&temp, "no-frontier");
    remove(&dir, &["frontier-0"]);
    corrupt(&dir, "frontier-0");

    let dir = self::store(&temp, "user-file");
    remove(&dir, &["settled", "boot-0", "boot-1"]);
    fs::write(dir.join("notes.txt"), "keep").unwrap();
    corrupt(&dir, "boot-0");

    let dir = self::store(&temp, "checkpoint");
    remove(&dir, &["settled", "boot-0", "boot-1"]);
    fs::write(dir.join("checkpoint-0000000000000001"), "x").unwrap();
    corrupt(&dir, "boot-0");

    let dir = self::store(&temp, "interrupted");
    remove(&dir, &["settled", "boot-0", "boot-1"]);
    fs::write(dir.join("tmp-boot"), "").unwrap();
    unfinished(&dir);
    remove(&dir, &["notices"]);
    fs::write(dir.join("tmp-notices"), "").unwrap();
    unfinished(&dir);
    fs::write(dir.join("frontier-1"), "").unwrap();
    unfinished(&dir);

    // What each stop point of init leaves, in the order of its writes.
    let whole = self::store(&temp, "whole");
    let stops = temp.0.join("stops");
    fs::create_dir(&stops).unwrap();
    fs::write(stops.join("LOCK"), "").unwrap();
    unfinished(&stops);
    let write = |name: &str, from: &str| {
        let bytes = fs::read(whole.join(from)).unwrap();
        // Empty, torn and whole.
        for length in [0, bytes.len() / 2, bytes.len()] {
            fs::write(stops.join(name), &bytes[..length]).unwrap();
            unfinished(&stops);
        }
    };
    let rename = |from: &str, to: &str| {
        fs::rename(stops.join(from), stops.join(to)).unwrap();
    };
    for name in ["log-00000001", "frontier-0", "frontier-1"] {
        write(name, name);
    }
    write("tmp-notices", "notices");
    rename("tmp-notices", "notices");
    unfinished(&stops);
    write("tmp-boot", "boot-0");
    rename("tmp-boot", "boot-0");
    unfinished(&stops);
    write("tmp-boot", "boot-1");
    rename("tmp-boot", "boot-1");
    succeeds("doctor", &stops);

    let dir = self::store(&temp, "full-lock");
    fs::write(dir.join("LOCK"), "pid 7").unwrap();
    corrupt(&dir, "LOCK");

    #[cfg(unix)]
    {
        let dir = self::store(&temp, "linked");
        let moved = temp.0.join("moved-boot");
        fs::rename(dir.join("boot-0"), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, dir.join("boot-0")).unwrap();
        corrupt(&dir, "boot-0");
        unreadable_files_are_io_errors(&temp);
    }
}

#[cfg(unix)]
fn unreadable_files_are_io_errors(temp: &Temp) {
    use std::os::unix::fs::PermissionsExt;

    let check = |dir: &Path, name: &str| {
        let file = dir.join(name);
        let before = snapshot(dir);
        let mode = |bits| fs::set_permissions(&file, fs::Permissions::from_mode(bits)).unwrap();
        mode(0);
        // Root reads any file, so the case cannot be set up.
        if fs::File::open(&file).is_err() {
            let error = refuses("doctor", dir, 5, "IO_ERROR");
            assert!(error.contains(name), "{error}");
        }
        mode(0o644);
        assert_eq!(snapshot(dir), before);
    };
    let whole = store(temp, "unreadable");
    for name in ["LOCK", "boot-0", "frontier-1", "log-00000001", "notices"] {
        check(&whole, name);
    }
    let partial = store(temp, "unreadable-partial");
    remove(&partial, &["settled", "boot-0", "boot-1"]);
    check(&partial, "frontier-0");
    check(&partial, "log-00000001");
    fs::write(partial.join("notes.txt"), "keep").unwrap();
    check(&partial, "log-00000001");
}
