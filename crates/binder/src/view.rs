//! `CREATE VIEW` and `DROP VIEW`, which are not supported yet.

use boundsdb_catalog::{Catalog, Change};
use boundsdb_syntax::ast::{Name, Select};
use boundsdb_types::Error;

use crate::plan::QueryPlan;
use crate::unsupported;

/// A query over a view; there is none until `CREATE VIEW` can make one.
pub(crate) fn bind_select(query: &Select, _catalog: &Catalog) -> Result<QueryPlan, Error> {
    Err(unsupported("a query over a view", query.from.span))
}

pub(crate) fn create_view(
    name: &Name,
    _query: &Select,
    _text: &str,
    _catalog: &Catalog,
) -> Result<Change, Error> {
    Err(unsupported("CREATE VIEW", name.span))
}

pub(crate) fn drop_view(name: &Name, _catalog: &Catalog) -> Result<Change, Error> {
    Err(unsupported("DROP VIEW", name.span))
}
