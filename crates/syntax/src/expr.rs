//! Expressions, loosest operator first. The recursive functions return boxes so
//! that the deepest allowed expression parses within a small stack.

use boundsdb_types::value::{MAX_DECIMAL_DIGITS, pow10};
use boundsdb_types::{AggregateFunction, BinaryOp, Error, ErrorCode, UnaryOp, Value};

use crate::ast::{Expr, ExprKind};
use crate::cursor::Cursor;
use crate::lexer::TokenKind;

const COMPARISONS: [(&str, BinaryOp); 7] = [
    ("=", BinaryOp::Equal),
    ("<>", BinaryOp::NotEqual),
    ("!=", BinaryOp::NotEqual),
    ("<", BinaryOp::Less),
    ("<=", BinaryOp::LessEqual),
    (">", BinaryOp::Greater),
    (">=", BinaryOp::GreaterEqual),
];

type Parsed = Result<Box<Expr>, Box<Error>>;

pub(crate) fn expression(c: &mut Cursor<'_>) -> Result<Expr, Error> {
    match nested(c) {
        Ok(expr) => Ok(*expr),
        Err(error) => Err(*error),
    }
}

fn nested(c: &mut Cursor<'_>) -> Parsed {
    c.enter()?;
    let expr = disjunction(c)?;
    c.leave();
    Ok(expr)
}

fn node(c: &mut Cursor<'_>, kind: ExprKind, start: usize) -> Parsed {
    Ok(Box::new(c.node(kind, start)?))
}

fn disjunction(c: &mut Cursor<'_>) -> Parsed {
    let left = conjunction(c)?;
    if c.is("or") {
        return or(c);
    }
    Ok(left)
}

fn conjunction(c: &mut Cursor<'_>) -> Parsed {
    let left = negation(c)?;
    if c.is("and") {
        return and(c);
    }
    Ok(left)
}

fn negation(c: &mut Cursor<'_>) -> Parsed {
    if c.is("not") {
        return not(c);
    }
    comparison(c)
}

fn comparison(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    let left = additive(c)?;
    if ["is", "between", "in", "like", "not"]
        .iter()
        .any(|k| c.is(k))
    {
        return predicate(c);
    }
    let Some(&(_, op)) = COMPARISONS.iter().find(|(symbol, _)| c.is(symbol)) else {
        return Ok(left);
    };
    c.advance();
    let right = additive(c)?;
    let expr = binary(c, op, left, right, start)?;
    if COMPARISONS.iter().any(|(symbol, _)| c.is(symbol)) {
        return Err(c.syntax("comparisons do not chain").into());
    }
    Ok(expr)
}

fn binary(
    c: &mut Cursor<'_>,
    op: BinaryOp,
    left: Box<Expr>,
    right: Box<Expr>,
    start: usize,
) -> Parsed {
    node(c, ExprKind::Binary { op, left, right }, start)
}

fn additive(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    let mut left = multiplicative(c)?;
    loop {
        let op = if c.is("+") {
            BinaryOp::Add
        } else if c.is("-") {
            BinaryOp::Subtract
        } else if c.is("||") {
            return Err(c.unsupported("concatenation").into());
        } else {
            return Ok(left);
        };
        c.advance();
        let right = multiplicative(c)?;
        left = binary(c, op, left, right, start)?;
    }
}

fn multiplicative(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    let mut left = unary(c)?;
    loop {
        if c.is("/") || c.is("%") {
            return Err(c.unsupported("division").into());
        }
        if !c.eat("*") {
            return Ok(left);
        }
        let right = unary(c)?;
        left = binary(c, BinaryOp::Multiply, left, right, start)?;
    }
}

fn unary(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    if c.is("+") {
        return Err(c.unsupported("a unary plus").into());
    }
    if !c.eat("-") {
        return primary(c);
    }
    // A sign on a number is part of it, so that the lowest value of a type can be written.
    if matches!(c.kind(), TokenKind::Integer | TokenKind::Decimal) {
        return number(c, start, "-");
    }
    c.enter()?;
    let operand = unary(c)?;
    c.leave();
    let op = UnaryOp::Negate;
    node(c, ExprKind::Unary { op, operand }, start)
}

fn overflow(c: &Cursor<'_>) -> Error {
    let mut error = Error::new(
        ErrorCode::ArithmeticOverflow,
        "a number does not fit its type",
    );
    error.span = Some(c.span());
    error
}

/// An integer is `BIGINT`, or `HUGEINT` when larger; a fraction is `DECIMAL`
/// with its written scale.
fn number(c: &mut Cursor<'_>, start: usize, sign: &str) -> Parsed {
    let text = format!("{sign}{}", c.raw());
    let value = match c.kind() {
        TokenKind::Decimal => {
            let (whole, fraction) = text.split_once('.').expect("a decimal has a point");
            let scale = u8::try_from(fraction.len())
                .ok()
                .filter(|&scale| scale <= MAX_DECIMAL_DIGITS)
                .ok_or_else(|| overflow(c))?;
            let unscaled: i128 = format!("{whole}{fraction}")
                .parse()
                .map_err(|_| overflow(c))?;
            if unscaled.unsigned_abs() >= pow10(MAX_DECIMAL_DIGITS) as u128 {
                return Err(overflow(c).into());
            }
            Value::Decimal { unscaled, scale }
        }
        _ => match text.parse() {
            Ok(small) => Value::BigInt(small),
            Err(_) => Value::HugeInt(text.parse().map_err(|_| overflow(c))?),
        },
    };
    c.advance();
    node(c, ExprKind::Literal(value), start)
}

