use std::ffi::OsString;
use std::fmt::Write;

use boundsdb::{Error, ErrorCode, limits};

const CHARGE: &str = "
MAX_STORE_BYTES counts what the catalog and the live rows cost in memory, not what they take on
disk:
- 32 bytes for each value, NULL included, plus 32 and the length for a TEXT or BYTES value that
  is not empty;
- for each block of rows (those of one INSERT, 65536 to a block at most) 320 bytes plus 16 for
  each of its columns;
- 256 bytes for each table, column, key, key column and CHECK, 128 for each expression node, and
  the length of each name and of each TEXT or BYTES literal;
- for each entry of a key index 64 bytes plus the charge of its values. A key value with a NULL
  has no entry and no charge.
DROP TABLE frees all of the charge of the table. DROP COLUMN frees only what the catalog held for
the column, because the rows keep its values. A change of the catalog is refused only when it
raises the charge above the limit.
The limit is on what the newest revision keeps, not on the peak of the process. Measured at the
limit, an open needs up to about 1.35 times as much memory. A write that drops a table and loads
another at least once in one transaction needs up to about 3.1 times, and the open that replays
it about 3.0 times, so leave room for more than that.";

const INDEX: &str = "boundsdb help TOPIC, where TOPIC is one of:
  commands  what each command takes
  sql       the supported statements and expressions
  types     the column types
  errors    every error code, its exit code and its action
  recovery  what to do after a failed commit or init
  json      the output lines
  limits    the fixed limits";

const COMMANDS: &str =
    "boundsdb init PATH                  create a database in an absent or empty directory
boundsdb sql PATH [-c SQL]          run statements from -c or standard input
boundsdb compare PATH --table T --baseline EXPR --candidate EXPR [--where EXPR]
                                    total two rules over the rows that --where picks
boundsdb catalog PATH               list the tables
boundsdb doctor PATH [--transaction ID]
                                    check a database, and look a transaction up
boundsdb help [TOPIC]
boundsdb --version

An example, which makes the database `shop` in the current directory:
  boundsdb init shop
  boundsdb sql shop -c \"CREATE TABLE usage (class TEXT PRIMARY KEY, units BIGINT NOT NULL)\"
  boundsdb sql shop -c \"BEGIN; INSERT INTO usage (class, units) VALUES ('L', 1); ROLLBACK\"
  boundsdb sql shop -c \"BEGIN; INSERT INTO usage (class, units) VALUES ('L', 220), ('M', 600), ('H', 180); COMMIT\"
  boundsdb sql shop -c \"SELECT class, units FROM usage ORDER BY class\"
  boundsdb sql shop -c \"SELECT SUM(2 * units) AS baseline, SUM(CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units) AS candidate FROM usage\"
  boundsdb compare shop --table usage --baseline \"2 * units\" --candidate \"CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units\"";

const SQL: &str = "Statements end with `;`, which the last one may leave out. A write outside BEGIN
commits on success.
CREATE TABLE name (column type [[NOT] NULL] [PRIMARY KEY] [UNIQUE] [CHECK (rule)], ...,
  PRIMARY KEY (columns), UNIQUE (columns), CHECK (rule))
ALTER TABLE name RENAME TO name
ALTER TABLE name RENAME COLUMN column TO name
ALTER TABLE name DROP COLUMN column     (not a column of a key or CHECK, nor the last one)
DROP TABLE name
SHOW TABLES
DESCRIBE name
INSERT INTO name [(columns)] VALUES (values), ...
BEGIN [TRANSACTION]
BEGIN TRANSACTION ID '32 hex digits'
COMMIT [TRANSACTION]
ROLLBACK [TRANSACTION]
SELECT [ALL] items FROM name [[AS] alias] [WHERE condition] [GROUP BY expressions]
  [ORDER BY expression [ASC|DESC] [NULLS FIRST|LAST], ...] [LIMIT n] [OFFSET n]
EXPLAIN SELECT ...
An item is `*` or an expression, with an optional [AS] name.
Expressions: literals, columns, also as table.column, parentheses, + - *, - before a value,
= <> != < <= > >=, AND, OR, NOT, [NOT] IN (values), [NOT] BETWEEN low AND high, IS [NOT] NULL,
CASE, CAST(value AS type), COALESCE, NULLIF, and in a SELECT also COUNT(*), COUNT, SUM, MIN and
MAX.
In table.column, table is the alias of FROM when there is one.
A rule (a CHECK, --baseline, --candidate or --where) is one expression without aggregates.
INSERT converts a number to the type of its column only when nothing is lost; any other value
must have the type of its column.
After a refused statement inside BEGIN, run ROLLBACK and begin again.
In a terminal session, do so also after any refused statement that contains the letters BEGIN, in
upper or lower case.
A name in double quotes is taken as written and may be a reserved word; write \"\" for a quote
inside it.
A statement may hold `--` and `/* */` comments.
Unquoted names fold to lower case. NULL sorts last unless NULLS FIRST. Anything else is refused.";

