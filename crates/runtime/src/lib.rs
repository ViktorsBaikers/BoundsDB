//! Expression evaluation, grouping, ordering and limits.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod aggregate;
mod eval;
mod sort;

use std::collections::BinaryHeap;

use boundsdb_binder::QueryPlan;
use boundsdb_types::{
    ColumnAt, Error, ErrorCode, Expr, ExprKind, FieldId, Row, Span, Value, limit_exceeded, limits,
};
pub use eval::eval;

use sort::Sorted;

/// The clause of a query whose expression failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clause {
    Filter,
    /// The aggregate at this place of the plan.
    Aggregate(usize),
}

/// An error of a run, with its clause when it is one of these.
#[derive(Debug)]
pub struct Failure {
    pub clause: Option<Clause>,
    pub error: Error,
}

impl From<Error> for Failure {
    fn from(error: Error) -> Failure {
        Failure {
            clause: None,
            error,
        }
    }
}

/// Gives an error of a run the place of the clause that it came from.
fn spanned<T>(result: Result<T, Error>, span: Option<&Span>) -> Result<T, Error> {
    result.map_err(|mut error| {
        error.span = error.span.or(span.copied());
        error
    })
}

/// Counts memory that the result holds, before it grows past the limit.
fn hold(bytes: &mut usize, more: usize) -> Result<(), Error> {
    *bytes = bytes.saturating_add(more);
    if *bytes > limits::MAX_RESULT_BYTES {
        return Err(limit_exceeded("MAX_RESULT_BYTES", limits::MAX_RESULT_BYTES));
    }
    Ok(())
}

/// Evaluates the values of one result row, sort key or group key into a vector
/// of their number, counting the memory of each before the next is made. The
/// caller counts what holds the vector.
fn values<'a>(
    expressions: impl ExactSizeIterator<Item = &'a Expr>,
    spans: &[Span],
    row: Row<'_>,
    params: &[Value],
    bytes: &mut usize,
) -> Result<Vec<Value>, Error> {
    let mut values = Vec::with_capacity(expressions.len());
    for (at, expr) in expressions.enumerate() {
        let value = spanned(eval(expr, row, params), spans.get(at))?;
        let held = hold(bytes, size_of::<Value>() + value.heap_bytes());
        spanned(held, spans.get(at))?;
        values.push(value);
    }
    Ok(values)
}

/// Refuses a value that its place cannot take, before any row is read.
pub fn check_parameters(plan: &QueryPlan, params: &[Value]) -> Result<(), Error> {
    let spans = &plan.spans;
    let clauses = plan.filter.iter().map(|e| (e, spans.filter.as_ref()));
    let keys = plan.group_by.iter().enumerate();
    let keys = keys.map(|(at, e)| (e, spans.group_by.get(at)));
    let arguments = plan.aggregates.iter().enumerate();
    let arguments =
        arguments.filter_map(|(at, a)| a.argument.as_ref().map(|e| (e, spans.aggregates.get(at))));
    let outputs = plan.outputs.iter().enumerate();
    let outputs = outputs.map(|(at, e)| (e, spans.outputs.get(at)));
    let order = plan.order.iter().enumerate();
    let order = order.map(|(at, key)| (&key.expr, spans.order.get(at)));
    let limit = plan.limit.iter().map(|e| (e, spans.limit.as_ref()));
    let offset = plan.offset.iter().map(|e| (e, spans.offset.as_ref()));
    let all = clauses.chain(keys).chain(arguments).chain(outputs);
    for (expr, span) in all.chain(order).chain(limit).chain(offset) {
        let mut found = Ok(());
        expr.visit(&mut |node| {
            if let ExprKind::Parameter(number) = node.kind
                && found.is_ok()
            {
                found = parameter(params, number, node.data_type).map(drop);
            }
        });
        spanned(found, span)?;
    }
    Ok(())
}

/// The value of parameter `number` as a value of `data_type`.
fn parameter(
    params: &[Value],
    number: u16,
    data_type: boundsdb_types::DataType,
) -> Result<Value, Error> {
    let value = params.get(usize::from(number)).ok_or_else(|| {
        let message = format!("parameter {} has no value", u32::from(number) + 1);
        Error::new(ErrorCode::InvalidArgument, message)
    })?;
    if value.heap_bytes() > limits::MAX_VALUE_BYTES {
        return Err(limit_exceeded("MAX_VALUE_BYTES", limits::MAX_VALUE_BYTES));
    }
    value.clone().widen(data_type)
}

