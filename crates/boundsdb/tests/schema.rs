mod common;

use common::Temp;

use boundsdb::{Database, Error, ErrorCode, Outcome, Prepared, Rows, Session, Value};

impl Temp {
    fn database(&self) -> Database {
        Database::init(&self.0.join("db")).unwrap()
    }
}

fn run(session: &mut Session<'_>, sql: &str) -> Outcome {
    session
        .execute(sql, &[])
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn all(session: &mut Session<'_>, statements: &[&str]) {
    for sql in statements {
        run(session, sql);
    }
}

fn prepare(session: &mut Session<'_>, sql: &str) -> Prepared {
    session
        .prepare(sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn read(session: &mut Session<'_>, prepared: &Prepared) -> Rows {
    match session.execute_prepared(prepared, &[]) {
        Ok(Outcome::Rows(rows)) => rows,
        other => panic!("{other:?}"),
    }
}

fn select(session: &mut Session<'_>, sql: &str) -> Rows {
    match run(session, sql) {
        Outcome::Rows(rows) => rows,
        other => panic!("{sql}: {other:?}"),
    }
}

fn refused(session: &mut Session<'_>, prepared: &Prepared) -> Error {
    let error = match session.execute_prepared(prepared, &[]) {
        Err(error) => error,
        Ok(outcome) => panic!("ran: {outcome:?}"),
    };
    assert_eq!(error.code, ErrorCode::SchemaChanged, "{error}");
    error
}

fn code(session: &mut Session<'_>, sql: &str) -> ErrorCode {
    session.execute(sql, &[]).unwrap_err().code
}

fn names(rows: &Rows) -> Vec<&str> {
    rows.columns.iter().map(|c| c.name.as_str()).collect()
}

fn ints(values: &[i64]) -> Vec<Value> {
    values.iter().map(|&v| Value::BigInt(v)).collect()
}

fn text(value: &str) -> Value {
    Value::Text(value.into())
}

const TABLE: &str = "CREATE TABLE t (a BIGINT, b BIGINT, c BIGINT)";
const ROW: &str = "INSERT INTO t VALUES (1, 2, 3)";

#[test]
fn renamed_and_dropped_columns_return_schema_changed() {
    let temp = Temp::new("renamed");
    let database = temp.database();
    let s = &mut database.session();
    all(s, &[TABLE, ROW]);
    let a = prepare(s, "  SELECT a FROM t");
    let c = prepare(s, "SELECT c FROM t WHERE c = 3");
    let insert = prepare(s, "INSERT INTO t VALUES (7, 8, 9)");

    run(s, "ALTER TABLE t RENAME COLUMN a TO z");
    let error = refused(s, &a);
    // The cause and where it stands in the statement.
    assert_eq!(
        (error.detail("table"), error.detail("columns")),
        (Some("t"), Some("a")),
        "{error}"
    );
    assert!(error.message.contains('a'), "{error}");
    assert_eq!(
        error.span.map(|s| (s.start, s.end)),
        Some((9, 10)),
        "{error}"
    );
    assert_eq!(read(s, &c).rows, [ints(&[3])]);

    // The name means the same column again.
    run(s, "ALTER TABLE t RENAME COLUMN z TO a");
    assert_eq!(read(s, &a).rows, [ints(&[1])]);

    run(s, "ALTER TABLE t DROP COLUMN a");
    refused(s, &a);
    // A statement without a column list wrote three values.
    refused(s, &insert);
    assert_eq!(database.catalog().tables[0].rows, 1);

    // Renamed onto the dropped name: the same type, another column.
    run(s, "ALTER TABLE t RENAME COLUMN b TO a");
    refused(s, &a);
    assert_eq!(select(s, "SELECT a FROM t").rows, [ints(&[2])]);

    run(s, "ALTER TABLE t RENAME TO u");
    refused(s, &c);
    run(s, "DROP TABLE u");
    refused(s, &c);
    assert!(database.catalog().tables.is_empty());
}

#[test]
fn name_reuse_returns_schema_changed() {
    let temp = Temp::new("reuse");
    let database = temp.database();
    let s = &mut database.session();
    all(s, &[TABLE, ROW]);
    // Each reads or writes column a in one place only.
    let on_a = [
        "SELECT a FROM t",
        "INSERT INTO t (a) VALUES (5)",
        "SELECT c FROM t WHERE a = 1",
        "SELECT SUM(a) FROM t",
    ]
    .map(|sql| prepare(s, sql));
    all(
        s,
        &[
            "ALTER TABLE t DROP COLUMN a",
            "ALTER TABLE t RENAME COLUMN b TO a",
        ],
    );
    for prepared in &on_a {
        refused(s, prepared);
    }
    assert_eq!(database.catalog().tables[0].rows, 1);

    // A swap leaves every name in place and changes what each one means.
    let ordered = prepare(s, "SELECT * FROM t ORDER BY a");
    let drop_a = prepare(s, "ALTER TABLE t DROP COLUMN a");
    let rename_a = prepare(s, "ALTER TABLE t RENAME COLUMN a TO x");
    all(
        s,
        &[
            "ALTER TABLE t RENAME COLUMN a TO x",
            "ALTER TABLE t RENAME COLUMN c TO a",
            "ALTER TABLE t RENAME COLUMN x TO c",
        ],
    );
    refused(s, &ordered);
    refused(s, &drop_a);
    refused(s, &rename_a);
    assert_eq!(names(&select(s, "SELECT * FROM t")), ["c", "a"]);

    let by_name = prepare(s, "SELECT c FROM t");
    let describe = prepare(s, "DESCRIBE t");
    let insert = prepare(s, "INSERT INTO t (c) VALUES (5)");
    let drop_table = prepare(s, "DROP TABLE t");
    let rename = prepare(s, "ALTER TABLE t RENAME TO v");
    all(s, &["DROP TABLE t", TABLE]);
    for prepared in [&by_name, &describe, &insert, &drop_table, &rename] {
        refused(s, prepared);
    }
    // The table that took the name is untouched.
    let catalog = database.catalog();
    assert_eq!(
        (catalog.tables[0].name.as_str(), catalog.tables[0].rows),
        ("t", 0)
    );

    // A table renamed onto the dropped name.
    let by_name = prepare(s, "SELECT c FROM t");
    all(
        s,
        &[
            "CREATE TABLE w (c BIGINT)",
            "DROP TABLE t",
            "ALTER TABLE w RENAME TO t",
        ],
    );
    refused(s, &by_name);
}

#[test]
fn unrelated_change_rebinds() {
    let temp = Temp::new("unrelated");
    let database = temp.database();
    let s = &mut database.session();
    all(s, &[TABLE, ROW]);
    let filtered = prepare(s, "SELECT a FROM t WHERE b = 2");
    let wildcard = prepare(s, "SELECT * FROM t");
    let insert = prepare(s, "INSERT INTO t (a, b) VALUES (4, 2)");
    let tables = prepare(s, "SHOW TABLES");
    let describe = prepare(s, "DESCRIBE t");
    let create = prepare(s, "CREATE TABLE made (x BIGINT PRIMARY KEY)");

    run(s, "CREATE TABLE other (x BIGINT)");
    // The object IDs of the plan made before would be taken now.
    s.execute_prepared(&create, &[]).unwrap();
    assert_eq!(
        read(s, &tables).rows,
        [[text("t")], [text("other")], [text("made")]]
    );
    // Its name is taken now, so it can no longer be bound.
    refused(s, &create);

    run(s, "ALTER TABLE t RENAME COLUMN c TO z");
    assert_eq!(read(s, &filtered).rows, [ints(&[1])]);
    let rows = read(s, &wildcard);
    assert_eq!(names(&rows), ["a", "b", "z"]);
    assert_eq!(rows.rows, [ints(&[1, 2, 3])]);

    run(s, "ALTER TABLE t DROP COLUMN z");
    assert_eq!(read(s, &filtered).rows, [ints(&[1])]);
    refused(s, &wildcard);
    s.execute_prepared(&insert, &[]).unwrap();
    assert_eq!(read(s, &filtered).rows, [ints(&[1]), ints(&[4])]);
    let described = read(s, &describe);
    assert_eq!(names(&described), ["name", "type", "nullable", "key"]);
    let row = |name| {
        [
            text(name),
            text("BIGINT"),
            Value::Boolean(true),
            Value::Null,
        ]
    };
    assert_eq!(described.rows, [row("a"), row("b")]);

    // Uncommitted changes of other objects leave a statement as it was.
    all(
        s,
        &["BEGIN", "CREATE TABLE third (x BIGINT)", "DROP TABLE other"],
    );
    let rows = read(s, &filtered);
    assert_eq!((rows.uncommitted, rows.rows.len()), (true, 2));
    assert_eq!(
        select(s, "SHOW TABLES").rows,
        [[text("t")], [text("made")], [text("third")]]
    );
    run(s, "ROLLBACK");
    assert_eq!(read(s, &tables).rows.len(), 3);
}

#[test]
fn rolled_back_ddl_does_not_alias() {
    let temp = Temp::new("rolled");
    let database = temp.database();
    let mut one = database.session();
    let mut two = database.session();
    let s = &mut one;
    let create = "CREATE TABLE x (a BIGINT)";
    let query = "SELECT a FROM x";

    all(s, &["BEGIN", create]);
    let staged = prepare(s, query);
    let staged_insert = prepare(s, "INSERT INTO x VALUES (1)");
    s.execute_prepared(&staged_insert, &[]).unwrap();
    assert_eq!(read(s, &staged).rows, [ints(&[1])]);
    // Still valid after more changes of the same transaction.
    run(s, "CREATE TABLE y (a BIGINT)");
    assert_eq!(read(s, &staged).rows, [ints(&[1])]);
    run(s, "ROLLBACK");

    // The same ID, name, column and catalog version.
    all(s, &["BEGIN", create]);
    refused(s, &staged);
    assert_eq!(s.commit().unwrap_err().code, ErrorCode::TxnAborted);
    s.rollback().unwrap();
    run(s, create);
    refused(s, &staged);
    refused(s, &staged_insert);
    assert_eq!(database.catalog().tables[0].rows, 0);

    // Valid only inside its transaction, also once that has committed.
    all(s, &["BEGIN", "CREATE TABLE y (a BIGINT)"]);
    let inside = prepare(s, query);
    // The same table afterwards, so only the transaction tells them apart.
    let inside_insert = prepare(s, "INSERT INTO x VALUES (2)");
    run(s, "COMMIT");
    refused(s, &inside);
    refused(s, &inside_insert);
    assert_eq!(database.catalog().tables[0].rows, 0);

    // Two open transactions give the same ID to different tables: `one` pins
    // the revision before `two` commits its table.
    let z = "CREATE TABLE z (a BIGINT)";
    for sql in [
        "SELECT a FROM z",
        "INSERT INTO z VALUES (1)",
        "DESCRIBE z",
        "DROP TABLE z",
        "ALTER TABLE z RENAME TO v",
    ] {
        run(s, "BEGIN");
        run(&mut two, z);
        let committed = prepare(&mut two, sql);
        run(s, z);
        refused(s, &committed);
        s.rollback().unwrap();
        run(&mut two, "DROP TABLE z");
    }
    run(s, "BEGIN");
    run(&mut two, z);
    let committed = prepare(&mut two, "SELECT a FROM z");
    let drop_z = prepare(&mut two, "DROP TABLE z");
    run(s, z);
    refused(s, &committed);
    s.rollback().unwrap();
    run(s, "BEGIN");
    // Pinned after the commit, so the name means the committed table.
    assert!(read(s, &committed).rows.is_empty());
    s.execute_prepared(&drop_z, &[]).unwrap();
    s.rollback().unwrap();
}

#[cfg(feature = "fault-injection")]
#[test]
fn refusal_reads_no_row() {
    let temp = Temp::new("reads");
    let database = temp.database();
    let s = &mut database.session();
    all(s, &[TABLE, ROW]);
    let prepared = [
        "SELECT a FROM t",
        "SELECT SUM(a) FROM t",
        "SELECT * FROM t ORDER BY a",
        "SELECT b FROM t WHERE a = 1",
    ]
    .map(|sql| prepare(s, sql));
    run(s, "ALTER TABLE t RENAME COLUMN a TO z");
    for prepared in &prepared[..2] {
        refused(s, prepared);
    }
    for prepared in &prepared[2..] {
        refused(s, prepared);
    }

    let span = |s: &mut Session<'_>, sql: &str, code: ErrorCode| {
        let error = s.execute(sql, &[]).unwrap_err();
        assert_eq!(error.code, code, "{sql}: {error}");
        let span = error.span.unwrap_or_else(|| panic!("{sql}: {error}"));
        sql[span.start as usize..span.end as usize].to_owned()
    };
    for (sql, code, at) in [
        ("SELECT a FROM t", ErrorCode::UnknownColumn, "a"),
        ("DROP TABLE no", ErrorCode::UnknownTable, "no"),
        ("DESCRIBE no", ErrorCode::UnknownTable, "no"),
        ("ALTER TABLE no RENAME TO n", ErrorCode::UnknownTable, "no"),
        (
            "ALTER TABLE t DROP COLUMN no",
            ErrorCode::UnknownColumn,
            "no",
        ),
        (
            "ALTER TABLE t RENAME COLUMN no TO n",
            ErrorCode::UnknownColumn,
            "no",
        ),
        (
            "ALTER TABLE t RENAME COLUMN b TO c",
            ErrorCode::DuplicateName,
            "c",
        ),
        ("ALTER TABLE t RENAME TO t", ErrorCode::DuplicateName, "t"),
        (
            "CREATE TABLE u (i BIGINT PRIMARY KEY, j BIGINT PRIMARY KEY)",
            ErrorCode::InvalidArgument,
            "j",
        ),
        (
            "CREATE TABLE u (i BIGINT PRIMARY KEY, j BIGINT, PRIMARY KEY (j, i))",
            ErrorCode::InvalidArgument,
            "j, i",
        ),
        (
            "CREATE TABLE u (i BIGINT, UNIQUE (i, i))",
            ErrorCode::InvalidArgument,
            "i",
        ),
        (
            "CREATE TABLE u (CHECK (true))",
            ErrorCode::InvalidArgument,
            "u",
        ),
        (
            "CREATE TABLE u (i BIGINT, CHECK (no > 0))",
            ErrorCode::UnknownColumn,
            "no",
        ),
        (
            "INSERT INTO t (b, no) VALUES (1, 2)",
            ErrorCode::UnknownColumn,
            "no",
        ),
        (
            "ALTER TABLE t ADD COLUMN d BIGINT",
            ErrorCode::Unsupported,
            "ADD",
        ),
        ("ALTER TABLE t DROP b", ErrorCode::Unsupported, "b"),
        (
            "ALTER TABLE IF EXISTS t RENAME TO n",
            ErrorCode::Unsupported,
            "IF EXISTS",
        ),
        ("ALTER VIEW t RENAME TO n", ErrorCode::Unsupported, "VIEW"),
        (
            "DROP TABLE IF EXISTS t",
            ErrorCode::Unsupported,
            "IF EXISTS",
        ),
        ("DROP TABLE t CASCADE", ErrorCode::Unsupported, "CASCADE"),
        ("DROP TABLE t, t", ErrorCode::Unsupported, ","),
        ("DROP VIEW t", ErrorCode::Unsupported, "VIEW"),
        ("SHOW COLUMNS", ErrorCode::Unsupported, "COLUMNS"),
        ("ALTER TABLE t RENAME b TO n", ErrorCode::Unsupported, "b"),
        ("SHOW TABLES t", ErrorCode::SyntaxError, "t"),
        ("SHOW", ErrorCode::SyntaxError, ""),
        ("DROP", ErrorCode::SyntaxError, ""),
        ("ALTER TABLE t", ErrorCode::SyntaxError, ""),
        ("DESCRIBE t t", ErrorCode::SyntaxError, "t"),
        (
            "ALTER TABLE t DROP COLUMN IF EXISTS b",
            ErrorCode::Unsupported,
            "IF EXISTS",
        ),
        (
            "ALTER TABLE t DROP COLUMN b, DROP COLUMN c",
            ErrorCode::Unsupported,
            ",",
        ),
        ("DROP TABLE main.t", ErrorCode::Unsupported, "."),
        ("DESCRIBE main.t", ErrorCode::Unsupported, "."),
        ("SHOW TABLES LIKE 'x'", ErrorCode::Unsupported, "LIKE"),
        ("SHOW TABLES FROM main", ErrorCode::Unsupported, "FROM"),
        ("SHOW TABLES IN main", ErrorCode::Unsupported, "IN"),
        ("SHOW TABLES WHERE true", ErrorCode::Unsupported, "WHERE"),
        (
            "ALTER TABLE t RENAME TO main.n",
            ErrorCode::Unsupported,
            ".",
        ),
        (
            "ALTER TABLE t RENAME COLUMN b TO t.n",
            ErrorCode::Unsupported,
            ".",
        ),
        (
            "ALTER TABLE t RENAME COLUMN IF EXISTS b TO n",
            ErrorCode::Unsupported,
            "IF EXISTS",
        ),
        // A final `;` leaves a statement that stops short as short as before.
        ("SHOW;", ErrorCode::SyntaxError, ";"),
        ("DROP;", ErrorCode::SyntaxError, ";"),
        ("ALTER;", ErrorCode::SyntaxError, ";"),
        ("ALTER TABLE t;", ErrorCode::SyntaxError, ";"),
        ("ALTER TABLE t RENAME;", ErrorCode::SyntaxError, ";"),
    ] {
        assert_eq!(span(s, sql, code), at, "{sql}");
    }
    assert_eq!(database.rows_read(), 0);
    // The counter does count.
    select(s, "SELECT z FROM t");
    assert_eq!(database.rows_read(), 1);
}

#[test]
fn last_column_drop_is_refused() {
    let temp = Temp::new("last");
    let database = temp.database();
    let s = &mut database.session();
    all(
        s,
        &[
            "CREATE TABLE t (a BIGINT PRIMARY KEY CHECK (a > 0))",
            "CREATE TABLE k (a BIGINT PRIMARY KEY, b BIGINT CHECK (b > 0), c BIGINT)",
            "CREATE TABLE m (a BIGINT, b BIGINT, c BIGINT, PRIMARY KEY (a, b))",
        ],
    );
    let before = database.catalog();
    assert_eq!(
        code(s, "ALTER TABLE t DROP COLUMN a"),
        ErrorCode::InvalidArgument
    );
    for (table, column) in [("k", "a"), ("k", "b"), ("m", "b")] {
        let sql = format!("ALTER TABLE {table} DROP COLUMN {column}");
        let error = s.execute(&sql, &[]).unwrap_err();
        assert_eq!(
            (error.code, error.detail("columns")),
            (ErrorCode::DependentObject, Some(column)),
            "{error}"
        );
        assert!(error.span.is_some(), "{error}");
    }
    assert_eq!(
        code(s, "ALTER TABLE t RENAME TO k"),
        ErrorCode::DuplicateName
    );
    assert_eq!(database.catalog(), before);

    // Dropping the others leaves one, which stays.
    all(
        s,
        &["ALTER TABLE t RENAME TO u", "ALTER TABLE k DROP COLUMN c"],
    );
    assert_eq!(database.catalog().tables[1].columns.len(), 2);
}

#[test]
fn schema_changes_survive_reopen() {
    let temp = Temp::new("reopen");
    let database = temp.database();
    let s = &mut database.session();
    all(
        s,
        &[
            "CREATE TABLE t (a BIGINT PRIMARY KEY, b TEXT, c BIGINT CHECK (c > 0))",
            "INSERT INTO t VALUES (1, 'old', 10)",
            "BEGIN",
            "INSERT INTO t VALUES (2, 'older', 20)",
            "ALTER TABLE t DROP COLUMN b",
            "INSERT INTO t VALUES (3, 30)",
            "COMMIT",
            "ALTER TABLE t RENAME COLUMN c TO b",
            "ALTER TABLE t RENAME TO u",
            "CREATE TABLE t (x BIGINT)",
            "INSERT INTO t VALUES (9)",
            "DROP TABLE t",
            "CREATE TABLE t (x BIGINT)",
        ],
    );
    let before = database.catalog();
    database.close().unwrap();

    let database = Database::open(&temp.0.join("db")).unwrap();
    assert_eq!(database.catalog(), before);
    let [u, t] = &before.tables[..] else {
        panic!("{before:?}");
    };
    assert_eq!(
        (u.name.as_str(), u.rows, t.name.as_str(), t.rows),
        ("u", 3, "t", 0)
    );
    // Table, key and check took 1 to 3, the dropped table 4.
    assert_eq!(
        (u.id.to_string(), t.id.to_string()),
        ("1".into(), "5".into())
    );
    let columns: Vec<_> = u
        .columns
        .iter()
        .map(|c| (c.id.to_string(), c.name.as_str()))
        .collect();
    assert_eq!(columns, [("1".into(), "a"), ("3".into(), "b")]);
    let checks: Vec<&str> = u.checks.iter().map(|check| check.sql.as_str()).collect();
    assert_eq!(checks, ["(\"b\" > 0)"]);

    let s = &mut database.session();
    let rows = select(s, "SELECT * FROM u ORDER BY a");
    assert_eq!(names(&rows), ["a", "b"]);
    assert_eq!(rows.rows, [ints(&[1, 10]), ints(&[2, 20]), ints(&[3, 30])]);
    // The key and the check still hold over rows that carry the dropped field.
    assert_eq!(
        code(s, "INSERT INTO u VALUES (1, 1)"),
        ErrorCode::ConstraintViolation
    );
    assert_eq!(
        code(s, "INSERT INTO u VALUES (4, 0)"),
        ErrorCode::ConstraintViolation
    );
    run(s, "INSERT INTO u VALUES (4, 40)");
    drop(database);

    let database = Database::open(&temp.0.join("db")).unwrap();
    let s = &mut database.session();
    let rows = select(s, "SELECT b FROM u WHERE a = 4");
    assert_eq!(rows.rows, [ints(&[40])]);
    let described = select(s, "DESCRIBE u").rows;
    let row = |name, nullable, key| [text(name), text("BIGINT"), Value::Boolean(nullable), key];
    assert_eq!(
        described,
        [
            row("a", false, text("primary")),
            row("b", true, Value::Null)
        ]
    );
}

/// The store weighs a change against its limit before the catalog sees it.
#[cfg(feature = "fault-injection")]
#[test]
fn name_errors_come_before_the_store_limit() {
    use std::sync::Arc;

    use boundsdb::StoreLimits;

    let temp = Temp::new("limit");
    let path = temp.0.join("db");
    let database = temp.database();
    drop(database);
    // Exactly the charge of the two tables: 514 bytes and 524.
    let limits = StoreLimits {
        max_store_bytes: 514 + 524,
        ..StoreLimits::default()
    };
    let vfs = Arc::new(boundsdb_store::StdVfs);
    let database = Database::open_with(&path, vfs, limits).unwrap();
    let s = &mut database.session();
    all(
        s,
        &[
            "CREATE TABLE t (a BIGINT)",
            "CREATE TABLE longer_name (a BIGINT)",
        ],
    );
    for (sql, expected) in [
        (
            "ALTER TABLE t RENAME TO longer_name",
            ErrorCode::DuplicateName,
        ),
        (
            "ALTER TABLE t RENAME TO fresh_name",
            ErrorCode::LimitExceeded,
        ),
        (
            "ALTER TABLE t RENAME COLUMN a TO aa",
            ErrorCode::LimitExceeded,
        ),
    ] {
        assert_eq!(code(s, sql), expected, "{sql}");
    }
}

#[test]
fn qualified_names_are_unsupported() {
    let temp = Temp::new("qualified");
    let database = temp.database();
    let s = &mut database.session();
    all(s, &[TABLE]);
    for sql in [
        "INSERT INTO main.t VALUES (1, 2, 3)",
        "CREATE TABLE main.u (a BIGINT)",
        "INSERT INTO t (t.a) VALUES (1)",
        "INSERT INTO t (a, t.b) VALUES (1, 2)",
        "CREATE TABLE u (main.a BIGINT)",
        "CREATE TABLE u (a BIGINT, PRIMARY KEY (u.a))",
        "CREATE TABLE u (a BIGINT, b BIGINT, UNIQUE (a, u.b))",
    ] {
        let error = s.execute(sql, &[]).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported, "{sql}: {error}");
        let span = error.span.unwrap_or_else(|| panic!("{sql}: {error}"));
        assert_eq!(&sql[span.start as usize..span.end as usize], ".", "{sql}");
        assert!(error.message.contains("a qualified name"), "{error}");
    }
    assert_eq!(database.catalog().tables.len(), 1);
    assert_eq!(database.catalog().tables[0].rows, 0);
}

#[test]
fn every_clause_reference_reports_schema_changed() {
    let temp = Temp::new("clauses");
    let database = temp.database();
    let s = &mut database.session();
    all(s, &[TABLE, ROW]);
    // Column a is read by one clause of each.
    let prepared = [
        "SELECT COUNT(*) FROM t GROUP BY a",
        "SELECT c FROM t ORDER BY a",
        "SELECT COUNT(*) FROM t ORDER BY SUM(a)",
        "SELECT c FROM t WHERE a = 1",
        "SELECT SUM(a) FROM t",
        "SELECT COUNT(a) FROM t",
        "SELECT MIN(a) FROM t",
        "SELECT MAX(a) FROM t",
        "SELECT CASE WHEN a = 1 THEN 1 END FROM t",
        "SELECT CASE WHEN true THEN a END FROM t",
        "SELECT CASE WHEN false THEN 1 ELSE a END FROM t",
        "SELECT CASE a WHEN 1 THEN 1 END FROM t",
        "SELECT CASE 1 WHEN a THEN 1 END FROM t",
        "EXPLAIN SELECT c FROM t WHERE a = 1",
    ]
    .map(|sql| (sql, prepare(s, sql)));
    // Another column of the same type takes the name.
    all(
        s,
        &[
            "ALTER TABLE t RENAME COLUMN a TO z",
            "ALTER TABLE t RENAME COLUMN b TO a",
        ],
    );
    for (sql, prepared) in &prepared {
        let error = refused(s, prepared);
        assert!(error.message.contains("no longer means"), "{sql}: {error}");
    }
}

#[test]
fn dependent_object_action_works_as_written() {
    let temp = Temp::new("dependent");
    let database = temp.database();
    let s = &mut database.session();
    for (table, column) in [
        ("CREATE TABLE t (a BIGINT PRIMARY KEY, b BIGINT)", "a"),
        ("CREATE TABLE t (a BIGINT, b BIGINT CHECK (b > 0))", "b"),
    ] {
        all(s, &[table, "INSERT INTO t VALUES (1, 2)"]);
        let drop_column = format!("ALTER TABLE t DROP COLUMN {column}");
        let error = s.execute(&drop_column, &[]).unwrap_err();
        assert_eq!(error.code, ErrorCode::DependentObject, "{error}");
        assert_eq!(
            error.action(),
            "Keep the column, or make the table again without the key or CHECK that uses it, \
             because only DROP TABLE removes those."
        );
        // The column stays: the table works as before.
        assert_eq!(select(s, "SELECT * FROM t").rows, [ints(&[1, 2])]);
        // Or the table is made again without the key or CHECK.
        all(
            s,
            &[
                "DROP TABLE t",
                "CREATE TABLE t (a BIGINT, b BIGINT)",
                "INSERT INTO t VALUES (1, 2)",
                &drop_column,
                "DROP TABLE t",
            ],
        );
    }
}
