mod common;

use common::Temp;
use std::cell::Cell;
use std::io::{BufRead, BufReader, Read, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use boundsdb::{
    Comparison, Database, Error, ErrorCode, Outcome, Revision, Session, TransactionId, Value,
    limits,
};

const HOLD: &str = "BOUNDSDB_LOAD_HOLD";
const COLUMNS: [&str; 4] = ["a", "b", "c", "d"];

type Load<'a> = &'a dyn Fn(&mut Session<'_>) -> Result<Outcome, Error>;

impl Temp {
    fn path(&self) -> PathBuf {
        self.0.join("db")
    }

    /// A new database after `setup`.
    fn database(&self, setup: &[&str]) -> Database {
        let database = Database::init(&self.path()).unwrap();
        let mut session = database.session();
        for sql in setup {
            run(&mut session, sql);
        }
        drop(session);
        database
    }

    /// Closes and opens again; the revision and the rows of `t` stay.
    fn reopen(&self, database: Database) -> Database {
        let before = state(&database);
        drop(database);
        let database = Database::open(&self.path()).unwrap();
        assert_eq!(state(&database), before, "after reopen");
        database
    }
}

fn run(session: &mut Session<'_>, sql: &str) -> Outcome {
    session
        .execute(sql, &[])
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn refuse(session: &mut Session<'_>, sql: &str) -> Error {
    session.execute(sql, &[]).unwrap_err()
}

fn rows(session: &mut Session<'_>, sql: &str) -> Vec<Vec<Value>> {
    let Outcome::Rows(rows) = run(session, sql) else {
        panic!("{sql}");
    };
    rows.rows
}

/// The revision, and the values of `a` as a new session sees them.
fn state(database: &Database) -> (u64, Vec<Vec<Value>>) {
    let found = rows(&mut database.session(), "SELECT a FROM t");
    (database.revision().0, found)
}

fn batch(
    session: &mut Session<'_>,
    columns: &[&str],
    rows: Vec<Vec<Value>>,
) -> Result<Outcome, Error> {
    session.load("t", columns, &mut rows.into_iter())
}

fn count(session: &mut Session<'_>) -> usize {
    rows(session, "SELECT a FROM t").len()
}

/// Runs a load that is refused, alone and inside `BEGIN`, and checks that it
/// left nothing: no revision, no row and no log byte.
fn refused(database: &Database, case: &str, load: Load<'_>) -> Error {
    let before = state(database);
    let log = database.health().log_bytes;
    let tables = database.health().tables;
    let mut session = database.session();

    let error = load(&mut session).expect_err(case);
    assert_eq!(count(&mut session), before.1.len(), "{case}");

    run(&mut session, "BEGIN");
    let inside = load(&mut session).expect_err(case);
    assert_eq!((inside.code, inside.row), (error.code, error.row), "{case}");
    let aborted = [
        session.commit().unwrap_err(),
        refuse(&mut session, "SELECT a FROM t"),
    ];
    for later in aborted {
        assert_eq!(later.code, ErrorCode::TxnAborted, "{case}");
    }
    session.rollback().unwrap();
    assert_eq!(count(&mut session), before.1.len(), "{case}");

    let after = state(database);
    println!(
        "{case}: {} row {:?}; revision {} rows {} before, revision {} rows {} after",
        error.code.as_str(),
        error.row,
        before.0,
        before.1.len(),
        after.0,
        after.1.len(),
    );
    assert_eq!(after, before, "{case}");
    let health = database.health();
    assert_eq!((health.log_bytes, health.tables), (log, tables), "{case}");
    error
}

fn text(value: &str) -> Value {
    Value::Text(value.into())
}

fn decimal(unscaled: i128, scale: u8) -> Value {
    Value::Decimal { unscaled, scale }
}

fn at(error: &Error) -> (ErrorCode, Option<u64>, Option<&str>) {
    (error.code, error.row, error.detail("columns"))
}

#[test]
fn compare_totals_the_revision_that_it_names() {
    let temp = Temp::new("compare");
    let database = temp.database(&["CREATE TABLE t (a BIGINT)"]);
    let request = Comparison {
        table: "t",
        baseline: "a",
        candidate: "a",
        filter: None,
    };
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let mut session = database.session();
            for _ in 0..200 {
                run(&mut session, "INSERT INTO t VALUES (1)");
            }
        });
        while !writer.is_finished() {
            let found = database.compare(&request).unwrap();
            // One row of 1 for each commit after that of the table.
            let total = match i128::from(found.revision.0 - 1) {
                0 => Value::Null,
                rows => Value::HugeInt(rows),
            };
            let totals = (found.baseline, found.candidate);
            assert_eq!(totals, (total.clone(), total), "{}", found.revision);
        }
    });
}

