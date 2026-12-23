use std::fs;
use std::path::{Path, PathBuf};

use boundsdb::{Comparison, ComparisonResult, DataType, Database, Error, ErrorCode, Value};

const INPUTS: [&str; 3] = ["baseline", "candidate", "filter"];

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Temp {
        let path = std::env::temp_dir().join(format!("boundsdb-r-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Temp(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn load(path: &Path) -> Database {
    let database = Database::init(path).unwrap();
    let mut session = database.session();
    let mut run = |sql| session.execute(sql, &[]).unwrap();
    run("CREATE TABLE usage (class TEXT PRIMARY KEY, units BIGINT NOT NULL)");
    run("INSERT INTO usage (class, units) VALUES ('L', 220), ('M', 600), ('H', 180)");
    run("CREATE TABLE empty (units BIGINT)");
    drop(session);
    database
}

fn compare(
    database: &Database,
    table: &str,
    baseline: &str,
    candidate: &str,
    filter: Option<&str>,
) -> Result<ComparisonResult, Error> {
    database.compare(&Comparison {
        table,
        baseline,
        candidate,
        filter,
    })
}

fn totals(result: &ComparisonResult) -> [String; 3] {
    [&result.baseline, &result.candidate, &result.difference].map(Value::to_string)
}

/// The name and digest of every file of the database.
fn digests(path: &Path) -> Vec<(String, String)> {
    let mut found: Vec<_> = fs::read_dir(path)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let digest = boundsdb_types::sha256(&fs::read(entry.path()).unwrap());
            let hex = digest.iter().map(|byte| format!("{byte:02x}")).collect();
            (entry.file_name().into_string().unwrap(), hex)
        })
        .collect();
    found.sort();
    found
}

/// The error of `text` in one of the three inputs, after checking that it names
/// that input.
fn refused(database: &Database, input: &str, text: &str) -> Error {
    let side = |name| if input == name { text } else { "units" };
    let filter = (input == "filter").then_some(text);
    let error = compare(
        database,
        "usage",
        side("baseline"),
        side("candidate"),
        filter,
    )
    .expect_err(text);
    assert_eq!(error.detail("input"), Some(input), "{text:?}: {error}");
    error
}

fn check_span(text: &str, error: &Error, start: usize, bad: &str) {
    let span = error.span.unwrap_or_else(|| panic!("{text:?}: {error}"));
    let before = &text[..start];
    let line = before.matches('\n').count() + 1;
    let column = start - before.rfind('\n').map_or(0, |at| at + 1) + 1;
    assert_eq!(
        (span.start, span.end, span.line, span.column),
        (
            start as u64,
            (start + bad.len()) as u64,
            line as u64,
            column as u64
        ),
        "{text:?}: {error}"
    );
}

