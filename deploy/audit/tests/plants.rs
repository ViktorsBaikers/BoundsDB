//! Each planted engine, and each call the journey never runs, is named by its
//! exact path; the real artifact passes with something counted.

use std::collections::BTreeSet;
use std::fs;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::{SocketAddr, UnixListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TARGET: &str = "x86_64-unknown-linux-gnu";

fn repository() -> PathBuf {
    fs::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")).unwrap()
}

/// Waits for any other run of these tests in this checkout: runs share the
/// plant's socket name and, under one target directory, the tests' folders.
/// Held until the process ends, so a killed run blocks nothing.
fn one_run_at_a_time() {
    static LOCK: OnceLock<fs::File> = OnceLock::new();
    LOCK.get_or_init(|| {
        let shared = fs::File::open(repository().join("fixtures/audit/subprocess")).unwrap();
        shared.lock().unwrap();
        shared
    });
}

/// An empty directory of one test.
fn scratch(test: &str) -> PathBuf {
    one_run_at_a_time();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn build_command(manifest: &str, package: &str, out: &Path) -> Command {
    let mut command = Command::new("sh");
    command
        .arg(repository().join("deploy/build.sh"))
        .arg(TARGET)
        .arg(repository().join(manifest))
        .arg(package)
        .arg(out);
    command
}

fn build_sh(manifest: &str, package: &str, out: &Path, extra: &[&str]) -> Output {
    let mut command = build_command(manifest, package, out);
    command.args(extra).output().unwrap()
}

/// Builds as a release is built, and returns the executable called `name`.
fn build(manifest: &str, package: &str, name: &str, out: &Path, extra: &[&str]) -> PathBuf {
    let built = build_sh(manifest, package, out, extra);
    let said = String::from_utf8_lossy(&built.stderr);
    assert!(built.status.success(), "{said}");
    let artifacts = String::from_utf8(built.stdout).unwrap();
    let artifact = artifacts.lines().find(|line| line.ends_with(name));
    PathBuf::from(artifact.unwrap())
}

fn real(out: &Path, extra: &[&str]) -> PathBuf {
    build("Cargo.toml", "boundsdb-cli", "/boundsdb", out, extra)
}

/// The exit code and everything the audit printed.
fn audit(artifact: &Path, args: &[&str]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_boundsdb-audit"))
        .arg("--artifact")
        .arg(artifact)
        .args(args)
        .output()
        .unwrap();
    let mut said = String::from_utf8(out.stdout).unwrap();
    said.push_str(&String::from_utf8(out.stderr).unwrap());
    (out.status.code().unwrap(), said)
}

fn audit_fixtures(test: &str, artifact: &Path, allowed: &str) -> (i32, String) {
    let list = scratch(test).join("allowed.txt");
    let paths = "path /proc/self/maps\npath /proc/self/exe\n";
    fs::write(&list, format!("{allowed}{paths}")).unwrap();
    let manifest = repository().join("fixtures/audit/Cargo.toml");
    let manifest = manifest.to_str().unwrap();
    let list = list.to_str().unwrap();
    audit(artifact, &["--manifest", manifest, "--allowed", list])
}

/// Builds one planted package and audits it with only `packages` allowed.
fn plant(test: &str, name: &str, packages: &[&str]) -> (PathBuf, String) {
    let manifest = "fixtures/audit/Cargo.toml";
    let artifact = build(manifest, name, &format!("/{name}"), &scratch(test), &[]);
    let mut allowed = format!("[{name}]\n");
    for package in packages {
        allowed.push_str(&format!("{package} {package}\n"));
    }
    let (code, said) = audit_fixtures(test, &artifact, &allowed);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("\naudit: fail"), "{said}");
    (artifact, said)
}

/// The abstract socket name that the subprocess plant connects to.
fn plant_socket() -> Vec<u8> {
    let dir = repository().join("fixtures/audit/subprocess");
    let dir = dir.as_os_str().as_encoded_bytes();
    dir[dir.len().saturating_sub(100)..].to_vec()
}

/// The report, and how often the plant reached a socket of the host network.
fn subprocess_report() -> &'static (PathBuf, String, usize) {
    static REPORT: OnceLock<(PathBuf, String, usize)> = OnceLock::new();
    REPORT.get_or_init(|| {
        one_run_at_a_time();
        let address = SocketAddr::from_abstract_name(plant_socket()).unwrap();
        let listener = UnixListener::bind_addr(&address).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (artifact, said) = plant("subprocess", "subprocess", &["subprocess"]);
        let connections = std::iter::from_fn(|| listener.accept().ok()).count();
        (artifact, said, connections)
    })
}

