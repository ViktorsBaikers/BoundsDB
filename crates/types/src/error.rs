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

    /// The next step for the user. For `LIMIT_EXCEEDED` the `limit` detail, a
    /// constant name from `limits`, selects it.
    pub fn action(&self) -> &str {
        if self.code != ErrorCode::LimitExceeded {
            return self.code.action();
        }
        match self.detail("limit") {
            Some("MAX_LOG_SINCE_CHECKPOINT") => {
                "Run `boundsdb sql PATH -c \"\"` or call `Database::checkpoint`, then run again only \
                 what was not reported as committed."
            }
            Some("MAX_STORE_BYTES") => "Load less, drop a table or use a new store.",
            Some("MAX_COMMITS") => {
                "Use a new store, because this one stays readable but accepts no more commits."
            }
            Some("MAX_TABLES") => "Drop a table or use a new store.",
            Some("MAX_RESULT_BYTES") => {
                "Narrow the result with WHERE, fewer columns, or LIMIT and OFFSET."
            }
            _ => self.code.action(),
        }
    }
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
                "`boundsdb sql PATH -c \"\"` or call `Database::checkpoint`, then run again only \
                 what was not reported as committed",
            ),
            (
                "MAX_STORE_BYTES",
                "Load less, drop a table or use a new store",
            ),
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
}
