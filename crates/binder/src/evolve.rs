//! `DEFAULT`, `ADD COLUMN` and `ALTER COLUMN`, which are not supported yet.

use boundsdb_catalog::{Catalog, Change};
use boundsdb_syntax::ast::{ColumnAction, ColumnDef, Expr, Name};
use boundsdb_types::{DataType, Error, Value};

use crate::unsupported;

/// The stored value of a `DEFAULT` of a column of this type.
pub(crate) fn default_value(source: &Expr, _data_type: DataType) -> Result<Value, Error> {
    Err(unsupported("DEFAULT", source.span))
}

pub(crate) fn add_column(
    _table: &Name,
    column: &ColumnDef,
    _catalog: &Catalog,
) -> Result<Change, Error> {
    Err(unsupported("ADD COLUMN", column.name.span))
}

pub(crate) fn alter_column(
    _table: &Name,
    column: &Name,
    _action: &ColumnAction,
    _catalog: &Catalog,
) -> Result<Change, Error> {
    Err(unsupported("ALTER COLUMN", column.span))
}