fn lines<'a>(said: &'a str, start: &str) -> Vec<&'a str> {
    said.lines().filter(|l| l.starts_with(start)).collect()
}

#[track_caller]
fn has(said: &str, line: &str) {
    assert!(said.lines().any(|l| l == line), "no `{line}` in:\n{said}");
}

fn traced(said: &str) -> u64 {
    let line = lines(said, "components=")[0];
    line.split_once("traced=").unwrap().1.parse().unwrap()
}

#[test]
fn direct_engine_is_named() {
    let (_, said) = plant("direct", "direct", &["direct"]);
    // The manifest renames the dependency to `db`; the package is what counts.
    assert_eq!(
        lines(&said, "FAIL dependency"),
        ["FAIL dependency not allowed: direct > rusqlite (rusqlite)"]
    );
    // A wrong answer is the only fault of its journey.
    let wrong =
        r#"`compare` did not answer "baseline":"2000","candidate":"2500","difference":"500""#;
    assert_eq!(
        lines(&said, "FAIL isolated"),
        [format!("FAIL isolated journey: {wrong}")]
    );
    assert_eq!(
        lines(&said, "FAIL traced"),
        [format!("FAIL traced journey: {wrong}")]
    );
}

#[test]
fn transitive_engine_path_is_named() {
    // The approved gate reads "subprocess ... ok" before this test's line, and
    // tests report in the order they finish.
    subprocess_report();
    let (_, said) = plant("transitive", "transitive", &["transitive", "helper"]);
    assert_eq!(
        lines(&said, "FAIL dependency"),
        ["FAIL dependency not allowed: transitive > helper > duckdb (duckdb)"]
    );
}

#[test]
fn subprocess_engine_path_is_named() {
    let (artifact, said, connections) = subprocess_report();
    // The traced run reaches the host's socket; the isolated one must not.
    assert_eq!(*connections, 1, "{said}");
    let hidden = artifact.with_file_name("fake-sqlite3");
    has(
        said,
        &format!("FAIL traced: program started: {}", hidden.display()),
    );
    has(said, &format!("program {}", hidden.display()));
    for tried in [
        "program started: /absent/engine",
        "socket opened: domain 2 type 2",
        "socket bind: 127.0.0.1:0",
        "file outside the database: /etc/boundsdb-plant (open)",
    ] {
        has(said, &format!("FAIL traced: {tried}"));
    }
    let name = String::from_utf8(plant_socket()).unwrap();
    has(said, &format!("FAIL traced: socket connect: unix @{name}"));
    let loaded = lines(said, "FAIL traced: code loaded at run time: ");
    assert!(loaded.iter().any(|l| l.contains("/libc.so")), "{said}");
    // A development dependency.
    has(
        said,
        "FAIL dependency not allowed: subprocess > duckdb (duckdb)",
    );
}

#[test]
fn build_script_is_named() {
    let (_, said) = plant("build-script", "build-script", &["build-script"]);
    assert_eq!(
        lines(&said, "FAIL build script"),
        [
            "FAIL build script not allowed: build-script (build-script/build.rs)",
            "FAIL build script not allowed: build-script > rusqlite (build-script/build.rs)",
        ]
    );
    // Right answers without a look at the database are the only journey fault.
    has(&said, "isolated=5");
    assert!(lines(&said, "FAIL isolated").is_empty(), "{said}");
    assert_eq!(
        lines(&said, "FAIL traced"),
        ["FAIL traced journey: `init` made no traced call on the database"]
    );
    // A build dependency of another platform.
    has(
        &said,
        "FAIL dependency not allowed: build-script > rusqlite (rusqlite)",
    );
}

#[test]
fn unreached_calls_are_named() {
    let (_, said) = plant("unreached", "unreached", &["unreached"]);
    let source = fs::read_to_string(repository().join("fixtures/audit/unreached/src/main.rs"));
    let source = source.unwrap();
    let named = |class: &str, code: &str, what: &str| {
        let line = 1 + source.lines().position(|l| l.contains(code)).unwrap();
        has(
            &said,
            &format!("FAIL source: {class}: unreached/src/main.rs:{line} `{what}`"),
        );
    };
    named("process start", "process::Command::new", "Command");
    named("dynamic load", "fn dlopen(", "dlopen");
    named("foreign function", "fn getppid()", "getppid");
    // In a dependency, which is no root and whose call nothing runs.
    let helper = fs::read_to_string(repository().join("fixtures/audit/helper/src/lib.rs"));
    let line = 1 + helper
        .unwrap()
        .lines()
        .position(|l| l.contains("Command"))
        .unwrap();
    has(
        &said,
        &format!("FAIL source: process start: helper/src/lib.rs:{line} `Command`"),
    );
    // The journey ran and none of these did.
    assert!(traced(&said) > 0, "{said}");
    assert!(!said.contains("program started"), "{said}");
    // An optional dependency of a feature that is off.
    has(
        &said,
        "FAIL dependency not allowed: unreached > helper (helper)",
    );
}