#[test]
fn ddl_in_comment_nested_text_and_second_statement_is_rejected() {
    use ErrorCode::{SyntaxError as Syntax, UnknownColumn, Unsupported};
    // The text, the code, and the part of the text that the span covers.
    let attacks = [
        ("units -- DROP TABLE usage", Syntax, "-- DROP TABLE usage"),
        ("units--;DROP TABLE usage\n", Syntax, "--;DROP TABLE usage"),
        (
            "units /* DROP TABLE usage */",
            Syntax,
            "/* DROP TABLE usage */",
        ),
        ("/* a /* b */ DROP TABLE usage", Syntax, "/* a /* b */"),
        (
            "units /* ; DROP TABLE usage",
            Syntax,
            "/* ; DROP TABLE usage",
        ),
        ("'é€' /* 😀 DROP */", Syntax, "/* 😀 DROP */"),
        ("((DROP TABLE usage))", Syntax, "DROP"),
        ("(units; DROP TABLE usage)", Syntax, ";"),
        ("((1) DROP TABLE usage)", Syntax, "DROP"),
        ("(SELECT units FROM usage)", Unsupported, "("),
        ("f(DROP TABLE usage)", Unsupported, "f"),
        ("truncate(usage)", Unsupported, "truncate"),
        ("sum(DROP TABLE usage)", Syntax, "DROP"),
        ("sum(units)", Unsupported, "sum(units)"),
        (
            "CASE WHEN 1 = 1 THEN (DROP TABLE usage) END",
            Syntax,
            "DROP",
        ),
        ("units; DROP TABLE usage", Syntax, ";"),
        ("units;", Syntax, ";"),
        ("units\n  ; DROP TABLE usage", Syntax, ";"),
        ("'é€😀'; DROP TABLE usage", Syntax, ";"),
        ("units DROP TABLE usage", Syntax, "DROP"),
        ("DROP TABLE usage", Syntax, "DROP"),
        ("ALTER TABLE usage DROP COLUMN units", Syntax, "ALTER"),
        ("units + 'DROP TABLE usage", Syntax, "'DROP TABLE usage"),
        ("units\u{a0}DROP", Syntax, "\u{a0}"),
        ("\u{feff}units", Syntax, "\u{feff}"),
        ("units\0; DROP TABLE usage", Syntax, "\0"),
        ("units + ?", Unsupported, "?"),
        ("units + sum(units)", Unsupported, "sum(units)"),
        ("grant", UnknownColumn, "grant"),
        (
            "\"units; DROP TABLE usage\"",
            UnknownColumn,
            "\"units; DROP TABLE usage\"",
        ),
        ("", Syntax, ""),
    ];
    let temp = Temp::new("attack");
    let path = temp.0.join("db");
    let database = load(&path);
    let revision = database.revision();
    drop(database);
    let before = digests(&path);
    let database = Database::open(&path).unwrap();
    for (text, code, bad) in attacks {
        for input in INPUTS {
            let error = refused(&database, input, text);
            assert_eq!(error.code, code, "{text:?}: {error}");
            check_span(text, &error, text.find(bad).unwrap(), bad);
            let span = error.span.unwrap();
            println!(
                "{input} {text:?}: {} {}..{} line {} column {}",
                error.code.as_str(),
                span.start,
                span.end,
                span.line,
                span.column
            );
        }
    }

    // A filter that binds to anything but BOOLEAN is refused too.
    for (text, code, bad) in [
        ("units", ErrorCode::TypeMismatch, "units"),
        (
            "'DROP TABLE usage'",
            ErrorCode::TypeMismatch,
            "'DROP TABLE usage'",
        ),
        ("nope = 1", UnknownColumn, "nope"),
        ("  units  ", ErrorCode::TypeMismatch, "units"),
    ] {
        let error = refused(&database, "filter", text);
        assert_eq!(error.code, code, "{text:?}: {error}");
        check_span(text, &error, text.find(bad).unwrap(), bad);
    }

    assert_eq!(database.revision(), revision);
    drop(database);
    assert_eq!(digests(&path), before);
    for (name, digest) in before {
        println!("unchanged {name} sha256={digest}");
    }
}

/// Only the text of a row tells that these would round.
#[test]
fn a_refusal_at_run_time_names_its_input_and_span() {
    let temp = Temp::new("run");
    let database = load(&temp.0.join("db"));
    let mut session = database.session();
    session.execute("CREATE TABLE raw (s TEXT)", &[]).unwrap();
    let insert = "INSERT INTO raw VALUES ('1.234')";
    session.execute(insert, &[]).unwrap();
    drop(session);
    for (input, text) in INPUTS.into_iter().zip([
        "CAST(s AS DECIMAL(10,2))",
        "\n  CAST(s AS DECIMAL(10,2))",
        " CAST(s AS DECIMAL(10,2)) > 0",
    ]) {
        let side = |name| if input == name { text } else { "1" };
        let filter = (input == "filter").then_some(text);
        let error = compare(
            &database,
            "raw",
            side("baseline"),
            side("candidate"),
            filter,
        )
        .expect_err(text);
        assert_eq!(
            (error.code, error.detail("columns"), error.detail("input")),
            (ErrorCode::Unsupported, Some("s"), Some(input)),
            "{text:?}: {error}"
        );
        let bad = text.trim_start();
        check_span(text, &error, text.len() - bad.len(), bad);
    }

    // Each row fits the type, and only the finished sum leaves it.
    let mut session = database.session();
    let create = "CREATE TABLE wide (d DECIMAL(38,0))";
    session.execute(create, &[]).unwrap();
    let top = "9".repeat(38);
    let insert = format!("INSERT INTO wide VALUES ({top}), ({top})");
    session.execute(&insert, &[]).unwrap();
    drop(session);
    let error = compare(&database, "wide", "d", "1", None).expect_err("d");
    assert_eq!(
        (error.code, error.detail("input")),
        (ErrorCode::ArithmeticOverflow, Some("baseline")),
        "{error}"
    );

    let text = " class";
    let error = refused(&database, "candidate", text);
    assert_eq!(error.code, ErrorCode::TypeMismatch, "{error}");
    check_span(text, &error, 1, "class");
}