#[test]
fn an_insert_alone_is_uncommitted_and_takes_no_parameter() {
    let temp = Temp::new("uncommitted");
    let database = temp.database(&["CREATE TABLE t (a BIGINT)"]);
    let mut s = database.session();
    let before = database.revision();
    let error = s.execute("INSERT INTO t VALUES (1)", &[Value::BigInt(2)]);
    assert_eq!(error.unwrap_err().code, ErrorCode::InvalidArgument);
    assert_eq!(database.revision(), before);

    let uncommitted = |s: &mut Session<'_>| match run(s, "SELECT a FROM t") {
        Outcome::Rows(rows) => rows.uncommitted,
        other => panic!("{other:?}"),
    };
    run(&mut s, "BEGIN");
    assert!(!uncommitted(&mut s));
    run(&mut s, "INSERT INTO t VALUES (1)");
    assert!(uncommitted(&mut s));
}

#[test]
fn last_row_type_error_leaves_prior_root() {
    let temp = Temp::new("type");
    let database = temp.database(&[
        "CREATE TABLE t (a BIGINT PRIMARY KEY, b SMALLINT NOT NULL, c DECIMAL(6,2), d TEXT, \
         CHECK (b < c))",
        "INSERT INTO t VALUES (1, 1, 10, 'one')",
    ]);
    let good = |a| {
        vec![
            Value::BigInt(a),
            Value::SmallInt(1),
            Value::BigInt(10),
            text("g"),
        ]
    };
    let last = |b, c| vec![Value::BigInt(4), b, c, text("f")];
    let (one, ten) = (Value::SmallInt(1), Value::BigInt(10));
    use ErrorCode::{ArithmeticOverflow, ConstraintViolation, TypeMismatch, Unsupported};
    let cases = [
        ("'x', 10", text("x"), ten.clone(), TypeMismatch, "b"),
        ("1.5, 10", decimal(15, 1), ten.clone(), TypeMismatch, "b"),
        (
            "40000, 10",
            Value::BigInt(40_000),
            ten.clone(),
            ArithmeticOverflow,
            "b",
        ),
        ("1, 1.005", one.clone(), decimal(1005, 3), TypeMismatch, "c"),
        (
            "1, 10000",
            one.clone(),
            Value::BigInt(10_000),
            ArithmeticOverflow,
            "c",
        ),
        // A scale that no column has, from a batch only in this form.
        (
            "1, 0.000001",
            one.clone(),
            decimal(1, 200),
            TypeMismatch,
            "c",
        ),
        (
            "1, TRUE",
            one.clone(),
            Value::Boolean(true),
            TypeMismatch,
            "c",
        ),
        (
            "NULL, 10",
            Value::Null,
            ten.clone(),
            ConstraintViolation,
            "b",
        ),
        (
            "5, 1",
            Value::SmallInt(5),
            Value::BigInt(1),
            ConstraintViolation,
            "b,c",
        ),
    ];
    for (values, b, c, code, column) in cases {
        let sql =
            format!("INSERT INTO t VALUES (2, 1, 10, 'g'), (3, 1, 10, 'g'), (4, {values}, 'f')");
        let error = refused(&database, &sql, &|session| session.execute(&sql, &[]));
        assert_eq!(at(&error), (code, Some(3), Some(column)), "{sql}: {error}");
        assert_eq!(error.detail("table"), Some("t"), "{sql}");
        let start = error.span.expect("a span").start as usize;
        assert_eq!(start, sql.find("(4,").unwrap(), "{sql}");

        let case = format!("batch ({values})");
        let error = refused(&database, &case, &|session| {
            let rows = vec![good(2), good(3), last(b.clone(), c.clone())];
            batch(session, &COLUMNS, rows)
        });
        assert_eq!(at(&error), (code, Some(3), Some(column)), "{case}: {error}");
    }

    // A type error that binding finds names its row and column too.
    let sql = "INSERT INTO t VALUES (2, 1, 10, 'g'), (3, 1, 10, 'g'), (4, 1 + 'x', 10, 'f')";
    let error = refused(&database, sql, &|session| session.execute(sql, &[]));
    assert_eq!(at(&error), (TypeMismatch, Some(3), Some("b")), "{error}");

    // A value that overflows while it is evaluated.
    let sql = "INSERT INTO t VALUES (2, 1, 10, 'g'), (3, 1, 10, 'g'), \
               (4, 170141183460469231731687303715884105727 + 1, 10, 'f')";
    let error = refused(&database, sql, &|session| session.execute(sql, &[]));
    assert_eq!(
        at(&error),
        (ArithmeticOverflow, Some(3), Some("b")),
        "{error}"
    );

    // A number that is refused while the row is parsed, in each place of the
    // row, with and without a column list.
    let numbers = [
        (
            "170141183460469231731687303715884105728",
            ArithmeticOverflow,
        ),
        (
            "-170141183460469231731687303715884105729",
            ArithmeticOverflow,
        ),
        // A scale above 38.
        ("0.000000000000000000000000000000000000001", Unsupported),
        (
            "1 + (170141183460469231731687303715884105728)",
            ArithmeticOverflow,
        ),
    ];
    for (list, names) in [("", COLUMNS), (" (d, c, b, a)", ["d", "c", "b", "a"])] {
        for (number, code) in numbers {
            for (place, name) in names.into_iter().enumerate() {
                let mut last = ["1"; 4];
                last[place] = number;
                let sql = format!(
                    "INSERT INTO t{list} VALUES (1, 1, 1, 1), (1, 1, 1, 1), ({})",
                    last.join(", ")
                );
                let error = refused(&database, &sql, &|session| session.execute(&sql, &[]));
                let expected = (code, Some(3), Some(name));
                assert_eq!(at(&error), expected, "{sql}: {error}");
                let keys: Vec<_> = error.details.iter().map(|(key, _)| *key).collect();
                assert_eq!(keys, ["table", "columns"], "{sql}");
            }
        }
        // A place that no column has names its row only.
        let sql = format!("INSERT INTO t{list} VALUES (1, 1, 1, 1, {})", numbers[0].0);
        let error = refused(&database, &sql, &|session| session.execute(&sql, &[]));
        assert_eq!(at(&error), (ArithmeticOverflow, Some(1), None), "{sql}");
    }

    let error = refused(&database, "batch without b", &|session| {
        let rows = vec![vec![Value::BigInt(2), ten.clone()]];
        batch(session, &["a", "c"], rows)
    });
    assert_eq!(at(&error), (ConstraintViolation, Some(1), Some("b")));
    let error = refused(&database, "batch with a short row", &|session| {
        batch(session, &COLUMNS, vec![good(2), vec![Value::BigInt(3)]])
    });
    assert_eq!(
        (error.code, error.row),
        (ErrorCode::InvalidArgument, Some(2))
    );
    for (columns, code) in [
        (&["a", "B"][..], ErrorCode::UnknownColumn),
        (&["a", "a"][..], ErrorCode::InvalidArgument),
        (&[][..], ErrorCode::InvalidArgument),
    ] {
        let error = refused(&database, &format!("batch {columns:?}"), &|session| {
            batch(session, columns, Vec::new())
        });
        assert_eq!(error.code, code, "{columns:?}: {error}");
    }
    let error = refused(&database, "batch into no table", &|session| {
        session.load("nowhere", &["a"], &mut std::iter::empty())
    });
    assert_eq!(error.code, ErrorCode::UnknownTable);

    // A table of the refused load is gone with it.
    let mut session = database.session();
    run(&mut session, "BEGIN");
    run(&mut session, "CREATE TABLE u (a BIGINT)");
    let error = session
        .load(
            "u",
            &["a"],
            &mut vec![vec![Value::BigInt(1)], vec![text("x")]].into_iter(),
        )
        .unwrap_err();
    assert_eq!(at(&error), (TypeMismatch, Some(2), Some("a")));
    session.rollback().unwrap();
    let database_after = |database: &Database, session: &mut Session<'_>| {
        assert_eq!(database.health().tables, 1);
        let error = refuse(session, "SELECT a FROM u");
        assert_eq!(error.code, ErrorCode::UnknownTable);
    };
    database_after(&database, &mut session);
    database_after(&database, &mut database.session());
    // Its column is named while only the transaction knows the table.
    run(&mut session, "BEGIN");
    run(&mut session, "CREATE TABLE u (z BIGINT)");
    let sql = "INSERT INTO u VALUES (170141183460469231731687303715884105728)";
    let error = refuse(&mut session, sql);
    assert_eq!(at(&error), (ArithmeticOverflow, Some(1), Some("z")));
    session.rollback().unwrap();
    drop(session);
    let database = temp.reopen(database);
    database_after(&database, &mut database.session());

    // Conversions without loss are kept, by SQL and by batch.
    let mut session = database.session();
    run(&mut session, "INSERT INTO t VALUES (2, 2.00, 4.500, NULL)");
    let rows_in = vec![vec![
        Value::HugeInt(3),
        decimal(200, 2),
        decimal(45000, 4),
        Value::Null,
    ]];
    batch(&mut session, &COLUMNS, rows_in).unwrap();
    let kept = |a| {
        vec![
            Value::BigInt(a),
            Value::SmallInt(2),
            decimal(450, 2),
            Value::Null,
        ]
    };
    let found = rows(&mut session, "SELECT a, b, c, d FROM t ORDER BY a");
    assert_eq!(found[1..], [kept(2), kept(3)]);
    drop(session);
    temp.reopen(database);
}

