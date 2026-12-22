use std::cmp::Ordering;

use boundsdb_types::value::pow10;
use boundsdb_types::{
    BinaryOp, DataType, Error, ErrorCode, Expr, ExprKind, Row, UnaryOp, Value, Wide,
};

fn mismatch() -> Error {
    Error::new(
        ErrorCode::TypeMismatch,
        "an operator does not take these values",
    )
}

fn unsupported(what: &str) -> Error {
    let message = format!("{what} is not supported");
    Error::new(ErrorCode::Unsupported, message)
}

/// The value of a bound expression for one row.
#[allow(
    clippy::only_used_in_recursion,
    reason = "the parameter form is still refused"
)]
pub fn eval(expression: &Expr, row: Row<'_>, params: &[Value]) -> Result<Value, Error> {
    let data_type = expression.data_type;
    match &expression.kind {
        ExprKind::Literal(value) => Ok(value.clone()),
        ExprKind::Field(field) => row
            .get(*field)
            .cloned()
            .ok_or_else(|| Error::new(ErrorCode::Corrupt, format!("a row lacks field {field}"))),
        ExprKind::Unary(UnaryOp::Negate, operand) => {
            let value = eval(operand, row, params)?;
            if value.is_null() {
                return Ok(value);
            }
            let (number, _) = value.numeric().ok_or_else(mismatch)?;
            Value::from_wide(Wide::product(number, -1), data_type)
        }
        ExprKind::Unary(UnaryOp::Not, _) => Err(unsupported("NOT")),
        ExprKind::Binary(BinaryOp::And | BinaryOp::Or, ..) => Err(unsupported("AND and OR")),
        ExprKind::Binary(op, left, right) => {
            let left = eval(left, row, params)?;
            let right = eval(right, row, params)?;
            if left.is_null() || right.is_null() {
                Ok(Value::Null)
            } else if op.is_arithmetic() {
                arithmetic(*op, &left, &right, data_type)
            } else {
                let order = left.compare(&right).ok_or_else(mismatch)?;
                Ok(Value::Boolean(holds(*op, order)))
            }
        }
        ExprKind::Case { arms, otherwise } => {
            for (when, then) in arms {
                if eval(when, row, params)? == Value::Boolean(true) {
                    return eval(then, row, params)?.widen(data_type);
                }
            }
            match otherwise {
                Some(otherwise) => eval(otherwise, row, params)?.widen(data_type),
                None => Ok(Value::Null),
            }
        }
        ExprKind::Parameter(_) => Err(unsupported("a parameter")),
        ExprKind::Cast(_) => Err(unsupported("CAST")),
        ExprKind::Coalesce(_) => Err(unsupported("COALESCE")),
        ExprKind::NullIf(..) => Err(unsupported("NULLIF")),
        ExprKind::In(..) => Err(unsupported("IN")),
        ExprKind::IsNull { .. } => Err(unsupported("IS NULL")),
        ExprKind::Between { .. } => Err(unsupported("BETWEEN")),
    }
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
