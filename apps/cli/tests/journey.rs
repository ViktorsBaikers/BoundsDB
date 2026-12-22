use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use boundsdb::ErrorCode;

const LOAD: &str = "CREATE TABLE usage (class TEXT PRIMARY KEY, units BIGINT NOT NULL);
BEGIN;
INSERT INTO usage (class, units) VALUES ('L', 220), ('M', 600), ('H', 180);
COMMIT;
";
const QUERY: &str = "SELECT class, units FROM usage ORDER BY class;
SELECT SUM(2 * units) AS baseline, SUM(CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units) AS candidate FROM usage;
";
const CANDIDATE: &str = "CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units";

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Temp {
        let path = std::env::temp_dir().join(format!("boundsdb-j-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Temp(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tool() -> Command {
    Command::new(env!("CARGO_BIN_EXE_boundsdb"))
}

fn run(args: &[&str]) -> Output {
    tool().args(args).stdin(Stdio::null()).output().unwrap()
}

fn lines(args: &[&str]) -> Vec<String> {
    let out = run(args);
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!((out.status.code(), err.as_str()), (Some(0), ""), "{args:?}");
    let out = String::from_utf8(out.stdout).unwrap();
    out.lines().map(String::from).collect()
}

/// The one error line, after checking the exit code against the registry.
fn refused(args: &[&str], code: ErrorCode) -> String {
    let out = run(args);
    let err = String::from_utf8(out.stderr).unwrap();
    let start = format!(
        "{{\"schema\":\"boundsdb.error/1\",\"code\":\"{}\",",
        code.as_str()
    );
    let error = err.lines().last().unwrap_or_default();
    assert!(error.starts_with(&start), "{args:?}: {err}");
    assert_eq!(
        out.status.code(),
        Some(code.exit().into()),
        "{args:?}: {err}"
    );
    error.to_owned()
}

fn matches(expected: &str, actual: &str, ids: &mut BTreeMap<String, String>) {
    let mut rest = actual;
    for (index, part) in expected.split('@').enumerate() {
        let mut part = part;
        if index > 0 {
            let end = part.find('"').unwrap();
            let (id, tail) = rest.split_at(32);
            let hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
            assert!(id.bytes().all(hex), "{actual}");
            let name = part[..end].to_owned();
            assert_eq!(ids.entry(name).or_insert_with(|| id.into()), id, "{actual}");
            (part, rest) = (&part[end..], tail);
        }
        rest = rest
            .strip_prefix(part)
            .unwrap_or_else(|| panic!("{actual}\nexpected {expected}"));
    }
    assert_eq!(rest, "", "{actual}");
}

#[test]
fn journey_before_and_after_restart() {
    let temp = Temp::new("journey");
    let db = temp.0.join("db");
    let db = db.to_str().unwrap();
    let compare = [
        "compare",
        db,
        "--table",
        "usage",
        "--baseline",
        "2 * units",
        "--candidate",
        CANDIDATE,
    ];
    let mut actual = lines(&["init", db]);
    actual.extend(lines(&["sql", db, "-c", &format!("{LOAD}{QUERY}")]));
    actual.extend(lines(&compare));
    actual.extend(lines(&["sql", db, "-c", QUERY]));
    actual.extend(lines(&compare));

    let fixture = include_str!("../../../fixtures/cli/journey.jsonl");
    assert_eq!(actual.len(), fixture.lines().count(), "{actual:#?}");
    let mut ids = BTreeMap::new();
    for (expected, actual) in fixture.lines().zip(&actual) {
        matches(expected, actual, &mut ids);
    }
    let distinct: std::collections::BTreeSet<_> = ids.values().collect();
    assert_eq!(distinct.len(), ids.len());
}

fn store(temp: &Temp) -> String {
    let db = temp.0.join("db").to_str().unwrap().to_owned();
    lines(&["init", &db]);
    lines(&["sql", &db, "-c", LOAD]);
    db
}

#[test]
fn unknown_column_is_refused_with_span() {
    let temp = Temp::new("unknown");
    let db = store(&temp);
    let error = refused(
        &["sql", &db, "-c", "SELECT nope FROM usage"],
        ErrorCode::UnknownColumn,
    );
    let span = r#""statement":1,"span":{"start":"7","end":"11","line":"1","column":"8"}"#;
    assert!(error.contains(span), "{error}");

    let script = "SELECT class FROM usage; SELECT\n  units, nope FROM usage;";
    let error = refused(&["sql", &db, "-c", script], ErrorCode::UnknownColumn);
    let span = r#""statement":2,"span":{"start":"41","end":"45","line":"2","column":"10"}"#;
    assert!(error.contains(span), "{error}");

    let script = "SELECT class FROM usage;\nSELECT class FROM usage; SELECT nope FROM usage";
    let error = refused(&["sql", &db, "-c", script], ErrorCode::UnknownColumn);
    let span = r#""statement":3,"span":{"start":"57","end":"61","line":"2","column":"33"}"#;
    assert!(error.contains(span), "{error}");

    let filter = [
        "--table",
        "usage",
        "--baseline",
        "units",
        "--candidate",
        "nope",
    ];
    let args = [&["compare", db.as_str()][..], &filter].concat();
    let error = refused(&args, ErrorCode::UnknownColumn);
    assert!(error.contains(r#""input":"candidate""#), "{error}");
}

#[cfg(target_os = "linux")]
#[test]
fn identity_is_printed_before_an_implicit_commit() {
    let temp = Temp::new("printed");
    let db = store(&temp);
    let full = fs::File::options().write(true).open("/dev/full").unwrap();
    let out = tool()
        .args(["sql", &db, "-c", "INSERT INTO usage VALUES ('X', 1)"])
        .stdout(full)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(5));
    let health = lines(&["doctor", &db]).concat();
    assert!(health.contains(r#""revision":"2""#), "{health}");
}

#[cfg(unix)]
#[test]
fn interrupt_exits_130() {
    use std::io::{BufRead, BufReader, Write};

    let temp = Temp::new("interrupt");
    let db = store(&temp);
    let mut child = tool()
        .args(["sql", &db])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"SELECT units FROM usage;\n")
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(line.contains("\"kind\":\"rows\""), "{line}");
    let killed = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    assert_eq!(child.wait().unwrap().code(), Some(130));
}

/// A command that a later slice adds. Until then it is refused as UNSUPPORTED;
/// an answer contains `shows`. It never changes the store.
fn reads_or_refuses(db: &str, args: &[&str], shows: &str) -> Option<String> {
    let before = lines(&["doctor", db]);
    let out = run(args);
    assert_eq!(lines(&["doctor", db]), before, "{args:?}");
    let err = String::from_utf8(out.stderr).unwrap();
    if out.status.code() == Some(0) {
        assert_eq!(err, "", "{args:?}");
        let said = String::from_utf8(out.stdout).unwrap();
        assert!(said.contains(shows), "{args:?}: {said}");
        // A lookup of an unused identity never says committed, or at what revision.
        if let Some((_, transaction)) = said.split_once(r#""transaction":"#) {
            for wrong in [r#""committed""#, r#""revision""#] {
                assert!(!transaction.contains(wrong), "{said}");
            }
        }
        return None;
    }
    assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
    assert!(err.contains(r#""code":"UNSUPPORTED""#), "{args:?}: {err}");
    Some(err)
}

#[test]
fn errors_use_registered_exit_codes() {
    let help = lines(&["help", "errors"]);
    for &code in ErrorCode::ALL {
        let start = format!("{} (exit {}): ", code.as_str(), code.exit());
        assert!(help.iter().any(|line| line.starts_with(&start)), "{start}");
    }

    let temp = Temp::new("errors");
    let db = store(&temp);
    let sql = |text: &str, code| refused(&["sql", &db, "-c", text], code);
    sql("SELEC 1", ErrorCode::SyntaxError);
    sql("DELETE FROM usage", ErrorCode::Unsupported);
    if let Some(error) = reads_or_refuses(&db, &["sql", &db, "-c", "SHOW TABLES"], "usage") {
        assert!(error.contains(r#""span":{"#), "{error}");
    }
    sql("SELECT units FROM nowhere", ErrorCode::UnknownTable);
    sql("CREATE TABLE usage (a TEXT)", ErrorCode::DuplicateName);
    sql("SELECT units + class FROM usage", ErrorCode::TypeMismatch);
    sql(
        "INSERT INTO usage VALUES ('L', 1)",
        ErrorCode::ConstraintViolation,
    );
    sql(
        "SELECT 170141183460469231731687303715884105727 * units FROM usage",
        ErrorCode::ArithmeticOverflow,
    );
    sql("COMMIT", ErrorCode::TxnState);
    sql("BEGIN; SELECT units FROM usage", ErrorCode::TxnState);
    sql(&"x".repeat(129), ErrorCode::SyntaxError);
    sql(
        &format!("SELECT {} FROM usage", "x".repeat(129)),
        ErrorCode::LimitExceeded,
    );
    refused(&["init", &db], ErrorCode::NotEmpty);
    refused(
        &["doctor", temp.0.to_str().unwrap()],
        ErrorCode::NotADatabase,
    );
    refused(&["sql"], ErrorCode::InvalidArgument);
    reads_or_refuses(&db, &["catalog", &db], "usage");
    let id = "0".repeat(32);
    let lookup = ["doctor", &db, "--transaction", &id];
    reads_or_refuses(&db, &lookup, r#""status":"not_committed""#);
    let held = boundsdb::Database::open(Path::new(&db)).unwrap();
    refused(&["sql", &db, "-c", ""], ErrorCode::DbBusy);
    drop(held);
    fs::write(Path::new(&db).join("frontier-0"), "x").unwrap();
    refused(&["sql", &db, "-c", ""], ErrorCode::Corrupt);
}
