use boundsdb_catalog::{Catalog, Table};
use boundsdb_syntax::ast::{Expr as Ast, ExprKind, Name, OrderItem, Select, SelectItem};
use boundsdb_types::{
    AggregateFunction, Column, DataType, Error, ErrorCode, Expr, ExprKind as Bound, Span, Value,
    limit_exceeded, limits,
};

use crate::expr::Binder;
use crate::plan::{QueryPlan, SortKey};
use crate::view;
use crate::{at, unsupported};

pub(crate) fn find_table<'a>(catalog: &'a Catalog, name: &Name) -> Result<&'a Table, Error> {
    if catalog.find_view(&name.text).is_some() {
        let message = format!(
            "{} is a view, which is read-only and not a table",
            name.text
        );
        return Err(at(ErrorCode::Unsupported, message, name.span));
    }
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

/// A number in `GROUP BY` or `ORDER BY` would be read by some as a position.
fn position(expr: &Ast) -> Result<(), Error> {
    match expr.kind {
        ExprKind::Literal(Value::BigInt(_) | Value::HugeInt(_)) => {
            Err(unsupported("a column position", expr.span))
        }
        _ => Ok(()),
    }
}

/// Adds the sort key: one unqualified name that is an alias is that output,
/// and everything else is an expression over the table. A key equal to an
/// earlier one can decide nothing and is left out.
fn sort_key<'a>(
    item: &'a OrderItem,
    aliases: &[(&str, usize)],
    binder: &mut Binder<'a>,
    plan: &mut QueryPlan,
) -> Result<(), Error> {
    position(&item.expr)?;
    let span = item.expr.span;
    let name = match &item.expr.kind {
        ExprKind::Column { table: None, name } => Some(name),
        _ => None,
    };
    let mut named = aliases
        .iter()
        .filter(|&&(alias, _)| name.is_some_and(|n| alias == n.text));
    let kept = |expr: &Expr| plan.order.iter().any(|key| key.expr == *expr);
    let expr = match named.next() {
        Some(&(_, output)) => {
            if named.next().is_some() {
                let message = "the sort key names two output columns";
                return Err(at(ErrorCode::InvalidArgument, message, span));
            }
            let output = &plan.outputs[output];
            if kept(output) {
                return Ok(());
            }
            binder.copy(output, span)?
        }
        None => {
            let expr = binder.expression(&item.expr, None)?;
            if kept(&expr) {
                return Ok(());
            }
            expr
        }
    };
    plan.order.push(SortKey {
        expr,
        descending: item.descending,
        nulls_first: item.nulls_first.unwrap_or(false),
    });
    plan.spans.order.push(span);
    Ok(())
}

/// `LIMIT` or `OFFSET`: a count that is written, or a parameter for one.
pub(crate) fn window(source: &Ast, binder: &mut Binder<'_>) -> Result<(Expr, Span), Error> {
    let span = source.span;
    match source.kind {
        ExprKind::Literal(Value::BigInt(n)) if n >= 0 => {}
        ExprKind::Literal(Value::HugeInt(n)) if n >= 0 => {}
        ExprKind::Literal(Value::BigInt(_) | Value::HugeInt(_)) => {
            let message = "a row count cannot be negative";
            return Err(at(ErrorCode::InvalidArgument, message, span));
        }
        ExprKind::Parameter(_) => {}
        _ => return Err(unsupported("anything but a count here", span)),
    }
    Ok((binder.expression(source, Some(DataType::HugeInt))?, span))
}