#[test]
fn empty_scan_fails() {
    let out = scratch("empty");
    let artifact = build("fixtures/audit/Cargo.toml", "direct", "/direct", &out, &[]);
    let (code, said) = audit_fixtures("empty", &artifact, "");
    assert_eq!(code, 1, "{said}");
    has(&said, "FAIL graph: no component was listed");
    has(&said, "FAIL source: no file was scanned");
    assert!(said.contains("\ncomponents=0 "), "{said}");

    let (code, said) = audit_fixtures("empty", &artifact, "[nobody]\n");
    assert_eq!(code, 1, "{said}");
    has(
        &said,
        "FAIL graph: shipped root not in the workspace: nobody",
    );

    let (code, said) = audit(&out.join("no-such-file"), &[]);
    assert_eq!(code, 1, "{said}");
    has(&said, "FAIL traced: no call was traced");
    assert!(said.contains(" traced=0\n"), "{said}");

    // A program that answers nothing is not a journey that passed.
    let (code, said) = audit(Path::new("/usr/bin/true"), &[]);
    assert_eq!(code, 1, "{said}");
    has(&said, "FAIL linkage: needed library libc.so.6");
    assert!(said.contains("FAIL traced journey: `init`"), "{said}");
}

/// How many packages the closed list of the real artifact names.
fn listed_components() -> usize {
    let list = fs::read_to_string(repository().join("deploy/audit/allowed.txt")).unwrap();
    let packages: BTreeSet<Vec<&str>> = list
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|w| w.len() == 2 && !w[0].starts_with('#') && w[0] != "path")
        .collect();
    packages.len()
}

/// The real artifact, built once for the tests that only read it.
fn release() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| real(&scratch("release"), &[]))
}

#[test]
fn clean_artifact_passes() {
    let (code, said) = audit(release(), &[]);
    assert_eq!(code, 0, "{said}");
    assert!(said.ends_with("\naudit: pass\n"), "{said}");
    let listed = format!("\ncomponents={} traced=", listed_components());
    assert!(said.contains(&listed), "{said}");
    assert!(traced(&said) > 0, "{said}");
    has(&said, "file DATA/db/log-00000001");
    has(&said, "isolated=5");
    has(
        &said,
        "scope: the traced run covers the executed paths of the first journey only; \
         it is no proof over all inputs",
    );
}

#[test]
fn allowlist_is_exact() {
    let out = scratch("exact");
    let artifact = build("fixtures/audit/Cargo.toml", "direct", "/direct", &out, &[]);
    // `rusqlite` is right for this root only, and `helper` below for that one.
    let transitive = "[transitive]\ntransitive transitive\nhelper helper\nduckdb duckdb\n\
                      rusqlite rusqlite\n";
    // The first root's list is checked, not only the last one's.
    let allowed = format!("[direct]\ndirect direct\nnothing nothing\nhelper helper\n{transitive}");
    let (code, said) = audit_fixtures("exact", &artifact, &allowed);
    assert_eq!(code, 1, "{said}");
    has(
        &said,
        "FAIL graph: allowed package not in the graph of direct: nothing nothing",
    );
    has(
        &said,
        "FAIL graph: allowed package not in the graph of direct: helper helper",
    );
    has(
        &said,
        "FAIL dependency not allowed: direct > rusqlite (rusqlite)",
    );

    // An artifact that no listed root built.
    let (code, said) = audit_fixtures("exact", &artifact, transitive);
    assert_eq!(code, 1, "{said}");
    let unlisted = lines(
        &said,
        "FAIL compiled into the artifact but not a listed component:",
    );
    assert!(unlisted.iter().any(|l| l.contains("/direct#")), "{said}");
    let record = artifact.with_file_name("direct.build.json");
    has(
        &said,
        &format!(
            "FAIL build record: {}: no shipped root built an executable of this name",
            record.display()
        ),
    );

    // The record of this build beside the same bytes under another name.
    let other = artifact.with_file_name("other");
    let beside = artifact.with_file_name("other.build.json");
    fs::copy(&artifact, &other).unwrap();
    fs::copy(&record, &beside).unwrap();
    let (code, said) = audit_fixtures("exact", &other, "[direct]\ndirect direct\n");
    assert_eq!(code, 1, "{said}");
    has(
        &said,
        &format!(
            "FAIL build record: {}: no shipped root built an executable of this name",
            beside.display()
        ),
    );

    let whole = fs::read_to_string(&record).unwrap();
    let kept: Vec<&str> = whole
        .lines()
        .filter(|l| !l.starts_with("source "))
        .collect();
    fs::write(&beside, kept.join("\n")).unwrap();
    let (code, said) = audit_fixtures("exact", &other, "[direct]\ndirect direct\n");
    assert_eq!(code, 1, "{said}");
    has(
        &said,
        &format!(
            "FAIL build record: {}: it names no source; build the artifact with deploy/build.sh",
            beside.display()
        ),
    );
}

