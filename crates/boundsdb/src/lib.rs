//! An embeddable database whose every commit publishes one revision.
//!
//! A process that writes past its file size limit is killed by `SIGXFSZ` unless
//! it ignores that signal. A host that sets such a limit should ignore it, so
//! that the write fails with an error instead.

#![deny(missing_docs)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod catalog;
mod compare;
mod database;
mod load;
mod prepared;
mod session;

#[doc(hidden)]
pub use boundsdb_store::doctor_step;
pub use boundsdb_store::{Health, Notice, NoticeKind};
#[cfg(feature = "fault-injection")]
pub use boundsdb_store::{StoreLimits, Vfs, VfsFile};
pub use boundsdb_syntax::{Piece, Splitter};
pub use boundsdb_types::{
    Column, DataType, DatabaseId, Error, ErrorCode, FieldId, Revision, Span, TableId,
    TransactionId, Value, limits,
};
pub use catalog::{CatalogView, ColumnView, KeyView, TableView};
pub use compare::{Comparison, ComparisonResult};
pub use database::Database;
pub use prepared::{Prepared, StatementKind};
pub use session::{Outcome, Rows, Session};
