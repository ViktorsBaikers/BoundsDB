use std::fmt;

use crate::{FieldId, Revision, TransactionId};

macro_rules! codes {
    ($($(#[$doc:meta])* $code:ident = $name:literal, $exit:literal, $action:expr;)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[non_exhaustive]
        /// Why something failed. [`Error::action`] gives the recovery of each.
        pub enum ErrorCode {
            $($(#[$doc])* $code),*
        }

        impl ErrorCode {
            /// Every code.
            pub const ALL: &'static [ErrorCode] = &[$(Self::$code),*];

            /// The name in output and documentation, such as `SYNTAX_ERROR`.
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$code => $name),* }
            }

            /// The exit status of the tool: 2 for a refused request, 5 for a failure of the
            /// database or the system.
            pub fn exit(self) -> u8 {
                match self { $(Self::$code => $exit),* }
            }

            fn action(self) -> &'static str {
                match self { $(Self::$code => $action),* }
            }
        }
    };
}

const REOPEN: &str = "Drop this handle, reopen the database, look up the transaction identity, then retry under the same identity.";

codes! {
    /// The text is not a statement; correct it at the span.
    SyntaxError = "SYNTAX_ERROR", 2, "Correct the statement at the named position; if nothing is mistyped there, this form is not supported, and `boundsdb help sql` lists those that are.";
    /// SQL that BoundsDB does not have, or a text value that a CAST would have to round.
    Unsupported = "UNSUPPORTED", 2, "Rewrite it within the supported subset, which `boundsdb help sql` lists, or, when the message is about a value, use another type or filter the value out.";
    /// A limit of [`limits`](crate::limits), named in the `limit` detail, was passed.
    LimitExceeded = "LIMIT_EXCEEDED", 2, "Split or shorten the input.";
    /// A value or call that is not accepted as it stands.
    InvalidArgument = "INVALID_ARGUMENT", 2, "Correct what the message names, then run again only what was not reported as committed.";
    /// No table has this name.
    UnknownTable = "UNKNOWN_TABLE", 2, "Use the name of an existing table, or create it first.";
    /// The table has no column of this name.
    UnknownColumn = "UNKNOWN_COLUMN", 2, "Use a column name that the table has.";
    /// The name is in use already.
    DuplicateName = "DUPLICATE_NAME", 2, "Choose a name that is not in use.";
    /// A key or CHECK uses the column that would be dropped.
    DependentObject = "DEPENDENT_OBJECT", 2, "Keep the column, or make the table again without the key or CHECK that uses it, because only DROP TABLE removes those.";
    /// A value has another type than its place takes.
    TypeMismatch = "TYPE_MISMATCH", 2, "Supply a value of the declared type, or filter out the row whose stored value a CAST refuses.";
    /// A row breaks NOT NULL, a key or a CHECK; nothing of the statement is kept.
    ConstraintViolation = "CONSTRAINT_VIOLATION", 2, "Correct the named row and submit the whole statement again.";
    /// A number left the range of its type.
    ArithmeticOverflow = "ARITHMETIC_OVERFLOW", 2, "Use smaller values or a wider result type.";
    /// A prepared statement no longer fits the tables; prepare it again.
    SchemaChanged = "SCHEMA_CHANGED", 2, "Prepare the statement again.";
    /// BEGIN inside a transaction, or COMMIT or ROLLBACK outside one.
    TxnState = "TXN_STATE", 2, "Use BEGIN outside a transaction, and COMMIT or ROLLBACK inside one.";
    /// An earlier statement of the transaction failed; roll it back.
    TxnAborted = "TXN_ABORTED", 2, "Run ROLLBACK, then start the transaction again.";
    /// This identity is committed already, so do not retry it.
    DuplicateTransaction = "DUPLICATE_TRANSACTION", 2, "A transaction with this identity is stored at the named revision, so do not retry it, and use a new identity for different rows.";
    /// Init needs an absent or empty directory.
    NotEmpty = "NOT_EMPTY", 2, "Use a path that does not exist yet, or run `boundsdb doctor` on this one when an earlier init of it did not finish, and never empty a directory to use it again.";
    /// The path holds no database.
    NotADatabase = "NOT_A_DATABASE", 2, "Check the path, or run `boundsdb init` on a path that does not exist yet.";
    /// Another handle holds the database; close it and try again.
    DbBusy = "DB_BUSY", 5, "Close the other process that holds the database, then follow the message if it names a step, and otherwise try again.";
    /// Another transaction committed first; begin again.
    SerializationConflict = "SERIALIZATION_CONFLICT", 5, "Begin again on the new revision.";
    /// The commit may or may not have taken place; reopen and look up its identity.
    CommitUnknown = "COMMIT_UNKNOWN", 5, REOPEN;
    /// This handle takes no more writes; reopen and look up the identity.
    ReadOnly = "READ_ONLY", 5, REOPEN;
    /// The system refused a file operation or an output.
    IoError = "IO_ERROR", 5, "Fix the cause, then follow the message if it names a step, and otherwise run again only what was not reported as committed.";
    /// The stored files are damaged; keep them and restore a copy.
    Corrupt = "CORRUPT", 5, "Keep the files as they are and restore a copy.";
    /// The files have a format that this build does not read.
    UnsupportedFormat = "UNSUPPORTED_FORMAT", 5, "Use a build that supports the found format.";
    /// A write in a session that reads an old snapshot.
    HistoricalSession = "HISTORICAL_SESSION", 2, "Run ROLLBACK, then write in an ordinary transaction.";
    /// The revision was removed, or a running compaction is removing it.
    SnapshotExpired = "SNAPSHOT_EXPIRED", 2, "Choose a revision that SHOW SNAPSHOTS lists.";
    /// The session was withdrawn.
    AccessWithdrawn = "ACCESS_WITHDRAWN", 2, "Ask the owner of the store for a new session.";
    /// No index, view, pin, preview, grant or snapshot of that identity exists.
    UnknownObject = "UNKNOWN_OBJECT", 2, "List that kind with its command; for a grant, register it; for a preview, make a new one with `retention preview`, or run `compact` without one to finish an interrupted run; this upgrades a 1.0 store to format 1.1.";
    /// The pin was cancelled or passed its expiry.
    PinExpired = "PIN_EXPIRED", 5, "Begin again on a retained snapshot.";
    /// The copy and the log cannot be shown to end at the acknowledged frontier.
    RepairRefused = "REPAIR_REFUSED", 5, "PATH is unchanged; follow the step that the message names.";
}

