//! Table definitions and the catalog version.

mod change;

use std::collections::BTreeMap;
use std::sync::Arc;

use boundsdb_types::{ConstraintId, DataType, Expr, FieldId, TableId};
pub use change::Change;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    pub id: FieldId,
    pub name: String,
    pub data_type: DataType,
    pub nullable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub id: ConstraintId,
    pub primary: bool,
    /// In declared order.
    pub fields: Vec<FieldId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub id: ConstraintId,
    pub expr: Expr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub id: TableId,
    pub name: String,
    pub next_field_id: u32,
    /// Live columns in ascending field ID.
    pub columns: Vec<ColumnDef>,
    /// In ascending constraint ID.
    pub keys: Vec<Key>,
    /// In ascending constraint ID.
    pub checks: Vec<Check>,
}

impl Table {
    pub fn column(&self, name: &str) -> Option<&ColumnDef> {
        self.columns.iter().find(|column| column.name == name)
    }

    pub fn column_by_id(&self, id: FieldId) -> Option<&ColumnDef> {
        self.columns.iter().find(|column| column.id == id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Catalog {
    version: u64,
    next_object_id: u32,
    tables: BTreeMap<TableId, Arc<Table>>,
}

impl Default for Catalog {
    fn default() -> Catalog {
        Catalog {
            version: 0,
            next_object_id: 1,
            tables: BTreeMap::new(),
        }
    }
}

impl Catalog {
    pub fn version(&self) -> u64 {
        self.version
    }

    /// The next unused table or constraint ID.
    pub fn next_object_id(&self) -> u32 {
        self.next_object_id
    }

    /// Restores the counters of a checkpoint, which are authoritative.
    pub fn set_counters(&mut self, next_object_id: u32, version: u64) {
        self.next_object_id = next_object_id;
        self.version = version;
    }

    pub fn table(&self, id: TableId) -> Option<&Arc<Table>> {
        self.tables.get(&id)
    }

    pub fn find(&self, name: &str) -> Option<&Arc<Table>> {
        self.tables.values().find(|table| table.name == name)
    }

    /// In ascending table ID.
    pub fn tables(&self) -> impl Iterator<Item = &Arc<Table>> {
        self.tables.values()
    }
}
