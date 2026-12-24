use std::fs;
use std::path::PathBuf;

use boundsdb::{Database, Error, ErrorCode, Outcome, Rows, Value, limits};

struct Store {
    path: PathBuf,
    database: Option<Database>,
}

impl Store {
    fn new(name: &str, setup: &[&str]) -> Store {
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("query-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        let database = Database::init(&path.join("db")).unwrap();
        let mut session = database.session();
        for sql in setup {
            session.execute(sql, &[]).unwrap();
        }
        drop(session);
        Store {
            path,
            database: Some(database),
        }
    }

    fn try_run(&self, sql: &str, params: &[Value]) -> Result<Rows, Error> {
        let mut session = self.database.as_ref().unwrap().session();
        match session.execute(sql, params)? {
            Outcome::Rows(rows) => Ok(rows),
            other => panic!("{sql}: {other:?}"),
        }
    }

    fn with(&self, sql: &str, params: &[Value]) -> Vec<String> {
        let rows = self.try_run(sql, params);
        let rows = rows.unwrap_or_else(|error| panic!("{sql}: {error}"));
        let text = |row: &Vec<Value>| {
            let values: Vec<String> = row.iter().map(Value::to_string).collect();
            values.join("|")
        };
        rows.rows.iter().map(text).collect()
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        self.with(sql, &[])
    }

    /// The columns as `name type`.
    fn columns(&self, sql: &str) -> Vec<String> {
        let rows = self.try_run(sql, &[]).unwrap();
        let columns = rows.columns.iter();
        columns
            .map(|c| format!("{} {}", c.name, c.data_type))
            .collect()
    }

    /// The code of a refusal and the text that its span covers.
    fn refused(&self, sql: &str, params: &[Value]) -> (ErrorCode, String) {
        let error = self.try_run(sql, params).expect_err(sql);
        let span = error.span.unwrap_or_else(|| panic!("{sql}: {error}"));
        let covered = &sql[span.start as usize..span.end as usize];
        (error.code, covered.to_owned())
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.database = None;
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn refusals_name_their_column_item_and_constraint() {
    let store = Store::new(
        "named",
        &[
            "CREATE TABLE t (i BIGINT UNIQUE, s TEXT CHECK (s <> ''))",
            "INSERT INTO t VALUES (1, 'x')",
        ],
    );
    for (sql, column) in [
        ("SELECT CAST(s AS DATE) FROM t", Some("s")),
        ("SELECT i FROM t WHERE CAST(s AS DATE) IS NULL", Some("s")),
        ("SELECT COUNT(CAST(s AS DATE)) FROM t", Some("s")),
        // The second grouping key, not the second column of a group row.
        ("SELECT CAST(s AS DATE) FROM t GROUP BY i, s", Some("s")),
        // A grouping key that is an expression is no column.
        (
            "SELECT CAST(COALESCE(s, 'a') AS DATE) FROM t GROUP BY i, COALESCE(s, 'a')",
            None,
        ),
        ("SELECT CAST(MIN(s) AS DATE) FROM t GROUP BY i", None),
        ("SELECT CAST('x' AS DATE) FROM t", None),
    ] {
        let error = store.try_run(sql, &[]).expect_err(sql);
        let found = (error.code, error.detail("columns"));
        assert_eq!(found, (ErrorCode::TypeMismatch, column), "{sql}");
    }

    let extra = store.try_run("SELECT i FROM t", &[Value::BigInt(1)]);
    assert_eq!(extra.unwrap_err().code, ErrorCode::InvalidArgument);

    let many = vec!["i"; limits::MAX_SELECT_ITEMS - 1].join(",");
    let sql = format!("SELECT {many}, * FROM t");
    let item = (ErrorCode::LimitExceeded, "*".into());
    assert_eq!(store.refused(&sql, &[]), item);

    let database = store.database.as_ref().unwrap();
    let table = database.catalog().tables.remove(0);
    for (values, id) in [("1, 'y'", table.keys[0].id), ("2, ''", table.checks[0].id)] {
        let sql = format!("INSERT INTO t VALUES ({values})");
        let error = store.try_run(&sql, &[]).expect_err(&sql);
        assert_eq!(error.detail("constraint"), Some(&*id.to_string()), "{sql}");
    }
}

const CANDIDATE: &str = "CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units";

fn sample(name: &str) -> Store {
    Store::new(
        name,
        &[
            "CREATE TABLE usage (class TEXT PRIMARY KEY, units BIGINT NOT NULL)",
            "INSERT INTO usage VALUES ('L', 220), ('M', 600), ('H', 180)",
        ],
    )
}

// Hand calculation:
//   class  units  2*units  factor  factor*units
//   L        220      440       1           220
//   M        600     1200       2          1200
//   H        180      360       6          1080
//   all     1000     2000                  2500   difference 500
#[test]
fn grouped_and_ungrouped_match_hand_calculation() {
    let store = sample("hand");
    let sums = format!(
        "SUM(2 * units) AS baseline, SUM({CANDIDATE}) AS candidate, \
         SUM({CANDIDATE}) - SUM(2 * units) AS difference"
    );
    let ungrouped = format!("SELECT {sums} FROM usage");
    assert_eq!(store.rows(&ungrouped), ["2000|2500|500"]);
    assert_eq!(
        store.columns(&ungrouped),
        [
            "baseline HUGEINT",
            "candidate HUGEINT",
            "difference HUGEINT"
        ]
    );
    let grouped = format!("SELECT class, {sums} FROM usage GROUP BY class ORDER BY class");
    assert_eq!(
        store.rows(&grouped),
        ["H|360|1080|720", "L|440|220|-220", "M|1200|1200|0"]
    );
    // A grouping expression, an aggregate that only orders, and a key that
    // only groups.
    assert_eq!(
        store.rows(
            "SELECT units > 200, COUNT(*), SUM(units) FROM usage \
             GROUP BY units > 200 ORDER BY SUM(units) DESC"
        ),
        ["true|2|820", "false|1|180"]
    );
    assert_eq!(
        store.rows("SELECT MIN(class), MAX(units) FROM usage GROUP BY class ORDER BY class DESC"),
        ["M|600", "L|220", "H|180"]
    );
    assert_eq!(
        store.rows("SELECT * FROM usage GROUP BY units, class ORDER BY units"),
        ["H|180", "L|220", "M|600"]
    );
    assert_eq!(
        store.refused("SELECT class, SUM(units) FROM usage", &[]),
        (ErrorCode::InvalidArgument, "class".into())
    );
    assert_eq!(
        store.refused("SELECT units + 1 FROM usage GROUP BY units + 2", &[]),
        (ErrorCode::InvalidArgument, "units".into())
    );
    for sql in [
        "SELECT SUM(SUM(units)) FROM usage",
        "SELECT 1 FROM usage WHERE SUM(units) > 0",
        "SELECT 1 FROM usage GROUP BY COUNT(*)",
    ] {
        assert_eq!(store.refused(sql, &[]).0, ErrorCode::InvalidArgument);
    }
}

#[test]
fn a_total_is_exact_and_a_decided_condition_stops() {
    let max = i128::MAX;
    let insert = format!("INSERT INTO h VALUES ({max}), ({max}), (-{max})");
    let store = Store::new("wide", &["CREATE TABLE h (x HUGEINT)", &insert]);
    // The partial sum leaves 128 bits and comes back.
    assert_eq!(store.rows("SELECT SUM(x) FROM h"), [max.to_string()]);
    let refused = store.refused("SELECT SUM(x) FROM h WHERE x > 0", &[]);
    let wanted = (ErrorCode::ArithmeticOverflow, "SUM(x)".into());
    assert_eq!(refused, wanted);
    for filter in ["1 = 0 AND x * x = 0", "NOT (1 = 1 OR x * x = 0)"] {
        let sql = format!("SELECT COUNT(*) FROM h WHERE {filter}");
        assert_eq!(store.rows(&sql), ["0"], "{sql}");
    }
}

#[test]
fn empty_filter_and_null_groups() {
    let store = sample("empty");
    let none = "FROM usage WHERE units > 1000";
    assert_eq!(
        store.rows(&format!(
            "SELECT SUM(units), COUNT(*), COUNT(units), MIN(units), MAX(class) {none}"
        )),
        ["NULL|0|0|NULL|NULL"]
    );
    let grouped = format!("SELECT class, SUM(units) {none} GROUP BY class");
    assert!(store.rows(&grouped).is_empty());
    let constant = format!("SELECT 7 {none} GROUP BY units");
    assert!(store.rows(&constant).is_empty());

    let store = Store::new(
        "nulls",
        &[
            "CREATE TABLE g (k TEXT, v BIGINT)",
            "INSERT INTO g VALUES ('a', NULL), ('b', 0), ('c', 5), ('c', NULL), \
             (NULL, 3), (NULL, 4)",
        ],
    );
    let sql = "SELECT k, SUM(v), COUNT(*), COUNT(v), MIN(v), MAX(v) FROM g GROUP BY k";
    assert_eq!(
        store.rows(&format!("{sql} ORDER BY k")),
        [
            "a|NULL|1|0|NULL|NULL",
            "b|0|1|1|0|0",
            "c|5|2|1|5|5",
            "NULL|7|2|2|3|4"
        ]
    );
    // NULLs sort last in both directions unless the key says otherwise.
    let keys = |order: &str| store.rows(&format!("SELECT k FROM g GROUP BY k ORDER BY {order}"));
    assert_eq!(keys("k ASC"), ["a", "b", "c", "NULL"]);
    assert_eq!(keys("k DESC"), ["c", "b", "a", "NULL"]);
    assert_eq!(keys("k NULLS FIRST"), ["NULL", "a", "b", "c"]);
    assert_eq!(keys("k DESC NULLS FIRST"), ["NULL", "c", "b", "a"]);
    assert_eq!(keys("k DESC NULLS LAST"), ["c", "b", "a", "NULL"]);
}

#[test]
fn every_form_has_an_exact_answer() {
    let store = Store::new(
        "forms",
        &[
            "CREATE TABLE t (i BIGINT, d DECIMAL(10,2), s TEXT, b BOOLEAN, x BYTES, \
             day DATE, at TIMESTAMP)",
            "INSERT INTO t VALUES \
             (1, 1.50, 'a', TRUE, X'00ff', CAST('2024-02-29' AS DATE), \
              CAST('1969-12-31 23:59:59.5' AS TIMESTAMP)), \
             (2, -0.05, 'é', FALSE, X'', CAST('0001-01-01' AS DATE), \
              CAST('9999-12-31 23:59:59.999999' AS TIMESTAMP)), \
             (NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
        ],
    );
    let cases: &[(&str, &[&str])] = &[
        (
            "SELECT i, d AS price, t.s FROM t WHERE i = 1",
            &["1|1.50|a"],
        ),
        (
            "SELECT u.* FROM t AS u WHERE u.i = 9",
            // `u.*` is not a form of the dialect.
            &[],
        ),
        (
            "SELECT * FROM t WHERE i = 1",
            &["1|1.50|a|true|00ff|2024-02-29|1969-12-31 23:59:59.500000"],
        ),
        (
            "SELECT i + 1, d - i, d * d, -d, i * 2 FROM t WHERE i = 2",
            &["3|-2.05|0.0025|0.05|4"],
        ),
        (
            "SELECT i FROM t WHERE i <> 2 AND NOT b = FALSE OR s = 'é'",
            &["1", "2"],
        ),
        (
            "SELECT b AND FALSE, b OR TRUE, NOT b FROM t WHERE i IS NULL",
            &["false|true|NULL"],
        ),
        (
            "SELECT i < 2, i <= 2, i > 1, i >= 3, i != 1 FROM t WHERE i = 2",
            &["false|true|true|false|true"],
        ),
        (
            "SELECT i BETWEEN 1 AND 1, i NOT BETWEEN 1 AND 1, i BETWEEN NULL AND 0 FROM t",
            &["true|false|false", "false|true|false", "NULL|NULL|NULL"],
        ),
        (
            "SELECT i IN (1, NULL), i NOT IN (3, 4), s IN ('é') FROM t",
            &["true|true|false", "NULL|true|true", "NULL|NULL|NULL"],
        ),
        (
            "SELECT i IS NULL, x IS NOT NULL FROM t",
            &["false|true", "false|true", "true|false"],
        ),
        (
            "SELECT CASE WHEN i = 1 THEN 'one' WHEN i = 2 THEN 'two' END, \
             CASE i WHEN 1 THEN d ELSE 0 END FROM t",
            &["one|1.50", "two|0.00", "NULL|0.00"],
        ),
        (
            "SELECT COALESCE(NULL, d, i), NULLIF(i, 1), NULLIF(d, 9) FROM t",
            &["1.50|NULL|1.50", "-0.05|2|-0.05", "NULL|NULL|NULL"],
        ),
        (
            "SELECT CAST(i AS SMALLINT), CAST(d AS DECIMAL(5,3)), CAST(i AS TEXT), \
             CAST('-12.5' AS DECIMAL(4,1)), CAST(day AS TIMESTAMP), CAST('true' AS BOOLEAN) \
             FROM t WHERE i = 1",
            &["1|1.500|1|-12.5|2024-02-29 00:00:00.000000|true"],
        ),
        (
            "SELECT COUNT(*), COUNT(x), MIN(s), MAX(s), MIN(b), MAX(at), MIN(day), SUM(d), \
             MAX(x) FROM t",
            &["3|2|a|é|false|9999-12-31 23:59:59.999999|0001-01-01|1.45|00ff"],
        ),
        (
            "SELECT i FROM t ORDER BY b, i DESC NULLS FIRST",
            &["2", "1", "NULL"],
        ),
        ("SELECT i FROM t ORDER BY i + d DESC", &["1", "2", "NULL"]),
        ("SELECT i AS k FROM t ORDER BY k DESC", &["2", "1", "NULL"]),
        ("SELECT i FROM t ORDER BY i LIMIT 1", &["1"]),
        (
            "SELECT i FROM t ORDER BY i LIMIT 2 OFFSET 1",
            &["2", "NULL"],
        ),
        ("SELECT i FROM t ORDER BY i OFFSET 9", &[]),
        ("SELECT i FROM t LIMIT 0", &[]),
        ("SELECT i FROM t OFFSET 2", &["NULL"]),
        ("SELECT i FROM t LIMIT 1 OFFSET 1", &["2"]),
        (
            "SELECT i, COUNT(*) FROM t GROUP BY i ORDER BY i LIMIT 1 OFFSET 2",
            &["NULL|1"],
        ),
        (
            "SELECT CASE WHEN SUM(i) > 2 THEN COUNT(*) ELSE 0 END FROM t",
            &["3"],
        ),
    ];
    for (sql, expected) in cases {
        if sql.starts_with("SELECT u.*") {
            assert_eq!(
                store.try_run(sql, &[]).unwrap_err().code,
                ErrorCode::Unsupported
            );
        } else {
            assert_eq!(store.rows(sql), *expected, "{sql}");
        }
    }
    assert_eq!(
        store.columns(
            "SELECT NULLIF(i, 1), CASE WHEN b THEN i ELSE d END, COALESCE(i, 1), \
             COUNT(s), SUM(d), MIN(d), NULL FROM t GROUP BY i, b, d"
        ),
        [
            "column1 BIGINT",
            "column2 DECIMAL(38,2)",
            "column3 BIGINT",
            "count BIGINT",
            "sum DECIMAL(38,2)",
            "min DECIMAL(10,2)",
            "column7 TEXT"
        ]
    );
    for (sql, code) in [
        ("SELECT i FROM t ORDER BY 1", ErrorCode::Unsupported),
        ("SELECT i FROM t GROUP BY 1", ErrorCode::Unsupported),
        ("SELECT i FROM t LIMIT -1", ErrorCode::InvalidArgument),
        ("SELECT i FROM t LIMIT 1 + 1", ErrorCode::Unsupported),
        ("SELECT i FROM t WHERE i = 'a'", ErrorCode::TypeMismatch),
        (
            "SELECT i FROM t WHERE i IN (1, 'a')",
            ErrorCode::TypeMismatch,
        ),
        ("SELECT i FROM t WHERE i AND b", ErrorCode::TypeMismatch),
        ("SELECT NOT i FROM t", ErrorCode::TypeMismatch),
        ("SELECT COALESCE(i, s) FROM t", ErrorCode::TypeMismatch),
        ("SELECT SUM(s) FROM t", ErrorCode::TypeMismatch),
        ("SELECT SUM(b), COUNT(*) FROM t", ErrorCode::TypeMismatch),
        ("SELECT COUNT(*), SUM(b) FROM t", ErrorCode::TypeMismatch),
        (
            "SELECT i FROM t WHERE i = 'a' GROUP BY 1",
            ErrorCode::Unsupported,
        ),
        ("SELECT CAST('x' AS BIGINT) FROM t", ErrorCode::TypeMismatch),
        (
            "SELECT CAST('2023-02-29' AS DATE) FROM t",
            ErrorCode::TypeMismatch,
        ),
        (
            "SELECT CAST(40000 AS SMALLINT) FROM t",
            ErrorCode::ArithmeticOverflow,
        ),
        ("SELECT i FROM t WHERE i LIKE 'a'", ErrorCode::Unsupported),
        ("SELECT i FROM t WHERE i IS TRUE", ErrorCode::Unsupported),
        ("SELECT COUNT(DISTINCT i) FROM t", ErrorCode::Unsupported),
        ("SELECT AVG(i) FROM t", ErrorCode::Unsupported),
        ("SELECT i FROM t WHERE i = 1 = 1", ErrorCode::SyntaxError),
    ] {
        assert_eq!(store.refused(sql, &[]).0, code, "{sql}");
    }
    // A stored CHECK takes the same forms, and no parameter.
    let mut session = store.database.as_ref().unwrap().session();
    session
        .execute(
            "CREATE TABLE c (a BIGINT CHECK (a IS NULL OR a BETWEEN 1 AND 9 AND NOT a IN (5)))",
            &[],
        )
        .unwrap();
    session
        .execute("INSERT INTO c VALUES (NULL), (1)", &[])
        .unwrap();
    let error = session
        .execute("INSERT INTO c VALUES (5)", &[])
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ConstraintViolation);
    for sql in [
        "CREATE TABLE p (a BIGINT CHECK (a > ?))",
        "INSERT INTO c VALUES (?)",
    ] {
        let error = session.execute(sql, &[Value::BigInt(1)]).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported, "{sql}");
    }
}

#[test]
fn parameters_take_the_type_beside_them() {
    let store = Store::new(
        "params",
        &[
            "CREATE TABLE t (i SMALLINT, d DECIMAL(10,2), s TEXT)",
            "INSERT INTO t VALUES (CAST(1 AS SMALLINT), 1.50, 'a'), \
             (CAST(2 AS SMALLINT), 2.00, 'b')",
        ],
    );
    let big = Value::BigInt;
    assert_eq!(store.with("SELECT s FROM t WHERE i = ?", &[big(2)]), ["b"]);
    // An integer beyond the column type compares; it does not overflow.
    assert!(
        store
            .with("SELECT s FROM t WHERE i = ?", &[big(100_000)])
            .is_empty()
    );
    assert_eq!(
        store.with(
            "SELECT ? + i, d * ? FROM t LIMIT ?",
            &[big(10), big(2), big(1)]
        ),
        ["11|3.0000"]
    );
    assert_eq!(
        store.with(
            "SELECT CAST(? AS TEXT), COALESCE(s, ?) FROM t ORDER BY i OFFSET ?",
            &[Value::Text("z".into()), Value::Text("y".into()), big(1)]
        ),
        ["z|b"]
    );
    assert_eq!(
        store.with(
            "SELECT s FROM t WHERE i BETWEEN ? AND ? OR s IN (?) ORDER BY s",
            &[big(2), big(3), Value::Text("a".into())]
        ),
        ["a", "b"]
    );
    let sql = "SELECT COUNT(*) FROM t WHERE CAST(? AS BIGINT) IS NULL";
    assert_eq!(store.with(sql, &[Value::Null]), ["2"]);
    // Refused before any row is read, so also over no rows.
    let sql = "SELECT s FROM t WHERE i > 5 AND i = ?";
    for (value, code) in [
        (Value::Text("1".into()), ErrorCode::TypeMismatch),
        (
            Value::Decimal {
                unscaled: 15,
                scale: 1,
            },
            ErrorCode::TypeMismatch,
        ),
    ] {
        assert_eq!(store.refused(sql, &[value]).0, code);
    }
    for sql in [
        "SELECT ? FROM t",
        "SELECT i FROM t WHERE ? = ?",
        "SELECT COUNT(?) FROM t",
        "SELECT i FROM t WHERE ? IS NULL",
    ] {
        let params = vec![big(1); sql.matches('?').count()];
        assert_eq!(
            store.refused(sql, &params),
            (ErrorCode::Unsupported, "?".into()),
            "{sql}"
        );
    }
    for value in [big(-1), Value::Null] {
        assert_eq!(
            store.refused("SELECT i FROM t LIMIT ?", &[value]),
            (ErrorCode::InvalidArgument, "?".into())
        );
    }
    let long = Value::Text("x".repeat(1_048_577));
    let error = store
        .try_run("SELECT i FROM t WHERE s = ?", &[long])
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::LimitExceeded);
}

