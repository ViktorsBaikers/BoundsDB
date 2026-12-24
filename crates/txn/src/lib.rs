//! A transaction: its pinned snapshot, staged changes, constraints and commit.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod change;
pub mod constraint;
pub mod upsert;

use boundsdb_catalog::Change;
use boundsdb_store::{Root, Staged, Store, duplicate_transaction};
use boundsdb_types::{Error, ErrorCode, Revision, RowId, TableId, TransactionId, Value};
pub use constraint::RowCheck;

/// The changes of one statement or load.
pub enum Write<'a> {
    Change(Change),
    /// One assigned value for every column of the table, in column order.
    Rows {
        table: TableId,
        rows: &'a mut dyn Iterator<Item = Result<Vec<Value>, Error>>,
    },
    /// The new images of current rows, ascending by row, one value for every column.
    Update {
        table: TableId,
        rows: Vec<(RowId, Vec<Value>)>,
    },
    /// Current rows to remove, ascending.
    Delete {
        table: TableId,
        rows: Vec<RowId>,
    },
}

pub struct Transaction {
    id: TransactionId,
    staged: Staged,
    /// The catalog version of the pinned snapshot.
    version: u64,
    failed: bool,
}

/// What a statement of a failed transaction is answered.
pub fn aborted() -> Error {
    let message = "an earlier statement of this transaction failed";
    Error::new(ErrorCode::TxnAborted, message)
}

impl Transaction {
    /// Pins the newest revision. An identity that is committed already is refused.
    pub fn begin(store: &Store, id: TransactionId) -> Result<Transaction, Error> {
        if let Some(revision) = store.committed(id) {
            return Err(duplicate_transaction(id, revision));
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

    /// Before the first write stages a row: the store makes room, and the transaction
    /// pins what that left when no commit came between.
    pub fn make_room(&mut self, store: &Store) -> Result<(), Error> {
        if self.has_writes() {
            return Ok(());
        }
        store.make_room()?;
        let root = store.root();
        if root.revision() == self.base() {
            self.staged = Staged::new(&root);
        }
        Ok(())
    }

    /// Stages the position of a source, which the commit stores with its rows.
    pub fn set_source(&mut self, name: &str, position: &[u8]) -> Result<(), Error> {
        if self.failed {
            return Err(aborted());
        }
        let staged = self.staged.set_source(name, position);
        self.failed = staged.is_err();
        staged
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
            Write::Update { table, rows } => change::update(&mut self.staged, table, rows, check),
            Write::Delete { table, rows } => self.staged.delete(table, &rows),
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
