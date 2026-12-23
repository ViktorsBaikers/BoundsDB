use std::fmt;

use crate::{Revision, TransactionId};

macro_rules! codes {
    ($($code:ident = $name:literal, $exit:literal, $action:expr;)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[non_exhaustive]
        pub enum ErrorCode {
            $($code),*
        }

        impl ErrorCode {
            pub const ALL: &'static [ErrorCode] = &[$(Self::$code),*];

            pub fn as_str(self) -> &'static str {
                match self { $(Self::$code => $name),* }
            }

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
    SyntaxError = "SYNTAX_ERROR", 2, "Correct the statement at the named position; if nothing is mistyped there, this form is not supported, and `boundsdb help sql` lists those that are.";
    Unsupported = "UNSUPPORTED", 2, "Rewrite it within the supported subset.";
    LimitExceeded = "LIMIT_EXCEEDED", 2, "Split or shorten the input.";
    InvalidArgument = "INVALID_ARGUMENT", 2, "Correct the named argument and run it again.";
    UnknownTable = "UNKNOWN_TABLE", 2, "Use the name of an existing table, or create it first.";
    UnknownColumn = "UNKNOWN_COLUMN", 2, "Use a column name that the table has.";
    DuplicateName = "DUPLICATE_NAME", 2, "Choose a name that is not in use.";
    DependentObject = "DEPENDENT_OBJECT", 2, "Keep the column, or make the table again without the key or CHECK that uses it, because only DROP TABLE removes those.";
    TypeMismatch = "TYPE_MISMATCH", 2, "Supply a value of the declared type.";
    ConstraintViolation = "CONSTRAINT_VIOLATION", 2, "Correct the named row and submit the whole statement again.";
    ArithmeticOverflow = "ARITHMETIC_OVERFLOW", 2, "Use smaller values or a wider result type.";
    SchemaChanged = "SCHEMA_CHANGED", 2, "Prepare the statement again.";
    TxnState = "TXN_STATE", 2, "Use BEGIN outside a transaction, and COMMIT or ROLLBACK inside one.";
    TxnAborted = "TXN_ABORTED", 2, "Run ROLLBACK, then start the transaction again.";
    DuplicateTransaction = "DUPLICATE_TRANSACTION", 2, "A transaction with this identity is stored at the named revision, so do not retry it, and use a new identity for different rows.";
    NotEmpty = "NOT_EMPTY", 2, "Use a path that does not exist yet, or run `boundsdb doctor` on this one when an earlier init of it did not finish, and never empty a directory to use it again.";
    NotADatabase = "NOT_A_DATABASE", 2, "Check the path, or run `boundsdb init` on a path that does not exist yet.";
    DbBusy = "DB_BUSY", 5, "Close the other process that holds the database, then follow the message if it names a step, and otherwise try again.";
    SerializationConflict = "SERIALIZATION_CONFLICT", 5, "Begin again on the new revision.";
    CommitUnknown = "COMMIT_UNKNOWN", 5, REOPEN;
    ReadOnly = "READ_ONLY", 5, REOPEN;
    IoError = "IO_ERROR", 5, "Fix the cause, then follow the message if it names a step, and otherwise run the command again.";
    Corrupt = "CORRUPT", 5, "Keep the files as they are and restore a copy.";
    UnsupportedFormat = "UNSUPPORTED_FORMAT", 5, "Use a build that supports the found format.";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: u64,
    pub end: u64,
    pub line: u64,
    pub column: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
    pub span: Option<Span>,
    pub row: Option<u64>,
    pub details: Vec<(&'static str, String)>,
    pub transaction: Option<TransactionId>,
    pub revision: Option<Revision>,
}

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Error {
        Error {
            code,
            message: message.into(),
            span: None,
            row: None,
            details: Vec::new(),
            transaction: None,
            revision: None,
        }
    }

    pub fn with(mut self, key: &'static str, value: impl ToString) -> Error {
        self.details.push((key, value.to_string()));
        self
    }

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
                "Run `boundsdb sql PATH -c \"\"` or call `Database::checkpoint`, then retry."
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
                 the command again",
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
                "`boundsdb sql PATH -c \"\"` or call `Database::checkpoint`",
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