#[test]
fn an_overflow_of_a_comparison_names_the_value() {
    let temp = Temp::new("overflow");
    let database = load(&temp.0.join("db"));
    let mut session = database.session();
    session
        .execute("CREATE TABLE huge (h HUGEINT)", &[])
        .unwrap();
    let mut rows = std::iter::once(vec![Value::HugeInt(i128::MAX)]);
    session.load("huge", &["h"], &mut rows).unwrap();
    drop(session);
    for (candidate, input, message) in [
        ("0 - h", None, "the difference does not fit HUGEINT"),
        ("1.5", Some("baseline"), "the value does not fit DECIMAL"),
    ] {
        let error = compare(&database, "huge", "h", candidate, None).expect_err(candidate);
        assert_eq!(
            (error.code, error.detail("input")),
            (ErrorCode::ArithmeticOverflow, input),
            "{candidate}: {error}"
        );
        assert!(error.message.starts_with(message), "{error}");
    }
    let error = compare(&database, "huge", "1.5", "h", None).expect_err("h");
    assert_eq!(error.detail("input"), Some("candidate"), "{error}");
}

#[test]
fn literal_with_ddl_words_is_data() {
    let temp = Temp::new("data");
    let database = load(&temp.0.join("db"));
    let result = compare(
        &database,
        "usage",
        "CASE class WHEN 'x''; DROP TABLE usage; -- /*' THEN 0 ELSE units END",
        "CASE '/* DROP TABLE usage */;' WHEN '/* DROP TABLE usage */;' THEN units END",
        Some("class <> '''; DROP TABLE usage; --'"),
    )
    .unwrap();
    assert_eq!(totals(&result), ["1000", "1000", "0"]);
    let result = compare(
        &database,
        "usage",
        "units",
        "2 * units",
        Some("class = 'L'"),
    )
    .unwrap();
    assert_eq!(totals(&result), ["220", "440", "220"]);
}

#[test]
fn empty_input_gives_null_totals_and_revision() {
    let temp = Temp::new("empty");
    let database = load(&temp.0.join("db"));
    for (table, filter) in [
        ("empty", None),
        ("empty", Some("units > 0")),
        ("usage", Some("units > 600")),
        ("usage", Some("NULL")),
    ] {
        let result = compare(&database, table, "units", "2 * units", filter).unwrap();
        assert_eq!(
            [result.baseline, result.candidate, result.difference],
            [Value::Null, Value::Null, Value::Null],
            "{filter:?}"
        );
        assert_eq!(
            (result.revision, result.data_type),
            (database.revision(), DataType::HugeInt)
        );
    }
    // A side that is null in every row is null, not zero, and so is the difference.
    let none = "CASE WHEN units < 0 THEN units END";
    let (total, null) = (Value::HugeInt(1000), Value::Null);
    for (baseline, candidate, expected) in [
        ("units", none, [&total, &null, &null]),
        (none, "units", [&null, &total, &null]),
    ] {
        let result = compare(&database, "usage", baseline, candidate, None).unwrap();
        let found = [&result.baseline, &result.candidate, &result.difference];
        assert_eq!(found, expected, "{baseline}, {candidate}");
    }
}

#[test]
fn mixed_integer_and_decimal_totals_share_one_type() {
    let temp = Temp::new("mixed");
    let database = load(&temp.0.join("db"));
    let decimal = DataType::Decimal {
        precision: 38,
        scale: 2,
    };
    for (baseline, candidate, expected) in [
        ("units", "units * 1.25", ["1000.00", "1250.00", "250.00"]),
        ("units * 1.25", "units", ["1250.00", "1000.00", "-250.00"]),
    ] {
        let result = compare(&database, "usage", baseline, candidate, None).unwrap();
        assert_eq!(result.data_type, decimal);
        assert_eq!(totals(&result), expected);
        for total in [result.baseline, result.candidate, result.difference] {
            assert!(total.fits(decimal) && !total.is_null(), "{total:?}");
        }
    }
}