/// DEC-004: a form of a later position is told apart from malformed text.
#[test]
fn later_forms_are_refused_with_span() {
    let store = Store::new(
        "later",
        &[
            "CREATE TABLE t (i BIGINT, s TEXT, at TIMESTAMP)",
            "CREATE TABLE only (i BIGINT, user BIGINT)",
        ],
    );
    for (sql, covered) in [
        ("INSERT OR REPLACE INTO t (i) VALUES (1)", "INSERT OR"),
        ("INSERT OR IGNORE INTO t (i) VALUES (1)", "INSERT OR"),
        (
            "INSERT INTO t AS a (i) VALUES (1) ON CONFLICT DO NOTHING",
            "AS",
        ),
        ("INSERT INTO t (SELECT * FROM t)", "("),
        ("INSERT INTO t (i) (SELECT i FROM t)", "("),
        (
            "INSERT INTO t (WITH c AS (SELECT i FROM t) SELECT * FROM c)",
            "(",
        ),
        ("INSERT INTO t (i) VALUES (1) UNION ALL VALUES (2)", "UNION"),
        ("INSERT INTO t VALUES (DEFAULT, 'x', NULL)", "DEFAULT"),
        ("INSERT INTO t (i, s) VALUES (1, DEFAULT)", "DEFAULT"),
        ("SELECT i FROM t AS OF SNAPSHOT 3", "AS OF SNAPSHOT"),
        ("SELECT i FROM t a AS OF SNAPSHOT 3", "AS OF SNAPSHOT"),
        (
            "SELECT i FROM t WHERE i = 1 AS OF SNAPSHOT 3",
            "AS OF SNAPSHOT",
        ),
        (
            "SELECT i FROM t ORDER BY i AS OF SNAPSHOT 3",
            "AS OF SNAPSHOT",
        ),
        ("EXPLAIN SELECT i FROM t AS OF SNAPSHOT 3", "AS OF SNAPSHOT"),
        ("UPDATE t SET i = 1 FROM only", "FROM"),
        ("DELETE FROM t USING only", "USING"),
        ("INSERT INTO t (i) VALUES (1) ON CONFLICT DO NOTHING", "DO"),
        (
            "INSERT INTO t (i) VALUES (1) ON CONFLICT (i) DO NOTHING",
            "NOTHING",
        ),
        (
            "INSERT INTO t (i) VALUES (1) ON CONFLICT ON CONSTRAINT k DO NOTHING",
            "ON",
        ),
        ("UPDATE t SET i = 1 RETURNING i", "RETURNING"),
        ("SET a = 1", "SET"),
        ("UPDATE t AS a SET i = 1", "AS"),
        ("UPDATE t SET i = DEFAULT", "DEFAULT"),
        ("UPDATE ONLY t SET i = 1", "ONLY"),
        ("DELETE FROM ONLY t", "ONLY"),
        (
            "INSERT INTO t (i) VALUES (1) ON CONFLICT (i) DO UPDATE SET i = 1 WHERE t.i = 1",
            "WHERE",
        ),
        ("CREATE INDEX x ON t (i DESC)", "DESC"),
        ("CREATE INDEX IF NOT EXISTS x ON t (i)", "IF"),
        ("ALTER TABLE t ADD COLUMN d BIGINT UNIQUE", "UNIQUE"),
        ("ALTER TABLE t ALTER COLUMN i DROP NOT NULL", "NOT"),
        ("CREATE TABLE u (i BIGINT, INDEX (i))", "INDEX"),
        ("CREATE TABLE u (i BIGINT, KEY (i))", "KEY"),
        (
            "SELECT i FROM t WHERE i IN (WITH c AS (SELECT i FROM t) SELECT * FROM c)",
            "(",
        ),
        (
            "SELECT (WITH c AS (SELECT i FROM t) SELECT * FROM c) FROM t",
            "(",
        ),
        ("SELECT i FROM LATERAL (SELECT i FROM t) AS d", "LATERAL"),
        ("SELECT i FROM t WINDOW w AS (ORDER BY i)", "WINDOW"),
        ("SELECT i FROM t WINDOW \"w\" AS (ORDER BY i)", "WINDOW"),
        ("SELECT i FROM t FETCH FIRST 1 ROWS ONLY", "FETCH"),
        ("SELECT i FROM t FETCH NEXT 1 ROWS ONLY", "FETCH"),
        ("SELECT DOUBLE '1.5' FROM t", "DOUBLE"),
        ("SELECT REAL '1.5' FROM t", "REAL"),
        ("SELECT FLOAT '1.5' FROM t", "FLOAT"),
        ("SELECT DOUBLE PRECISION '1.5' FROM t", "DOUBLE"),
        (
            "SELECT TIMESTAMPTZ '2024-01-01 00:00:00Z' FROM t",
            "TIMESTAMPTZ",
        ),
        (
            "SELECT TIMESTAMP WITH TIME ZONE '2024-01-01 00:00:00Z' FROM t",
            "TIMESTAMP",
        ),
        ("CREATE TABLE u (x TIMESTAMP(6) WITH TIME ZONE)", "("),
        ("SELECT at AT TIME ZONE 'UTC' FROM t", "AT"),
        ("SELECT i FROM t WHERE at AT TIME ZONE 'UTC' IS NULL", "AT"),
    ] {
        assert_eq!(
            store.refused(sql, &[]),
            (ErrorCode::Unsupported, covered.into()),
            "{sql}"
        );
    }
    // The `ON` of `ON CONSTRAINT`, not the one before `CONFLICT`.
    let sql = "INSERT INTO t (i) VALUES (1) ON CONFLICT ON CONSTRAINT k DO NOTHING";
    let error = store.try_run(sql, &[]).unwrap_err();
    let second = sql.rfind("ON CONSTRAINT").map(|at| at as u64);
    assert_eq!(error.span.map(|span| span.start), second);
    // The same words are names where nothing makes them a later form.
    for sql in [
        "SELECT i AS of FROM t",
        "SELECT i FROM t AS of",
        "SELECT i FROM t of",
        "SELECT i FROM t AS OF",
        "SELECT i FROM t window",
        "SELECT i FROM t AS window",
        "SELECT i FROM t window ORDER BY i",
        "SELECT i FROM t fetch WHERE i = 1",
        "SELECT i at, i window, s fetch, at FROM t of",
        "SELECT COUNT(*) within FROM t",
        "SELECT i FROM t semi",
        "SELECT i FROM t AS anti",
        "SELECT i FROM t many WHERE i = 1",
        "SELECT i many, i semi, i anti FROM t",
        "SELECT i FROM only",
        "SELECT i FROM only AS t",
        "SELECT i FROM only WHERE i = 1",
        "SELECT user, only.user FROM only",
    ] {
        store.try_run(sql, &[]).expect(sql);
    }
    let database = store.database.as_ref().unwrap();
    let update = database.session().execute("UPDATE only SET i = 1", &[]);
    update.expect("`only` names a table");
    for sql in [
        "SELECT i FROM t of snapshot",
        "SELECT i FROM t window w",
        "SELECT i FROM t fetch 1",
    ] {
        assert_eq!(store.refused(sql, &[]).0, ErrorCode::SyntaxError, "{sql}");
    }
    // DEC-018: the word or operator at the refused place decides.
    for (sql, covered) in [
        ("SELECT i FROM t WHERE s ILIKE 'a'", "ILIKE"),
        ("SELECT s COLLATE \"C\" FROM t", "COLLATE"),
        ("SELECT i << 1 FROM t", "<"),
        ("SELECT 'a'\n'b' FROM t", "'b'"),
        ("SELECT ~i FROM t", "~"),
        ("SELECT i::TEXT FROM t", ":"),
        ("SELECT \u{fc} FROM t", "\u{fc}"),
        ("SELECT $1 FROM t", "$"),
        ("SELECT ?1 FROM t", "?"),
        ("SELECT 0x1F FROM t", "0x1F"),
        ("SELECT 1_000 FROM t", "1_000"),
        ("SELECT 1 WHERE TRUE", "WHERE"),
        ("SELECT 1 UNION SELECT 2", "UNION"),
        ("SELECT 1 LIMIT 1", "LIMIT"),
        ("SELECT i INTO u FROM t", "INTO"),
        ("SELECT i FROM t WHERE (i, s) = (1, 'a')", ","),
        ("SELECT i FROM generate_series(1, 2)", "("),
        ("SELECT i FROM t OFFSET 1 LIMIT 1", "LIMIT"),
        ("SELECT i FROM t LIMIT ALL", "LIMIT ALL"),
        ("SELECT i FROM t GROUP BY ALL", "ALL"),
        ("SELECT SUM(ALL i) FROM t", "ALL"),
        ("SELECT SUM(i ORDER BY i) FROM t", "ORDER"),
        ("SELECT a.t.i FROM t", "."),
        ("SELECT i = i IS NULL FROM t", "IS"),
        ("SELECT i IS NULL = TRUE FROM t", "="),
        ("SELECT i IS NULL IS NULL FROM t", "IS"),
        ("SELECT i = NOT TRUE FROM t", "NOT"),
        (
            "SELECT i BETWEEN SYMMETRIC 1 AND 2 FROM t",
            "BETWEEN SYMMETRIC",
        ),
        ("SELECT i = ALL (SELECT i FROM t) FROM t", "ALL"),
        ("SELECT t.* FROM t", "*"),
        ("SELECT COUNT(t.*) FROM t", "*"),
        ("SELECT i FROM t ORDER BY t.*", "*"),
        ("SELECT main.t.* FROM t", "*"),
        ("SELECT i FROM ONLY t", "FROM ONLY"),
        ("SELECT i FROM t SEMI JOIN only ON i = user", "SEMI"),
        ("SELECT i FROM t x ANTI JOIN only ON i = user", "ANTI"),
        (
            "SELECT i FROM t AS x MANY TO ONE JOIN only ON i = user",
            "MANY",
        ),
        (
            "SELECT i FROM t INNER MANY TO ONE JOIN only ON i = user",
            "INNER",
        ),
        (
            "SELECT i FROM t x LEFT MANY TO ONE JOIN only ON i = user",
            "LEFT",
        ),
        ("SELECT CURRENT_DATE FROM t", "CURRENT_DATE"),
        ("SELECT i FROM t WHERE s = user", "user"),
        (
            "INSERT INTO t (at) VALUES (CURRENT_TIMESTAMP)",
            "CURRENT_TIMESTAMP",
        ),
        (
            "CREATE TABLE u (i BIGINT UNIQUE INITIALLY DEFERRED)",
            "INITIALLY",
        ),
        (
            "CREATE TABLE u (i BIGINT NOT NULL NOT DEFERRABLE)",
            "DEFERRABLE",
        ),
        (
            "CREATE TABLE u (i BIGINT, UNIQUE (i) NOT ENFORCED)",
            "ENFORCED",
        ),
        ("CREATE TABLE u (i BIGINT CHECK (i > 0) NOT VALID)", "VALID"),
        ("CREATE TABLE u (i BIGINT ARRAY)", "ARRAY"),
        ("COMMIT PREPARED 'x'", "PREPARED"),
        ("ROLLBACK PREPARED 'x'", "PREPARED"),
        ("TABLE t UNION TABLE t", "TABLE"),
        ("TABLE t INTERSECT TABLE t", "TABLE"),
        ("TABLE t EXCEPT TABLE t", "TABLE"),
        ("TABLE t OFFSET 1", "TABLE"),
        ("TABLE t FETCH FIRST ROW ONLY", "TABLE"),
        ("SELECT i IN (VALUES (1)) FROM t", "("),
        ("SELECT DATE '2024-01-01' FROM t", "DATE"),
        ("SELECT E'x' FROM t", "E"),
        ("TABLE t", "TABLE"),
        ("DESC t", "DESC"),
        ("END", "END"),
        ("START TRANSACTION", "START"),
        ("BEGIN READ ONLY", "READ"),
        ("BEGIN NOT DEFERRABLE", "NOT"),
        ("COMMIT AND CHAIN", "AND"),
        ("ROLLBACK TO a", "ROLLBACK TO"),
        // `WORK` is no part of the statement; a word before `TO` leaves it alone.
        ("ROLLBACK WORK TO a", "WORK"),
        ("ROLLBACK TRANSACTION TO a", "TO"),
        ("CREATE TABLE IF NOT EXISTS u (i BIGINT)", "IF NOT EXISTS"),
        ("DESCRIBE SELECT i FROM t", "SELECT"),
        ("CREATE TABLE u AS SELECT i FROM t", "AS"),
        ("CREATE TABLE u (LIKE t)", "LIKE"),
        ("CREATE TABLE u (i BIGINT UNIQUE NULLS DISTINCT)", "NULLS"),
    ] {
        assert_eq!(
            store.refused(sql, &[]),
            (ErrorCode::Unsupported, covered.into()),
            "{sql}"
        );
    }
    // Text that neither the standard nor PostgreSQL takes stays malformed.
    for sql in [
        "SELECT FROM t",
        "SELECT i FROM WHERE",
        "SELECT i i i FROM t",
        "SELECT i FROM t WHERE",
        "SELECT (i FROM t",
        "SELECT i FROM t WHERE WHERE (i = 1)",
        "SELECT i FROM t WHERE i == 1",
        "SELECT ** FROM t",
        "SELECT i FROM t WHERE (i, s = 1",
        "SELECT {i} FROM t",
        "SELECT 1z FROM t",
        "SELECT i IS FROM t",
        "SELECT i FROM t WHERE s IS IS NULL",
        "SELECT CAST(i AS AS TEXT) FROM t",
        "DROP DROP TABLE t",
        "ALTER TABLE t COLUMN i",
        "EXPLAIN EXPLAIN SELECT i FROM t",
    ] {
        assert_eq!(store.refused(sql, &[]).0, ErrorCode::SyntaxError, "{sql}");
    }
    // A quoted or qualified one is the name of a column.
    for sql in ["SELECT \"user\" FROM t", "SELECT t.user FROM t"] {
        assert_eq!(store.refused(sql, &[]).0, ErrorCode::UnknownColumn, "{sql}");
    }
}

