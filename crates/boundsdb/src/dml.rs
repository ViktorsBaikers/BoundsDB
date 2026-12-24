//! The statements that change stored rows.

use boundsdb_binder::{InsertPlan, QueryPlan, UpdatePlan};
use boundsdb_txn::{Transaction, Write};
use boundsdb_types::{Error, ErrorCode, RowId, Value, assign, limit_exceeded, limits};

use crate::database::View;
use crate::session::{Checks, named};

pub(crate) fn unsupported(what: &str) -> Error {
    Error::new(ErrorCode::Unsupported, format!("{what} is not supported"))
}

/// Stages the new images of the rows that pass the `WHERE`. Every value is read from
/// the row as the statement found it.
pub(crate) fn update(
    transaction: &mut Transaction,
    plan: &UpdatePlan,
    params: &[Value],
) -> Result<u64, Error> {
    let rows = images(transaction, plan, params)?;
    let table = plan.scan.table;
    transaction.stage(Write::Update { table, rows }, &Checks)
}

fn images(
    transaction: &Transaction,
    plan: &UpdatePlan,
    params: &[Value],
) -> Result<Vec<(RowId, Vec<Value>)>, Error> {
    let view = View::current(transaction.root());
    let table = view.catalog.table(plan.scan.table).cloned();
    let table = table.ok_or_else(|| Error::new(ErrorCode::UnknownTable, "the table is gone"))?;
    let mut keys = view.catalog.unique_targets(&table);
    if keys.any(|(_, key)| key.iter().any(|field| plan.fields.contains(field))) {
        return Err(unsupported("an UPDATE of a key column"));
    }
    boundsdb_runtime::check_parameters(&plan.scan, params)?;
    let fields: Vec<_> = table.columns.iter().map(|column| column.id).collect();
    // For each column, the place of its assignment.
    let assigned: Vec<_> = fields
        .iter()
        .map(|&field| plan.fields.iter().position(|&found| found == field))
        .collect();
    let mut bytes = 0;
    let mut images = Vec::new();
    for group in view.groups(&plan.scan, &fields, params)? {
        for (id, row) in group.rows() {
            if let Some(filter) = &plan.scan.filter {
                let found = boundsdb_runtime::eval(filter, row, params).map_err(|mut error| {
                    error.span = error.span.or(plan.scan.spans.filter);
                    named(Some(&table), error)
                })?;
                if found != Value::Boolean(true) {
                    continue;
                }
            }
            let columns = table.columns.iter().enumerate();
            let image: Vec<Value> = columns
                .map(|(at, column)| {
                    let Some(assignment) = assigned[at] else {
                        return Ok(row.values[at].clone());
                    };
                    boundsdb_runtime::eval(&plan.scan.outputs[assignment], row, params)
                        .and_then(|value| assign(value, column.data_type))
                        .map_err(|mut error| {
                            let span = plan.scan.spans.outputs.get(assignment);
                            error.span = error.span.or(span.copied());
                            named(Some(&table), error)
                                .with("table", &table.name)
                                .with("columns", &column.name)
                        })
                })
                .collect::<Result<_, _>>()?;
            // The images alone, before any of them is staged.
            bytes += image.iter().map(Value::encoded_len).sum::<usize>();
            if bytes > limits::MAX_TRANSACTION_BYTES {
                let max = limits::MAX_TRANSACTION_BYTES;
                return Err(limit_exceeded("MAX_TRANSACTION_BYTES", max));
            }
            images.push((id, image));
        }
    }
    Ok(images)
}

pub(crate) fn delete(
    _transaction: &mut Transaction,
    _scan: &QueryPlan,
    _params: &[Value],
) -> Result<u64, Error> {
    Err(unsupported("DELETE"))
}

/// `INSERT ... SELECT` and `ON CONFLICT`.
pub(crate) fn insert(
    _transaction: &mut Transaction,
    _plan: &InsertPlan,
    _params: &[Value],
) -> Result<u64, Error> {
    Err(unsupported("INSERT ... SELECT"))
}
