use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const LOAD: &str = "CREATE TABLE usage (class TEXT PRIMARY KEY, units BIGINT NOT NULL);
INSERT INTO usage (class, units) VALUES ('L', 220), ('M', 600), ('H', 180);";

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Temp {
        let path = std::env::temp_dir().join(format!("boundsdb-c-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Temp(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_boundsdb"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// Standard output of a command that succeeds.
fn output(args: &[&str]) -> String {
    let out = run(args);
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!((out.status.code(), err.as_str()), (Some(0), ""), "{args:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn store(temp: &Temp) -> String {
    let db = temp.0.join("db").to_str().unwrap().to_owned();
    output(&["init", &db]);
    output(&["sql", &db, "-c", LOAD]);
    db
}

fn compare<'a>(db: &'a str, more: &[&'a str]) -> Vec<&'a str> {
    let base = ["compare", db, "--table", "usage", "--baseline", "2 * units"];
    let candidate = "CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units";
    [&base[..], &["--candidate", candidate], more].concat()
}

#[test]
fn output_has_no_verdict_words() {
    let temp = Temp::new("verdict");
    let db = store(&temp);
    let select = "SELECT class, units FROM usage ORDER BY class; SELECT SUM(units) FROM usage";
    let lines = [
        output(&["sql", &db, "-c", select]),
        output(&compare(&db, &[])),
        output(&compare(&db, &["--where", "units < 0"])),
    ]
    .concat();
    assert_eq!(lines.lines().count(), 4, "{lines}");
    let lower = lines.to_lowercase();
    for word in ["pass", "approved", "verified", "eligible"] {
        assert!(!lower.contains(word), "{word}: {lines}");
    }
}

#[test]
fn where_of_the_tool_filters_the_totals() {
    let temp = Temp::new("where");
    let db = store(&temp);
    let line = output(&compare(&db, &["--where", "class = 'L'"]));
    let totals = r#""baseline":"440","candidate":"220","difference":"-220"}"#;
    assert!(line.trim_end().ends_with(totals), "{line}");

    for (filter, code) in [
        ("class = 'L'; DROP TABLE usage", "SYNTAX_ERROR"),
        ("units", "TYPE_MISMATCH"),
        ("", "SYNTAX_ERROR"),
    ] {
        let out = run(&compare(&db, &["--where", filter]));
        let error = String::from_utf8(out.stderr).unwrap();
        assert_eq!((out.status.code(), out.stdout.len()), (Some(2), 0));
        for part in [
            &format!(r#""code":"{code}""#),
            r#""span":{"start":""#,
            r#""details":{"input":"filter"}"#,
        ] {
            assert!(error.contains(part), "{filter}: {error}");
        }
    }
}
