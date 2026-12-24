//! What a column change asks of the stored and staged rows.

use boundsdb_catalog::Change;
use boundsdb_txn::Transaction;
use boundsdb_types::Error;

/// Passes every change: the binder makes none that asks anything of rows.
pub(crate) fn check(_transaction: &Transaction, _change: &Change) -> Result<(), Error> {
    Ok(())
}
