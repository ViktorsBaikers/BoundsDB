//! `help history`, run by a shell as printed.
#![cfg(unix)]

mod common;

use common::Temp;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn shell(dir: &Path, line: &str) -> Output {
    let tool = Path::new(env!("CARGO_BIN_EXE_boundsdb"));
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = [tool.parent().unwrap().to_path_buf()];
    let path = std::env::join_paths(dirs.into_iter().chain(std::env::split_paths(&path)));
    Command::new("sh")
        .args(["-c", line])
        .current_dir(dir)
        .env("PATH", path.unwrap())
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// What a line prints on standard output and on standard error.
fn said(dir: &Path, line: &str) -> (String, String) {
    let out = shell(dir, line);
    assert_eq!(out.status.code(), Some(0), "{line}: {out:?}");
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (text(out.stdout), text(out.stderr))
}

/// The indented lines of `help history` that start with `start`.
fn lines(start: &str) -> Vec<String> {
    let (help, _) = said(Path::new("."), "boundsdb help history");
    let indented = help.lines().filter_map(|line| line.strip_prefix("  "));
    let found = indented.filter(|line| line.starts_with(start));
    found.map(String::from).collect()
}

/// An output line with its identities and times named, in order of appearance.
fn named(line: &str, ids: &mut BTreeMap<String, usize>) -> String {
    let mut line = line.to_owned();
    for (key, name) in [
        ("\"database\":\"", "database"),
        ("\"transaction\":\"", "tx"),
        ("\"committed_at\":\"", "*"),
    ] {
        let Some(start) = line.find(key).map(|at| at + key.len()) else {
            continue;
        };
        let end = start + line[start..].find('"').unwrap();
        let value = match name {
            "tx" => {
                let next = ids.len() + 1;
                let id = ids.entry(line[start..end].to_owned()).or_insert(next);
                format!("@tx{id}")
            }
            "*" => {
                let time = line[start..end].chars();
                let digits = |c: char| if c.is_ascii_digit() { '0' } else { c };
                let shape: String = time.map(digits).collect();
                assert!(shape.starts_with("0000-00-00 00:00:00"), "{line}");
                "*".into()
            }
            _ => format!("@{name}"),
        };
        line.replace_range(start..end, &value);
    }
    line
}

#[test]
fn history_example_from_help_gives_504_and_500() {
    let temp = Temp::new("history");
    let mut actual = Vec::new();
    let mut ids = BTreeMap::new();
    for command in lines("boundsdb ") {
        let (out, err) = said(&temp.0, &command);
        assert_eq!(err, "", "{command}");
        actual.extend(out.lines().map(|line| named(line, &mut ids)));
    }
    let fixture = include_str!("../../../fixtures/cli/history.jsonl");
    assert_eq!(actual, fixture.lines().collect::<Vec<_>>());
    for difference in ["\"difference\":\"504\"", "\"difference\":\"500\""] {
        assert!(fixture.contains(difference));
    }
}

fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let entries = fs::read_dir(dir).unwrap().map(|entry| entry.unwrap());
    let files = entries.map(|entry| {
        let name = entry.file_name().into_string().unwrap();
        (name, fs::read(entry.path()).unwrap())
    });
    files.filter(|(name, _)| name != "settled").collect()
}

#[test]
fn upgrade_is_announced_and_documented_copy_stays_1_0() {
    let temp = Temp::new("upgrade");
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/format/v1/replay");
    let copy = lines("cp ").join("\n");
    assert_eq!(copy, "cp -a PATH COPY");
    said(&temp.0, &format!("cp -a '{}' db", golden.display()));
    said(&temp.0, &copy.replace("PATH", "db").replace("COPY", "kept"));
    // A session that only reads changes no byte of a 1.0 store.
    said(
        &temp.0,
        "boundsdb sql db -c 'SELECT * FROM goods; SHOW TABLES'",
    );
    assert!(files(&temp.0.join("db")) == files(&golden));
    let upgraded = "\"kind\":\"FORMAT_UPGRADED\"";
    let write = "boundsdb sql db -c 'CREATE TABLE z (a BIGINT); CREATE TABLE y (a BIGINT)'";
    let (_, err) = said(&temp.0, write);
    assert_eq!(err.matches(upgraded).count(), 1, "{err}");
    let (_, err) = said(&temp.0, "boundsdb sql db -c 'CREATE TABLE x (a BIGINT)'");
    assert!(!err.contains(upgraded), "{err}");
    let (out, _) = said(&temp.0, "boundsdb doctor db");
    assert!(out.contains("\"format\":\"1.1\""), "{out}");

    // A store that `init` just made holds nothing that an old build could lose.
    said(&temp.0, "boundsdb init new");
    let (_, err) = said(&temp.0, "boundsdb sql new -c 'CREATE TABLE z (a BIGINT)'");
    assert_eq!(err, "");

    assert!(files(&temp.0.join("kept")) == files(&golden));
    let (out, _) = said(&temp.0, "boundsdb doctor kept");
    assert!(out.contains("\"format\":\"1.0\""), "{out}");
}
