//! Which row groups and index runs a filtered scan has to read.

use boundsdb_catalog::{Index, Table};
use boundsdb_types::{ScanBounds, ScanGroups, Value};

use crate::plan::QueryPlan;

/// The bounds of the scan of `plan` with these parameter values. Every group is read.
pub fn path(_plan: &QueryPlan, _params: &[Value]) -> ScanBounds {
    ScanBounds::default()
}

/// The access path as `EXPLAIN` shows it; there is none to show.
pub fn describe(
    _bounds: &ScanBounds,
    _table: &Table,
    _indexes: &[Index],
    _groups: Option<&ScanGroups>,
) -> Option<String> {
    None
}
