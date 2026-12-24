//! `CREATE INDEX` and `DROP INDEX`, which are not supported yet.

use boundsdb_catalog::{Catalog, Change};
use boundsdb_syntax::ast::Name;
use boundsdb_types::Error;

use crate::unsupported;

pub(crate) fn create_index(
    _unique: bool,
    name: &Name,
    _table: &Name,
    _columns: &[Name],
    _catalog: &Catalog,
) -> Result<Change, Error> {
    Err(unsupported("CREATE INDEX", name.span))
}

pub(crate) fn drop_index(name: &Name, _catalog: &Catalog) -> Result<Change, Error> {
    Err(unsupported("DROP INDEX", name.span))
}