/// The number of rows of `LIMIT` or `OFFSET`.
pub fn row_count(expr: &Expr, params: &[Value], span: Option<&Span>) -> Result<usize, Error> {
    let none = Row {
        fields: &[],
        values: &[],
    };
    let value = spanned(eval(expr, none, params), span)?;
    match value.numeric() {
        Some((number, 0)) if number >= 0 => Ok(usize::try_from(number).unwrap_or(usize::MAX)),
        _ => {
            let message = "a row count must be zero or more";
            let error = Error::new(ErrorCode::InvalidArgument, message);
            spanned(Err(error), span)
        }
    }
}

/// The result rows of `plan` over the rows of its table.
pub fn run<'a>(
    plan: &QueryPlan,
    rows: impl Iterator<Item = Row<'a>>,
    params: &[Value],
) -> Result<Vec<Vec<Value>>, Error> {
    run_by_clause(plan, rows, params).map_err(|failure| failure.error)
}

/// `run`, naming the clause of a failure.
pub fn run_by_clause<'a>(
    plan: &QueryPlan,
    rows: impl Iterator<Item = Row<'a>>,
    params: &[Value],
) -> Result<Vec<Vec<Value>>, Failure> {
    check_parameters(plan, params)?;
    let spans = &plan.spans;
    let limit = plan.limit.as_ref();
    let limit = limit.map(|e| row_count(e, params, spans.limit.as_ref()));
    let offset = plan.offset.as_ref();
    let offset = offset.map(|e| row_count(e, params, spans.offset.as_ref()));
    let window = (
        offset.transpose()?.unwrap_or(0),
        limit.transpose()?.unwrap_or(usize::MAX),
    );
    let filtered = rows.filter_map(|row| {
        let Some(filter) = &plan.filter else {
            return Some(Ok(row));
        };
        match spanned(eval(filter, row, params), spans.filter.as_ref()) {
            Ok(value) => (value == Value::Boolean(true)).then_some(Ok(row)),
            Err(error) => Some(Err(Failure {
                clause: Some(Clause::Filter),
                error,
            })),
        }
    });
    let mut bytes = 0;
    if !plan.grouped() {
        return select(plan, filtered, params, window, bytes);
    }
    let groups = aggregate::group(plan, filtered, params, &mut bytes)?;
    let width = plan.group_by.len() + plan.aggregates.len();
    let fields: Vec<FieldId> = (1..=width as u32).map(FieldId).collect();
    let rows = groups.iter().map(|values| {
        Ok(Row {
            fields: &fields,
            values,
        })
    });
    select(plan, rows, params, window, bytes).map_err(|mut failure| {
        // A field of a group row is a grouping key, which may be a column.
        if let Some(ColumnAt::Field(key)) = failure.error.unnamed_column {
            let key = plan.group_by.get(key.0 as usize - 1);
            failure.error.unnamed_column = key.and_then(|key| match key.kind {
                ExprKind::Field(field) => Some(ColumnAt::Field(field)),
                _ => None,
            });
        }
        failure
    })
}

