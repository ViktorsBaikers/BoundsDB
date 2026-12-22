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
The limit is on what the newest revision keeps. An open needs up to about 1.35 times as much
memory, and a write that puts many keys between stored ones up to about 2.1 times, so leave room
for more than twice MAX_STORE_BYTES.";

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
boundsdb catalog PATH               list the tables
boundsdb doctor PATH [--transaction ID]
boundsdb help [TOPIC]
boundsdb --version";

const SQL: &str = "Statements end with `;`. A write outside BEGIN commits on success.
CREATE TABLE name (column type [NOT NULL] [PRIMARY KEY] [UNIQUE] [CHECK (rule)], ...,
  PRIMARY KEY (columns), UNIQUE (columns), CHECK (rule))
INSERT INTO name [(columns)] VALUES (values), ...
BEGIN [TRANSACTION]; COMMIT; ROLLBACK
SELECT items FROM name [WHERE condition] [ORDER BY column [ASC|DESC]]
Expressions: literals, columns, + - *, = <> < <= > >=, CASE, SUM, COUNT(*).
Unquoted names fold to lower case. NULL sorts last. Anything else is refused as UNSUPPORTED.";

const TYPES: &str = "BOOLEAN, SMALLINT, INTEGER, BIGINT, HUGEINT, DECIMAL(p,s) with p up to 38,
TEXT, BYTES, DATE, TIMESTAMP.
Integer results are HUGEINT. Decimal results are DECIMAL(38,s). Overflow is an error.";

const RECOVERY: &str =
    "Every `begin` line names the transaction identity before anything is written.
After COMMIT_UNKNOWN, IO_ERROR or a lost connection, look the identity up:
  boundsdb doctor PATH --transaction ID
If it is not committed, run the same statements again under the same identity:
  boundsdb sql PATH -c \"BEGIN TRANSACTION ID 'ID'; ...; COMMIT;\"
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