#[test]
fn rounding_forms_are_refused_with_span() {
    let store = Store::new(
        "rounding",
        &[
            "CREATE TABLE t (i BIGINT, d DECIMAL(10,2), s TEXT, at TIMESTAMP, \
             w DECIMAL(38,20))",
            "INSERT INTO t VALUES (7, 1.25, '1.234', CAST('2024-01-01 12:00:00' AS TIMESTAMP), \
             1.00000000000000000000)",
        ],
    );
    for (sql, covered) in [
        ("SELECT d / 2 FROM t", "/"),
        ("SELECT i % 2 FROM t", "%"),
        ("SELECT ROUND(d, 1) FROM t", "ROUND"),
        ("SELECT SUM(FLOOR(d)) FROM t", "FLOOR"),
        ("SELECT 1.5e2 FROM t", "1.5e2"),
        (
            "SELECT CAST(d AS DECIMAL(10,1)) FROM t",
            "CAST(d AS DECIMAL(10,1))",
        ),
        ("SELECT SUM(CAST(d AS BIGINT)) FROM t", "CAST(d AS BIGINT)"),
        ("SELECT CAST(1.0 AS INTEGER) FROM t", "CAST(1.0 AS INTEGER)"),
        ("SELECT CAST(at AS DATE) FROM t", "CAST(at AS DATE)"),
        ("SELECT CAST(d AS DOUBLE) FROM t", "DOUBLE"),
        // A group key keeps the type of its key, whatever stands around it.
        (
            "SELECT CAST(d AS INTEGER) FROM t GROUP BY d",
            "CAST(d AS INTEGER)",
        ),
        // Too many digits come before the range error of year 0.
        (
            "SELECT CAST('0000-01-01 00:00:00.1234567' AS TIMESTAMP) FROM t",
            "CAST('0000-01-01 00:00:00.1234567' AS TIMESTAMP)",
        ),
        ("SELECT w * w FROM t", "w * w"),
        // Only the text of a row tells that these would round.
        (
            "SELECT i, CAST(s AS DECIMAL(10,2)) FROM t",
            "CAST(s AS DECIMAL(10,2))",
        ),
        (
            "SELECT i FROM t WHERE CAST(s AS BIGINT) > 0",
            "CAST(s AS BIGINT) > 0",
        ),
        (
            "SELECT SUM(CAST(s AS DECIMAL(9,1))) FROM t",
            "SUM(CAST(s AS DECIMAL(9,1)))",
        ),
        (
            "SELECT i FROM t ORDER BY CAST('2024-01-01 00:00:00.0000001' AS TIMESTAMP)",
            "CAST('2024-01-01 00:00:00.0000001' AS TIMESTAMP)",
        ),
        // Too many digits come before a range error.
        (
            "SELECT CAST('99999.123' AS DECIMAL(5,2)) FROM t",
            "CAST('99999.123' AS DECIMAL(5,2))",
        ),
    ] {
        assert_eq!(
            store.refused(sql, &[]),
            (ErrorCode::Unsupported, covered.into()),
            "{sql}"
        );
    }
    // A date that does not exist is malformed, whatever its digits.
    let malformed = "CAST('2023-02-29 00:00:00.1234567' AS TIMESTAMP)";
    assert_eq!(
        store.refused(&format!("SELECT {malformed} FROM t"), &[]),
        (ErrorCode::TypeMismatch, malformed.into())
    );
    let negated = "SELECT -d FROM t GROUP BY d";
    assert_eq!(store.rows(negated), ["-1.25"]);
    assert_eq!(store.columns(negated), ["column1 DECIMAL(38,2)"]);
    let condition = "SELECT CASE WHEN i THEN 1 END FROM t GROUP BY i";
    assert_eq!(store.refused(condition, &[]).0, ErrorCode::TypeMismatch);
    // Sums are exact before any check, so nothing is rounded first.
    assert_eq!(store.rows("SELECT SUM(d + 0.005) FROM t"), ["1.255"]);
}

