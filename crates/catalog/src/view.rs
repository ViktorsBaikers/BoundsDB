//! Named queries over one table.

use std::sync::Arc;

use boundsdb_types::{Error, ErrorCode, FieldId, TableId};

use crate::Catalog;
use crate::change::{duplicate_table, invalid, name_fits, refuse};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub id: u32,
    pub name: String,
    pub table: TableId,
    /// The columns that the query reads, ascending.
    pub fields: Vec<FieldId>,
    /// The SELECT as written.
    pub text: String,
}

pub(crate) fn create(catalog: &mut Catalog, view: &View) -> Result<(), Error> {
    name_fits(&view.name)?;
    if catalog.find(&view.name).is_some() || catalog.find_view(&view.name).is_some() {
        return Err(duplicate_table(&view.name));
    }
    for &field in &view.fields {
        catalog.expect_column(view.table, field)?;
    }
    if view.fields.is_empty()
        || view.text.is_empty()
        || view.id < catalog.next_object_id
        || view.id == u32::MAX
    {
        return Err(invalid("a view is not sound"));
    }
    catalog.next_object_id = view.id + 1;
    catalog.views.insert(view.id, Arc::new(view.clone()));
    Ok(())
}

pub(crate) fn drop(catalog: &mut Catalog, id: u32) -> Result<(), Error> {
    let found = catalog.views.remove(&id);
    found.map(|_| ()).ok_or_else(|| {
        refuse(ErrorCode::UnknownObject, format!("no view has the ID {id}")).with("object", id)
    })
}

/// Refuses to drop or rename a table, or one of its columns, that a view reads.
pub(crate) fn unused(
    catalog: &Catalog,
    table: TableId,
    field: Option<FieldId>,
) -> Result<(), Error> {
    let uses = |view: &&Arc<View>| {
        view.table == table && field.is_none_or(|field| view.fields.contains(&field))
    };
    match catalog.views.values().find(uses) {
        Some(view) => {
            let message = format!("the view {} uses it", view.name);
            Err(refuse(ErrorCode::DependentObject, message).with("object", &view.name))
        }
        None => Ok(()),
    }
}
