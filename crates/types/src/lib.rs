#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod assign;
pub mod digest;
pub mod error;
pub mod expr;
pub mod id;
pub mod limits;
pub mod value;
pub mod wide;

pub use assign::assign;
pub use digest::{Digest, Sha256, sha256};
pub use error::{Error, ErrorCode, Span};
pub use expr::{AggregateFunction, BinaryOp, Expr, ExprKind, UnaryOp};
pub use id::{ConstraintId, DatabaseId, FieldId, Revision, RowId, TableId, TransactionId};
pub use value::{Column, DataType, Reader, Row, Value};
pub use wide::Wide;

/// `LIMIT_EXCEEDED` for the named constant of `limits`.
pub fn limit_exceeded(name: &'static str, max: impl std::fmt::Display) -> Error {
    let message = format!("the input passes {name}, which is {max}");
    Error::new(ErrorCode::LimitExceeded, message).with("limit", name)
}