#[test]
fn unknown_names_are_refused_with_span() {
    let store = sample("unknown");
    for sql in [
        "SELECT nope FROM usage",
        "SELECT units FROM usage WHERE nope = 1",
        "SELECT COUNT(*) FROM usage GROUP BY nope",
        "SELECT units FROM usage ORDER BY nope",
        "SELECT SUM(nope) FROM usage",
        "SELECT CASE units WHEN nope THEN 1 END FROM usage",
        "SELECT units IN (1, nope) FROM usage",
        "EXPLAIN SELECT nope FROM usage",
        "SELECT u.nope FROM usage u",
    ] {
        assert_eq!(
            store.refused(sql, &[]),
            (ErrorCode::UnknownColumn, "nope".into()),
            "{sql}"
        );
    }
    for (sql, covered) in [
        ("SELECT units FROM nope", "nope"),
        ("SELECT nope.units FROM usage", "nope"),
        ("SELECT usage.units FROM usage u", "usage"),
        ("SELECT nope.class FROM usage GROUP BY class", "nope"),
    ] {
        assert_eq!(
            store.refused(sql, &[]),
            (ErrorCode::UnknownTable, covered.into()),
            "{sql}"
        );
    }
}

#[test]
fn explain_names_each_step() {
    let store = sample("explain");
    let steps = store.rows(
        "EXPLAIN SELECT class AS c, SUM(units) * 2 FROM usage WHERE units > 0 \
         GROUP BY class ORDER BY c DESC NULLS FIRST LIMIT 2 OFFSET 1",
    );
    assert_eq!(
        steps,
        [
            "1|scan|usage",
            "2|filter|(\"units\" > 0)",
            "3|aggregate|GROUP BY #1 = \"class\"; #2 = SUM(\"units\")",
            "4|sort|\"#1\" DESC NULLS FIRST",
            "5|limit|LIMIT 2 OFFSET 1",
            "6|project|\"#1\" AS c, (\"#2\" * 2) AS column2",
        ]
    );
    assert_eq!(
        store.columns("EXPLAIN SELECT * FROM usage"),
        ["step BIGINT", "operator TEXT", "detail TEXT"]
    );
    assert_eq!(
        store.rows("EXPLAIN SELECT * FROM usage"),
        [
            "1|scan|usage",
            "2|project|\"class\" AS class, \"units\" AS units"
        ]
    );
    let steps = store.rows("EXPLAIN SELECT COUNT(*), COUNT(units), MIN(units), MAX(1) FROM usage");
    assert_eq!(
        steps[1],
        "2|aggregate|#1 = COUNT(*); #2 = COUNT(\"units\"); #3 = MIN(\"units\"); #4 = MAX(1)"
    );
    // EXPLAIN reads no row, so a value that would overflow is not met.
    store.rows("EXPLAIN SELECT units * 170141183460469231731687303715884105727 FROM usage");
    assert_eq!(
        store
            .refused("EXPLAIN INSERT INTO usage VALUES ('x', 1)", &[])
            .0,
        ErrorCode::Unsupported
    );
}

