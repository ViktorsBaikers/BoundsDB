//! Which grants a commit withdraws.

use boundsdb_types::{Error, FenceReason, GrantId};
use boundsdb_wal::Op;

use crate::Root;

/// The current grants that `ops` affect, ascending, with the reason of each. `before`
/// holds the images of the changed rows from before the commit.
pub(crate) fn affected(_before: &Root, _ops: &[Op]) -> Result<Vec<(GrantId, FenceReason)>, Error> {
    Ok(Vec::new())
}
