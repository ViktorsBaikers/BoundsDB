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
pub use id::{ConstraintId, DatabaseId, FieldId, Revision, RowId, TableId, TransactionId};
pub use value::{Column, DataType, Reader, Row, Value};
pub use wide::Wide;

/// `LIMIT_EXCEEDED` for the named constant of `limits`.
pub fn limit_exceeded(name: &'static str, max: impl std::fmt::Display) -> Error {
    let message = format!("the input passes {name}, which is {max}");
    Error::new(ErrorCode::LimitExceeded, message).with("limit", name)
}
