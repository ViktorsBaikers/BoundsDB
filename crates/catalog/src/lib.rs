//! Table definitions and the catalog version.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod change;
mod evolve;
mod history;
mod index;
mod view;

use std::collections::BTreeMap;
use std::sync::Arc;

use boundsdb_types::{ConstraintId, DataType, Expr, FieldId, TableId, Value};
pub use change::Change;
pub use index::Index;
pub use view::View;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    pub id: FieldId,
    pub name: String,
    pub data_type: DataType,
    pub nullable: bool,
    /// What an INSERT that leaves the column out stores.
    pub default: Option<Value>,
    /// What a row from before the column was added reads as.
    pub missing: Option<Value>,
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

/// Tells which `CREATE TABLE` made a table. An ID that a transaction has staged
/// and not committed is issued again, to what may be another table.
#[derive(Debug, Clone, Default)]
pub struct Origin(Arc<()>);

impl PartialEq for Origin {
    fn eq(&self, other: &Origin) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Origin {}

#[derive(Debug, Clone)]
pub struct Catalog {
    version: u64,
    next_object_id: u32,
    tables: BTreeMap<TableId, Arc<Table>>,
    origins: BTreeMap<TableId, Origin>,
    indexes: BTreeMap<u32, Arc<Index>>,
    views: BTreeMap<u32, Arc<View>>,
    history: Option<Arc<history::Entry>>,
}

/// Equal contents; where the tables came from is not compared.
impl PartialEq for Catalog {
    fn eq(&self, other: &Catalog) -> bool {
        (self.version, self.next_object_id, &self.tables)
            == (other.version, other.next_object_id, &other.tables)
            && (&self.indexes, &self.views) == (&other.indexes, &other.views)
    }
}

impl Eq for Catalog {}

impl Default for Catalog {
    fn default() -> Catalog {
        Catalog {
            version: 0,
            next_object_id: 1,
            tables: BTreeMap::new(),
            origins: BTreeMap::new(),
            indexes: BTreeMap::new(),
            views: BTreeMap::new(),
            history: None,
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

    pub fn origin(&self, id: TableId) -> Option<&Origin> {
        self.origins.get(&id)
    }

    pub fn find(&self, name: &str) -> Option<&Arc<Table>> {
        self.tables.values().find(|table| table.name == name)
    }

    /// In ascending table ID.
    pub fn tables(&self) -> impl Iterator<Item = &Arc<Table>> {
        self.tables.values()
    }

    /// In ascending index ID.
    pub fn indexes(&self) -> impl Iterator<Item = &Arc<Index>> {
        self.indexes.values()
    }

    /// In ascending view ID.
    pub fn views(&self) -> impl Iterator<Item = &Arc<View>> {
        self.views.values()
    }

    pub fn find_view(&self, name: &str) -> Option<&Arc<View>> {
        self.views.values().find(|view| view.name == name)
    }

    /// The columns of each key and unique index of a table, keys first: every set of
    /// columns whose values no two rows may repeat, with the ID that names it.
    pub fn unique_targets<'a>(
        &'a self,
        table: &'a Table,
    ) -> impl Iterator<Item = (u32, &'a [FieldId])> {
        let keys = table.keys.iter().map(|key| (key.id.0, &key.fields[..]));
        let unique = self
            .indexes
            .values()
            .filter(|index| index.unique && index.table == table.id);
        keys.chain(unique.map(|index| (index.id, &index.fields[..])))
    }
}