#[test]
fn duplicate_in_batch_and_stored_report_row() {
    let temp = Temp::new("duplicate");
    let database = temp.database(&[
        "CREATE TABLE t (a INTEGER, b TEXT, c BIGINT UNIQUE, PRIMARY KEY (a, b))",
        "INSERT INTO t VALUES (1, 'x', 10)",
    ]);
    let row = |a, b, c| vec![Value::Integer(a), text(b), Value::BigInt(c)];
    let cases = [
        ("primary key in the batch", (2, "x", 40), "a,b"),
        ("primary key stored", (1, "x", 40), "a,b"),
        ("unique key in the batch", (4, "x", 20), "c"),
        ("unique key stored", (4, "x", 10), "c"),
    ];
    for (case, (a, b, c), columns) in cases {
        let expected = (ErrorCode::ConstraintViolation, Some(3), Some(columns));
        let sql = format!("INSERT INTO t VALUES (2, 'x', 20), (3, 'x', 30), ({a}, '{b}', {c})");
        let error = refused(&database, case, &|session| session.execute(&sql, &[]));
        assert_eq!(at(&error), expected, "{case}: {error}");
        let error = refused(&database, &format!("batch, {case}"), &|session| {
            let rows = vec![row(2, "x", 20), row(3, "x", 30), row(a, b, c)];
            batch(session, &["a", "b", "c"], rows)
        });
        assert_eq!(at(&error), expected, "batch, {case}: {error}");
    }

    // The first offending row is named: its number, not the number of rows.
    let sql = "INSERT INTO t VALUES (2, 'x', 20), (2, 'x', 30), (4, 'x', 40)";
    let error = refused(&database, sql, &|session| session.execute(sql, &[]));
    assert_eq!(error.row, Some(2), "{error}");

    // A stored key in row 1 comes before the value of row 2 ...
    let sql = "INSERT INTO t VALUES (1, 'x', 99), ('z', 'q', 98)";
    let error = refused(&database, sql, &|session| session.execute(sql, &[]));
    let expected = (ErrorCode::ConstraintViolation, Some(1), Some("a,b"));
    assert_eq!(at(&error), expected, "{error}");
    let error = refused(&database, "batch, stored key first", &|session| {
        let second = vec![text("z"), text("q"), Value::BigInt(98)];
        batch(session, &["a", "b", "c"], vec![row(1, "x", 99), second])
    });
    assert_eq!(at(&error), expected, "{error}");
    // ... and a type error inside an expression comes before every value.
    let sql = "INSERT INTO t VALUES (3000000000, 'q', 1), (7, 'q', 2), (1 + 'x', 'q', 3)";
    let error = refused(&database, sql, &|session| session.execute(sql, &[]));
    let expected = (ErrorCode::TypeMismatch, Some(3), Some("a"));
    assert_eq!(at(&error), expected, "{error}");

    // Against the rows that the same transaction staged.
    let mut session = database.session();
    run(&mut session, "BEGIN");
    batch(&mut session, &["a", "b", "c"], vec![row(5, "x", 50)]).unwrap();
    let error = batch(&mut session, &["a", "b", "c"], vec![row(5, "x", 51)]).unwrap_err();
    assert_eq!((error.row, error.detail("columns")), (Some(1), Some("a,b")));
    session.rollback().unwrap();

    // The keys of refused loads are free, and nulls are distinct.
    run(
        &mut session,
        "INSERT INTO t VALUES (2, 'x', 20), (2, 'y', NULL), (3, 'x', NULL), (5, 'x', 50)",
    );
    drop(session);
    assert_eq!(state(&database).1.len(), 5);
    temp.reopen(database);
}

