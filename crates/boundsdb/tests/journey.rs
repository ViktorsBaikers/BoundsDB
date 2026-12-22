use std::fs;
use std::path::{Path, PathBuf};

use boundsdb::{Comparison, Database, ErrorCode, Outcome, Prepared, Session, Value};

const CANDIDATE: &str = "CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units";

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Temp {
        let path = std::env::temp_dir().join(format!("boundsdb-l-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Temp(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn load(database: &Database) {
    let mut session = database.session();
    let mut run = |sql| session.execute(sql, &[]).unwrap();
    run("CREATE TABLE usage (class TEXT PRIMARY KEY, units BIGINT NOT NULL)");
    run("BEGIN");
    run("INSERT INTO usage (class, units) VALUES ('L', 220), ('M', 600), ('H', 180)");
    run("COMMIT");
}

fn text(value: &Value) -> String {
    format!("\"{value}\"")
}

/// The result and comparison lines of the fixture, from library values.
fn answers(database: &Database, first: u64) -> Vec<String> {
    let mut session = database.session();
    let select = "SELECT class, units FROM usage ORDER BY class";
    let sums =
        format!("SELECT SUM(2 * units) AS baseline, SUM({CANDIDATE}) AS candidate FROM usage");
    let mut lines = Vec::new();
    for (statement, sql) in (first..).zip([select, &sums]) {
        let Outcome::Rows(rows) = session.execute(sql, &[]).unwrap() else {
            panic!("{sql}");
        };
        let columns = rows
            .columns
            .iter()
            .map(|c| format!("{{\"name\":\"{}\",\"type\":\"{}\"}}", c.name, c.data_type));
        let values = rows
            .rows
            .iter()
            .map(|row| format!("[{}]", row.iter().map(text).collect::<Vec<_>>().join(",")));
        lines.push(format!(
            "{{\"schema\":\"boundsdb.sql/1\",\"statement\":{statement},\"kind\":\"rows\",\
             \"revision\":\"{}\",\"uncommitted\":{},\"columns\":[{}],\"rows\":[{}]}}",
            rows.revision,
            rows.uncommitted,
            columns.collect::<Vec<_>>().join(","),
            values.collect::<Vec<_>>().join(","),
        ));
    }
    let result = database
        .compare(&Comparison {
            table: "usage",
            baseline: "2 * units",
            candidate: CANDIDATE,
            filter: None,
        })
        .unwrap();
    lines.push(format!(
        "{{\"schema\":\"boundsdb.compare/1\",\"table\":\"{}\",\"revision\":\"{}\",\"type\":\"{}\",\
         \"baseline\":{},\"candidate\":{},\"difference\":{}}}",
        result.table,
        result.revision,
        result.data_type,
        text(&result.baseline),
        text(&result.candidate),
        text(&result.difference),
    ));
    lines
}

#[test]
fn library_matches_cli_fixture() {
    let fixture: Vec<&str> = include_str!("../../../fixtures/cli/journey.jsonl")
        .lines()
        .collect();
    let temp = Temp::new("fixture");
    let path = temp.0.join("db");
    let database = Database::init(&path).unwrap();
    load(&database);
    assert_eq!(database.revision().0, 2);
    assert_eq!(answers(&database, 5), fixture[7..10]);
    database.close().unwrap();
    let database = Database::open(&path).unwrap();
    assert_eq!(answers(&database, 1), fixture[10..13]);
}

#[test]
fn refusals_publish_nothing() {
    let temp = Temp::new("refusals");
    let path = temp.0.join("db");
    let database = Database::init(&path).unwrap();
    load(&database);
    let mut session = database.session();
    let mut other = database.session();
    let code = |result: Result<Outcome, boundsdb::Error>| result.unwrap_err().code;

    // The last row repeats a stored key, so no row of the statement is kept.
    let error = session
        .execute(
            "INSERT INTO usage VALUES ('A', 1), ('A2', 2), ('L', 3)",
            &[],
        )
        .unwrap_err();
    assert_eq!(
        (error.code, error.row),
        (ErrorCode::ConstraintViolation, Some(3)),
        "{error}"
    );
    let error = session
        .execute("INSERT INTO usage VALUES ('B', 1), ('B', 2)", &[])
        .unwrap_err();
    assert_eq!(error.row, Some(2), "{error}");

    session.execute("BEGIN", &[]).unwrap();
    session
        .execute("INSERT INTO usage VALUES ('C', 1)", &[])
        .unwrap();
    assert_eq!(
        code(session.execute("SELECT nope FROM usage", &[])),
        ErrorCode::UnknownColumn
    );
    assert_eq!(
        code(session.execute("SELECT units FROM usage", &[])),
        ErrorCode::TxnAborted
    );
    assert_eq!(session.commit().unwrap_err().code, ErrorCode::TxnAborted);
    session.rollback().unwrap();

    let first = session.begin(None).unwrap();
    other.begin(None).unwrap();
    session
        .execute("INSERT INTO usage VALUES ('D', 1)", &[])
        .unwrap();
    other
        .execute("INSERT INTO usage VALUES ('D', 2)", &[])
        .unwrap();
    assert_eq!(session.commit().unwrap().0, 3);
    assert_eq!(
        other.commit().unwrap_err().code,
        ErrorCode::SerializationConflict
    );
    let again = other.begin(Some(first)).unwrap_err();
    assert_eq!(
        (again.code, again.revision.map(|r| r.0)),
        (ErrorCode::DuplicateTransaction, Some(3))
    );
    drop((session, other));
    drop(database);

    let database = Database::open(&path).unwrap();
    let catalog = database.catalog();
    assert_eq!((database.revision().0, catalog.tables[0].rows), (3, 4));
    let again = database.session().begin(Some(first)).unwrap_err();
    assert_eq!(again.code, ErrorCode::DuplicateTransaction);
    let _: &dyn Fn(boundsdb::Session<'_>) = &|session| sends(session);
    shares(&database);
}

fn sends<T: Send>(_: T) {}
fn shares<T: Send + Sync>(_: &T) {}

/// Every changed byte of a committed log is refused, never accepted or a panic.
#[test]
fn damaged_log_is_refused() {
    let temp = Temp::new("damaged");
    let path = temp.0.join("db");
    let database = Database::init(&path).unwrap();
    load(&database);
    database
        .session()
        .execute(
            "CREATE TABLE t (a INTEGER CHECK (a > 0), b DECIMAL(9,2), UNIQUE (b, a))",
            &[],
        )
        .unwrap();
    drop(database);
    let log = path.join("log-00000001");
    let bytes = fs::read(&log).unwrap();
    for at in 0..bytes.len() {
        let mut damaged = bytes.clone();
        damaged[at] ^= 0x41;
        fs::write(&log, damaged).unwrap();
        let error = Database::open(&path).err().expect("damage");
        assert_eq!(error.code, ErrorCode::Corrupt, "byte {at}: {error}");
        // Byte 100 is in the first frame, which follows the 96 bytes of the header.
        if at == 100 {
            assert_eq!(error.detail("offset"), Some("96"), "{error}");
        }
    }
    fs::write(&log, bytes).unwrap();
    let catalog = Database::open(&path).unwrap().catalog();
    assert_eq!(catalog.tables[1].checks, ["(\"a\" > 0)"]);
}

const PRICES: &str = "CREATE TABLE prices (price BIGINT)";
/// Uncommitted, so its catalog version is the one the next commit takes.
const SECRET: [&str; 3] = [
    "BEGIN",
    "CREATE TABLE secret (x BIGINT)",
    "INSERT INTO secret VALUES (666)",
];

fn run(session: &mut Session<'_>, statements: &[&str]) {
    for sql in statements {
        session.execute(sql, &[]).unwrap();
    }
}

fn published(database: &Database) -> (u64, Vec<u64>) {
    let tables = database.catalog().tables;
    let rows = tables.iter().map(|table| table.rows).collect();
    (database.revision().0, rows)
}

/// Refused, with nothing published.
fn refused(database: &Database, session: &mut Session<'_>, prepared: &Prepared) -> boundsdb::Error {
    let before = published(database);
    let error = session.execute_prepared(prepared, &[]).unwrap_err();
    assert_eq!(published(database), before, "{error}");
    error
}

#[test]
fn prepared_statement_never_reads_another_catalog() {
    for (secret, prices) in [
        ("SELECT x FROM secret", "SELECT price FROM prices"),
        (
            "INSERT INTO secret VALUES (7)",
            "INSERT INTO prices VALUES (7)",
        ),
    ] {
        // Each case has its own database, so both catalogs are at version 1.
        for case in 0..5 {
            let temp = Temp::new("scope");
            let database = Database::init(&temp.0.join("db")).unwrap();
            let mut a = database.session();
            let mut b = database.session();
            run(&mut a, &SECRET);
            let (prepared, session) = match case {
                // Prepared on a committed catalog, run on an uncommitted one.
                0 => {
                    run(&mut b, &[PRICES]);
                    (b.prepare(prices).unwrap(), &mut a)
                }
                // The other way.
                1 => {
                    run(&mut b, &[PRICES]);
                    (a.prepare(secret).unwrap(), &mut b)
                }
                // Both uncommitted, in two sessions.
                2 => {
                    run(&mut b, &["BEGIN", PRICES]);
                    (b.prepare(prices).unwrap(), &mut a)
                }
                // A later transaction of the same session.
                3 => {
                    let prepared = a.prepare(secret).unwrap();
                    a.execute_prepared(&prepared, &[]).unwrap();
                    a.rollback().unwrap();
                    run(&mut a, &["BEGIN", PRICES]);
                    (prepared, &mut a)
                }
                // Rolled back, and its version reached by another commit.
                _ => {
                    let prepared = a.prepare(secret).unwrap();
                    a.rollback().unwrap();
                    run(&mut b, &[PRICES]);
                    (prepared, &mut a)
                }
            };
            let error = refused(&database, session, &prepared);
            assert!(error.span.is_some(), "case {case}, {secret}: {error}");
            let refusals = [ErrorCode::Unsupported, ErrorCode::SchemaChanged];
            assert!(refusals.contains(&error.code), "case {case}: {error}");
        }
    }
    another_open_is_another_database();
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
}

/// Copies share a database ID and may reach one catalog version with other tables.
fn another_open_is_another_database() {
    let temp = Temp::new("copies");
    let (first, second) = (temp.0.join("a"), temp.0.join("b"));
    let older = temp.0.join("older");
    drop(Database::init(&first).unwrap());
    copy(&first, &second);
    copy(&first, &older);
    let prepare = |database: &Database| {
        let mut session = database.session();
        run(&mut session, &[PRICES]);
        ["SELECT price FROM prices", "INSERT INTO prices VALUES (7)"]
            .map(|sql| session.prepare(sql).unwrap())
    };
    let refused_by = |database: &Database, prepared: &[Prepared; 2]| {
        let mut session = database.session();
        let salaries = "CREATE TABLE salaries (secret BIGINT)";
        run(
            &mut session,
            &[salaries, "INSERT INTO salaries VALUES (666)"],
        );
        for prepared in prepared {
            let error = refused(database, &mut session, prepared);
            assert_eq!(error.code, ErrorCode::InvalidArgument, "{error}");
        }
    };

    let one = Database::open(&first).unwrap();
    let two = Database::open(&second).unwrap();
    refused_by(&two, &prepare(&one));
    drop(one);

    // One path, restored from the older copy between prepare and run.
    fs::remove_dir_all(&first).unwrap();
    copy(&older, &first);
    let one = Database::open(&first).unwrap();
    let prepared = prepare(&one);
    drop(one);
    fs::remove_dir_all(&first).unwrap();
    copy(&older, &first);
    refused_by(&Database::open(&first).unwrap(), &prepared);
}

#[test]
fn a_refused_row_carries_its_span() {
    let temp = Temp::new("rows");
    let database = Database::init(&temp.0.join("db")).unwrap();
    load(&database);
    let mut session = database.session();
    let create = "CREATE TABLE d (a DECIMAL(5,2) CHECK (a > 0.00))";
    session.execute(create, &[]).unwrap();
    for (into, good, bad, code) in [
        (
            "usage",
            "('A', 1)",
            "('L', 2)",
            ErrorCode::ConstraintViolation,
        ),
        (
            "usage",
            "('A', 1)",
            "('B', NULL)",
            ErrorCode::ConstraintViolation,
        ),
        ("usage", "('A', 1)", "(2, 2)", ErrorCode::TypeMismatch),
        ("d", "(1.00)", "(-1.00)", ErrorCode::ConstraintViolation),
        ("d", "(1.00)", "(12345.67)", ErrorCode::ArithmeticOverflow),
    ] {
        let sql = format!("INSERT INTO {into} VALUES {good},\n  {bad}");
        let error = session.execute(&sql, &[]).unwrap_err();
        assert_eq!((error.code, error.row), (code, Some(2)), "{sql}: {error}");
        let span = error.span.unwrap_or_else(|| panic!("{sql}: no span"));
        assert_eq!((span.line, span.column), (2, 3), "{sql}");
        let found = &sql[span.start as usize..span.end as usize];
        assert_eq!(found, bad, "{sql}");
    }
}

/// A filter is applied or refused, never dropped.
#[test]
fn a_comparison_filter_is_never_ignored() {
    let temp = Temp::new("filter");
    let database = Database::init(&temp.0.join("db")).unwrap();
    load(&database);
    let result = database.compare(&Comparison {
        table: "usage",
        baseline: "2 * units",
        candidate: CANDIDATE,
        filter: Some("class = 'L'"),
    });
    match result {
        Ok(found) => assert_eq!(
            [found.baseline, found.candidate, found.difference].map(|total| total.to_string()),
            ["440", "220", "-220"]
        ),
        Err(error) => assert_eq!(error.code, ErrorCode::Unsupported, "{error}"),
    }
}

#[test]
fn a_difference_beyond_128_bits_is_refused() {
    let temp = Temp::new("difference");
    let database = Database::init(&temp.0.join("db")).unwrap();
    let mut session = database.session();
    let create = "CREATE TABLE h (b HUGEINT, c HUGEINT)";
    session.execute(create, &[]).unwrap();
    let max = i128::MAX;
    let insert = format!("INSERT INTO h VALUES (-{max}, {max})");
    session.execute(&insert, &[]).unwrap();
    let error = database
        .compare(&Comparison {
            table: "h",
            baseline: "b",
            candidate: "c",
            filter: None,
        })
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ArithmeticOverflow, "{error}");
}