#[test]
fn results_are_bounded_before_they_are_held() {
    let text = "x".repeat(1_000_000);
    let insert = |i: u8| format!("INSERT INTO t VALUES ({i}, '{text}')");
    let store = Store::new(
        "bounded",
        &[
            "CREATE TABLE t (i BIGINT, s TEXT)",
            &insert(1),
            &insert(2),
            &insert(3),
        ],
    );
    let wide = vec!["s"; 140].join(", ");
    let limit = |sql: &str| {
        let error = store.try_run(sql, &[]).unwrap_err();
        assert_eq!(
            (error.code, error.detail("limit")),
            (ErrorCode::LimitExceeded, Some("MAX_RESULT_BYTES")),
            "{error}"
        );
    };
    limit(&format!("SELECT {wide} FROM t"));
    limit(&format!("SELECT {wide} FROM t ORDER BY i"));
    // The keys of every group count, though none of them is returned.
    limit(&format!("SELECT COUNT(*) FROM t GROUP BY {wide}, i"));
    // Only the returned rows are built.
    let one = format!("SELECT {wide} FROM t ORDER BY i DESC LIMIT 1");
    assert_eq!(store.try_run(&one, &[]).unwrap().rows.len(), 1);
    // Every group and every held minimum counts.
    let held: Vec<String> = (0..300).map(|_| "MIN(s)".to_owned()).collect();
    limit(&format!("SELECT {} FROM t", held.join(", ")));
    // A sort keeps only the keys that it can still return.
    let first = "SELECT i FROM t ORDER BY CASE WHEN i = 1 THEN s ELSE s END, i LIMIT 1";
    assert_eq!(store.rows(first), ["1"]);
    // Three rows of 100 MB of keys fit only when a dropped entry is released.
    let keys: Vec<String> = (0..100).map(|n| format!("COALESCE(s, 'n{n}')")).collect();
    let sorted = format!("SELECT i FROM t ORDER BY {} LIMIT 1", keys.join(", "));
    assert_eq!(store.rows(&sorted), ["1"]);
    // Small keys, but the states of 4,000 groups do not fit.
    let numbers: Vec<String> = (0..4_000).map(|n| format!("({n})")).collect();
    let insert = format!("INSERT INTO g VALUES {}", numbers.join(", "));
    let store = Store::new("group-states", &["CREATE TABLE g (i BIGINT)", &insert]);
    let counts = vec!["COUNT(*)"; 1_024].join(", ");
    let grouped = format!("SELECT {counts} FROM g GROUP BY i LIMIT 0");
    let error = store.try_run(&grouped, &[]).unwrap_err();
    assert_eq!(error.detail("limit"), Some("MAX_RESULT_BYTES"), "{error}");
}

