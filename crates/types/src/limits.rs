/// Bytes of one statement or rule; split a longer one.
pub const MAX_STATEMENT_BYTES: usize = 1_048_576;
/// Tokens of one statement or rule; split a longer one.
pub const MAX_TOKENS: usize = 262_144;
/// Levels of nesting of one expression; flatten a deeper one.
pub const MAX_EXPR_DEPTH: usize = 128;
/// Operators and operands of one expression; shorten a larger one.
pub const MAX_EXPR_NODES: usize = 4_096;
/// Bytes of one name; use a shorter one.
pub const MAX_IDENTIFIER_BYTES: usize = 128;
/// `?` marks of one statement; split a statement with more.
pub const MAX_PARAMETERS: usize = 65_535;
/// Tables of one database; drop one or use a new store.
pub const MAX_TABLES: usize = 4_096;
/// Columns of one table; use a second table for more.
pub const MAX_COLUMNS: usize = 1_024;
/// Columns of one result, `*` counting each column; select fewer.
pub const MAX_SELECT_ITEMS: usize = 1_024;
/// `PRIMARY KEY` and `UNIQUE` constraints of one table; keep fewer keys.
pub const MAX_KEYS: usize = 64;
/// `CHECK` constraints of one table; join several with `AND`.
pub const MAX_CHECKS: usize = 64;
/// Columns of one key; make the key from fewer.
pub const MAX_KEY_COLUMNS: usize = 16;
/// Bytes of one `TEXT` or `BYTES` value; store it in parts.
pub const MAX_VALUE_BYTES: usize = 1_048_576;
/// Bytes of one row as stored; move large values to another table.
pub const MAX_ROW_BYTES: usize = 4_194_304;
/// Bytes that one commit writes to the log; commit in smaller parts.
pub const MAX_TRANSACTION_BYTES: usize = 67_108_864;
/// Operations, schema changes and blocks of rows, of one commit; commit in smaller parts.
pub const MAX_OPS: usize = 65_536;
/// Bytes of log after the newest checkpoint; make a checkpoint, then retry.
pub const MAX_LOG_SINCE_CHECKPOINT: u64 = 268_435_456;
/// Bytes of memory that the catalog and the live rows are charged; load less or drop a table.
pub const MAX_STORE_BYTES: u64 = 1_073_741_824;
/// Bytes of memory that one query holds for its result; narrow it.
pub const MAX_RESULT_BYTES: usize = 268_435_456;
/// Commits of one store in its life; then it is readable only, so use a new store.
pub const MAX_COMMITS: u64 = 4_194_304;
