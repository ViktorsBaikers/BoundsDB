use boundsdb_catalog::{Catalog, Change, Check, ColumnDef, Key, Table};
use boundsdb_syntax::ast::{CreateTable, Name};
use boundsdb_types::{
    ConstraintId, DataType, Error, ErrorCode, FieldId, Span, TableId, limit_exceeded,
};

use crate::expr::Binder;
use crate::plan::Plan;
use crate::{at, unsupported};

/// The next ID of the counter that tables and constraints share.
fn take(next: &mut u32) -> Result<u32, Error> {
    let id = *next;
    *next = next
        .checked_add(1)
        .ok_or_else(|| limit_exceeded("MAX_TABLES", "the number of object IDs"))?;
    Ok(id)
}

pub(crate) fn create_table(create: &CreateTable, catalog: &Catalog) -> Result<Change, Error> {
    let name = &create.name;
    if catalog.find(&name.text).is_some() {
        let message = format!("a table named {} exists already", name.text);
        return Err(at(ErrorCode::DuplicateName, message, name.span).with("table", &name.text));
    }
    let mut next = catalog.next_object_id();
    let mut table = Table {
        id: TableId(take(&mut next)?),
        name: name.text.clone(),
        next_field_id: create.columns.len() as u32 + 1,
        columns: Vec::new(),
        keys: Vec::new(),
        checks: Vec::new(),
    };
    for (id, column) in (1..).zip(&create.columns) {
        if table.column(&column.name.text).is_some() {
            let message = format!("column {} is declared twice", column.name.text);
            return Err(at(ErrorCode::DuplicateName, message, column.name.span)
                .with("columns", &column.name.text));
        }
        table.columns.push(ColumnDef {
            id: FieldId(id),
            name: column.name.text.clone(),
            data_type: column.data_type,
            nullable: !column.not_null,
        });
    }
    for key in &create.keys {
        let mut fields = Vec::new();
        for column in &key.columns {
            let found = table.columns.iter_mut().find(|c| c.name == column.text);
            let found = found.ok_or_else(|| {
                let message = format!("the key names no column {}", column.text);
                at(ErrorCode::UnknownColumn, message, column.span).with("columns", &column.text)
            })?;
            found.nullable &= !key.primary;
            fields.push(found.id);
        }
        table.keys.push(Key {
            id: ConstraintId(take(&mut next)?),
            primary: key.primary,
            fields,
        });
    }
    let mut literals = 0;
    for source in &create.checks {
        let mut binder = Binder::new(Some(&table), Some(&table.name), &mut literals);
        let expr = binder.expression(source, Some(DataType::Boolean))?;
        if expr.data_type != DataType::Boolean {
            let message = format!("CHECK needs BOOLEAN, not {}", expr.data_type);
            return Err(at(ErrorCode::TypeMismatch, message, source.span));
        }
        let id = ConstraintId(take(&mut next)?);
        table.checks.push(Check { id, expr });
    }
    Ok(Change::CreateTable {
        table,
        next_row_id: 1,
    })
}

pub(crate) fn drop_table(table: &Name, _catalog: &Catalog) -> Result<Change, Error> {
    Err(unsupported("DROP TABLE", table.span))
}

pub(crate) fn rename_table(table: &Name, _to: &Name, _catalog: &Catalog) -> Result<Change, Error> {
    Err(unsupported("ALTER TABLE", table.span))
}

pub(crate) fn rename_column(
    table: &Name,
    _column: &Name,
    _to: &Name,
    _catalog: &Catalog,
) -> Result<Change, Error> {
    Err(unsupported("ALTER TABLE", table.span))
}

pub(crate) fn drop_column(
    table: &Name,
    _column: &Name,
    _catalog: &Catalog,
) -> Result<Change, Error> {
    Err(unsupported("ALTER TABLE", table.span))
}

pub(crate) fn show_tables(span: Span) -> Result<Plan, Error> {
    Err(unsupported("SHOW TABLES", span))
}

pub(crate) fn describe(table: &Name, _catalog: &Catalog) -> Result<Plan, Error> {
    Err(unsupported("DESCRIBE", table.span))
}