#[test]
fn second_session_gets_serialization_conflict() {
    let temp = Temp::new("conflict");
    let database = temp.database(&["CREATE TABLE t (a BIGINT PRIMARY KEY)"]);
    let (mut first, mut second) = (database.session(), database.session());
    first.begin(None).unwrap();
    let late = second.begin(None).unwrap();
    run(&mut first, "INSERT INTO t VALUES (1)");
    run(&mut second, "INSERT INTO t VALUES (2)");
    let revision = first.commit().unwrap();
    let error = second.commit().unwrap_err();
    assert_eq!(
        (error.code, error.revision, error.transaction),
        (ErrorCode::SerializationConflict, Some(revision), Some(late))
    );
    assert_eq!(second.rollback().unwrap_err().code, ErrorCode::TxnState);
    assert_eq!(state(&database), (2, vec![vec![Value::BigInt(1)]]));

    // The identity is checked before the pinned revision.
    let id = first.next_transaction_id();
    first.begin(Some(id)).unwrap();
    second.begin(Some(id)).unwrap();
    let revision = first.commit().unwrap();
    let error = second.commit().unwrap_err();
    assert_eq!(
        (error.code, error.revision),
        (ErrorCode::DuplicateTransaction, Some(revision))
    );

    // A commit while the rows of a load arrive.
    let other = Cell::new(false);
    let mut rows = [7, 8].into_iter().map(|a| {
        if !other.replace(true) {
            run(&mut database.session(), "INSERT INTO t VALUES (3)");
        }
        vec![Value::BigInt(a)]
    });
    let error = second.load("t", &["a"], &mut rows).unwrap_err();
    assert_eq!(error.code, ErrorCode::SerializationConflict);
    let held = [1, 3].map(|a| vec![Value::BigInt(a)]).to_vec();
    assert_eq!(state(&database), (4, held));
    drop((first, second));
    temp.reopen(database);
}