/// Where in the input an error is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    /// The offset of the first byte, from zero.
    pub start: u64,
    /// The offset of the byte after the last one.
    pub end: u64,
    /// The line of the first byte, from 1.
    pub line: u64,
    /// The column of the first byte on its line, from 1, in bytes.
    pub column: u64,
}

/// Why a request failed. Whether a commit took place after `COMMIT_UNKNOWN` or `IO_ERROR`
/// is answered by looking its identity up.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Error {
    /// The kind of failure.
    pub code: ErrorCode,
    /// What happened, for a person; match on `code`, not on this text.
    pub message: String,
    /// The part of the input that is at fault, when one is.
    pub span: Option<Span>,
    /// The row of an `INSERT` or a load that is at fault, from 1.
    pub row: Option<u64>,
    /// Names that the message speaks of, such as `table`, `columns`, `constraint` and `limit`.
    pub details: Vec<(&'static str, String)>,
    /// The transaction to look up, when its outcome matters.
    pub transaction: Option<TransactionId>,
    /// The revision that committed the transaction, when it is known to be committed. After
    /// `SERIALIZATION_CONFLICT` it is the revision that the other session committed, and the
    /// named transaction was not committed.
    pub revision: Option<Revision>,
    /// For the facade, which names it in the `columns` detail.
    #[doc(hidden)]
    pub unnamed_column: Option<ColumnAt>,
}

/// The column that an error is about, where only the catalog can name it.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnAt {
    /// Its place in the table, from zero.
    Position(usize),
    /// Its ID, the operand of a failed `CAST`.
    Field(FieldId),
}

