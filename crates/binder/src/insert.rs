use boundsdb_catalog::Catalog;
use boundsdb_syntax::ast::Insert;
use boundsdb_types::{Error, ErrorCode, FieldId};

use crate::ddl::find_column;
use crate::expr::Binder;
use crate::plan::InsertPlan;
use crate::select::{bind_select, find_table};
use crate::{at, unsupported};

pub(crate) fn bind_insert(statement: &Insert, catalog: &Catalog) -> Result<InsertPlan, Error> {
    let table = find_table(catalog, &statement.table)?;
    if let Some(conflict) = &statement.conflict {
        let span = conflict.target.first().map(|name| name.span);
        return Err(unsupported(
            "ON CONFLICT",
            span.unwrap_or(statement.table.span),
        ));
    }
    let query = statement.query.as_ref();
    let query = query.map(|query| bind_select(query, catalog)).transpose()?;
    let mut targets: Vec<FieldId> = Vec::new();
    for name in &statement.columns {
        let id = find_column(table, name)?;
        if targets.contains(&id) {
            let message = format!("column {} is named twice", name.text);
            return Err(at(ErrorCode::InvalidArgument, message, name.span));
        }
        targets.push(id);
    }
    if statement.columns.is_empty() {
        targets.extend(table.columns.iter().map(|column| column.id));
    }
    let mut rows = Vec::new();
    let mut literals = 0;
    for (number, row) in (1..).zip(&statement.rows) {
        if row.len() != targets.len() {
            let message = format!(
                "row {number} has {} values for {} columns",
                row.len(),
                targets.len()
            );
            let span = row.first().map_or(statement.table.span, |value| value.span);
            let mut error = at(ErrorCode::InvalidArgument, message, span);
            error.row = Some(number);
            return Err(error);
        }
        let mut values = Vec::new();
        for (source, &target) in row.iter().zip(&targets) {
            let column = table.column_by_id(target).expect("a target is a column");
            let mut binder = Binder::new(None, None, &mut literals);
            // The conversion to the column type, and its refusal, wait for the row.
            let value = binder.expression(source, Some(column.data_type));
            values.push(value.map_err(|mut error| {
                error.row = Some(number);
                error
                    .with("table", &table.name)
                    .with("columns", &column.name)
            })?);
        }
        rows.push(values);
    }
    Ok(InsertPlan {
        table: table.id,
        targets,
        rows,
        spans: statement.row_spans.clone(),
        query: query.map(Box::new),
        conflict: None,
    })
}