#[test]
fn duplicate_identity_returns_original_revision() {
    let temp = Temp::new("identity");
    let database = temp.database(&["CREATE TABLE t (a BIGINT PRIMARY KEY)"]);
    let hex = "0123456789abcdef0123456789abcdef";
    let id: TransactionId = hex.parse().unwrap();
    let begin = format!("BEGIN TRANSACTION ID '{hex}'");
    let mut session = database.session();
    assert_eq!(run(&mut session, &begin), Outcome::Begun(id));
    run(&mut session, "INSERT INTO t VALUES (1)");
    let original = session.commit().unwrap();
    run(&mut session, "INSERT INTO t VALUES (2)");

    let duplicate = |database: &Database| {
        let before = state(database);
        let mut session = database.session();
        let upper = format!("begin transaction id '{}';", hex.to_uppercase());
        let errors = [
            refuse(&mut session, &begin),
            refuse(&mut session, &upper),
            session.begin(Some(id)).unwrap_err(),
        ];
        for error in errors {
            assert_eq!(
                (error.code, error.revision, error.transaction),
                (ErrorCode::DuplicateTransaction, Some(original), Some(id))
            );
        }
        // No transaction opened, so nothing of a retry can run in one.
        assert_eq!(session.commit().unwrap_err().code, ErrorCode::TxnState);
        assert_eq!(state(database), before);
    };
    duplicate(&database);
    drop(session);
    let database = temp.reopen(database);
    duplicate(&database);
    assert_eq!(original, Revision(2));

    // An identity whose load was refused is still free.
    let mut session = database.session();
    let free: TransactionId = "f".repeat(32).parse().unwrap();
    session.begin(Some(free)).unwrap();
    refuse(&mut session, "INSERT INTO t VALUES (1)");
    session.rollback().unwrap();
    session.begin(Some(free)).unwrap();
    session.rollback().unwrap();

    // A batch outside BEGIN uses the identity that was announced.
    let next = session.next_transaction_id();
    let outcome = batch(&mut session, &["a"], vec![vec![Value::BigInt(3)]]).unwrap();
    assert_eq!(
        outcome,
        Outcome::Changed {
            rows: 1,
            committed: Some((next, Revision(4)))
        }
    );
    assert_ne!(session.next_transaction_id(), next);

    // Another session commits the identity that this one announced.
    let writes: [Load<'_>; 3] = [
        &|session| session.execute("INSERT INTO t VALUES (10)", &[]),
        &|session| batch(session, &["a"], vec![vec![Value::BigInt(11)]]),
        &|session| session.execute("BEGIN", &[]),
    ];
    for write in writes {
        let taken = session.next_transaction_id();
        let mut other = database.session();
        other.begin(Some(taken)).unwrap();
        other.commit().unwrap();
        // A supplied identity stays refused and replaces nothing.
        let error = session.begin(Some(taken)).unwrap_err();
        assert_eq!(error.code, ErrorCode::DuplicateTransaction);
        assert_eq!(session.next_transaction_id(), taken);
        let error = write(&mut session).unwrap_err();
        assert_eq!(
            (error.code, error.transaction),
            (ErrorCode::DuplicateTransaction, Some(taken))
        );
        assert_ne!(session.next_transaction_id(), taken);
        write(&mut session).unwrap();
        let _ = session.rollback();
    }

    for (sql, code) in [
        ("BEGIN TRANSACTION ID 'abc'", ErrorCode::InvalidArgument),
        ("BEGIN TRANSACTION ID 5", ErrorCode::SyntaxError),
        ("BEGIN TRANSACTION ID", ErrorCode::SyntaxError),
    ] {
        let error = refuse(&mut session, sql);
        assert_eq!(error.code, code, "{sql}: {error}");
        assert!(error.span.is_some(), "{sql}");
    }
    drop(session);
    temp.reopen(database);
}

#[test]
fn limits_refuse_before_write() {
    let temp = Temp::new("limits");
    let database = temp.database(&[
        "CREATE TABLE t (a BIGINT, b TEXT, c TEXT, d TEXT, e TEXT)",
        "INSERT INTO t (a) VALUES (1)",
    ]);
    let columns = ["a", "b", "c", "d", "e"];
    let row = |length: [usize; 4]| {
        let mut row = vec![Value::BigInt(2)];
        row.extend(length.map(|length| text(&"x".repeat(length))));
        row
    };
    let limit = |error: &Error| {
        assert_eq!(error.code, ErrorCode::LimitExceeded, "{error}");
        error.detail("limit").unwrap().to_owned()
    };

    let sql = format!(
        "INSERT INTO t (a, b) VALUES (2, '{}')",
        "x".repeat(limits::MAX_STATEMENT_BYTES)
    );
    let error = refused(&database, "statement", &|session| {
        session.execute(&sql, &[])
    });
    assert_eq!(limit(&error), "MAX_STATEMENT_BYTES");

    let error = refused(&database, "value", &|session| {
        let rows = vec![
            row([1; 4]),
            row([1; 4]),
            row([limits::MAX_VALUE_BYTES + 1, 1, 1, 1]),
        ];
        batch(session, &columns, rows)
    });
    assert_eq!(limit(&error), "MAX_VALUE_BYTES");
    assert_eq!((error.row, error.detail("columns")), (Some(3), Some("b")));

    let error = refused(&database, "row", &|session| {
        let rows = vec![row([1; 4]), row([limits::MAX_VALUE_BYTES; 4])];
        batch(session, &columns, rows)
    });
    assert_eq!(
        (limit(&error).as_str(), error.row),
        ("MAX_ROW_BYTES", Some(2))
    );

    // The source never ends: the load stops at the first row past the limit.
    let pulled = Cell::new(0);
    let large = || {
        std::iter::from_fn(|| {
            pulled.set(pulled.get() + 1);
            assert!(pulled.get() <= 64, "the load went on past the limit");
            Some(row([limits::MAX_VALUE_BYTES, 0, 0, 0]))
        })
    };
    let error = refused(&database, "transaction", &|session| {
        pulled.set(0);
        session.load("t", &columns, &mut large())
    });
    assert_eq!(limit(&error), "MAX_TRANSACTION_BYTES");
    assert_eq!((error.row, pulled.get()), (Some(64), 64));

    // The limit is one for all loads of a transaction.
    let mut session = database.session();
    run(&mut session, "BEGIN");
    pulled.set(0);
    session.load("t", &columns, &mut large().take(40)).unwrap();
    pulled.set(0);
    let error = session
        .load("t", &columns, &mut large().take(40))
        .unwrap_err();
    assert_eq!(
        (limit(&error).as_str(), error.row),
        ("MAX_TRANSACTION_BYTES", Some(24))
    );
    assert_eq!(session.commit().unwrap_err().code, ErrorCode::TxnAborted);
    session.rollback().unwrap();
    drop(session);
    assert_eq!(state(&database), (2, vec![vec![Value::BigInt(1)]]));
    temp.reopen(database);
}