const TYPES: &str = "BOOLEAN, SMALLINT, INTEGER, BIGINT, HUGEINT, DECIMAL(p,s) with p up to 38,
TEXT, BYTES, DATE, TIMESTAMP. DECIMAL(p) has scale 0.
Literals are written TRUE, FALSE, 12, -1.50, 'text' with '' for a quote, X'07ff' and NULL, and
dates as CAST('2024-01-31' AS DATE) and CAST('2024-01-31 12:00:00' AS TIMESTAMP).
Integer results are HUGEINT. Decimal results are DECIMAL(38,s). Overflow is an error.";

const RECOVERY: &str =
    "Every `begin` line names the transaction identity before anything is written.
After COMMIT_UNKNOWN, IO_ERROR or a lost connection, look the identity up:
  boundsdb doctor PATH --transaction ID
If it is not committed, run the same statements again under the same identity. With the database
of `boundsdb help commands` and the identity 00000000000000000000000000000001:
  boundsdb doctor shop --transaction 00000000000000000000000000000001
  boundsdb sql shop -c \"BEGIN TRANSACTION ID '00000000000000000000000000000001'; INSERT INTO usage (class, units) VALUES ('X', 5); COMMIT\"
A committed identity is refused as DUPLICATE_TRANSACTION and adds nothing.
Before you paste a retry into a session, finish any `--` or `/*` comment typed before it: a BEGIN
that a comment swallows does not run, so the statements after it would commit on their own and
could add their rows twice.
Every open needs a little free space, also below a file-size limit. When the disk is full, free
space or raise the limit and run the command again; nothing committed is lost.
If an init failed, run it on a path that does not exist yet.";

const JSON: &str = "Standard output carries one JSON object per line, with a `schema` field:
boundsdb.init/1, boundsdb.sql/1, boundsdb.compare/1, boundsdb.catalog/1, boundsdb.doctor/1.
Standard error carries boundsdb.error/1 and boundsdb.notice/1.
Exact values, identities and counts are strings. NULL is null and BOOLEAN is true or false.";

fn errors() -> String {
    let lines = ErrorCode::ALL.iter().map(|&code| {
        let action = Error::new(code, "").action().to_owned();
        format!("{} (exit {}): {action}", code.as_str(), code.exit())
    });
    lines.collect::<Vec<_>>().join("\n")
}

fn limits_text() -> String {
    macro_rules! table {
        ($($name:ident),*) => {{
            let mut text = String::new();
            $(let _ = writeln!(text, "{} = {}", stringify!($name), limits::$name);)*
            text.push_str(CHARGE);
            text
        }};
    }
    table!(
        MAX_STATEMENT_BYTES,
        MAX_TOKENS,
        MAX_EXPR_DEPTH,
        MAX_EXPR_NODES,
        MAX_IDENTIFIER_BYTES,
        MAX_PARAMETERS,
        MAX_TABLES,
        MAX_COLUMNS,
        MAX_SELECT_ITEMS,
        MAX_KEYS,
        MAX_CHECKS,
        MAX_KEY_COLUMNS,
        MAX_VALUE_BYTES,
        MAX_ROW_BYTES,
        MAX_TRANSACTION_BYTES,
        MAX_OPS,
        MAX_LOG_SINCE_CHECKPOINT,
        MAX_STORE_BYTES,
        MAX_RESULT_BYTES,
        MAX_COMMITS
    )
}

pub fn run(topic: Option<&OsString>) -> Result<(), Error> {
    let Some(topic) = topic else {
        return crate::emit(INDEX);
    };
    match topic.to_str() {
        Some("commands") => crate::emit(COMMANDS),
        Some("sql") => crate::emit(SQL),
        Some("types") => crate::emit(TYPES),
        Some("errors") => crate::emit(errors()),
        Some("recovery") => crate::emit(RECOVERY),
        Some("json") => crate::emit(JSON),
        Some("limits") => crate::emit(limits_text()),
        _ => Err(Error::new(
            ErrorCode::InvalidArgument,
            "unknown topic; run `boundsdb help` for the list",
        )),
    }
}