impl Error {
    /// An error with a code and a message and nothing else.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Error {
        Error {
            code,
            message: message.into(),
            span: None,
            row: None,
            details: Vec::new(),
            transaction: None,
            revision: None,
            unnamed_column: None,
        }
    }

    /// Adds a detail.
    pub fn with(mut self, key: &'static str, value: impl ToString) -> Error {
        self.details.push((key, value.to_string()));
        self
    }

    /// The value of the first detail of this name.
    pub fn detail(&self, key: &str) -> Option<&str> {
        let found = self.details.iter().find(|(name, _)| *name == key);
        found.map(|(_, value)| value.as_str())
    }

    /// The next step for the user. The `limit` detail of `LIMIT_EXCEEDED`, the `cause`
    /// of `CORRUPT` and `REPAIR_REFUSED`, and the `operation` of a failed write without a
    /// transaction identity select it.
    pub fn action(&self) -> &str {
        let detail = |key| self.detail(key).unwrap_or("");
        let chosen = match self.code {
            ErrorCode::LimitExceeded => limit_action(detail("limit")),
            ErrorCode::Corrupt => corrupt_action(detail("cause")),
            ErrorCode::RepairRefused => repair_action(detail("cause")),
            ErrorCode::CommitUnknown | ErrorCode::ReadOnly | ErrorCode::IoError => {
                operation_action(detail("operation"), detail("cause"))
            }
            _ => None,
        };
        chosen.unwrap_or_else(|| self.code.action())
    }
}

macro_rules! upgrades {
    ($text:literal) => {
        concat!($text, "; this upgrades a 1.0 store to format 1.1.")
    };
}

fn limit_action(limit: &str) -> Option<&'static str> {
    Some(match limit {
        "MAX_LOG_SINCE_CHECKPOINT" => upgrades!(
            "Wait for a running compaction, or run `boundsdb checkpoint PATH` or call \
             `Database::checkpoint`, then run again only what was not reported as committed"
        ),
        "MAX_HELD_BYTES" => upgrades!(
            "Wait for a running compaction, or run `boundsdb checkpoint PATH` or call \
             `Database::checkpoint`; when one transaction alone reports this, load in smaller \
             ones, and when a checkpoint does not help, drop a table, an index or a view"
        ),
        "MAX_CATALOG_BYTES" | "MAX_CATALOG_CHANGES" => upgrades!(
            "Set a retention limit with `boundsdb retention set PATH`, then preview and compact"
        ),
        "MAX_STORE_BYTES" => upgrades!(
            "Load less or run `boundsdb compact PATH`; when the next commit still reports this, \
             delete rows or drop a table and run `compact` again, or use a new store"
        ),
        "MAX_WORK_BYTES" => "Narrow the statement with WHERE.",
        "MAX_PINS" => {
            "Drop a session or reader of this process or call `Database::cancel_pin`; only for a \
             held pin, while no process has the store open, run `boundsdb pins PATH --cancel ID`."
        }
        "MAX_FILES" => upgrades!(
            "Run `boundsdb compact PATH`, and when the next commit still reports this, drop an \
             index or a table"
        ),
        "MAX_INDEXES" => "Drop an index of the table, then try again.",
        "MAX_VIEWS" => "Drop a view, then try again.",
        "MAX_DEPENDENCIES" => "Use a range dependency in place of many keys.",
        "MAX_GRANTS" | "MAX_GRANT_BYTES" => {
            "Use a new store, because this one still answers for its grants."
        }
        "MAX_SOURCES" => "Reuse the name of a stored source position.",
        "MAX_COMMITS" => {
            "Use a new store, because this one stays readable but accepts no more commits."
        }
        "MAX_TABLES" => "Drop a table or use a new store.",
        "MAX_RESULT_BYTES" => "Narrow the result with WHERE, fewer columns, or LIMIT and OFFSET.",
        _ => return None,
    })
}

