//! Secondary indexes.

use std::collections::HashSet;
use std::sync::Arc;

use boundsdb_types::{Error, ErrorCode, FieldId, TableId, limit_exceeded, limits};

use crate::Catalog;
use crate::change::{invalid, name_fits, refuse};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    pub id: u32,
    pub table: TableId,
    pub unique: bool,
    pub name: String,
    /// In declared order.
    pub fields: Vec<FieldId>,
}

pub(crate) fn create(catalog: &mut Catalog, index: &Index) -> Result<(), Error> {
    name_fits(&index.name)?;
    if catalog.indexes.values().any(|i| i.name == index.name) {
        let message = format!("an index named {} exists already", index.name);
        return Err(refuse(ErrorCode::DuplicateName, message));
    }
    if index.fields.len() > limits::MAX_KEY_COLUMNS {
        return Err(limit_exceeded("MAX_KEY_COLUMNS", limits::MAX_KEY_COLUMNS));
    }
    let mut seen = HashSet::new();
    for &field in &index.fields {
        catalog.expect_column(index.table, field)?;
        if !seen.insert(field) {
            return Err(invalid("an index names a column twice"));
        }
    }
    if index.fields.is_empty() || index.id < catalog.next_object_id || index.id == u32::MAX {
        return Err(invalid("an index is not sound"));
    }
    catalog.next_object_id = index.id + 1;
    catalog.indexes.insert(index.id, Arc::new(index.clone()));
    Ok(())
}

pub(crate) fn drop(catalog: &mut Catalog, id: u32) -> Result<(), Error> {
    let found = catalog.indexes.remove(&id);
    found.map(|_| ()).ok_or_else(|| {
        refuse(
            ErrorCode::UnknownObject,
            format!("no index has the ID {id}"),
        )
        .with("object", id)
    })
}

/// Refuses to take away a column that an index covers.
pub(crate) fn unused(catalog: &Catalog, table: TableId, field: FieldId) -> Result<(), Error> {
    let uses = |index: &&Arc<Index>| index.table == table && index.fields.contains(&field);
    match catalog.indexes.values().find(uses) {
        Some(index) => {
            let message = format!("the index {} uses the column", index.name);
            Err(refuse(ErrorCode::DependentObject, message).with("object", &index.name))
        }
        None => Ok(()),
    }
}
