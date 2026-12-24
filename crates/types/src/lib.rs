//! The values, identities, errors and limits that the crates of BoundsDB share.

#![deny(missing_docs)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

#[doc(hidden)]
pub mod assign;
#[doc(hidden)]
pub mod digest;
/// Errors and where in the input they are.
pub mod error;
#[doc(hidden)]
pub mod expr;
/// Grants, their dependencies and the fences that withdraw them.
pub mod grant;
/// Identities and revision numbers.
pub mod id;
/// The fixed limits. What passes one is refused as `LIMIT_EXCEEDED`, with its name in the
/// `limit` detail.
pub mod limits;
/// Column types and values.
pub mod value;
#[doc(hidden)]
pub mod wide;

#[doc(hidden)]
pub use assign::assign;
pub use digest::{Digest, Sha256, sha256};
pub use error::{ColumnAt, Error, ErrorCode, Span};
pub use expr::{AggregateFunction, BinaryOp, Expr, ExprKind, UnaryOp};
pub use grant::{Dependency, Fence, FenceReason, Grant, GrantId, GrantStatus, Outbox, OutboxEntry};
pub use id::{
    ConstraintId, DatabaseId, FieldId, PinId, PreviewId, Revision, RowId, TableId, TransactionId,
};
pub use value::{Column, DataType, Reader, Row, Value};
pub use wide::Wide;

/// `LIMIT_EXCEEDED` for the named constant of `limits`.
pub fn limit_exceeded(name: &'static str, max: impl std::fmt::Display) -> Error {
    let message = format!("the input passes {name}, which is {max}");
    Error::new(ErrorCode::LimitExceeded, message).with("limit", name)
}

/// One end of a range of values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bound {
    /// The value at the end.
    pub value: Value,
    /// Whether the value itself is inside.
    pub inclusive: bool,
}

/// The range that one field of a candidate row has to be in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldBound {
    /// The column.
    pub field: FieldId,
    /// The lowest value, if there is one.
    pub low: Option<Bound>,
    /// The highest value, if there is one.
    pub high: Option<Bound>,
}

/// What a scan may skip: every bound holds together. Empty means every row group.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanBounds {
    /// The bounds, joined by AND.
    pub bounds: Vec<FieldBound>,
    /// Another operand of the AND follows, so a NULL in a bounded field stays a candidate.
    pub operand_follows: bool,
}

/// What a scan of data files reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanGroups {
    /// Row groups that are read.
    pub candidates: u64,
    /// Row groups of the table.
    pub total: u64,
    /// The indexes whose runs the scan uses.
    pub index_runs: Vec<u32>,
}

/// Which old revisions a compaction may remove: those outside every limit that is set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Retention {
    /// The newest transaction revisions to keep.
    pub revisions: Option<u64>,
    /// How long to keep a revision.
    pub age: Option<std::time::Duration>,
}

impl Retention {
    /// A policy; a limit that is `None` is not set.
    pub fn new(revisions: Option<u64>, age: Option<std::time::Duration>) -> Retention {
        Retention { revisions, age }
    }
}
