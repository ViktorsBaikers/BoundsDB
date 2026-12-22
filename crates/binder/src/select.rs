use boundsdb_catalog::{Catalog, Table};
use boundsdb_syntax::ast::{Expr as Ast, ExprKind, Name, OrderItem, Select, SelectItem};
use boundsdb_types::{
    AggregateFunction, Column, DataType, Error, ErrorCode, Expr, ExprKind as Bound, limit_exceeded,
    limits,
};

use crate::expr::Binder;
use crate::plan::{QueryPlan, SortKey};
use crate::{at, unsupported};

pub(crate) fn find_table<'a>(catalog: &'a Catalog, name: &Name) -> Result<&'a Table, Error> {
    let table = catalog.find(&name.text).ok_or_else(|| {
        let message = format!("there is no table {}", name.text);
        at(ErrorCode::UnknownTable, message, name.span).with("table", &name.text)
    })?;
    Ok(table)
}

fn aggregates(expr: &Ast) -> bool {
    matches!(expr.kind, ExprKind::Aggregate { .. }) || expr.children().into_iter().any(aggregates)
}

fn output_name(expr: &Ast, position: usize) -> String {
    match &expr.kind {
        ExprKind::Column { name, .. } => name.text.clone(),
        ExprKind::Aggregate { function, .. } => match function {
            AggregateFunction::Count => "count".into(),
            AggregateFunction::Sum => "sum".into(),
            AggregateFunction::Min => "min".into(),
            AggregateFunction::Max => "max".into(),
        },
        _ => format!("column{position}"),
    }
}

/// A key names an output column, or else a column of the table.
fn sort_key(
    item: &OrderItem,
    binder: &mut Binder<'_>,
    columns: &[Column],
    outputs: &[Expr],
) -> Result<SortKey, Error> {
    let span = item.expr.span;
    let ExprKind::Column { table, name } = &item.expr.kind else {
        return Err(unsupported("ORDER BY anything but a column", span));
    };
    let mut named = columns
        .iter()
        .zip(outputs)
        .filter(|(column, _)| table.is_none() && column.name == name.text)
        .map(|(_, output)| output);
    let expr = match named.next() {
        Some(first) if named.all(|other| other == first) => binder.copy(first, span)?,
        Some(_) => {
            let message = format!("{} names two output columns", name.text);
            return Err(at(ErrorCode::InvalidArgument, message, span));
        }
        None => binder.expression(&item.expr, None)?,
    };
    Ok(SortKey {
        expr,
        descending: item.descending,
        nulls_first: item.nulls_first.unwrap_or(false),
    })
}

pub(crate) fn bind_select(query: &Select, catalog: &Catalog) -> Result<QueryPlan, Error> {
    let table = find_table(catalog, &query.from)?;
    if let Some(key) = query.group_by.first() {
        return Err(unsupported("GROUP BY", key.span));
    }
    if let Some(bound) = query.limit.as_ref().or(query.offset.as_ref()) {
        return Err(unsupported("LIMIT and OFFSET", bound.span));
    }
    let grouped = query.items.iter().any(|item| match item {
        SelectItem::Wildcard(_) => false,
        SelectItem::Expr { expr, .. } => aggregates(expr),
    });
    let qualifier = query.alias.as_ref().unwrap_or(&query.from);
    let mut literals = 0;
    let mut binder = Binder::new(Some(table), Some(&qualifier.text), &mut literals);
    binder.aggregates = grouped.then(Vec::new);
    binder.grouped = grouped;
    let mut columns = Vec::new();
    let mut outputs: Vec<Expr> = Vec::new();
    for item in &query.items {
        match item {
            SelectItem::Wildcard(span) => {
                if grouped {
                    let message = "`*` cannot be selected beside an aggregate";
                    return Err(at(ErrorCode::InvalidArgument, message, *span));
                }
                for column in &table.columns {
                    columns.push(Column {
                        name: column.name.clone(),
                        data_type: column.data_type,
                    });
                    outputs.push(Expr::new(column.data_type, Bound::Field(column.id)));
                }
            }
            SelectItem::Expr { expr, alias } => {
                let output = binder.expression(expr, None)?;
                let name = match alias {
                    Some(alias) => alias.text.clone(),
                    None => output_name(expr, columns.len() + 1),
                };
                columns.push(Column {
                    name,
                    data_type: output.data_type,
                });
                outputs.push(output);
            }
        }
        if columns.len() > limits::MAX_SELECT_ITEMS {
            return Err(limit_exceeded("MAX_SELECT_ITEMS", limits::MAX_SELECT_ITEMS));
        }
    }
    let aggregates = binder.aggregates.take().unwrap_or_default();
    binder.grouped = false;
    let filter = match &query.filter {
        Some(source) => {
            let filter = binder.expression(source, Some(DataType::Boolean))?;
            if filter.data_type != DataType::Boolean {
                let message = format!("WHERE needs BOOLEAN, not {}", filter.data_type);
                return Err(at(ErrorCode::TypeMismatch, message, source.span));
            }
            Some(filter)
        }
        None => None,
    };
    let mut order = Vec::new();
    for item in &query.order_by {
        if grouped {
            return Err(unsupported(
                "ORDER BY in an aggregate query",
                item.expr.span,
            ));
        }
        order.push(sort_key(item, &mut binder, &columns, &outputs)?);
    }
    Ok(QueryPlan {
        table: table.id,
        columns,
        filter,
        aggregates,
        outputs,
        order,
    })
}