#[test]
fn nesting_at_the_limit_stays_within_a_small_stack() {
    let store = sample("deep");
    let nested = |open: &str, close: &str, inner: &str, levels: usize| {
        format!(
            "SELECT {}{inner}{} FROM usage",
            open.repeat(levels),
            close.repeat(levels)
        )
    };
    let forms = [
        ("(", ")", "1"),
        ("NOT ", "", "TRUE"),
        ("- ", "", "units"),
        ("CASE WHEN TRUE THEN ", " END", "1"),
        ("CASE ", " WHEN 1 THEN 1 END", "1"),
        ("CAST(", " AS HUGEINT)", "1"),
        ("COALESCE(", ")", "1"),
        ("NULLIF(", ", 2)", "1"),
        ("1 IN (", ")", "1"),
        ("", " IS NULL", "1"),
        ("", " AND TRUE", "TRUE"),
        ("", " OR TRUE", "TRUE"),
        ("", " + 1", "1"),
        ("1 BETWEEN 0 AND (", ")", "1"),
    ];
    for (open, close, inner) in forms {
        for levels in [1, 60, 126, 127, 128, 129, 5_000] {
            // Predicates do not chain.
            if close == " IS NULL" && levels > 1 {
                continue;
            }
            let sql = nested(open, close, inner, levels);
            match store.try_run(&sql, &[]) {
                Ok(rows) => assert!(levels < 128, "{open}{close} {levels}: {rows:?}"),
                Err(error) => {
                    let limit = error.code == ErrorCode::LimitExceeded;
                    // A BOOLEAN or a number in the wrong place is refused too.
                    let typed = error.code == ErrorCode::TypeMismatch;
                    assert!(
                        limit && levels > 40 || typed,
                        "{open}{close} {levels}: {error}"
                    );
                }
            }
        }
    }
    let keys = vec!["units"; 1_025].join(", ");
    for clause in ["ORDER BY", "GROUP BY"] {
        let sql = format!("SELECT units FROM usage {clause} {keys}");
        assert_eq!(store.refused(&sql, &[]).0, ErrorCode::LimitExceeded);
    }
    // A key that is named again adds nothing and copies nothing that is kept.
    let big = vec!["units"; 100].join(" + ");
    let keys = vec!["k"; 1_024].join(", ");
    let sql = format!("SELECT {big} AS k FROM usage ORDER BY {keys} LIMIT 1");
    assert_eq!(store.rows(&sql), ["18000"]);
}