fn literal(c: &mut Cursor<'_>, value: Value) -> Parsed {
    let start = c.start();
    c.advance();
    node(c, ExprKind::Literal(value), start)
}

fn primary(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    match c.kind() {
        TokenKind::Integer | TokenKind::Decimal => return number(c, start, ""),
        TokenKind::Exponent => return Err(c.unsupported("exponent notation").into()),
        TokenKind::Text(text) => {
            let value = Value::Text(text.clone());
            return literal(c, value);
        }
        TokenKind::Bytes(bytes) => {
            let value = Value::Bytes(bytes.clone());
            return literal(c, value);
        }
        TokenKind::Question => return parameter(c),
        _ => {}
    }
    if c.is("(") {
        if c.next_is("select") {
            return Err(c.unsupported("a subquery").into());
        }
        c.advance();
        let expr = nested(c)?;
        c.expect(")")?;
        return Ok(expr);
    }
    if c.is("null") {
        return literal(c, Value::Null);
    }
    if c.is("true") || c.is("false") {
        let value = Value::Boolean(c.is("true"));
        return literal(c, value);
    }
    if c.is("case") {
        return case(c);
    }
    if c.is("cast") {
        return cast(c);
    }
    if c.is("exists") {
        return Err(c.unsupported("a subquery").into());
    }
    if *c.kind() == TokenKind::Word && c.next_is("(") {
        return call(c);
    }
    let mut name = c.name()?;
    let mut table = None;
    if c.eat(".") {
        table = Some(name);
        name = c.name()?;
    }
    node(c, ExprKind::Column { table, name }, start)
}

fn case(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    c.expect("case")?;
    let operand = match c.is("when") {
        true => None,
        false => Some(nested(c)?),
    };
    let mut arms = Vec::new();
    while c.eat("when") {
        let when = nested(c)?;
        c.expect("then")?;
        arms.push((*when, *nested(c)?));
    }
    if arms.is_empty() {
        return Err(c.syntax("expected WHEN").into());
    }
    let otherwise = match c.eat("else") {
        true => Some(nested(c)?),
        false => None,
    };
    c.expect("end")?;
    let kind = ExprKind::Case {
        operand,
        arms,
        otherwise,
    };
    node(c, kind, start)
}

fn call(c: &mut Cursor<'_>) -> Parsed {
    if c.is("sum") {
        sum(c)
    } else if c.is("count") {
        count(c)
    } else if c.is("min") || c.is("max") {
        extremum(c)
    } else if c.is("coalesce") {
        coalesce(c)
    } else if c.is("nullif") {
        nullif(c)
    } else {
        Err(c.unsupported("this function").into())
    }
}

fn aggregate(
    c: &mut Cursor<'_>,
    function: AggregateFunction,
    argument: Option<Box<Expr>>,
    start: usize,
) -> Parsed {
    c.expect(")")?;
    if c.is("filter") || c.is("over") {
        return Err(c.unsupported("an aggregate filter or window").into());
    }
    node(c, ExprKind::Aggregate { function, argument }, start)
}

fn sum(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    c.expect("sum")?;
    c.expect("(")?;
    if c.is("distinct") {
        return Err(c.unsupported("DISTINCT").into());
    }
    let argument = nested(c)?;
    aggregate(c, AggregateFunction::Sum, Some(argument), start)
}

fn count(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    c.expect("count")?;
    c.expect("(")?;
    if !c.eat("*") {
        return count_expression(c);
    }
    aggregate(c, AggregateFunction::Count, None, start)
}

fn count_expression(c: &mut Cursor<'_>) -> Parsed {
    Err(c.unsupported("COUNT of an expression").into())
}

fn extremum(c: &mut Cursor<'_>) -> Parsed {
    Err(c.unsupported("MIN and MAX").into())
}

fn coalesce(c: &mut Cursor<'_>) -> Parsed {
    Err(c.unsupported("COALESCE").into())
}

fn nullif(c: &mut Cursor<'_>) -> Parsed {
    Err(c.unsupported("NULLIF").into())
}

fn cast(c: &mut Cursor<'_>) -> Parsed {
    Err(c.unsupported("CAST").into())
}

fn parameter(c: &mut Cursor<'_>) -> Parsed {
    Err(c.unsupported("a parameter").into())
}

fn or(c: &mut Cursor<'_>) -> Parsed {
    Err(c.unsupported("OR").into())
}

fn and(c: &mut Cursor<'_>) -> Parsed {
    Err(c.unsupported("AND").into())
}

fn not(c: &mut Cursor<'_>) -> Parsed {
    Err(c.unsupported("NOT").into())
}

/// `IS NULL`, `BETWEEN` and `IN`, each possibly negated.
fn predicate(c: &mut Cursor<'_>) -> Parsed {
    Err(c.unsupported("this predicate").into())
}
