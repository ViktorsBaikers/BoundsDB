mod common;

use common::Temp;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::{fd::OwnedFd, unix::net::UnixStream};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
#[cfg(unix)]
use std::{
    io::{BufRead, BufReader},
    net::Shutdown,
};

impl Temp {
    fn store(&self) -> String {
        let db = self.0.join("db").to_str().unwrap().to_owned();
        assert_eq!(run(&["init", &db], &[]).status.code(), Some(0));
        db
    }
}

/// Makes a debug build treat piped input as a terminal session.
const TERMINAL: &[(&str, &str)] = &[("BOUNDSDB_TEST_TERMINAL", "1")];

fn spawn(args: &[&str], env: &[(&str, &str)]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_boundsdb"))
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Runs the tool and streams `input` to it in the given pieces.
fn run(args: &[&str], input: &[&str]) -> Output {
    run_in(&[], args, input)
}

fn run_in(env: &[(&str, &str)], args: &[&str], input: &[&str]) -> Output {
    let mut child = spawn(args, env);
    let mut stdin = child.stdin.take().unwrap();
    for piece in input {
        // A tool that stopped at an error no longer reads.
        let _ = stdin
            .write_all(piece.as_bytes())
            .and_then(|()| stdin.flush());
    }
    drop(stdin);
    child.wait_with_output().unwrap()
}

fn last_line(db: &str, sql: &str) -> String {
    let out = run(&["sql", db, "-c", sql], &[]);
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!((out.status.code(), err.as_str()), (Some(0), ""), "{sql}");
    let out = String::from_utf8(out.stdout).unwrap();
    out.lines().last().unwrap().to_owned()
}

#[test]
fn script_error_names_statement_and_row() {
    let script = "CREATE TABLE t (a BIGINT PRIMARY KEY, b SMALLINT NOT NULL);\n\
                  BEGIN;\n\
                  INSERT INTO t VALUES (1, 1),\n  (2, 2), (1, 3);\n\
                  COMMIT;\n";
    let start = script.find("(1, 3)").unwrap();
    let span = format!(
        r#""statement":3,"span":{{"start":"{start}","end":"{}","line":"4","column":"11"}},"row":"3","details":{{"table":"t","columns":"a","#,
        start + "(1, 3)".len()
    );
    let (head, tail) = script.split_at(start + 3);
    for streamed in [false, true] {
        let temp = Temp::new(&format!("script-{streamed}"));
        let db = temp.store();
        let out = match streamed {
            false => run(&["sql", &db, "-c", script], &[]),
            // Cut inside the offending row.
            true => run(&["sql", &db], &[head, tail]),
        };
        let err = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(2), "{err}");
        assert!(err.contains(r#""code":"CONSTRAINT_VIOLATION""#), "{err}");
        assert!(err.contains(&span), "{err}\nexpected {span}");
        // The table of statement 1 stays, without a row of the load.
        assert_eq!(
            last_line(&db, "SELECT a FROM t"),
            r#"{"schema":"boundsdb.sql/1","statement":1,"kind":"rows","revision":"1","uncommitted":false,"columns":[{"name":"a","type":"BIGINT"}],"rows":[]}"#
        );
    }
}

#[test]
fn usage_names_the_argument_that_was_not_understood() {
    for (args, named) in [
        (&["frob"][..], Some("frob")),
        (&["-h"], Some("-h")),
        (&["init", "--force"], Some("--force")),
        (&["sql", "db", "-x"], Some("-x")),
        (&["sql", "db", "-c", "SHOW TABLES", "more"], Some("more")),
        (&["--version", "x"], Some("x")),
        (&["sql"], None),
        (&["help", "a", "b"], Some("b")),
        (
            &["doctor", "db", "--transaction", "ID", "extra"],
            Some("extra"),
        ),
    ] {
        let out = run(args, &[]);
        let err = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(2), "{err}");
        let start = match named {
            Some(argument) => format!(r#""message":"`{argument}` was not understood; expected "#),
            None => r#""message":"expected "#.to_owned(),
        };
        assert!(err.contains(&start), "{args:?}: {err}");
    }
    for (args, start) in [
        (
            &["compare", "--table", "t"][..],
            "PATH is missing before `--table`; expected ",
        ),
        (
            &["sql", "-c", "x"],
            "PATH is missing before `-c`; expected ",
        ),
        (
            &["doctor", "--transaction", "x"],
            "PATH is missing before `--transaction`; expected ",
        ),
        (&["sql", "db", "-c"], "`-c` lacks its value; expected "),
        (
            &["doctor", "db", "--transaction"],
            "`--transaction` lacks its value; expected ",
        ),
        (
            &["compare", "db", "--table", "t", "--baseline", "1"],
            r#"compare needs --candidate""#,
        ),
        (
            &["compare", "db", "--table"],
            r#"`--table` lacks its value""#,
        ),
        (&["compare", "db", "stray"], r#"unknown option `stray`""#),
        (
            &["help", "nope"],
            r#"`nope` was not understood; run `boundsdb help` for the list""#,
        ),
    ] {
        let out = run(args, &[]);
        let err = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(2), "{err}");
        let start = format!(r#""message":"{start}"#);
        assert!(err.contains(&start), "{args:?}: {err}");
    }
}

#[test]
fn rows_keep_their_line_format() {
    let temp = Temp::new("rows");
    let db = temp.store();
    let setup = "CREATE TABLE t (a BIGINT, \"q\"\"q\" TEXT, f BOOLEAN);\n\
                 INSERT INTO t VALUES (1, 'x\"y\\', TRUE), (2, NULL, FALSE);";
    last_line(&db, setup);
    assert_eq!(
        last_line(&db, "SELECT a, \"q\"\"q\", f FROM t ORDER BY a"),
        r#"{"schema":"boundsdb.sql/1","statement":1,"kind":"rows","revision":"2","uncommitted":false,"columns":[{"name":"a","type":"BIGINT"},{"name":"q\"q","type":"TEXT"},{"name":"f","type":"BOOLEAN"}],"rows":[["1","x\"y\\",true],["2",null,false]]}"#
    );
}

/// Runs a script as a terminal session does, and returns the statement and code
/// of every error, and the output lines.
fn terminal(db: &str, script: &str) -> (Vec<(u64, String)>, Vec<String>) {
    let mut child = spawn(&["sql", db], TERMINAL);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{script}");
    let field = |line: &str, start: &str, end: char| {
        let from = line.find(start).unwrap() + start.len();
        line[from..].split(end).next().unwrap().to_owned()
    };
    let errors = String::from_utf8(out.stderr).unwrap();
    let errors = errors.lines().map(|line| {
        // The end of the input belongs to no statement: zero.
        let statement = match line.contains("\"statement\":") {
            true => field(line, "\"statement\":", ',').replace('}', ""),
            false => "0".to_owned(),
        };
        (statement.parse().unwrap(), field(line, "\"code\":\"", '"'))
    });
    let out = String::from_utf8(out.stdout).unwrap();
    (errors.collect(), out.lines().map(str::to_owned).collect())
}

fn codes(codes: &[(u64, &str)]) -> Vec<(u64, String)> {
    let codes = codes.iter();
    codes.map(|&(at, code)| (at, code.to_owned())).collect()
}

fn read_line(statement: u64, revision: u64, values: &[u64]) -> String {
    let rows: Vec<_> = values.iter().map(|v| format!("[\"{v}\"]")).collect();
    format!(
        r#"{{"schema":"boundsdb.sql/1","statement":{statement},"kind":"rows","revision":"{revision}","uncommitted":false,"columns":[{{"name":"a","type":"BIGINT"}}],"rows":[{}]}}"#,
        rows.join(",")
    )
}

#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs the terminal flag of a debug build"
)]
fn refused_begin_in_terminal_runs_nothing() {
    let temp = Temp::new("terminal");
    let db = temp.store();
    let retry = "BEGIN TRANSACTION ID '0123456789abcdef0123456789abcdef';\n\
                 INSERT INTO t VALUES (1);\nCOMMIT;\n";
    last_line(&db, "CREATE TABLE t (a BIGINT)");
    last_line(&db, retry);

    // A pasted retry from idle, and every kind of statement after it.
    let refused = [
        "INSERT INTO t VALUES (1)",
        "COMMIT",
        "SELECT a FROM t",
        "CREATE TABLE u (a BIGINT)",
        "SHOW TABLES",
        "DESCRIBE t",
        "EXPLAIN SELECT a FROM t",
        "BEGIN",
        "nonsense",
        "ROLLBACK now",
        "INSERT INTO t VALUES (1)",
        "COMMIT",
    ];
    let script = format!(
        "{}{};\nROLLBACK;\nSELECT a FROM t;\nBEGIN;\nROLLBACK;\n",
        retry.split_inclusive('\n').next().unwrap(),
        refused.join(";\n")
    );
    let (errors, lines) = terminal(&db, &script);
    let mut expected = vec![(1, "DUPLICATE_TRANSACTION")];
    let end = 1 + refused.len() as u64;
    expected.extend((2..=end).map(|at| (at, "TXN_ABORTED")));
    assert_eq!(errors, codes(&expected));
    assert_eq!(
        lines[0],
        format!(
            r#"{{"schema":"boundsdb.sql/1","statement":{},"kind":"rollback","revision":"2"}}"#,
            end + 1
        )
    );
    assert_eq!(lines[1], read_line(end + 2, 2, &[1]));
    assert_eq!(lines.len(), 4, "{lines:?}");

    // From an open transaction with an uncommitted row.
    let script = format!("BEGIN;\nINSERT INTO t VALUES (7);\n{retry}ROLLBACK;\nSELECT a FROM t;\n");
    let (errors, lines) = terminal(&db, &script);
    let expected = [(3, "TXN_STATE"), (4, "TXN_ABORTED"), (5, "TXN_ABORTED")];
    assert_eq!(errors, codes(&expected));
    assert_eq!(lines.last().unwrap(), &read_line(7, 2, &[1]));

    // From a failed transaction.
    let script = format!("BEGIN;\nnonsense;\n{retry}ROLLBACK;\nSELECT a FROM t;\n");
    let (errors, lines) = terminal(&db, &script);
    let expected = [
        (2, "SYNTAX_ERROR"),
        (3, "TXN_ABORTED"),
        (4, "TXN_ABORTED"),
        (5, "TXN_ABORTED"),
    ];
    assert_eq!(errors, codes(&expected));
    assert_eq!(lines.last().unwrap(), &read_line(7, 2, &[1]));

    // A BEGIN that does not parse, however it is written.
    for begin in [
        "BEGIN TRANSACTION ID",
        "BEGIN TRANSACTION ID 'abc'",
        "-- retry\n/* of; */ begin now",
        "\u{feff}\u{200b}Begin",
        "BEGIN\u{a0}TRANSACTION",
    ] {
        let script = format!("{begin};\nINSERT INTO t VALUES (8);\nCOMMIT;\n");
        let (errors, lines) = terminal(&db, &script);
        assert_eq!(
            errors[1..],
            codes(&[(2, "TXN_ABORTED"), (3, "TXN_ABORTED")]),
            "{begin}"
        );
        assert!(lines.is_empty(), "{begin}: {lines:?}");
    }

    // Text without a semicolon before a pasted retry becomes one statement with
    // it, wherever the BEGIN then stands.
    let paste = "BEGIN TRANSACTION ID '0123456789abcdef0123456789abcdef';\n\
                 INSERT INTO t VALUES (1);\nINSERT INTO t VALUES (1);\nCOMMIT;\n";
    let mut scripts: Vec<_> = [
        "SELECT a FROM t\n",
        "SELECT a FROM t",
        "COMMIT\n",
        "INSERT INTO t VALUES (9)\n",
        "foo\n",
        "\u{1b}[200~",
        "SELECT 1\n",
        "SELECT 1",
        // The comment takes the first INSERT into the statement.
        "SELECT 1 -- ",
    ]
    .iter()
    .map(|before| {
        let pieces = if before.ends_with("-- ") { 3 } else { 4 };
        (format!("{before}{paste}"), pieces)
    })
    .collect();
    // An open quote takes a whole retry; the next paste is refused as well.
    scripts.push((format!("'\n{retry}';\n{retry}"), 4));
    for (script, pieces) in scripts {
        let (errors, lines) = terminal(&db, &script);
        assert_eq!(errors[0].0, 1, "{script}");
        let later: Vec<_> = (2..=pieces).map(|at| (at, "TXN_ABORTED")).collect();
        assert_eq!(errors[1..], codes(&later), "{script}");
        assert!(lines.is_empty(), "{script}: {lines:?}");
    }
    assert_eq!(last_line(&db, "SELECT a FROM t"), read_line(1, 2, &[1]));

    // A command is no terminal session: it stops at its first error.
    let sql = "nonsense; INSERT INTO t VALUES (9)";
    let out = spawn(&["sql", &db, "-c", sql], TERMINAL)
        .wait_with_output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(last_line(&db, "SELECT a FROM t"), read_line(1, 2, &[1]));

    // The row of the discarded transaction is never published.
    let script = "BEGIN;\nINSERT INTO t VALUES (2);\nBEGIN;\nROLLBACK;\n\
                  INSERT INTO t VALUES (3);\nCOMMIT;\nSELECT a FROM t;\n";
    let (errors, lines) = terminal(&db, script);
    assert_eq!(errors, codes(&[(3, "TXN_STATE"), (6, "TXN_STATE")]));
    // The write after the ROLLBACK is announced as one of its own.
    let begin = r#"{"schema":"boundsdb.sql/1","statement":5,"kind":"begin","#;
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with(begin) && line.ends_with(r#""implicit":true}"#)),
        "{lines:?}"
    );
    assert_eq!(lines.last().unwrap(), &read_line(7, 3, &[1, 3]));

    // Input that ends before the ROLLBACK publishes nothing either.
    let (errors, _) = terminal(&db, "BEGIN;\nINSERT INTO t VALUES (4);\nBEGIN;\n");
    assert_eq!(errors, codes(&[(3, "TXN_STATE"), (0, "TXN_STATE")]));
    assert_eq!(last_line(&db, "SELECT a FROM t"), read_line(1, 3, &[1, 3]));
}

/// Standard output is a socket, which can be shut even while a child that
/// another test is starting still holds it, as a closed pipe cannot.
#[cfg(unix)]
#[test]
fn an_uncommitted_row_is_labelled_and_a_lost_commit_line_names_the_commit() {
    let temp = Temp::new("lost");
    let db = temp.store();
    last_line(&db, "CREATE TABLE t (a BIGINT)");
    let (ours, theirs) = UnixStream::pair().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_boundsdb"))
        .args(["sql", &db])
        .stdin(Stdio::piped())
        .stdout(OwnedFd::from(theirs))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(&ours);
    let script = b"BEGIN;\nINSERT INTO t VALUES (1);\nSELECT a FROM t;\n";
    input.write_all(script).unwrap();
    let mut said = String::new();
    for _ in 0..3 {
        assert_ne!(output.read_line(&mut said).unwrap(), 0, "{said}");
    }
    assert!(said.contains(r#""uncommitted":true"#), "{said}");
    // Closed before the commit line is written.
    ours.shutdown(Shutdown::Both).unwrap();
    input.write_all(b"COMMIT;\n").unwrap();
    drop(input);
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(5), "{err}");
    for part in [
        r#""code":"IO_ERROR""#,
        "; the transaction committed; do not run it again\"",
        r#""transaction":""#,
        r#""revision":"2""#,
    ] {
        assert!(err.contains(part), "{part}: {err}");
    }
    let stored = last_line(&db, "SELECT a FROM t");
    assert!(stored.ends_with(r#""rows":[["1"]]}"#), "{stored}");
}

/// Standard input commits a table, then `gone` of the directory, `""` for all of
/// it, leaves its path and `after` follows.
#[cfg(unix)]
fn moved_away(temp: &Temp, gone: &str, after: &[u8]) -> Output {
    let away = |db: &std::path::Path| {
        std::fs::rename(db.join(gone), temp.0.join("aside")).unwrap();
    };
    changed_under(temp, away, after)
}

/// Standard input commits a table, `change` meets the database and `after` follows.
#[cfg(unix)]
fn changed_under(temp: &Temp, change: impl FnOnce(&std::path::Path), after: &[u8]) -> Output {
    let db = temp.store();
    let mut child = spawn(&["sql", &db], &[]);
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    input.write_all(b"CREATE TABLE t (a BIGINT);\n").unwrap();
    let mut said = String::new();
    while !said.contains(r#""kind":"commit""#) {
        assert_ne!(output.read_line(&mut said).unwrap(), 0, "{said}");
    }
    change(std::path::Path::new(&db));
    input.write_all(after).unwrap();
    drop(input);
    child.wait_with_output().unwrap()
}

#[cfg(unix)]
#[test]
fn a_refused_statement_keeps_the_earlier_ones() {
    // Refused before its first write: the directory is no longer at its path.
    let out = moved_away(&Temp::new("kept"), "", b"INSERT INTO t VALUES (1);\n");
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(5), "{err}");
    for part in [
        r#""code":"IO_ERROR""#,
        "; this transaction was not committed\"",
        "run again only what was not reported as committed.",
    ] {
        assert!(err.contains(part), "{part}: {err}");
    }
    for part in ["nothing was committed", "run the command again"] {
        assert!(!err.contains(part), "{part}: {err}");
    }

    // The prohibition is for a refused input: this refusal after a commit is none.
    let cut = |db: &std::path::Path| {
        let log = std::fs::OpenOptions::new()
            .write(true)
            .open(db.join("log-00000001"))
            .unwrap();
        log.set_len(log.metadata().unwrap().len() - 1).unwrap();
    };
    let out = changed_under(&Temp::new("short"), cut, b"INSERT INTO t VALUES (1);\n");
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(5), "{err}");
    assert!(err.contains(r#""code":"CORRUPT""#), "{err}");
    assert!(!err.contains("do not run again"), "{err}");

    // A refusal that ends the run after a commit of the same input.
    let temp = Temp::new("twice");
    let db = temp.store();
    last_line(&db, "CREATE TABLE t (a BIGINT)");
    let commit = "INSERT INTO t VALUES (1);\n";
    let said = "; do not run again in this database what was reported as committed\"";
    // More than a statement may hold, and no end.
    let long = format!("SELECT '{}", "x".repeat(1 << 20));
    let piped: &[(&str, &str)] = &[];
    let cases = [
        (piped, "SELEC 1;", "SYNTAX_ERROR", 2, 1),
        (piped, &long, "LIMIT_EXCEEDED", 2, 1),
        (piped, "BEGIN;", "TXN_STATE", 2, 1),
        // A terminal session goes on, also to an open transaction at its end.
        (TERMINAL, "SELEC 1;\n", "SYNTAX_ERROR", 0, 0),
        (TERMINAL, "BEGIN;", "TXN_STATE", 0, 0),
        (TERMINAL, "SELEC 1;\nBEGIN;", "TXN_STATE", 0, 0),
        (TERMINAL, &long, "LIMIT_EXCEEDED", 2, 1),
    ];
    for (env, tail, code, exit, times) in cases {
        for (first, times) in [(commit, times), ("", 0)] {
            let out = run_in(env, &["sql", &db], &[first, tail]);
            let err = String::from_utf8(out.stderr).unwrap();
            let case = format!("{env:?} {first:?} {code}: {err:.2000}");
            assert_eq!(out.status.code(), Some(exit), "{case}");
            assert!(err.contains(code), "{case}");
            assert_eq!(err.matches(said).count(), times, "{case}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_moved_database_is_looked_up_again() {
    // Only the closing checkpoint meets the move, and no commit is refused.
    for (name, gone) in [("away", ""), ("unlogged", "log-00000001")] {
        let out = moved_away(&Temp::new(name), gone, b"");
        let err = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(0), "{err}");
        assert_eq!(err.lines().count(), 1, "{err}");
        for part in [
            r#""kind":"CHECKPOINT_FAILED""#,
            "look up there the identity of each commit made since the move or removal began",
            r#""action":"Follow the message if it names a step, and fix the cause before the next command.""#,
        ] {
            assert!(err.contains(part), "{part}: {err}");
        }
        for part in ["is saved in", "do not run"] {
            assert!(!err.contains(part), "{part}: {err}");
        }
    }
}

#[test]
fn input_that_is_not_utf_8_is_refused() {
    let temp = Temp::new("bytes");
    let db = temp.store();
    last_line(&db, "CREATE TABLE t (a BIGINT)");
    // A byte that starts no character, and half a character at the end.
    for (tail, ends) in [(&b"\xff"[..], false), (b"\xc3", true)] {
        let mut child = spawn(&["sql", &db], &[]);
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"INSERT INTO t VALUES (1);\n").unwrap();
        input.write_all(tail).unwrap();
        // A wrong byte is refused while the input is still open.
        let open = (!ends).then_some(input);
        let deadline = Instant::now() + Duration::from_secs(60);
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "{tail:?}: still reading");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(open);
        let out = child.wait_with_output().unwrap();
        let err = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(2), "{err}");
        assert!(
            err.contains(r#""message":"standard input is not UTF-8""#),
            "{err}"
        );
        // The row before the bad byte is stored, so the whole script must not run again.
        let action = r#""action":"Correct what the message names, then run again only what was not reported as committed.""#;
        assert!(err.contains(action), "{err}");
    }
    let stored = last_line(&db, "SELECT a FROM t");
    assert!(stored.ends_with(r#""rows":[["1"],["1"]]}"#), "{stored}");
}

/// The tool itself ignores the signal of the file size limit.
#[cfg(unix)]
#[test]
fn a_write_past_the_file_size_limit_is_an_io_error() {
    let temp = Temp::new("ulimit");
    let db = temp.store();
    last_line(&db, "CREATE TABLE t (b TEXT)");
    // At most 32 KiB, whatever unit this shell counts in.
    let mut child = Command::new("sh")
        .args(["-c", "ulimit -f 32; exec \"$0\" sql \"$1\""])
        .args([env!("CARGO_BIN_EXE_boundsdb"), &db])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let insert = format!("INSERT INTO t VALUES ('{}');\n", "x".repeat(40_000));
    let mut input = child.stdin.take().unwrap();
    input.write_all(insert.as_bytes()).unwrap();
    drop(input);
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(5), "{:?} {err}", out.status);
    assert!(err.contains(r#""code":"IO_ERROR""#), "{err}");
}

#[test]
fn lost_output_inside_a_rows_line_keeps_no_uncommitted_row() {
    let temp = Temp::new("output");
    let db = temp.store();
    last_line(&db, "CREATE TABLE t (b TEXT)");
    // Longer than a pipe holds, so that the line is cut while it is written.
    let value = format!("('{}')", "x".repeat(1000));
    let script = format!(
        "BEGIN;\nINSERT INTO t VALUES {};\nSELECT b FROM t;\nCOMMIT;\n",
        vec![value; 500].join(",")
    );
    let mut child = spawn(&["sql", &db], &[]);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let mut output = child.stdout.take().unwrap();
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("\"rows\":[") {
        let mut chunk = [0; 512];
        let length = output.read(&mut chunk).unwrap();
        assert_ne!(length, 0, "no rows line");
        seen.extend_from_slice(&chunk[..length]);
    }
    drop(output);
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(5), "{err}");
    assert!(err.contains(r#""code":"IO_ERROR""#), "{err}");
    assert!(err.contains(r#""statement":3"#), "{err}");
    let left = last_line(&db, "SELECT b FROM t");
    assert!(left.contains(r#""revision":"1""#), "{left}");
    assert!(left.ends_with(r#""rows":[]}"#), "{left}");
}