/// The other process of the death case: one open and one failed transaction.
#[test]
fn holder() {
    let Some(path) = std::env::var_os(HOLD) else {
        return;
    };
    let database = Database::open(Path::new(&path)).unwrap();
    let (mut open, mut failed) = (database.session(), database.session());
    run(&mut open, "BEGIN");
    run(&mut open, "INSERT INTO t VALUES (100)");
    run(&mut failed, "BEGIN");
    run(&mut failed, "INSERT INTO t VALUES (101)");
    refuse(&mut failed, "INSERT INTO t VALUES (101)");
    println!("{HOLD}");
    std::io::stdout().flush().unwrap();
    let _ = std::io::stdin().read(&mut [0]);
}

/// Kills a process while its transactions are open.
fn die_inside_transactions(path: &Path) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["holder", "--exact", "--nocapture"])
        .env(HOLD, path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.as_mut().unwrap()).lines();
    assert!(lines.any(|line| line.unwrap().contains(HOLD)));
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn every_transaction_state_row() {
    let temp = Temp::new("states");
    let database = temp.database(&["CREATE TABLE t (a BIGINT PRIMARY KEY)"]);
    let numbers = |found: &[i64]| {
        let found = found.iter().map(|&a| vec![Value::BigInt(a)]);
        found.collect::<Vec<_>>()
    };

    // idle, a single write statement: commits on success, rolls back on error.
    let mut session = database.session();
    let outcome = run(&mut session, "INSERT INTO t VALUES (1)");
    assert!(
        matches!(
            outcome,
            Outcome::Changed {
                rows: 1,
                committed: Some((_, Revision(2)))
            }
        ),
        "{outcome:?}"
    );
    refuse(&mut session, "INSERT INTO t VALUES (2), (1)");
    assert_eq!(session.commit().unwrap_err().code, ErrorCode::TxnState);
    assert_eq!(state(&database), (2, numbers(&[1])));

    // idle, BEGIN: the session pins the current revision.
    run(&mut session, "BEGIN");
    run(&mut database.session(), "INSERT INTO t VALUES (2)");
    let Outcome::Rows(pinned) = run(&mut session, "SELECT a FROM t") else {
        panic!("rows");
    };
    assert_eq!(
        (pinned.revision, pinned.uncommitted, pinned.rows),
        (Revision(2), false, numbers(&[1]))
    );
    assert_eq!(session.rollback().unwrap(), Revision(2));
    drop(session);
    let database = temp.reopen(database);

    // open, valid INSERT or DDL: only this session sees the change.
    let mut session = database.session();
    run(&mut session, "BEGIN");
    run(&mut session, "CREATE TABLE u (a BIGINT)");
    run(&mut session, "INSERT INTO u VALUES (7)");
    batch(&mut session, &["a"], numbers(&[3])).unwrap();
    assert_eq!(rows(&mut session, "SELECT a FROM u"), numbers(&[7]));
    assert_eq!(rows(&mut session, "SELECT a FROM t"), numbers(&[1, 2, 3]));
    assert_eq!(state(&database), (3, numbers(&[1, 2])));
    assert_eq!(database.health().tables, 1);

    // open, BEGIN again: TXN_STATE with no change.
    assert_eq!(session.begin(None).unwrap_err().code, ErrorCode::TxnState);
    assert_eq!(refuse(&mut session, "BEGIN").code, ErrorCode::TxnState);

    // open, COMMIT on the current revision: one new revision.
    assert_eq!(session.commit().unwrap(), Revision(4));
    for sql in ["COMMIT", "ROLLBACK"] {
        assert_eq!(refuse(&mut session, sql).code, ErrorCode::TxnState);
    }
    run(&mut session, "BEGIN");
    assert_eq!(session.commit().unwrap(), Revision(5), "nothing staged");
    assert_eq!(state(&database), (5, numbers(&[1, 2, 3])));
    drop(session);
    let database = temp.reopen(database);
    assert_eq!(database.health().tables, 2);

    // open, statement error: failed, and every later statement is refused.
    let errors = [
        ("SELEC", ErrorCode::SyntaxError),
        ("SELECT nope FROM t", ErrorCode::UnknownColumn),
        ("INSERT INTO t VALUES (1)", ErrorCode::ConstraintViolation),
        (
            "INSERT INTO t VALUES (9223372036854775807 + 1)",
            ErrorCode::ArithmeticOverflow,
        ),
    ];
    for (sql, code) in errors {
        let mut session = database.session();
        run(&mut session, "BEGIN");
        let ready = session.prepare("SELECT a FROM t").unwrap();
        let cause = refuse(&mut session, sql);
        assert_eq!(cause.code, code, "{sql}");
        let later = [
            refuse(&mut session, "SELEC"),
            refuse(&mut session, "ROLLBACK now"),
            session.prepare("SELEC").unwrap_err(),
            session
                .execute("SELECT a FROM t", &[Value::Null])
                .unwrap_err(),
            session
                .execute("INSERT INTO t VALUES (9)", &[Value::Null])
                .unwrap_err(),
            session
                .execute_prepared(&ready, &[Value::Null])
                .unwrap_err(),
            refuse(&mut session, "SELECT a FROM t"),
            refuse(&mut session, "INSERT INTO t VALUES (9)"),
            refuse(&mut session, "BEGIN"),
            session.begin(None).unwrap_err(),
            session.prepare("SELECT a FROM t").unwrap_err(),
            batch(&mut session, &["a"], numbers(&[9])).unwrap_err(),
        ];
        for error in later {
            assert_eq!(error.code, ErrorCode::TxnAborted, "{sql}: {error}");
        }
        // failed, COMMIT: stays failed and publishes nothing.
        for _ in 0..2 {
            assert_eq!(session.commit().unwrap_err().code, ErrorCode::TxnAborted);
        }
        assert_eq!(refuse(&mut session, "COMMIT").code, ErrorCode::TxnAborted);
        // COMMIT and ROLLBACK keep their own answer to a wrong count.
        for sql in ["COMMIT", "ROLLBACK"] {
            let error = session.execute(sql, &[Value::Null]).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidArgument, "{sql}");
        }
        // failed, ROLLBACK.
        assert_eq!(
            run(&mut session, "ROLLBACK"),
            Outcome::RolledBack(Revision(5))
        );
        run(&mut session, "BEGIN");
        assert_eq!(rows(&mut session, "SELECT a FROM t"), numbers(&[1, 2, 3]));
    }
    let database = temp.reopen(database);
    assert_eq!(state(&database), (5, numbers(&[1, 2, 3])));

    // open, COMMIT after another session committed: nothing published.
    let mut session = database.session();
    run(&mut session, "BEGIN");
    run(&mut session, "INSERT INTO t VALUES (9)");
    run(&mut database.session(), "INSERT INTO t VALUES (4)");
    let error = session.commit().unwrap_err();
    assert_eq!(error.code, ErrorCode::SerializationConflict);
    assert_eq!(session.commit().unwrap_err().code, ErrorCode::TxnState);
    assert_eq!(state(&database), (6, numbers(&[1, 2, 3, 4])));

    // open or failed, ROLLBACK or session drop.
    run(&mut session, "BEGIN");
    run(&mut session, "INSERT INTO t VALUES (9)");
    session.rollback().unwrap();
    run(&mut session, "BEGIN");
    run(&mut session, "INSERT INTO t VALUES (9)");
    drop(session);
    let mut session = database.session();
    run(&mut session, "BEGIN");
    refuse(&mut session, "INSERT INTO t VALUES (1)");
    drop(session);
    assert_eq!(state(&database), (6, numbers(&[1, 2, 3, 4])));

    // A source that panics mid-load leaves the transaction failed, not half loaded.
    let mut session = database.session();
    run(&mut session, "BEGIN");
    let mut rows = [9]
        .into_iter()
        .map(|_| -> Vec<Value> { panic!("the source failed") });
    let load = AssertUnwindSafe(|| session.load("t", &["a"], &mut rows));
    assert!(std::panic::catch_unwind(load).is_err());
    assert_eq!(session.commit().unwrap_err().code, ErrorCode::TxnAborted);
    drop(session);

    // open or failed, process death before COMMIT.
    drop(database);
    die_inside_transactions(&temp.path());
    let database = Database::open(&temp.path()).unwrap();
    assert_eq!(state(&database), (6, numbers(&[1, 2, 3, 4])));

    // idle, BEGIN with a committed identity: no statement runs.
    let mut session = database.session();
    let id = session.next_transaction_id();
    run(&mut session, "INSERT INTO t VALUES (5)");
    let error = session.begin(Some(id)).unwrap_err();
    assert_eq!(
        (error.code, error.revision),
        (ErrorCode::DuplicateTransaction, Some(Revision(7)))
    );
    assert_eq!(session.commit().unwrap_err().code, ErrorCode::TxnState);
    drop(session);
    temp.reopen(database);
}

