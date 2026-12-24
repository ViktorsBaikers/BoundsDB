//! `UPDATE` and `DELETE`.

use boundsdb_catalog::Catalog;
use boundsdb_syntax::ast::{Delete, Name, Update};
use boundsdb_types::{Error, ErrorCode};

use crate::at;
use crate::ddl::find_column;
use crate::expr::Binder;
use crate::plan::{QueryPlan, UpdatePlan};
use crate::select::find_table;

/// The rows of a table that pass the `WHERE`, as a query without outputs.
fn scan(
    table: &Name,
    filter: Option<&boundsdb_syntax::ast::Expr>,
    catalog: &Catalog,
    literals: &mut usize,
) -> Result<QueryPlan, Error> {
    let table = find_table(catalog, table)?;
    let mut plan = QueryPlan::new(table.id);
    if let Some(source) = filter {
        let mut binder = Binder::new(Some(table), Some(&table.name), literals);
        binder.parameters = true;
        plan.filter = Some(binder.clause(source, "WHERE")?);
        plan.spans.filter = Some(source.span);
    }
    Ok(plan)
}

pub(crate) fn bind_update(statement: &Update, catalog: &Catalog) -> Result<UpdatePlan, Error> {
    let table = find_table(catalog, &statement.table)?;
    let mut literals = 0;
    let mut binder = Binder::new(Some(table), Some(&table.name), &mut literals);
    binder.parameters = true;
    let mut fields = Vec::new();
    let mut plan = QueryPlan::new(table.id);
    for (name, source) in &statement.assignments {
        let field = find_column(table, name)?;
        if fields.contains(&field) {
            let message = format!("column {} is assigned twice", name.text);
            return Err(at(ErrorCode::InvalidArgument, message, name.span));
        }
        let column = table.column_by_id(field).expect("a found column");
        // The conversion to the column type, and its refusal, wait for the row.
        let value = binder.expression(source, Some(column.data_type));
        let value = value.map_err(|error| {
            error
                .with("table", &table.name)
                .with("columns", &column.name)
        })?;
        fields.push(field);
        plan.outputs.push(value);
        plan.spans.outputs.push(source.span);
    }
    let filter = statement.filter.as_ref();
    let rows = scan(&statement.table, filter, catalog, &mut literals)?;
    (plan.filter, plan.spans.filter) = (rows.filter, rows.spans.filter);
    Ok(UpdatePlan {
        fields,
        scan: Box::new(plan),
    })
}

pub(crate) fn bind_delete(statement: &Delete, catalog: &Catalog) -> Result<QueryPlan, Error> {
    let filter = statement.filter.as_ref();
    scan(&statement.table, filter, catalog, &mut 0)
}
