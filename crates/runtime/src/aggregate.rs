use std::cmp::Ordering;
use std::collections::HashMap;

use boundsdb_binder::{Aggregate, QueryPlan};
use boundsdb_types::value::pow10;
use boundsdb_types::{AggregateFunction, DataType, Error, ErrorCode, Row, Value, Wide};

use crate::{Clause, Failure, eval, hold, spanned, values};

/// The running result of one aggregate in one group.
enum State {
    Count(i64),
    /// `None` until a value that is not null, as `Min` and `Max` are.
    Sum(Option<Wide>),
    Min(Option<Value>),
    Max(Option<Value>),
}

impl State {
    fn new(aggregate: &Aggregate) -> State {
        match aggregate.function {
            AggregateFunction::Count => State::Count(0),
            AggregateFunction::Sum => State::Sum(None),
            AggregateFunction::Min => State::Min(None),
            AggregateFunction::Max => State::Max(None),
        }
    }

    /// Takes a value that is not null into a result of `data_type`.
    fn add(&mut self, value: Value, data_type: DataType, bytes: &mut usize) -> Result<(), Error> {
        match self {
            State::Count(count) => *count += 1,
            State::Sum(total) => {
                let scale = data_type.scale();
                let (number, from) = value
                    .numeric()
                    .filter(|&(_, from)| from <= scale)
                    .ok_or_else(|| Error::new(ErrorCode::TypeMismatch, "SUM needs a number"))?;
                let number = Wide::product(number, pow10(scale - from));
                let sum = total.unwrap_or_default().checked_add(number);
                *total = Some(sum.ok_or_else(|| {
                    Error::new(ErrorCode::ArithmeticOverflow, "a sum does not fit")
                })?);
            }
            State::Min(found) => keep(found, value, Ordering::Less, bytes)?,
            State::Max(found) => keep(found, value, Ordering::Greater, bytes)?,
        }
        Ok(())
    }

    fn finish(self, data_type: DataType) -> Result<Value, Error> {
        match self {
            State::Count(count) => Ok(Value::BigInt(count)),
            State::Sum(total) => {
                total.map_or(Ok(Value::Null), |total| Value::from_wide(total, data_type))
            }
            State::Min(found) | State::Max(found) => Ok(found.unwrap_or(Value::Null)),
        }
    }
}

/// Replaces the value of a `MIN` or `MAX` by one that is further `wanted`.
fn keep(
    found: &mut Option<Value>,
    value: Value,
    wanted: Ordering,
    bytes: &mut usize,
) -> Result<(), Error> {
    if let Some(old) = found
        && value.compare(old) != Some(wanted)
    {
        return Ok(());
    }
    *bytes -= found.as_ref().map_or(0, Value::heap_bytes);
    hold(bytes, value.heap_bytes())?;
    *found = Some(value);
    Ok(())
}

/// An error of the aggregate at `number`.
fn of(number: usize) -> impl FnOnce(Error) -> Failure {
    move |error| Failure {
        clause: Some(Clause::Aggregate(number)),
        error,
    }
}

/// One row for each group, its keys and then its aggregates, in the order in
/// which the groups appeared. Without keys there is one group, also of no rows.
pub(crate) fn group<'a>(
    plan: &QueryPlan,
    rows: impl Iterator<Item = Result<Row<'a>, Failure>>,
    params: &[Value],
    bytes: &mut usize,
) -> Result<Vec<Vec<Value>>, Failure> {
    let width = plan.aggregates.len();
    let fresh = || plan.aggregates.iter().map(State::new);
    let mut groups: HashMap<Vec<Value>, usize> = HashMap::new();
    // `width` states for each group, one group after another.
    let mut states = Vec::new();
    // What a group holds beside its key values: its entry in the map, then its
    // row, and a state and a value for each aggregate.
    let entry = size_of::<(Vec<Value>, usize)>()
        + size_of::<Vec<Value>>()
        + width * (size_of::<State>() + size_of::<Value>());
    if plan.group_by.is_empty() {
        hold(bytes, entry)?;
        groups.insert(Vec::new(), 0);
        states.extend(fresh());
    }
    for row in rows {
        let row = row?;
        let mut held = *bytes;
        let keys = plan.group_by.iter();
        let key = values(keys, &plan.spans.group_by, row, params, &mut held)?;
        let at = match groups.get(&key) {
            Some(&at) => at,
            None => {
                hold(&mut held, entry)?;
                *bytes = held;
                let at = groups.len();
                groups.insert(key, at);
                states.extend(fresh());
                at
            }
        };
        let own = &mut states[at * width..];
        for (number, (aggregate, state)) in plan.aggregates.iter().zip(own).enumerate() {
            let span = plan.spans.aggregates.get(number);
            let value = match &aggregate.argument {
                Some(argument) => spanned(eval(argument, row, params), span).map_err(of(number))?,
                None => Value::Boolean(true),
            };
            if !value.is_null() {
                let added = state.add(value, aggregate.data_type, bytes);
                spanned(added, span).map_err(of(number))?;
            }
        }
    }
    let mut found = vec![Vec::new(); groups.len()];
    for (key, at) in groups {
        found[at] = key;
    }
    let mut states = states.into_iter();
    for row in &mut found {
        row.reserve_exact(width);
        for (number, aggregate) in plan.aggregates.iter().enumerate() {
            let state = states.next().expect("a state for each aggregate");
            let value = state.finish(aggregate.data_type);
            row.push(spanned(value, plan.spans.aggregates.get(number)).map_err(of(number))?);
        }
    }
    Ok(found)
}