#[test]
fn refusals_name_their_row_and_column() {
    let temp = Temp::new("names");
    let database = temp.database(&[
        "CREATE TABLE t (a BIGINT, b BIGINT, c BIGINT, d BIGINT)",
        "CREATE TABLE h (x HUGEINT, y HUGEINT, CHECK (x + y > 0))",
        "CREATE TABLE u (x BIGINT, y BIGINT, UNIQUE (x, y))",
        "CREATE TABLE p (k BIGINT PRIMARY KEY, e BYTES)",
    ]);
    let mut session = database.session();
    let mut load = |table: &str, columns: &[&str], row: Vec<Value>| {
        session.load(table, columns, &mut vec![row].into_iter())
    };

    // A batch names its columns in any order.
    let numbers = |found: [i64; 4]| found.map(Value::BigInt).to_vec();
    load("t", &["d", "a", "c", "b"], numbers([4, 1, 3, 2])).unwrap();
    let error = load("t", &["a"], numbers([1, 2, 3, 4])).unwrap_err();
    assert_eq!(
        (error.code, error.row),
        (ErrorCode::InvalidArgument, Some(1))
    );

    let row = vec![Value::HugeInt(i128::MAX), Value::HugeInt(1)];
    let error = load("h", &["x", "y"], row).unwrap_err();
    let expected = (ErrorCode::ArithmeticOverflow, Some(1), Some("x,y"));
    assert_eq!(at(&error), expected, "{error}");

    let long = vec![
        Value::BigInt(1),
        Value::Bytes(vec![0; limits::MAX_VALUE_BYTES + 1]),
    ];
    let error = load("p", &["k", "e"], long).unwrap_err();
    let expected = (ErrorCode::LimitExceeded, Some(1), Some("e"));
    assert_eq!(at(&error), expected, "{error}");

    let mut session = database.session();
    assert_eq!(
        rows(&mut session, "SELECT a, b, c, d FROM t"),
        [numbers([1, 2, 3, 4])]
    );
    // A key with a NULL repeats nothing, and a primary key takes no NULL.
    run(&mut session, "INSERT INTO u VALUES (1, NULL), (1, NULL)");
    let error = refuse(&mut session, "INSERT INTO p VALUES (NULL, NULL)");
    let expected = (ErrorCode::ConstraintViolation, Some(1), Some("k"));
    assert_eq!(at(&error), expected, "{error}");
}