/// The sources of a scratch package, in a directory with a space in its name.
#[test]
fn record_binds_the_sources() {
    let dir = scratch("bound sources");
    let work = dir.join("work");
    let _ = fs::remove_dir_all(&work);
    let put = |name: &str, text: &str| {
        let path = work.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let manifest =
        "[workspace]\n[package]\nname = \"bound\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    put("Cargo.toml", manifest);
    let lock = "version = 4\n\n[[package]]\nname = \"bound\"\nversion = \"0.1.0\"\n";
    put("Cargo.lock", lock);
    // A module that the walk skips, at a path that a macro supplies.
    let one = "macro_rules! at {\n    ($m:meta) => {\n        #[$m]\n        mod hidden;\n    };\n}\n\
               at!(path = \"../target/hid den.rs\");\nfn main() {\n    println!(\"one\");\n}\n";
    let two = one.replace("\"one\"", "\"two\"");
    let hidden =
        "pub fn never() {\n    let _ = std::process::Command::new(\"sqlite3\").status();\n}\n";
    put("src/main.rs", one);
    put("target/hid den.rs", hidden);

    let manifest_path = work.join("Cargo.toml");
    let manifest_path = manifest_path.to_str().unwrap();
    let out = dir.join("out");
    let artifact = build(manifest_path, "bound", "/bound", &out, &[]);
    let record = artifact.with_file_name("bound.build.json");
    let list = dir.join("allowed.txt");
    fs::write(&list, "[bound]\nbound .\n").unwrap();
    let report = || {
        let list = list.to_str().unwrap();
        audit(&artifact, &["--manifest", manifest_path, "--allowed", list]).1
    };
    let said = report();
    has(
        &said,
        "FAIL source: process start: target/hid den.rs:2 `Command`",
    );
    assert!(!said.contains("since the build"), "{said}");
    assert!(!said.contains("FAIL build record"), "{said}");

    put("src/main.rs", &two);
    has(
        &report(),
        "FAIL source: changed since the build: src/main.rs",
    );
    put("src/main.rs", one);
    fs::remove_file(work.join("target/hid den.rs")).unwrap();
    let said = report();
    assert!(
        said.contains("\nFAIL source: missing since the build: target/hid den.rs: "),
        "{said}"
    );
    put("target/hid den.rs", hidden);

    // What dep-info names outside the repository, but for the standard library.
    let whole = fs::read_to_string(&record).unwrap();
    let outside = repository().join("Cargo.toml");
    let sysroot = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    let library = Path::new(String::from_utf8(sysroot.stdout).unwrap().trim_end())
        .join("lib/rustlib/src/rust/library/core/src/lib.rs");
    // An embedded binary file is no module, so it is not read as one.
    let binary = work.join("target/blob");
    fs::write(&binary, [0xff, 0x00]).unwrap();
    let mut added = String::new();
    for path in [&outside, &library, &binary] {
        if path.exists() {
            added.push_str(&format!("source {} {}\n", digest(path), path.display()));
        }
    }
    let last = whole.rfind("sha256 ").unwrap();
    fs::write(
        &record,
        format!("{}{added}{}", &whole[..last], &whole[last..]),
    )
    .unwrap();
    let said = report();
    assert_eq!(
        lines(&said, "FAIL source: compiled from outside"),
        [format!(
            "FAIL source: compiled from outside the repository: {}",
            outside.display()
        )]
    );
    assert!(!said.contains("library/core"), "{said}");
    assert!(!said.contains("not readable"), "{said}");

    // A library file that is itself a link is library source, a `..` out of the
    // library is not. A stand-in `rustc` names a sysroot that holds such a file.
    let sysroot = dir.join("sysroot");
    let src = sysroot.join("lib/rustlib/src");
    fs::create_dir_all(&src).unwrap();
    let linked = src.join("linked.rs");
    let _ = fs::remove_file(&linked);
    symlink(&outside, &linked).unwrap();
    let locked = repository().join("Cargo.lock");
    let escape = src
        .join("../".repeat(64))
        .join(locked.strip_prefix("/").unwrap());
    let added = [&linked, &escape]
        .map(|p| format!("source {} {}\n", digest(p), p.display()))
        .concat();
    fs::write(
        &record,
        format!("{}{added}{}", &whole[..last], &whole[last..]),
    )
    .unwrap();
    let stand_in = dir.join("rustc");
    let script = format!(
        "#!/bin/sh\n[ \"$*\" = '--print sysroot' ] && exec echo '{}'\nexec rustc \"$@\"\n",
        sysroot.display()
    );
    fs::write(&stand_in, script).unwrap();
    fs::set_permissions(&stand_in, fs::Permissions::from_mode(0o755)).unwrap();
    let ran = Command::new(env!("CARGO_BIN_EXE_boundsdb-audit"))
        .env("RUSTC", &stand_in)
        .arg("--artifact")
        .arg(&artifact)
        .args(["--manifest", manifest_path, "--allowed"])
        .arg(&list)
        .output()
        .unwrap();
    let said = String::from_utf8(ran.stdout).unwrap();
    assert_eq!(
        lines(&said, "FAIL source: compiled from outside"),
        [format!(
            "FAIL source: compiled from outside the repository: {}",
            locked.display()
        )]
    );
    assert!(!said.contains("since the build"), "{said}");
    assert!(!said.contains("FAIL build record"), "{said}");
    fs::write(&record, whole).unwrap();

    // A source that the walk finds is read, though nothing compiled it.
    fs::write(work.join("src/blob.rs"), [0xff, 0x00]).unwrap();
    has(
        &report(),
        "FAIL source: not readable: src/blob.rs: stream did not contain valid UTF-8",
    );
    fs::remove_file(work.join("src/blob.rs")).unwrap();

    put(".cargo/config.toml", "");
    put("src/.cargo/config", "");
    assert_eq!(
        lines(&report(), "FAIL cargo configuration"),
        [
            "FAIL cargo configuration in the repository: .cargo/config.toml",
            "FAIL cargo configuration in the repository: src/.cargo/config",
        ]
    );
    fs::remove_dir_all(work.join(".cargo")).unwrap();
    fs::remove_dir_all(work.join("src/.cargo")).unwrap();

    // A change under an old time stamp is compiled all the same, whatever build
    // directory the caller names.
    put("src/main.rs", &two);
    let dated = |name: &str, time| {
        let file = fs::File::options().write(true).open(work.join(name));
        file.unwrap().set_modified(time).unwrap();
    };
    dated("src/main.rs", UNIX_EPOCH);
    dated("target/hid den.rs", UNIX_EPOCH);
    let elsewhere = dir.join("elsewhere");
    let _ = fs::remove_dir_all(&elsewhere);
    fs::create_dir_all(out.join("release")).unwrap();
    fs::write(out.join("release/host-unit"), "").unwrap();
    let built = build_command(manifest_path, "bound", &out)
        .env("CARGO_BUILD_BUILD_DIR", &elsewhere)
        .output()
        .unwrap();
    assert!(built.status.success());
    assert!(!elsewhere.exists(), "the build directory is not pinned");
    assert!(
        !out.join("release/host-unit").exists(),
        "host units of an earlier build were kept"
    );
    let said = Command::new(&artifact).output().unwrap().stdout;
    assert_eq!(said, b"two\n");

    // A source newer than the start of the build may not be what was compiled.
    dated(
        "target/hid den.rs",
        SystemTime::now() + Duration::from_secs(3600),
    );
    let failed = build_sh(manifest_path, "bound", &out, &[]);
    let said = String::from_utf8_lossy(&failed.stderr);
    assert!(!failed.status.success(), "{said}");
    assert!(said.contains("changed during the build: "), "{said}");
    assert!(!record.exists(), "a record of a moving source");
    dated("target/hid den.rs", UNIX_EPOCH);
    build(manifest_path, "bound", "/bound", &out, &[]);

    // So is one that changes during the build: given the present time, or
    // replaced with its old time kept.
    let open = "let file = std::fs::File::options().write(true).open(\"src/main.rs\").unwrap();";
    let present = format!("{open}\nfile.set_modified(std::time::SystemTime::now()).unwrap();");
    let replaced = format!(
        "let time = std::fs::metadata(\"src/main.rs\").unwrap().modified().unwrap();\n\
         std::fs::write(\"src/main.rs\", std::fs::read(\"src/main.rs\").unwrap()).unwrap();\n\
         {open}\nfile.set_modified(time).unwrap();"
    );
    for script in [present, replaced] {
        dated("src/main.rs", UNIX_EPOCH);
        put("build.rs", &format!("fn main() {{\n{script}\n}}\n"));
        let failed = build_sh(manifest_path, "bound", &out, &[]);
        let said = String::from_utf8_lossy(&failed.stderr);
        assert!(!failed.status.success(), "{script}\n{said}");
        assert!(said.contains("changed during the build: "), "{said}");
        assert!(!record.exists(), "a record of a moving source");
    }
    fs::remove_file(work.join("build.rs")).unwrap();
    build(manifest_path, "bound", "/bound", &out, &[]);

    // One replaced while the digests are taken is found too.
    let wrapper = dir.join("bin/sha256sum");
    fs::create_dir_all(dir.join("bin")).unwrap();
    let main = work.join("src/main.rs");
    let script = format!(
        "#!/bin/sh\ntouch '{}'\nPATH=${{PATH#*:}}\nexec sha256sum\n",
        main.display()
    );
    fs::write(&wrapper, script).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    dated("src/main.rs", UNIX_EPOCH);
    let path = std::env::var("PATH").unwrap();
    let failed = build_command(manifest_path, "bound", &out)
        .env("PATH", format!("{}:{path}", dir.join("bin").display()))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&failed.stderr);
    assert!(!failed.status.success(), "{said}");
    assert!(said.contains("changed during the build: "), "{said}");
    assert!(!record.exists(), "a record of a moving source");
    build(manifest_path, "bound", "/bound", &out, &[]);

    // A failed build leaves no record, even when cargo cannot read the manifest.
    assert!(record.exists());
    put("Cargo.toml", "[");
    let failed = build_sh(manifest_path, "bound", &out, &[]);
    assert!(!failed.status.success());
    assert!(!record.exists(), "an old record outlived a failed build");
}