#[test]
fn a_sort_name_is_an_alias_before_a_column() {
    let store = Store::new(
        "sort-names",
        &[
            "CREATE TABLE t (a BIGINT, b BIGINT, column1 BIGINT, column2 BIGINT, class TEXT)",
            "INSERT INTO t VALUES (1, 2, 5, 7, 'x'), (2, 1, 6, 8, 'x'), (3, 3, 7, 9, 'y')",
            // No column here has a name that an unnamed output is given.
            "CREATE TABLE u (a BIGINT)",
        ],
    );
    let cases: &[(&str, &[&str])] = &[
        ("SELECT a AS b, b AS a FROM t ORDER BY a LIMIT 1", &["2|1"]),
        ("SELECT a, b AS a FROM t ORDER BY a LIMIT 1", &["2|1"]),
        (
            "SELECT class AS n, COUNT(*) AS class FROM t GROUP BY class ORDER BY class LIMIT 1",
            &["y|1"],
        ),
        ("SELECT -a AS a FROM t ORDER BY a + 0", &["-1", "-2", "-3"]),
        ("SELECT -a AS a FROM t ORDER BY t.a", &["-1", "-2", "-3"]),
        ("SELECT -a AS a FROM t ORDER BY a", &["-3", "-2", "-1"]),
        // `column2` is a column, not the invented name of `-column1`.
        (
            "SELECT column1, -column1 FROM t ORDER BY column2 LIMIT 1",
            &["5|-5"],
        ),
    ];
    for (sql, expected) in cases {
        assert_eq!(store.rows(sql), *expected, "{sql}");
    }
    for sql in [
        "SELECT a AS k, b AS k FROM t ORDER BY k",
        "SELECT a AS k, a AS k FROM t ORDER BY k",
    ] {
        let wanted = (ErrorCode::InvalidArgument, "k".into());
        assert_eq!(store.refused(sql, &[]), wanted, "{sql}");
    }
    for (sql, name) in [
        ("SELECT SUM(a) FROM t GROUP BY b ORDER BY sum", "sum"),
        ("SELECT COUNT(*) FROM t ORDER BY count", "count"),
        ("SELECT a + 1 FROM u ORDER BY column1", "column1"),
    ] {
        let wanted = (ErrorCode::UnknownColumn, name.into());
        assert_eq!(store.refused(sql, &[]), wanted, "{sql}");
    }
}

