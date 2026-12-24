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
/// Encoded bytes of the live rows in files; a refusal threshold, not a tested capacity.
pub const MAX_STORE_BYTES: u64 = 1_099_511_627_776;
/// Bytes of memory that the catalog and the rows that no data file holds are charged.
pub const MAX_HELD_BYTES: u64 = 1_073_741_824;
/// Bytes of memory that one query holds for its result; narrow it.
pub const MAX_RESULT_BYTES: usize = 268_435_456;
/// Commits of one store in its life; a refusal threshold, not a tested capacity.
pub const MAX_COMMITS: u64 = 4_294_967_296;
/// Bytes of log after a checkpoint at which a commit first runs one.
pub const CHECKPOINT_AFTER_BYTES: u64 = 134_217_728;
/// Held charge without the catalog at which a commit first runs a checkpoint.
pub const CHECKPOINT_AFTER_CHARGE: u64 = 268_435_456;
/// Bytes of the sort and group state of one statement.
pub const MAX_WORK_BYTES: u64 = 1_073_741_824;
/// Bytes charged for what the catalog changes after the oldest kept catalog create or name.
pub const MAX_CATALOG_BYTES: u64 = 268_435_456;
/// Catalog changes after the oldest kept catalog.
pub const MAX_CATALOG_CHANGES: u64 = 65_536;
/// Files that the newest manifest names.
pub const MAX_FILES: u64 = 1_048_576;
/// Indexes of one table.
pub const MAX_INDEXES: usize = 64;
/// Views of one database.
pub const MAX_VIEWS: usize = 4_096;
/// Pins of sessions, readers, backups and held pins.
pub const MAX_PINS: usize = 1_024;
/// The default lifetime of a pin, in seconds.
pub const PIN_SECONDS: u64 = 86_400;
/// The longest lifetime of a pin, in seconds.
pub const MAX_PIN_SECONDS: u64 = 31_536_000;
/// Dependencies of one grant.
pub const MAX_DEPENDENCIES: usize = 4_096;
/// Bytes of all grants as encoded.
pub const MAX_GRANT_BYTES: u64 = 268_435_456;
/// Grants of one database.
pub const MAX_GRANTS: usize = 1_048_576;
/// Bytes of the body of one commit frame of format 1.1.
pub const MAX_FRAME_BYTES: usize = 134_217_728;
/// Named source positions.
pub const MAX_SOURCES: usize = 4_096;
/// Bytes of one source position.
pub const MAX_SOURCE_BYTES: usize = 1_024;
/// Data file handles that a store keeps open.
pub const MAX_OPEN_FILES: usize = 128;
/// Data files above which `check` advises a compaction.
pub const FILES_NOTICE: u64 = 1_024;