fn corrupt_action(cause: &str) -> Option<&'static str> {
    Some(match cause {
        "store" => upgrades!(
            "Keep the files and run `boundsdb repair PATH --from BACKUP --to NEW`, which writes \
             NEW in format 1.1, or restore a copy when no backup exists; when PATH is itself a \
             backup, keep it and make a new one of the source with `backup` instead"
        ),
        "compaction" => upgrades!(
            "Nothing was published and no commit is lost: reopen, run `boundsdb check PATH`, and \
             when it is ok run `boundsdb compact PATH` again"
        ),
        "copy" => "The damaged store is unchanged; run `repair` again with another backup.",
        "destination" => "Choose another destination.",
        _ => return None,
    })
}

macro_rules! refused {
    ($text:literal) => {
        concat!(
            $text,
            "; PATH is unchanged, and a file copy of a backup can also be opened, as a store \
             that lacks the later commits."
        )
    };
}

fn repair_action(cause: &str) -> Option<&'static str> {
    Some(match cause {
        "gap" => refused!(
            "Supply a backup at or after revision `missing_to`, which only a backup that the \
             store did not record can hold when that is the named frontier revision"
        ),
        "frontier" => refused!("No backup can be joined to what is left of this store"),
        "ahead" | "diverged" => refused!("Supply a backup that nobody has written to"),
        "uncertain" => refused!(
            "Supply an unwritten backup that holds the named revision, which only a backup that \
             the store did not record can do"
        ),
        _ => return None,
    })
}

