//! The writes that change current rows.

use boundsdb_store::Staged;
use boundsdb_types::{Error, RowId, TableId, Value};

use crate::constraint::{self, RowCheck};

/// Stages the new images, each of which must pass the CHECKs of the table.
pub(crate) fn update(
    staged: &mut Staged,
    table: TableId,
    rows: Vec<(RowId, Vec<Value>)>,
    check: &dyn RowCheck,
) -> Result<u64, Error> {
    let found = staged.root().catalog().table(table).cloned();
    staged.update(table, rows, &mut |row| match &found {
        Some(table) => constraint::hold(table, check, row),
        None => Ok(()),
    })
}