#[test]
fn fault_injection_artifact_is_refused() {
    let features = ["--features", "boundsdb/fault-injection"];
    let artifact = real(&scratch("fault"), &features);
    let (code, said) = audit(&artifact, &[]);
    assert_eq!(code, 1, "{said}");
    assert_eq!(
        lines(&said, "FAIL "),
        [
            "FAIL artifact feature fault-injection: boundsdb",
            "FAIL artifact feature fault-injection: boundsdb-store",
        ]
    );
}

fn digest(path: &Path) -> String {
    let out = Command::new("sha256sum").arg(path).output().unwrap();
    String::from_utf8(out.stdout).unwrap()[..64].to_owned()
}

#[test]
fn no_trace_is_labelled_and_refused_for_the_host_type() {
    let (code, said) = audit(release(), &["--no-trace"]);
    assert_eq!(code, 2, "{said}");
    assert!(said.contains("--no-trace is refused"), "{said}");
    assert!(!said.contains("audit: pass"), "{said}");

    // The same file, marked as arm64, with the record of those bytes.
    let foreign = scratch("foreign").join("boundsdb");
    let mut bytes = fs::read(release()).unwrap();
    bytes[18] = 183;
    fs::write(&foreign, bytes).unwrap();
    let record = fs::read_to_string(release().with_file_name("boundsdb.build.json")).unwrap();
    let record = record.replace(&digest(release()), &digest(&foreign));
    let beside = foreign.with_file_name("boundsdb.build.json");
    fs::write(&beside, &record).unwrap();

    let (code, said) = audit(&foreign, &["--no-trace"]);
    assert_eq!(code, 0, "{said}");
    let listed = format!("components={} traced=skipped", listed_components());
    has(&said, &listed);
    has(&said, "isolated=skipped");

    // A record of other bytes proves nothing about these.
    fs::write(&beside, record.replace(&digest(&foreign), &"0".repeat(64))).unwrap();
    let (code, said) = audit(&foreign, &["--no-trace"]);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("does not describe this artifact"), "{said}");
}
