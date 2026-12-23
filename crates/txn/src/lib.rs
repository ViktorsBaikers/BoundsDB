//! A transaction: its pinned snapshot, staged changes, constraints and commit.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod constraint;

use boundsdb_catalog::Change;
use boundsdb_store::{Root, Staged, Store};
use boundsdb_types::{Error, ErrorCode, Revision, TableId, TransactionId, Value};
pub use constraint::RowCheck;

/// The changes of one statement or load.
pub enum Write<'a> {
    Change(Change),
    /// One assigned value for every column of the table, in column order.
    Rows {
        table: TableId,
        rows: &'a mut dyn Iterator<Item = Result<Vec<Value>, Error>>,
    },
}

pub struct Transaction {
    id: TransactionId,
    staged: Staged,
    /// The catalog version of the pinned snapshot.
    version: u64,
    failed: bool,
}

fn aborted() -> Error {
    let message = "an earlier statement of this transaction failed";
    Error::new(ErrorCode::TxnAborted, message)
}

impl Transaction {
    /// Pins the newest revision. An identity that is committed already is refused.
    pub fn begin(store: &Store, id: TransactionId) -> Result<Transaction, Error> {
        if let Some(revision) = store.committed(id) {
            let message = format!("the identity {id} is committed at revision {revision}");
            let mut error = Error::new(ErrorCode::DuplicateTransaction, message);
            error.transaction = Some(id);
            error.revision = Some(revision);
            return Err(error);
        }
        let root = store.root();
        Ok(Transaction {
            id,
            staged: Staged::new(&root),
            version: root.catalog().version(),
            failed: false,
        })
    }

    pub fn id(&self) -> TransactionId {
        self.id
    }

    /// The pinned revision.
    pub fn base(&self) -> Revision {
        self.staged.base()
    }

    /// The pinned state with the staged changes.
    pub fn root(&self) -> &Root {
        self.staged.root()
    }

    pub fn has_writes(&self) -> bool {
        !self.staged.is_empty()
    }

    pub fn changed_catalog(&self) -> bool {
        self.root().catalog().version() != self.version
    }

    pub fn failed(&self) -> bool {
        self.failed
    }

    /// After this only a rollback is left.
    pub fn fail(&mut self) {
        self.failed = true;
    }

    /// Stages one statement or load whole, or none of it, and returns the count
    /// of its rows. A refusal fails the transaction.
    pub fn stage(&mut self, write: Write<'_>, check: &dyn RowCheck) -> Result<u64, Error> {
        if self.failed {
            return Err(aborted());
        }
        // Stays set when the rows' source panics, so that nothing else commits.
        self.failed = true;
        let staged = match write {
            Write::Change(change) => self.staged.change(change).map(|()| 0),
            Write::Rows { table, rows } => {
                let found = self.staged.root().catalog().table(table).cloned();
                self.staged.insert(table, rows, &mut |row| match &found {
                    Some(table) => constraint::hold(table, check, row),
                    None => Ok(()),
                })
            }
        };
        self.failed = staged.is_err();
        staged
    }

    pub fn commit(self, store: &Store) -> Result<Revision, Error> {
        if self.failed {
            return Err(aborted());
        }
        store.commit(self.id, self.staged)
    }
}
