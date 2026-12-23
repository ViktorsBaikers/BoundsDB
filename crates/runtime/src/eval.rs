use std::cmp::Ordering;

use boundsdb_types::value::pow10;
use boundsdb_types::{
    BinaryOp, ColumnAt, DataType, Error, ErrorCode, Expr, ExprKind, Row, UnaryOp, Value, Wide,
};

use crate::parameter;

fn mismatch() -> Error {
    Error::new(
        ErrorCode::TypeMismatch,
        "an operator does not take these values",
    )
}

/// The value of a bound expression for one row.
pub fn eval(expression: &Expr, row: Row<'_>, params: &[Value]) -> Result<Value, Error> {
    let data_type = expression.data_type;
    let value = |of: &Expr| eval(of, row, params);
    match &expression.kind {
        ExprKind::Literal(value) => Ok(value.clone()),
        ExprKind::Field(field) => row
            .get(*field)
            .cloned()
            .ok_or_else(|| Error::new(ErrorCode::Corrupt, format!("a row lacks field {field}"))),
        ExprKind::Parameter(number) => parameter(params, *number, data_type),
        ExprKind::Unary(UnaryOp::Negate, operand) => negate(value(operand)?, data_type),
        ExprKind::Unary(UnaryOp::Not, operand) => {
            Ok(boolean(truth(&value(operand)?).map(|found| !found)))
        }
        ExprKind::Binary(op @ (BinaryOp::And | BinaryOp::Or), left, right) => {
            // The value of one operand that decides alone.
            let decides = *op == BinaryOp::Or;
            let left = truth(&value(left)?);
            if left == Some(decides) {
                return Ok(Value::Boolean(decides));
            }
            let right = truth(&value(right)?);
            Ok(match right == Some(decides) {
                true => Value::Boolean(decides),
                false => boolean(left.and(right).map(|_| !decides)),
            })
        }
        ExprKind::Binary(op, left, right) => binary(*op, value(left)?, value(right)?, data_type),
        ExprKind::Case { arms, otherwise } => {
            for (when, then) in arms {
                if value(when)? == Value::Boolean(true) {
                    return value(then)?.widen(data_type);
                }
            }
            match otherwise {
                Some(otherwise) => value(otherwise)?.widen(data_type),
                None => Ok(Value::Null),
            }
        }
        ExprKind::Cast(operand) => value(operand)?.cast(data_type).map_err(|mut error| {
            if let ExprKind::Field(field) = operand.kind {
                error.unnamed_column = Some(ColumnAt::Field(field));
            }
            error
        }),
        ExprKind::Coalesce(items) => {
            for item in items {
                let found = value(item)?;
                if !found.is_null() {
                    return found.widen(data_type);
                }
            }
            Ok(Value::Null)
        }
        ExprKind::NullIf(first, second) => {
            let (first, second) = (value(first)?, value(second)?);
            Ok(match first.compare(&second) {
                Some(Ordering::Equal) => Value::Null,
                _ => first,
            })
        }
        ExprKind::In(operand, items) => in_list(operand, items, row, params),
        ExprKind::IsNull { negated, operand } => {
            Ok(Value::Boolean(value(operand)?.is_null() != *negated))
        }
        ExprKind::Between {
            negated,
            operand,
            low,
            high,
        } => {
            let (operand, low, high) = (value(operand)?, value(low)?, value(high)?);
            Ok(between(&operand, &low, &high, *negated))
        }
    }
}

fn truth(value: &Value) -> Option<bool> {
    match value {
        &Value::Boolean(found) => Some(found),
        _ => None,
    }
}

/// A truth value, where unknown is `NULL`.
fn boolean(value: Option<bool>) -> Value {
    value.map_or(Value::Null, Value::Boolean)
}

fn negate(value: Value, data_type: DataType) -> Result<Value, Error> {
    if value.is_null() {
        return Ok(value);
    }
    let (number, _) = value.numeric().ok_or_else(mismatch)?;
    Value::from_wide(Wide::product(number, -1), data_type)
}

fn binary(op: BinaryOp, left: Value, right: Value, data_type: DataType) -> Result<Value, Error> {
    if left.is_null() || right.is_null() {
        Ok(Value::Null)
    } else if op.is_arithmetic() {
        arithmetic(op, &left, &right, data_type)
    } else {
        let order = left.compare(&right).ok_or_else(mismatch)?;
        Ok(Value::Boolean(holds(op, order)))
    }
}

/// True when an item equals the operand, else unknown when a `NULL` was met.
fn in_list(operand: &Expr, items: &[Expr], row: Row<'_>, params: &[Value]) -> Result<Value, Error> {
    let operand = eval(operand, row, params)?;
    let mut found = Some(false);
    for item in items {
        let item = eval(item, row, params)?;
        match operand.compare(&item) {
            Some(Ordering::Equal) => found = Some(true),
            Some(_) => {}
            None if found == Some(false) => found = None,
            None => {}
        }
    }
    Ok(boolean(found))
}

/// `low <= operand AND operand <= high`, or its negation.
fn between(operand: &Value, low: &Value, high: &Value, negated: bool) -> Value {
    let above = operand.compare(low).map(Ordering::is_ge);
    let below = operand.compare(high).map(Ordering::is_le);
    let within = match (above, below) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        _ => above.and(below),
    };
    boolean(within.map(|within| within != negated))
}

fn holds(op: BinaryOp, order: Ordering) -> bool {
    match op {
        BinaryOp::Equal => order.is_eq(),
        BinaryOp::NotEqual => order.is_ne(),
        BinaryOp::Less => order.is_lt(),
        BinaryOp::LessEqual => order.is_le(),
        BinaryOp::Greater => order.is_gt(),
        _ => order.is_ge(),
    }
}

/// Exact in 256 bits, then checked once against the result type.
fn arithmetic(
    op: BinaryOp,
    left: &Value,
    right: &Value,
    data_type: DataType,
) -> Result<Value, Error> {
    let (a, x) = left.numeric().ok_or_else(mismatch)?;
    let (b, y) = right.numeric().ok_or_else(mismatch)?;
    let scale = data_type.scale();
    let result = if op == BinaryOp::Multiply {
        if u16::from(x) + u16::from(y) != u16::from(scale) {
            return Err(mismatch());
        }
        Some(Wide::product(a, b))
    } else {
        if x > scale || y > scale {
            return Err(mismatch());
        }
        let a = Wide::product(a, pow10(scale - x));
        let b = Wide::product(b, pow10(scale - y));
        match op {
            BinaryOp::Add => a.checked_add(b),
            _ => a.checked_sub(b),
        }
    };
    let overflow = || Error::new(ErrorCode::ArithmeticOverflow, "a result does not fit");
    Value::from_wide(result.ok_or_else(overflow)?, data_type)
}