#[test]
fn the_group_of_a_parameter_alone_types_it() {
    let store = Store::new(
        "groups",
        &[
            "CREATE TABLE t (si SMALLINT, i BIGINT, d DECIMAL(10,2), s TEXT)",
            "INSERT INTO t VALUES (CAST(1 AS SMALLINT), 1, 1.50, 'a'), (NULL, 2, 2.00, 'b')",
        ],
    );
    let (big, huge) = (Value::BigInt, Value::HugeInt(1 << 70));
    let tenths = |unscaled| Value::Decimal { unscaled, scale: 1 };
    let cases: &[(&str, &[Value], &[&str])] = &[
        (
            "SELECT - ? FROM t LIMIT 1",
            std::slice::from_ref(&huge),
            &["-1180591620717411303424"],
        ),
        (
            "SELECT SUM(?) FROM t",
            std::slice::from_ref(&huge),
            &["2361183241434822606848"],
        ),
        (
            "SELECT ? IN (1, 1.5) FROM t LIMIT 1",
            &[tenths(15)],
            &["true"],
        ),
        (
            "SELECT ? IN (1.5, 1) FROM t LIMIT 1",
            &[tenths(15)],
            &["true"],
        ),
        (
            "SELECT ? BETWEEN 1 AND 2.5 FROM t LIMIT 1",
            &[tenths(25)],
            &["true"],
        ),
        (
            "SELECT COALESCE(si, ?) FROM t ORDER BY i",
            &[big(100_000)],
            &["1", "100000"],
        ),
        (
            "SELECT COALESCE(?, si) FROM t LIMIT 1",
            &[big(100_000)],
            &["100000"],
        ),
        (
            "SELECT CASE ? WHEN 1 THEN 'one' WHEN 1.5 THEN 'more' END FROM t LIMIT 1",
            &[tenths(15)],
            &["more"],
        ),
        (
            "SELECT CASE ? WHEN 1.5 THEN 'more' WHEN 1 THEN 'one' END FROM t LIMIT 1",
            &[tenths(15)],
            &["more"],
        ),
        (
            "SELECT ? = - ? FROM t LIMIT 1",
            &[big(1), big(-1)],
            &["true"],
        ),
        (
            "SELECT - ? = ? FROM t LIMIT 1",
            &[big(1), big(-1)],
            &["true"],
        ),
        (
            "SELECT i + ? + ? FROM t ORDER BY i",
            &[big(10), big(20)],
            &["31", "32"],
        ),
        // Untyped forms take the type of their place.
        (
            "SELECT COALESCE(s, NULLIF(NULL, 1)) FROM t ORDER BY i",
            &[],
            &["a", "b"],
        ),
        (
            "SELECT s = NULLIF(NULL, 1), i = NULLIF(NULL, 'a') FROM t LIMIT 1",
            &[],
            &["NULL|NULL"],
        ),
        (
            "SELECT i = COALESCE(NULL) FROM t GROUP BY COALESCE(NULL), i LIMIT 1",
            &[],
            &["NULL"],
        ),
        (
            "SELECT i + COALESCE(NULL) FROM t GROUP BY COALESCE(NULL), i",
            &[],
            &["NULL", "NULL"],
        ),
        (
            "SELECT -COALESCE(NULL) FROM t GROUP BY COALESCE(NULL)",
            &[],
            &["NULL"],
        ),
    ];
    for (sql, params, expected) in cases {
        assert_eq!(store.with(sql, params), *expected, "{sql}");
    }
    assert_eq!(
        store.columns(
            "SELECT -NULL * d, COALESCE(NULLIF(NULL, i), NULL), COALESCE(si, NULLIF(NULL, 1)), \
             NULLIF(NULL, 1) FROM t"
        ),
        [
            "column1 DECIMAL(38,2)",
            "column2 TEXT",
            "column3 SMALLINT",
            "column4 BIGINT"
        ]
    );
    for sql in [
        "SELECT i = COALESCE(?, NULL) FROM t",
        "SELECT COALESCE(?, NULL) = i FROM t",
        "SELECT i = CASE WHEN TRUE THEN ? END FROM t",
        "SELECT i = NULLIF(NULL, ?) FROM t",
        "SELECT -COALESCE(?, NULL) FROM t",
        "SELECT SUM(COALESCE(?, NULL)) FROM t",
        "SELECT CAST(COALESCE(?, NULL) AS BIGINT) FROM t",
        "SELECT i FROM t WHERE COALESCE(?, NULL)",
        "SELECT ? + ? + i FROM t",
    ] {
        let params = vec![big(1); sql.matches('?').count()];
        let wanted = (ErrorCode::Unsupported, "?".into());
        assert_eq!(store.refused(sql, &params), wanted, "{sql}");
    }
    let mixed = "SELECT CASE NULL WHEN 1 THEN 1 WHEN 'a' THEN 2 END FROM t";
    assert_eq!(store.refused(mixed, &[]).0, ErrorCode::TypeMismatch);
    for (sql, written) in [
        ("SELECT i <> s FROM t", "BIGINT <> TEXT"),
        ("SELECT i IN (s) FROM t", "BIGINT IN TEXT"),
        ("SELECT i BETWEEN 1 AND s FROM t", "BIGINT BETWEEN TEXT"),
        ("SELECT NULLIF(i, s) FROM t", "BIGINT NULLIF TEXT"),
    ] {
        let message = store.try_run(sql, &[]).unwrap_err().to_string();
        assert!(message.contains(written), "{sql}: {message}");
    }
}

#[test]
fn a_near_miss_of_a_group_key_is_refused() {
    let store = sample("near");
    for (output, key) in [
        ("units + 1", "units - 1"),
        ("units < 1", "units <= 1"),
        ("units IS NOT NULL", "units IS NULL"),
        ("units IS NULL", "units IS NOT NULL"),
        ("CAST(units AS BIGINT)", "CAST(units AS HUGEINT)"),
    ] {
        let sql = format!("SELECT {output} FROM usage GROUP BY {key}");
        let wanted = (ErrorCode::InvalidArgument, "units".into());
        assert_eq!(store.refused(&sql, &[]), wanted, "{sql}");
        store.rows(&format!("SELECT {key} FROM usage GROUP BY {key}"));
    }
}

#[test]
fn integer_widths_that_meet_are_one_group() {
    let store = Store::new(
        "widths",
        &[
            "CREATE TABLE w (si SMALLINT, bi BIGINT)",
            "INSERT INTO w VALUES (CAST(1 AS SMALLINT), NULL), (NULL, 1)",
        ],
    );
    for key in [
        "CASE WHEN si IS NULL THEN bi ELSE si END",
        "COALESCE(si, bi)",
    ] {
        let sql = format!("SELECT {key}, COUNT(*) FROM w GROUP BY {key}");
        assert_eq!(store.rows(&sql), ["1|2"], "{sql}");
    }
}

#[test]
fn text_at_the_edge_of_a_type_is_read_or_refused() {
    let store = sample("text");
    let cast = |text: &str, to: &str| {
        format!("SELECT CAST('{text}' AS {to}) FROM usage WHERE class = 'L'")
    };
    let lowest = i128::MIN.to_string();
    let read = store.rows(&cast(&lowest, "HUGEINT"));
    assert_eq!(read, std::slice::from_ref(&lowest));
    for (text, to, code) in [
        (
            "-170141183460469231731687303715884105729",
            "HUGEINT",
            ErrorCode::ArithmeticOverflow,
        ),
        ("2024-01-01 24:00:00", "TIMESTAMP", ErrorCode::TypeMismatch),
        ("2024-01-01 00:60:00", "TIMESTAMP", ErrorCode::TypeMismatch),
        ("2024-01-01 00:00:60", "TIMESTAMP", ErrorCode::TypeMismatch),
        (
            "0000-01-01 00:00:00",
            "TIMESTAMP",
            ErrorCode::ArithmeticOverflow,
        ),
        ("1.", "DECIMAL(4,2)", ErrorCode::TypeMismatch),
        ("TRUE", "BOOLEAN", ErrorCode::TypeMismatch),
    ] {
        let sql = cast(text, to);
        assert_eq!(store.refused(&sql, &[]).0, code, "{sql}");
    }
}

#[test]
fn the_edges_of_a_window_a_plan_and_a_refusal() {
    let store = sample("window");
    let past = "18446744073709551616";
    let all = format!("SELECT class FROM usage ORDER BY class LIMIT {past}");
    assert_eq!(store.rows(&all), ["H", "L", "M"]);
    assert!(
        store
            .rows(&format!("SELECT class FROM usage OFFSET {past}"))
            .is_empty()
    );
    assert_eq!(
        store.rows("EXPLAIN SELECT class FROM usage ORDER BY class ASC")[1],
        "2|sort|\"class\" ASC NULLS LAST"
    );
    // Refused while its argument is read, and when its total is taken.
    for second in [
        "SUM(units * 170141183460469231731687303715884105727)",
        "SUM(COALESCE(170141183460469231731687303715884105727, units))",
    ] {
        let sql = format!("SELECT SUM(units), {second} FROM usage");
        let wanted = (ErrorCode::ArithmeticOverflow, second.to_owned());
        assert_eq!(store.refused(&sql, &[]), wanted);
    }
    let tiny = "0.000000000000000000000000000000000000001";
    let sql = format!("SELECT {tiny} FROM usage");
    let wanted = (ErrorCode::Unsupported, tiny.to_owned());
    assert_eq!(store.refused(&sql, &[]), wanted);
}

#[test]
fn copied_case_operand_is_named_by_the_literal_limit() {
    let store = Store::new("operand", &["CREATE TABLE t (a BIGINT)"]);
    let operand = format!("'{}'", "x".repeat(limits::MAX_STATEMENT_BYTES * 3 / 4));
    let sql = format!("SELECT CASE {operand} WHEN 'y' THEN 1 WHEN 'z' THEN 2 END FROM t");
    let error = store.try_run(&sql, &[]).unwrap_err();
    assert_eq!(
        error.detail("limit"),
        Some("MAX_STATEMENT_BYTES"),
        "{error}"
    );
    let span = error.span.unwrap();
    assert_eq!(&sql[span.start as usize..span.end as usize], operand);
}