#[test]
fn a_read_binds_and_reads_one_root() {
    let temp = Temp::new("one-root");
    let database = temp.database(&["CREATE TABLE t (a BIGINT)"]);
    // Binding takes long and reading is short, so that a schema change of the
    // other session lands between the two many times.
    let sql = format!("SELECT {} FROM t", vec!["a + 1"; 1000].join(", "));
    let done = AtomicBool::new(false);
    let renames = AtomicUsize::new(0);
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    std::thread::scope(|scope| {
        // Renames for as long as the reads go on.
        let writer = scope.spawn(|| {
            let mut session = database.session();
            while !done.load(Ordering::Relaxed) {
                run(&mut session, "ALTER TABLE t RENAME COLUMN a TO b");
                run(&mut session, "ALTER TABLE t RENAME COLUMN b TO a");
                renames.fetch_add(2, Ordering::Relaxed);
            }
        });
        // Ends the renames when the reads end, also by a panic.
        let _stop = Stop(&done);
        let mut session = database.session();
        // Bound on the root that is read, the column is there or it is not.
        // A second root would answer SCHEMA_CHANGED. A rename takes long on a
        // disk, so the reads wait for enough of them. A writer that ends early
        // has panicked, and the scope reports it.
        let other = (0..)
            .take_while(|&reads| {
                (reads < 100 || renames.load(Ordering::Relaxed) < 100) && !writer.is_finished()
            })
            .find_map(|_| {
                let error = session.execute(&sql, &[]).err();
                error.filter(|error| error.code != ErrorCode::UnknownColumn)
            });
        assert!(other.is_none(), "{other:?}");
    });
}

#[test]
fn null_and_integer_expressions_load_into_decimal() {
    let temp = Temp::new("decimal");
    let database = temp.database(&["CREATE TABLE t (a DECIMAL(5,2))"]);
    let mut session = database.session();
    run(
        &mut session,
        "INSERT INTO t VALUES (-NULL), (1 + 1), (-(2)), (2 * 3 - NULL)",
    );
    let Outcome::Rows(rows) = run(&mut session, "SELECT a FROM t") else {
        panic!("no rows");
    };
    let decimal = |unscaled| Value::Decimal { unscaled, scale: 2 };
    let expected = [
        [Value::Null],
        [decimal(200)],
        [decimal(-200)],
        [Value::Null],
    ];
    assert_eq!(rows.rows, expected);
    let error = refuse(&mut session, "INSERT INTO t VALUES (999 + 1)");
    assert_eq!(error.code, ErrorCode::ArithmeticOverflow, "{error}");
    // At scale 0 an integer differs from the column only by its type.
    run(&mut session, "CREATE TABLE u (a DECIMAL(5,0))");
    run(&mut session, "INSERT INTO u VALUES (1 + 1)");
    let Outcome::Rows(rows) = run(&mut session, "SELECT a FROM u") else {
        panic!("no rows");
    };
    let two = Value::Decimal {
        unscaled: 2,
        scale: 0,
    };
    assert_eq!(rows.rows, [[two]]);
}
