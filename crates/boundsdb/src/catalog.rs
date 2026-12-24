use boundsdb_catalog::Catalog;
use boundsdb_store::Root;
use boundsdb_types::{
    Column, ConstraintId, DataType, Error, ErrorCode, FieldId, Revision, TableId, Value,
};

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
    /// In order of their IDs.
    pub views: Vec<ViewDefinition>,
}

/// One view.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ViewDefinition {
    /// The current name.
    pub name: String,
    /// The table that it reads.
    pub table: String,
    /// The columns of that table that it reads.
    pub columns: Vec<String>,
    /// Its `SELECT` as written.
    pub sql: String,
}

/// One index.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IndexView {
    /// Unique among the indexes of the database.
    pub name: String,
    /// Whether it refuses two rows with the same values.
    pub unique: bool,
    /// Column names in declared order.
    pub columns: Vec<String>,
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
    /// The CHECK constraints.
    pub checks: Vec<CheckView>,
    /// In order of their IDs.
    pub indexes: Vec<IndexView>,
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
    /// The value of the column in a row that names none.
    pub default: Option<Value>,
}

/// One primary or unique key.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeyView {
    /// What a refusal names in its `constraint` detail; never used again.
    pub id: ConstraintId,
    /// `primary` or `unique`.
    pub kind: &'static str,
    /// Column names in declared order.
    pub columns: Vec<String>,
}

/// One CHECK constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CheckView {
    /// What a refusal names in its `constraint` detail; never used again.
    pub id: ConstraintId,
    /// The rule as SQL text with quoted names.
    pub sql: String,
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
            default: column.default.clone(),
        });
        let indexes = catalog.indexes().filter(|index| index.table == table.id);
        let indexes = indexes.map(|index| IndexView {
            name: index.name.clone(),
            unique: index.unique,
            columns: index.fields.iter().map(|&field| name(field)).collect(),
        });
        let keys = table.keys.iter().map(|key| KeyView {
            id: key.id,
            kind: if key.primary { "primary" } else { "unique" },
            columns: key.fields.iter().map(|&field| name(field)).collect(),
        });
        let checks = table.checks.iter().map(|check| {
            let mut sql = String::new();
            check.expr.render(&mut sql, &name);
            CheckView { id: check.id, sql }
        });
        TableView {
            id: table.id,
            name: table.name.clone(),
            rows: root.row_count(table.id),
            columns: columns.collect(),
            keys: keys.collect(),
            checks: checks.collect(),
            indexes: indexes.collect(),
        }
    });
    let views = catalog.views().filter_map(|view| {
        let table = catalog.table(view.table)?;
        let columns = view.fields.iter().filter_map(|&f| table.column_by_id(f));
        Some(ViewDefinition {
            name: view.name.clone(),
            table: table.name.clone(),
            columns: columns.map(|column| column.name.clone()).collect(),
            sql: view.text.clone(),
        })
    });
    CatalogView {
        revision: root.revision(),
        catalog_version: catalog.version(),
        tables: tables.collect(),
        views: views.collect(),
    }
}

impl Database {
    /// The committed tables.
    pub fn catalog(&self) -> CatalogView {
        view(&self.store.root())
    }
}

fn column(name: &str, data_type: DataType) -> Column {
    Column {
        name: name.into(),
        data_type,
    }
}

/// The rows of `SHOW TABLES`.
pub(crate) fn show_tables(catalog: &Catalog) -> Result<(Vec<Column>, Vec<Vec<Value>>), Error> {
    let tables = catalog.tables();
    let rows = tables.map(|table| vec![Value::Text(table.name.clone())]);
    Ok((vec![column("name", DataType::Text)], rows.collect()))
}

/// The rows of `DESCRIBE`.
pub(crate) fn describe(
    catalog: &Catalog,
    table: TableId,
) -> Result<(Vec<Column>, Vec<Vec<Value>>), Error> {
    let found = catalog.table(table);
    let found = found.ok_or_else(|| Error::new(ErrorCode::UnknownTable, "the table is gone"))?;
    let columns = vec![
        column("name", DataType::Text),
        column("type", DataType::Text),
        column("nullable", DataType::Boolean),
        column("key", DataType::Text),
    ];
    let rows = found.columns.iter().map(|column| {
        let keys = found.keys.iter().filter(|k| k.fields.contains(&column.id));
        // A primary key is named before a unique one.
        let key = match keys.map(|key| key.primary).max() {
            Some(true) => Value::Text("primary".into()),
            Some(false) => Value::Text("unique".into()),
            None => Value::Null,
        };
        vec![
            Value::Text(column.name.clone()),
            Value::Text(column.data_type.to_string()),
            Value::Boolean(column.nullable),
            key,
        ]
    });
    Ok((columns, rows.collect()))
}
