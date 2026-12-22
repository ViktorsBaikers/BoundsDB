use boundsdb_store::Root;
use boundsdb_types::{Column, DataType, Error, ErrorCode, FieldId, Revision, TableId, Value};

use crate::Database;

/// The tables of one revision.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CatalogView {
    /// The revision that was read.
    pub revision: Revision,
    /// How many catalog changes made this catalog.
    pub catalog_version: u64,
    /// In order of their IDs.
    pub tables: Vec<TableView>,
}

/// One table.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TableView {
    /// Stable across renames, and never used again.
    pub id: TableId,
    /// The current name.
    pub name: String,
    /// The committed row count.
    pub rows: u64,
    /// In declared order.
    pub columns: Vec<ColumnView>,
    /// Primary and unique keys.
    pub keys: Vec<KeyView>,
    /// Each CHECK as SQL text with quoted names.
    pub checks: Vec<String>,
}

/// One column.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ColumnView {
    /// Stable across renames, and never used again in its table.
    pub id: FieldId,
    /// The current name.
    pub name: String,
    /// The declared type.
    pub data_type: DataType,
    /// Whether `NULL` is allowed.
    pub nullable: bool,
}

/// One primary or unique key.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeyView {
    /// `primary` or `unique`.
    pub kind: &'static str,
    /// Column names in declared order.
    pub columns: Vec<String>,
}

fn view(root: &Root) -> CatalogView {
    let catalog = root.catalog();
    let tables = catalog.tables().map(|table| {
        let name = |field| {
            let column = table.column_by_id(field);
            column.map_or_else(String::new, |column| column.name.clone())
        };
        let columns = table.columns.iter().map(|column| ColumnView {
            id: column.id,
            name: column.name.clone(),
            data_type: column.data_type,
            nullable: column.nullable,
        });
        let keys = table.keys.iter().map(|key| KeyView {
            kind: if key.primary { "primary" } else { "unique" },
            columns: key.fields.iter().map(|&field| name(field)).collect(),
        });
        let checks = table.checks.iter().map(|check| {
            let mut text = String::new();
            check.expr.render(&mut text, &name);
            text
        });
        TableView {
            id: table.id,
            name: table.name.clone(),
            rows: root.row_count(table.id),
            columns: columns.collect(),
            keys: keys.collect(),
            checks: checks.collect(),
        }
    });
    CatalogView {
        revision: root.revision(),
        catalog_version: catalog.version(),
        tables: tables.collect(),
    }
}

impl Database {
    /// The committed tables.
    pub fn catalog(&self) -> CatalogView {
        view(&self.store.root())
    }
}

/// The rows of `SHOW TABLES`.
pub(crate) fn show_tables(_root: &Root) -> Result<(Vec<Column>, Vec<Vec<Value>>), Error> {
    let message = "SHOW TABLES is not supported";
    Err(Error::new(ErrorCode::Unsupported, message))
}

/// The rows of `DESCRIBE`.
pub(crate) fn describe(
    _root: &Root,
    _table: TableId,
) -> Result<(Vec<Column>, Vec<Vec<Value>>), Error> {
    let message = "DESCRIBE is not supported";
    Err(Error::new(ErrorCode::Unsupported, message))
}
