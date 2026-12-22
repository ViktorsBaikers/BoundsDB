use boundsdb_binder::Aggregate;
use boundsdb_types::value::pow10;
use boundsdb_types::{AggregateFunction, DataType, Error, ErrorCode, Expr, Row, Value, Wide};

use crate::eval;

pub(crate) enum Accumulator<'a> {
    Count(i64),
    Sum {
        argument: &'a Expr,
        data_type: DataType,
        /// `None` until a value that is not null.
        total: Option<Wide>,
    },
}

impl<'a> Accumulator<'a> {
    pub fn new(aggregate: &'a Aggregate) -> Result<Accumulator<'a>, Error> {
        match (aggregate.function, &aggregate.argument) {
            (AggregateFunction::Count, None) => Ok(Accumulator::Count(0)),
            (AggregateFunction::Sum, Some(argument)) => Ok(Accumulator::Sum {
                argument,
                data_type: aggregate.data_type,
                total: None,
            }),
            _ => Err(Error::new(
                ErrorCode::Unsupported,
                "this aggregate is not supported",
            )),
        }
    }

    pub fn add(&mut self, row: Row<'_>, params: &[Value]) -> Result<(), Error> {
        match self {
            Accumulator::Count(count) => *count += 1,
            Accumulator::Sum {
                argument,
                data_type,
                total,
            } => {
                let value = eval(argument, row, params)?;
                if value.is_null() {
                    return Ok(());
                }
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
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Value, Error> {
        match self {
            Accumulator::Count(count) => Ok(Value::BigInt(count)),
            Accumulator::Sum {
                data_type, total, ..
            } => total.map_or(Ok(Value::Null), |total| Value::from_wide(total, data_type)),
        }
    }
}