/// Orders the rows, takes the window of them and evaluates the outputs of the
/// rows that are returned. Every row is read, so that an error in its filter or
/// sort keys is met whatever the window.
fn select<'a>(
    plan: &QueryPlan,
    rows: impl Iterator<Item = Result<Row<'a>, Failure>>,
    params: &[Value],
    (offset, limit): (usize, usize),
    mut bytes: usize,
) -> Result<Vec<Vec<Value>>, Failure> {
    let spans = &plan.spans;
    let output = |row, bytes: &mut usize| {
        hold(bytes, size_of::<Vec<Value>>())?;
        values(plan.outputs.iter(), &spans.outputs, row, params, bytes)
    };
    let mut found = Vec::new();
    if plan.order.is_empty() {
        for (at, row) in rows.enumerate() {
            let row = row?;
            if at >= offset && found.len() < limit {
                found.push(output(row, &mut bytes)?);
            }
        }
        return Ok(found);
    }
    // The least rows seen so far, as many as the window can reach.
    let keep = offset.saturating_add(limit);
    let mut least = BinaryHeap::new();
    for (at, row) in rows.enumerate() {
        let row = row?;
        hold(&mut bytes, size_of::<Sorted>())?;
        let before = bytes;
        let keys = plan.order.iter().map(|key| &key.expr);
        let keys = values(keys, &spans.order, row, params, &mut bytes)?;
        least.push(Sorted {
            keys,
            order: &plan.order,
            at,
            bytes: bytes - before,
            row,
        });
        if least.len() > keep
            && let Some(last) = least.pop()
        {
            bytes -= size_of::<Sorted>() + last.bytes;
        }
    }
    for (at, sorted) in least.into_sorted_vec().into_iter().enumerate() {
        // The keys are dropped here; the entries stay until the last one.
        bytes -= sorted.bytes;
        if at >= offset {
            found.push(output(sorted.row, &mut bytes)?);
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use boundsdb_binder::SortKey;
    use boundsdb_types::{DataType, TableId};

    use super::*;

    /// A plan with no clause but what a test sets.
    fn plan() -> QueryPlan {
        QueryPlan::totals(TableId(1), None, Vec::new()).unwrap()
    }

    fn count(rows: i128) -> Option<Expr> {
        let kind = ExprKind::Literal(Value::HugeInt(rows));
        Some(Expr::new(DataType::HugeInt, kind))
    }

    const EMPTY: Row<'static> = Row {
        fields: &[],
        values: &[],
    };

    /// Rows whose keys fit, but not with their entries, and then more rows than
    /// entries fit, of which one is kept. In the crate, because millions of rows
    /// are cheap only without a store.
    #[test]
    fn the_entries_of_a_sort_are_counted() {
        let fields = [FieldId(1)];
        let key = || SortKey {
            expr: Expr::new(DataType::BigInt, ExprKind::Field(fields[0])),
            descending: false,
            nulls_first: false,
        };
        // Ten keys, so that fewer rows reach the limit, and each row before
        // the last one, so that the heap has nothing to move.
        let mut sorted = plan();
        sorted.order = (0..10).map(|_| key()).collect();
        let entry = size_of::<Sorted>() + 10 * size_of::<Value>();
        let rows = limits::MAX_RESULT_BYTES / entry + 1;
        let ids: Vec<Value> = (0..rows as i64).rev().map(Value::BigInt).collect();
        let found = ids.iter().map(|id| Row {
            fields: &fields,
            values: std::slice::from_ref(id),
        });
        let error = run(&sorted, found, &[]).unwrap_err();
        assert_eq!(error.detail("limit"), Some("MAX_RESULT_BYTES"), "{error}");
        let literal = ExprKind::Literal(Value::Boolean(true));
        sorted.order.truncate(1);
        sorted.order[0].expr = Expr::new(DataType::Boolean, literal);
        sorted.limit = count(1);
        let rows = limits::MAX_RESULT_BYTES / size_of::<Sorted>() + 1;
        let found = run(&sorted, std::iter::repeat_n(EMPTY, rows), &[]).unwrap();
        assert_eq!(found.len(), 1);
    }

    /// Groups whose keys fit, but not with their entries, and no aggregate.
    #[test]
    fn the_entries_of_groups_are_counted() {
        let fields = [FieldId(1)];
        let key = Expr::new(DataType::BigInt, ExprKind::Field(fields[0]));
        let mut grouped = plan();
        // Twenty keys, so that fewer groups reach the limit.
        grouped.group_by = vec![key; 20];
        grouped.limit = count(0);
        let entry = size_of::<(Vec<Value>, usize)>() + size_of::<Vec<Value>>();
        let groups = limits::MAX_RESULT_BYTES / (entry + 20 * size_of::<Value>()) + 1;
        let ids: Vec<Value> = (0..groups as i64).map(Value::BigInt).collect();
        let rows = ids.iter().map(|id| Row {
            fields: &fields,
            values: std::slice::from_ref(id),
        });
        let error = run(&grouped, rows, &[]).unwrap_err();
        assert_eq!(error.detail("limit"), Some("MAX_RESULT_BYTES"), "{error}");
    }
}