/// Binds the outputs of the select list into `plan`, and gives each alias with
/// the place of its output.
fn items<'a>(
    query: &'a Select,
    table: &Table,
    wildcards: &'a [Ast],
    binder: &mut Binder<'a>,
    plan: &mut QueryPlan,
) -> Result<Vec<(&'a str, usize)>, Error> {
    let mut aliases = Vec::new();
    for item in &query.items {
        match item {
            SelectItem::Wildcard(span) => {
                for (column, source) in table.columns.iter().zip(wildcards) {
                    // A grouped query reads each column as if it were written.
                    let output = match binder.grouped {
                        true => binder.expression(source, None)?,
                        false => Expr::new(column.data_type, Bound::Field(column.id)),
                    };
                    plan.columns.push(Column {
                        name: column.name.clone(),
                        data_type: column.data_type,
                    });
                    plan.outputs.push(output);
                    plan.spans.outputs.push(*span);
                }
            }
            SelectItem::Expr { expr, alias } => {
                let output = binder.expression(expr, None)?;
                let name = match alias {
                    Some(alias) => {
                        aliases.push((alias.text.as_str(), plan.columns.len()));
                        alias.text.clone()
                    }
                    None => output_name(expr, plan.columns.len() + 1),
                };
                plan.columns.push(Column {
                    name,
                    data_type: output.data_type,
                });
                plan.outputs.push(output);
                plan.spans.outputs.push(expr.span);
            }
        }
        if plan.columns.len() > limits::MAX_SELECT_ITEMS {
            let mut error = limit_exceeded("MAX_SELECT_ITEMS", limits::MAX_SELECT_ITEMS);
            error.span = plan.spans.outputs.last().copied();
            return Err(error);
        }
    }
    Ok(aliases)
}

/// Every column of the table written where the `*` of a grouped query stands.
fn wildcards(query: &Select, table: &Table) -> Vec<Ast> {
    let span = query.items.iter().find_map(|item| match item {
        SelectItem::Wildcard(span) => Some(*span),
        SelectItem::Expr { .. } => None,
    });
    let Some(span) = span else {
        return Vec::new();
    };
    let columns = table.columns.iter().map(|column| Ast {
        kind: ExprKind::Column {
            table: None,
            name: Name {
                text: column.name.clone(),
                span,
            },
        },
        span,
        depth: 1,
    });
    columns.collect()
}

pub(crate) fn bind_select(query: &Select, catalog: &Catalog) -> Result<QueryPlan, Error> {
    if catalog.find_view(&query.from.text).is_some() {
        return view::bind_select(query, catalog);
    }
    let table = find_table(catalog, &query.from)?;
    let in_items = query.items.iter().any(|item| match item {
        SelectItem::Wildcard(_) => false,
        SelectItem::Expr { expr, .. } => aggregates(expr),
    });
    let grouped = !query.group_by.is_empty()
        || in_items
        || query.order_by.iter().any(|item| aggregates(&item.expr));
    let wildcards = wildcards(query, table);
    let qualifier = query.alias.as_ref().unwrap_or(&query.from);
    let mut literals = 0;
    let mut binder = Binder::new(Some(table), Some(&qualifier.text), &mut literals);
    binder.parameters = true;
    let mut plan = QueryPlan::new(table.id);
    let mut keys = Vec::new();
    for source in &query.group_by {
        position(source)?;
        let key = binder.expression(source, None)?;
        keys.push((source, key.data_type));
        plan.group_by.push(key);
        plan.spans.group_by.push(source.span);
    }
    binder.keys = keys;
    binder.aggregates = grouped.then(Vec::new);
    binder.grouped = grouped;
    let aliases = items(query, table, &wildcards, &mut binder, &mut plan)?;
    for item in &query.order_by {
        sort_key(item, &aliases, &mut binder, &mut plan)?;
    }
    plan.aggregates = binder.aggregates.take().unwrap_or_default();
    plan.spans.aggregates = std::mem::take(&mut binder.aggregate_spans);
    binder.grouped = false;
    if let Some(source) = &query.filter {
        plan.filter = Some(binder.clause(source, "WHERE")?);
        plan.spans.filter = Some(source.span);
    }
    let limit = query.limit.as_ref().map(|s| window(s, &mut binder));
    let offset = query.offset.as_ref().map(|s| window(s, &mut binder));
    (plan.limit, plan.spans.limit) = limit.transpose()?.unzip();
    (plan.offset, plan.spans.offset) = offset.transpose()?.unzip();
    Ok(plan)
}
