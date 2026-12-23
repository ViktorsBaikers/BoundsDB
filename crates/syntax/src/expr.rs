//! Expressions, loosest operator first. The recursive functions return boxes so
//! that the deepest allowed expression parses within a small stack.

use boundsdb_types::value::{MAX_DECIMAL_DIGITS, pow10};
use boundsdb_types::{AggregateFunction, BinaryOp, Error, ErrorCode, UnaryOp, Value};

use crate::ast::{Expr, ExprKind};
use crate::create::data_type;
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

/// The words that can follow the operand of a predicate.
const PREDICATES: [&str; 5] = ["is", "between", "in", "like", "not"];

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
    let start = c.start();
    let mut left = conjunction(c)?;
    while c.eat("or") {
        let right = conjunction(c)?;
        left = binary(c, BinaryOp::Or, left, right, start)?;
    }
    Ok(left)
}

fn conjunction(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    let mut left = negation(c)?;
    while c.eat("and") {
        let right = negation(c)?;
        left = binary(c, BinaryOp::And, left, right, start)?;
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
    if PREDICATES.iter().any(|k| c.is(k)) {
        return predicate(c, left, start);
    }
    let Some(&(_, op)) = COMPARISONS.iter().find(|(symbol, _)| c.is(symbol)) else {
        return Ok(left);
    };
    c.advance();
    if c.is("not") {
        return not_operand(c);
    }
    let right = additive(c)?;
    let expr = binary(c, op, left, right, start)?;
    if COMPARISONS.iter().any(|(symbol, _)| c.is(symbol)) {
        return Err(c.syntax("comparisons do not chain").into());
    }
    if PREDICATES.iter().any(|k| c.is(k)) {
        // PostgreSQL tests a comparison; it is read, then refused.
        let refusal = c.unsupported("a predicate of a comparison");
        one_predicate(c, expr, start)?;
        return Err(refusal.into());
    }
    Ok(expr)
}

/// `a = NOT b`, which PostgreSQL takes: the operand is read, then refused.
fn not_operand(c: &mut Cursor<'_>) -> Parsed {
    let refusal = c.unsupported("NOT as an operand");
    negation(c)?;
    Err(refusal.into())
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
            let digits = usize::from(MAX_DECIMAL_DIGITS);
            if fraction.len() > digits {
                return Err(c.unsupported("more than 38 fraction digits").into());
            }
            let scale = fraction.len() as u8;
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

/// The names of types, which PostgreSQL takes before a string.
const TYPE_NAMES: [&str; 32] = [
    "bigint",
    "bit",
    "bool",
    "boolean",
    "bytea",
    "bytes",
    "char",
    "character",
    "date",
    "decimal",
    "double",
    "float",
    "float4",
    "float8",
    "hugeint",
    "int",
    "int2",
    "int4",
    "int8",
    "integer",
    "interval",
    "json",
    "jsonb",
    "numeric",
    "real",
    "smallint",
    "text",
    "time",
    "timestamp",
    "timestamptz",
    "uuid",
    "varchar",
];

/// Whether a literal with its type before it, as `DATE '2024-01-01'`, or with a
/// prefix, as `E'x'`, stands here.
fn later_literal(c: &Cursor<'_>) -> bool {
    let text_at = |ahead| matches!(c.kind_at(ahead), TokenKind::Text(_));
    TYPE_NAMES.iter().any(|word| c.is(word)) && text_at(1)
        || ["b", "e", "n"].iter().any(|word| c.is(word)) && c.touches_next() && text_at(1)
        || c.follows(&["double", "precision"]) && text_at(2)
        || (c.is("time") || c.is("timestamp"))
            && (c.next_is("with") || c.next_is("without"))
            && c.ahead_is(2, "time")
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
    if later_literal(c) {
        return Err(c.unsupported("a literal with a type or a prefix").into());
    }
    if c.at_query() {
        return Err(c.unsupported("a subquery").into());
    }
    if c.is("(") {
        c.advance();
        let expr = nested(c)?;
        if c.is(",") && c.balanced() {
            return row_value(c);
        }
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
    if c.is(".") && !c.next_is("*") {
        c.advance();
        table = Some(name);
        name = c.name()?;
    }
    // `t.*` and `s.t.*` are forms of a later position.
    if c.is(".") && c.next_is("*") {
        c.advance();
        return Err(c.unsupported("every column of one table").into());
    }
    if c.is(".") && c.name_at(1) {
        return Err(c.unsupported("a name of three parts").into());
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
    } else if c.at_reserved() && !["all", "left", "right", "unique"].iter().any(|w| c.is(w)) {
        Err(c.syntax("expected a value").into())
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
    if c.is("order") && c.next_is("by") {
        return Err(c.unsupported("an ordered aggregate").into());
    }
    c.expect(")")?;
    if c.is("filter") || c.is("over") || c.is("within") && c.next_is("group") {
        return Err(c.unsupported("an aggregate filter or window").into());
    }
    node(c, ExprKind::Aggregate { function, argument }, start)
}

fn sum(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    c.expect("sum")?;
    c.expect("(")?;
    argument(c, AggregateFunction::Sum, start)
}

fn count(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    c.expect("count")?;
    c.expect("(")?;
    if c.eat("*") {
        return aggregate(c, AggregateFunction::Count, None, start);
    }
    argument(c, AggregateFunction::Count, start)
}

/// The one argument of `COUNT`, `SUM`, `MIN` or `MAX`, and what closes it.
fn argument(c: &mut Cursor<'_>, function: AggregateFunction, start: usize) -> Parsed {
    if c.is("distinct") {
        return Err(c.unsupported("DISTINCT").into());
    }
    if c.is("all") && c.value_at(1) {
        return Err(c.unsupported("ALL in an aggregate").into());
    }
    let argument = nested(c)?;
    aggregate(c, function, Some(argument), start)
}

fn extremum(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    let function = match c.eat("min") {
        true => AggregateFunction::Min,
        false => {
            c.expect("max")?;
            AggregateFunction::Max
        }
    };
    c.expect("(")?;
    argument(c, function, start)
}

/// Expressions between parentheses, one or more; the list opens at `(`.
fn list(c: &mut Cursor<'_>) -> Result<Vec<Expr>, Box<Error>> {
    c.expect("(")?;
    let mut items = Vec::new();
    loop {
        items.push(*nested(c)?);
        if !c.eat(",") {
            c.expect(")")?;
            return Ok(items);
        }
    }
}

fn coalesce(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    c.expect("coalesce")?;
    let items = list(c)?;
    node(c, ExprKind::Coalesce(items), start)
}

fn nullif(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    c.expect("nullif")?;
    c.expect("(")?;
    let first = nested(c)?;
    c.expect(",")?;
    let second = nested(c)?;
    c.expect(")")?;
    node(c, ExprKind::NullIf(first, second), start)
}

fn cast(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    c.expect("cast")?;
    c.expect("(")?;
    let operand = nested(c)?;
    c.expect("as")?;
    let data_type = data_type(c)?;
    c.expect(")")?;
    node(c, ExprKind::Cast { operand, data_type }, start)
}

fn parameter(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    if c.touches_next() && matches!(c.kind_at(1), TokenKind::Integer) {
        return Err(c.unsupported("a numbered parameter").into());
    }
    let number = c.parameter()?;
    node(c, ExprKind::Parameter(number), start)
}

fn not(c: &mut Cursor<'_>) -> Parsed {
    let start = c.start();
    c.expect("not")?;
    c.enter()?;
    let operand = negation(c)?;
    c.leave();
    let op = UnaryOp::Not;
    node(c, ExprKind::Unary { op, operand }, start)
}

/// `(a, b)` is read to its end, so that only a whole row value is refused as one.
fn row_value(c: &mut Cursor<'_>) -> Parsed {
    let refusal = c.unsupported("a row value");
    while c.eat(",") {
        nested(c)?;
    }
    c.expect(")")?;
    Err(refusal.into())
}

/// One predicate. Predicates and comparisons do not chain; where PostgreSQL goes
/// on, what follows is read and then refused.
fn predicate(c: &mut Cursor<'_>, operand: Box<Expr>, start: usize) -> Parsed {
    let tests_null = c.is("is");
    let expr = one_predicate(c, operand, start)?;
    let compared = COMPARISONS.iter().any(|(symbol, _)| c.is(symbol));
    let tested = PREDICATES.iter().any(|k| c.is(k));
    if compared || tested && (tests_null || c.is("is")) {
        let refusal = c.unsupported("going on from a predicate");
        if compared {
            c.advance();
            additive(c)?;
        } else {
            one_predicate(c, expr, start)?;
        }
        return Err(refusal.into());
    }
    if tested {
        return Err(c.syntax("predicates do not chain").into());
    }
    Ok(expr)
}

/// `IS NULL`, `BETWEEN` and `IN`, the last two possibly negated.
fn one_predicate(c: &mut Cursor<'_>, operand: Box<Expr>, start: usize) -> Parsed {
    let negated = c.eat("not");
    let expr = if !negated && c.eat("is") {
        is_null(c, operand, start)?
    } else if c.eat("between") {
        between(c, negated, operand, start)?
    } else if c.eat("in") {
        in_list(c, negated, operand, start)?
    } else if c.is("like") {
        return Err(c.unsupported("LIKE").into());
    } else {
        return Err(c.syntax("expected BETWEEN or IN").into());
    };
    Ok(expr)
}

fn is_null(c: &mut Cursor<'_>, operand: Box<Expr>, start: usize) -> Parsed {
    let negated = c.eat("not");
    // No reader of SQL has `IS` end here.
    let never = [
        ";", ")", ",", "and", "as", "else", "end", "from", "group", "is", "limit", "not", "or",
        "order", "then", "where",
    ];
    if c.at_end() || never.iter().any(|word| c.is(word)) {
        return Err(c.syntax("expected NULL").into());
    }
    if !c.is("null") {
        return Err(c.unsupported("IS with anything but NULL").into());
    }
    c.advance();
    node(c, ExprKind::IsNull { negated, operand }, start)
}

fn between(c: &mut Cursor<'_>, negated: bool, operand: Box<Expr>, start: usize) -> Parsed {
    if (c.is("symmetric") || c.is("asymmetric")) && c.value_at(1) {
        return Err(c.unsupported_words("BETWEEN SYMMETRIC", 1, 0).into());
    }
    let low = additive(c)?;
    c.expect("and")?;
    let high = additive(c)?;
    let kind = ExprKind::Between {
        negated,
        operand,
        low,
        high,
    };
    node(c, kind, start)
}

fn in_list(c: &mut Cursor<'_>, negated: bool, operand: Box<Expr>, start: usize) -> Parsed {
    if c.at_query() {
        return Err(c.unsupported("a subquery").into());
    }
    let items = list(c)?;
    let kind = ExprKind::In {
        negated,
        operand,
        items,
    };
    node(c, kind, start)
}