fn operation_action(operation: &str, cause: &str) -> Option<&'static str> {
    Some(match operation {
        "pin" => upgrades!(
            "Reopen the database, look in `pins`, and try again only when the pin is not listed, \
             because each try of `pins --open` opens a new one"
        ),
        "cancel_pin" => {
            "Reopen the database, and cancel again only when `pins` still lists the pin."
        }
        "retention" | "preview" | "checkpoint" => {
            upgrades!("Reopen the database, then run it again, which is safe")
        }
        "compact" => upgrades!(
            "Reopen the database, then run it again, which is safe; run `compact` without a \
             preview when the preview is used"
        ),
        "grant" => "Reopen the database, then run it again, which is safe.",
        "backup" if cause == "unrecorded" => {
            "DEST is a complete copy that the source did not record."
        }
        "backup" | "repair" if cause == "unfinished" => {
            "The destination is unusable and the source holds the same facts: keep every older \
             backup, fix the cause and run it again with a destination path that does not exist \
             yet."
        }
        _ => return None,
    })
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn codes_are_unique_and_have_exit() {
        let expected = [
            ("SYNTAX_ERROR", 2),
            ("UNSUPPORTED", 2),
            ("LIMIT_EXCEEDED", 2),
            ("INVALID_ARGUMENT", 2),
            ("UNKNOWN_TABLE", 2),
            ("UNKNOWN_COLUMN", 2),
            ("DUPLICATE_NAME", 2),
            ("DEPENDENT_OBJECT", 2),
            ("TYPE_MISMATCH", 2),
            ("CONSTRAINT_VIOLATION", 2),
            ("ARITHMETIC_OVERFLOW", 2),
            ("SCHEMA_CHANGED", 2),
            ("TXN_STATE", 2),
            ("TXN_ABORTED", 2),
            ("DUPLICATE_TRANSACTION", 2),
            ("NOT_EMPTY", 2),
            ("NOT_A_DATABASE", 2),
            ("DB_BUSY", 5),
            ("SERIALIZATION_CONFLICT", 5),
            ("COMMIT_UNKNOWN", 5),
            ("READ_ONLY", 5),
            ("IO_ERROR", 5),
            ("CORRUPT", 5),
            ("UNSUPPORTED_FORMAT", 5),
            ("HISTORICAL_SESSION", 2),
            ("SNAPSHOT_EXPIRED", 2),
            ("ACCESS_WITHDRAWN", 2),
            ("UNKNOWN_OBJECT", 2),
            ("PIN_EXPIRED", 5),
            ("REPAIR_REFUSED", 5),
        ];
        let found: Vec<_> = ErrorCode::ALL
            .iter()
            .map(|code| (code.as_str(), code.exit()))
            .collect();
        assert_eq!(found, expected);
        let names: HashSet<_> = found.iter().map(|(name, _)| name).collect();
        assert_eq!(names.len(), expected.len());
        for &code in ErrorCode::ALL {
            let action = Error::new(code, "").action().to_owned();
            assert!(action.len() > 20 && action.ends_with('.'), "{action}");
        }
        let required = [
            (ErrorCode::NotEmpty, "Use a path that does not exist yet"),
            (
                ErrorCode::NotEmpty,
                "run `boundsdb doctor` on this one when an earlier init of it did not finish, \
                 and never empty a directory",
            ),
            (
                ErrorCode::NotADatabase,
                "Check the path, or run `boundsdb init` on a path that does not exist yet",
            ),
            (
                ErrorCode::DbBusy,
                "Close the other process that holds the database, then follow the message if it \
                 names a step, and otherwise try again",
            ),
            (
                ErrorCode::IoError,
                "Fix the cause, then follow the message if it names a step, and otherwise run \
                 again only what was not reported as committed",
            ),
            (
                ErrorCode::InvalidArgument,
                "Correct what the message names, then run again only what was not reported as \
                 committed",
            ),
            (
                ErrorCode::Corrupt,
                "Keep the files as they are and restore a copy",
            ),
            (
                ErrorCode::CommitUnknown,
                "Drop this handle, reopen the database, look up the transaction identity, then \
                 retry under the same identity",
            ),
            (
                ErrorCode::ReadOnly,
                "Drop this handle, reopen the database, look up the transaction identity, then \
                 retry under the same identity",
            ),
            (
                ErrorCode::DuplicateTransaction,
                "A transaction with this identity is stored at the named revision, so do not \
                 retry it, and use a new identity for different rows",
            ),
        ];
        let action = Error::new(ErrorCode::Unsupported, "").action().to_owned();
        assert!(action.contains("`boundsdb help sql`"), "{action}");
        let value =
            "or, when the message is about a value, use another type or filter the value out.";
        assert!(action.ends_with(value), "{action}");
        let listed = "`boundsdb help sql` lists those that are";
        assert!(
            Error::new(ErrorCode::SyntaxError, "")
                .action()
                .contains(listed)
        );
        for (code, keyword) in required {
            let error = Error::new(code, "");
            assert!(error.action().contains(keyword), "{keyword}");
        }

        let limits = [
            (
                "MAX_LOG_SINCE_CHECKPOINT",
                "`boundsdb checkpoint PATH` or call `Database::checkpoint`, then run again only \
                 what was not reported as committed",
            ),
            (
                "MAX_STORE_BYTES",
                "Load less or run `boundsdb compact PATH`",
            ),
            ("MAX_HELD_BYTES", "load in smaller ones"),
            ("MAX_CATALOG_BYTES", "Set a retention limit"),
            (
                "MAX_COMMITS",
                "Use a new store, because this one stays readable but accepts no more",
            ),
            ("MAX_TABLES", "Drop a table or use a new store"),
            (
                "MAX_RESULT_BYTES",
                "WHERE, fewer columns, or LIMIT and OFFSET",
            ),
            ("MAX_STATEMENT_BYTES", "Split or shorten"),
        ];
        for (limit, keyword) in limits {
            let error = Error::new(ErrorCode::LimitExceeded, "").with("limit", limit);
            assert!(error.action().contains(keyword), "{limit}");
        }
    }

    #[test]
    fn actions_fit_their_cause() {
        let upgrade = "this upgrades a 1.0 store to format 1.1";
        let upgrading = [
            "boundsdb checkpoint",
            "boundsdb compact",
            "retention set",
            "retention preview",
            "pins --open",
            "`backup`",
        ];
        // The code, the detail that selects the text, and words of that text alone.
        let rows: &[(ErrorCode, &str, &str, &str)] = &[
            (ErrorCode::HistoricalSession, "", "", "Run ROLLBACK"),
            (ErrorCode::SnapshotExpired, "", "", "SHOW SNAPSHOTS lists"),
            (ErrorCode::AccessWithdrawn, "", "", "for a new session"),
            (ErrorCode::UnknownObject, "", "", "for a grant, register it"),
            (ErrorCode::PinExpired, "", "", "Begin again"),
            (
                ErrorCode::LimitExceeded,
                "limit",
                "MAX_LOG_SINCE_CHECKPOINT",
                "run `boundsdb checkpoint PATH`",
            ),
            (
                ErrorCode::LimitExceeded,
                "limit",
                "MAX_HELD_BYTES",
                "load in smaller ones",
            ),
            (
                ErrorCode::LimitExceeded,
                "limit",
                "MAX_CATALOG_BYTES",
                "retention limit",
            ),
            (
                ErrorCode::LimitExceeded,
                "limit",
                "MAX_STORE_BYTES",
                "Load less",
            ),
            (
                ErrorCode::LimitExceeded,
                "limit",
                "MAX_WORK_BYTES",
                "with WHERE",
            ),
            (ErrorCode::LimitExceeded, "limit", "MAX_PINS", "cancel_pin"),
            (
                ErrorCode::LimitExceeded,
                "limit",
                "MAX_FILES",
                "drop an index or a table",
            ),
            (
                ErrorCode::LimitExceeded,
                "limit",
                "MAX_INDEXES",
                "Drop an index of the table",
            ),
            (
                ErrorCode::LimitExceeded,
                "limit",
                "MAX_VIEWS",
                "Drop a view",
            ),
            (
                ErrorCode::LimitExceeded,
                "limit",
                "MAX_DEPENDENCIES",
                "range dependency",
            ),
            (
                ErrorCode::LimitExceeded,
                "limit",
                "MAX_GRANTS",
                "answers for its grants",
            ),
            (
                ErrorCode::LimitExceeded,
                "limit",
                "MAX_SOURCES",
                "Reuse the name",
            ),
            (ErrorCode::Corrupt, "cause", "store", "boundsdb repair PATH"),
            (
                ErrorCode::Corrupt,
                "cause",
                "compaction",
                "Nothing was published",
            ),
            (ErrorCode::Corrupt, "cause", "copy", "with another backup"),
            (
                ErrorCode::Corrupt,
                "cause",
                "destination",
                "another destination",
            ),
            (ErrorCode::IoError, "operation", "pin", "pins --open"),
            (
                ErrorCode::IoError,
                "operation",
                "cancel_pin",
                "cancel again",
            ),
            (
                ErrorCode::ReadOnly,
                "operation",
                "retention",
                "run it again, which is safe",
            ),
            (
                ErrorCode::CommitUnknown,
                "operation",
                "compact",
                "run `compact` without a preview",
            ),
            (
                ErrorCode::IoError,
                "operation",
                "grant",
                "run it again, which is safe",
            ),
            (ErrorCode::RepairRefused, "cause", "gap", "`missing_to`"),
            (
                ErrorCode::RepairRefused,
                "cause",
                "frontier",
                "No backup can be joined",
            ),
            (
                ErrorCode::RepairRefused,
                "cause",
                "diverged",
                "nobody has written to",
            ),
            (
                ErrorCode::RepairRefused,
                "cause",
                "uncertain",
                "Supply an unwritten backup",
            ),
        ];
        let mut found = HashSet::new();
        for &(code, key, value, words) in rows {
            let mut error = Error::new(code, "");
            if !key.is_empty() {
                error = error.with(key, value);
                assert_ne!(error.action(), code.action(), "{value}");
            }
            let action = error.action().to_owned();
            assert!(action.contains(words), "{value}: {action}");
            if upgrading.iter().any(|command| action.contains(command)) {
                assert!(action.contains(upgrade), "{action}");
            }
            assert!(found.insert(action.clone()), "{action}");
        }
        for (cause, keyword) in [
            ("unfinished", "does not exist yet"),
            ("unrecorded", "complete copy"),
        ] {
            let error = Error::new(ErrorCode::IoError, "").with("operation", "backup");
            assert!(error.with("cause", cause).action().contains(keyword));
        }
    }
}
