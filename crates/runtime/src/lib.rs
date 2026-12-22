//! Expression evaluation, grouping, ordering and limits.

mod aggregate;
mod eval;
mod sort;

use boundsdb_binder::QueryPlan;
use boundsdb_types::{Error, Expr, FieldId, Row, Value, limit_exceeded, limits};
pub use eval::eval;

use aggregate::Accumulator;

/// Evaluates the values of one result row, counting the memory that the result
/// holds so far, so that it is refused before it grows past the limit.
fn values<'a>(
    expressions: impl Iterator<Item = &'a Expr>,
    row: Row<'_>,
    params: &[Value],
    bytes: &mut usize,
) -> Result<Vec<Value>, Error> {
    let mut hold = |more: usize| {
        *bytes = bytes.saturating_add(more);
        if *bytes > limits::MAX_RESULT_BYTES {
            return Err(limit_exceeded("MAX_RESULT_BYTES", limits::MAX_RESULT_BYTES));
        }
        Ok(())
    };
    hold(size_of::<Vec<Value>>())?;
    expressions
        .map(|expr| {
            let value = eval(expr, row, params)?;
            let held = match &value {
                Value::Text(text) => text.len(),
                Value::Bytes(bytes) => bytes.len(),
                _ => 0,
            };
            hold(size_of::<Value>() + held)?;
            Ok(value)
        })
        .collect()
}

/// The result rows of `plan` over the rows of its table.
pub fn run<'a>(
    plan: &QueryPlan,
    rows: impl Iterator<Item = Row<'a>>,
    params: &[Value],
) -> Result<Vec<Vec<Value>>, Error> {
    let mut totals: Vec<Accumulator> = plan
        .aggregates
        .iter()
        .map(Accumulator::new)
        .collect::<Result<_, _>>()?;
    // Each result row behind its sort keys.
    let mut found = Vec::new();
    let mut bytes = 0;
    for row in rows {
        if let Some(filter) = &plan.filter
            && eval(filter, row, params)? != Value::Boolean(true)
        {
            continue;
        }
        if !totals.is_empty() {
            for total in &mut totals {
                total.add(row, params)?;
            }
            continue;
        }
        let keys = plan.order.iter().map(|key| &key.expr);
        let keys = values(keys, row, params, &mut bytes)?;
        let output = values(plan.outputs.iter(), row, params, &mut bytes)?;
        found.push((keys, output));
    }
    if !totals.is_empty() {
        let results = totals.into_iter().map(Accumulator::finish);
        let results: Vec<Value> = results.collect::<Result<_, _>>()?;
        let fields: Vec<FieldId> = (1..=results.len() as u32).map(FieldId).collect();
        let row = Row {
            fields: &fields,
            values: &results,
        };
        return Ok(vec![values(plan.outputs.iter(), row, params, &mut bytes)?]);
    }
    sort::sort(&mut found, &plan.order);
    Ok(found.into_iter().map(|(_, output)| output).collect())
}
