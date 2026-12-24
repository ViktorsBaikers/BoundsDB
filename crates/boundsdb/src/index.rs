//! What a new index asks of the stored and staged rows.

use boundsdb_catalog::Change;
use boundsdb_txn::Transaction;
use boundsdb_types::Error;

/// Passes every change: the binder makes no index yet.
pub(crate) fn check(_transaction: &Transaction, _change: &Change) -> Result<(), Error> {
    Ok(())
}
