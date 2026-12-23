//! An embeddable database whose every commit publishes one revision.
//!
//! A process that writes past its file size limit is killed by `SIGXFSZ` unless
//! it ignores that signal. A host that sets such a limit should ignore it, so
//! that the write fails with an error instead.
//!
//! # Example
//!
//! Load a table under an identity that was recorded first, compare two rules,
//! and after reopening look the identity up, which is how a host learns whether
//! a commit that was not answered took place.
//!
//! ```
//! use boundsdb::{Comparison, Database, ErrorCode, Value};
//!
//! # fn main() -> Result<(), boundsdb::Error> {
//! let name = format!("boundsdb-example-{}", std::process::id());
//! let path = std::env::temp_dir().join(name);
//! let database = Database::init(&path)?;
//! let mut session = database.session();
//! session.execute("CREATE TABLE usage (units BIGINT NOT NULL)", &[])?;
//! // Record it before any write.
//! let id = session.next_transaction_id();
//! session.begin(Some(id))?;
//! let mut rows = [220, 600].into_iter().map(|u| vec![Value::BigInt(u)]);
//! session.load("usage", &["units"], &mut rows)?;
//! let revision = session.commit()?;
//! let result = database.compare(&Comparison {
//!     table: "usage",
//!     baseline: "units",
//!     candidate: "units * 2",
//!     filter: None,
//! })?;
//! assert_eq!(result.difference, Value::HugeInt(820));
//! drop(session);
//! database.close()?;
//!
//! // Recovery: a revision means the load is stored. `None` means it is not,
//! // and it can be run again under the same identity.
//! let database = Database::open(&path)?;
//! assert_eq!(database.transaction_status(id)?, Some(revision));
//! let again = database.session().begin(Some(id));
//! assert_eq!(again.map_err(|e| e.code), Err(ErrorCode::DuplicateTransaction));
//! database.close()?;
//! std::fs::remove_dir_all(&path).expect("remove the example database");
//! # Ok(())
//! # }
//! ```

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
    Column, ConstraintId, DataType, DatabaseId, Error, ErrorCode, FieldId, Revision, Span, TableId,
    TransactionId, Value, limits,
};
pub use catalog::{CatalogView, CheckView, ColumnView, KeyView, TableView};
pub use compare::{Comparison, ComparisonResult};
pub use database::Database;
pub use prepared::{Prepared, StatementKind};
pub use session::{Outcome, Rows, Session};
