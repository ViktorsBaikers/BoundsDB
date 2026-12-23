use std::fmt::Write;

use crate::limits::{MAX_EXPR_DEPTH, MAX_EXPR_NODES};
use crate::value::{MAX_DECIMAL_DIGITS, pow10};
use crate::{DataType, Error, ErrorCode, FieldId, Reader, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Negate = 1,
    Not = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add = 1,
    Subtract = 2,
    Multiply = 3,
    Equal = 4,
    NotEqual = 5,
    Less = 6,
    LessEqual = 7,
    Greater = 8,
    GreaterEqual = 9,
    And = 10,
    Or = 11,
}

const BINARY: [(BinaryOp, &str); 11] = [
    (BinaryOp::Add, "+"),
    (BinaryOp::Subtract, "-"),
    (BinaryOp::Multiply, "*"),
    (BinaryOp::Equal, "="),
    (BinaryOp::NotEqual, "<>"),
    (BinaryOp::Less, "<"),
    (BinaryOp::LessEqual, "<="),
    (BinaryOp::Greater, ">"),
    (BinaryOp::GreaterEqual, ">="),
    (BinaryOp::And, "AND"),
    (BinaryOp::Or, "OR"),
];

impl BinaryOp {
    pub fn symbol(self) -> &'static str {
        BINARY[self as usize - 1].1
    }

    pub fn is_arithmetic(self) -> bool {
        matches!(
            self,
            BinaryOp::Add | BinaryOp::Subtract | BinaryOp::Multiply
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateFunction {
    Count,
    Sum,
    Min,
    Max,
}

// The type rules of A8. The binder types with them, and a `CHECK` read from a
// file is held to them.

/// The type that holds values of both.
pub fn unify(a: DataType, b: DataType) -> Option<DataType> {
    if a == b {
        return Some(a);
    }
    if a.is_integer() && b.is_integer() {
        return Some(DataType::HugeInt);
    }
    (a.is_numeric() && b.is_numeric()).then(|| decimal(a.scale().max(b.scale())))
}

fn decimal(scale: u8) -> DataType {
    DataType::Decimal {
        precision: MAX_DECIMAL_DIGITS,
        scale,
    }
}

/// Whether a `CAST` between these types is supported: it loses no digit of the
/// scale by the types alone.
pub fn castable(from: DataType, to: DataType) -> bool {
    from == to
        || (from.is_numeric() && to.is_numeric() && to.scale() >= from.scale())
        || (from == DataType::Text && to != DataType::Bytes)
        || (to == DataType::Text && from != DataType::Bytes)
        || (from == DataType::Date && to == DataType::Timestamp)
}

/// The type of a literal that is not `NULL`; a `NULL` takes that of its place.
pub fn literal_type(value: &Value) -> Option<DataType> {
    match value {
        &Value::Decimal { unscaled, scale } => {
            let magnitude = unscaled.unsigned_abs();
            let digits = (1..MAX_DECIMAL_DIGITS).find(|&d| magnitude < pow10(d) as u128);
            let precision = digits.unwrap_or(MAX_DECIMAL_DIGITS).max(scale);
            Some(DataType::Decimal { precision, scale })
        }
        other => other.data_type(),
    }
}

/// The type of `SUM` over `argument`, and of its negation.
pub fn sum_type(argument: DataType) -> Option<DataType> {
    if argument.is_integer() {
        return Some(DataType::HugeInt);
    }
    argument.is_numeric().then(|| decimal(argument.scale()))
}

/// The type of `a op b` for `+`, `-` and `*`; `None` unless both are numbers.
/// The scale of a product can pass `MAX_DECIMAL_DIGITS`, which no stored type
/// has and the binder refuses.
pub fn arithmetic_type(op: BinaryOp, a: DataType, b: DataType) -> Option<DataType> {
    if a.is_integer() && b.is_integer() {
        return Some(DataType::HugeInt);
    }
    (a.is_numeric() && b.is_numeric()).then(|| match op {
        BinaryOp::Multiply => decimal(a.scale() + b.scale()),
        _ => decimal(a.scale().max(b.scale())),
    })
}

/// A bound expression. `data_type` is the type of its result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expr {
    pub data_type: DataType,
    pub kind: ExprKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprKind {
    Literal(Value),
    Field(FieldId),
    /// Zero-based. Never stored in a file.
    Parameter(u16),
    Unary(UnaryOp, Box<Expr>),
    Binary(BinaryOp, Box<Expr>, Box<Expr>),
    /// A `CASE` with an operand is stored as `=` conditions.
    Case {
        arms: Vec<(Expr, Expr)>,
        otherwise: Option<Box<Expr>>,
    },
    Cast(Box<Expr>),
    Coalesce(Vec<Expr>),
    NullIf(Box<Expr>, Box<Expr>),
    In(Box<Expr>, Vec<Expr>),
    IsNull {
        negated: bool,
        operand: Box<Expr>,
    },
    Between {
        negated: bool,
        operand: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
    },
}

impl Expr {
    pub fn new(data_type: DataType, kind: ExprKind) -> Expr {
        Expr { data_type, kind }
    }

    /// The direct operands, in stored order.
    pub fn children(&self) -> Vec<&Expr> {
        match &self.kind {
            ExprKind::Literal(_) | ExprKind::Field(_) | ExprKind::Parameter(_) => Vec::new(),
            ExprKind::Unary(_, a) | ExprKind::Cast(a) | ExprKind::IsNull { operand: a, .. } => {
                vec![a]
            }
            ExprKind::Binary(_, a, b) | ExprKind::NullIf(a, b) => vec![a, b],
            ExprKind::Case { arms, otherwise } => {
                let arms = arms.iter().flat_map(|(when, then)| [when, then]);
                arms.chain(otherwise.as_deref()).collect()
            }
            ExprKind::Coalesce(items) => items.iter().collect(),
            ExprKind::In(operand, items) => std::iter::once(&**operand).chain(items).collect(),
            ExprKind::Between {
                operand, low, high, ..
            } => vec![operand, low, high],
        }
    }

    /// The tree depth and the node count.
    pub fn measure(&self) -> (usize, usize) {
        self.children()
            .iter()
            .fold((1, 1), |(depth, nodes), child| {
                let (below, within) = child.measure();
                (depth.max(below + 1), nodes + within)
            })
    }

    /// Calls `visit` on this node and every node below it.
    pub fn visit(&self, visit: &mut dyn FnMut(&Expr)) {
        visit(self);
        for child in self.children() {
            child.visit(visit);
        }
    }

    /// Whether every node is typed as the binder types it (A3). The type of a
    /// field is for the catalog, which knows the column.
    pub fn well_typed(&self) -> bool {
        self.always_null().is_some()
    }

    /// Whether the node is `NULL` for every row: a `NULL`, or a `CASE`,
    /// `COALESCE` or `NULLIF` whose results all are. `None` for an ill-typed node.
    fn always_null(&self) -> Option<bool> {
        let blank = self.children().into_iter().map(Expr::always_null);
        let blank = blank.collect::<Option<Vec<bool>>>()?;
        let own = self.data_type;
        let boolean = own == DataType::Boolean;
        let condition = |operand: &Expr| operand.data_type == DataType::Boolean;
        // The operands of one group unify, unless every one of them is `NULL`.
        let group = |operands: &[&Expr], blank: &[bool]| {
            let mut types = operands.iter().map(|operand| operand.data_type);
            let first = types.next();
            let mut common = || first.and_then(|first| types.try_fold(first, unify));
            blank.iter().all(|&null| null) || common().is_some()
        };
        // A node that is always `NULL` has any type; another has that of its results.
        let chosen = |results: &[&Expr], null: bool| {
            let mut types = results.iter().map(|result| result.data_type);
            let first = types.next();
            null || first.and_then(|first| types.try_fold(first, unify)) == Some(own)
        };
        let mut null = false;
        let typed = match &self.kind {
            ExprKind::Literal(value) => {
                null = *value == Value::Null;
                null || literal_type(value) == Some(own)
            }
            ExprKind::Field(_) => true,
            ExprKind::Parameter(_) => false,
            ExprKind::Unary(UnaryOp::Not, operand) => boolean && condition(operand),
            ExprKind::Unary(UnaryOp::Negate, operand) => sum_type(operand.data_type) == Some(own),
            ExprKind::Binary(op, left, right) if op.is_arithmetic() => {
                arithmetic_type(*op, left.data_type, right.data_type) == Some(own)
            }
            ExprKind::Binary(BinaryOp::And | BinaryOp::Or, left, right) => {
                boolean && condition(left) && condition(right)
            }
            ExprKind::Binary(..) | ExprKind::In(..) | ExprKind::Between { .. } => {
                boolean && group(&self.children(), &blank)
            }
            ExprKind::Case { arms, otherwise } => {
                // Condition and result by turns, then the `ELSE` result.
                let results = arms.iter().map(|(_, then)| then);
                let results: Vec<&Expr> = results.chain(otherwise.as_deref()).collect();
                null = (0..blank.len())
                    .filter(|&at| at % 2 == 1 || at == 2 * arms.len())
                    .all(|at| blank[at]);
                arms.iter().all(|(when, _)| condition(when)) && chosen(&results, null)
            }
            ExprKind::Coalesce(_) => {
                null = blank.iter().all(|&null| null);
                chosen(&self.children(), null)
            }
            ExprKind::NullIf(first, _) => {
                null = blank[0];
                group(&self.children(), &blank) && (null || first.data_type == own)
            }
            ExprKind::Cast(operand) => castable(operand.data_type, own),
            ExprKind::IsNull { .. } => boolean,
        };
        typed.then_some(null)
    }

    /// The length of `encode`, without writing it.
    pub fn encoded_len(&self) -> usize {
        let payload = match &self.kind {
            ExprKind::Literal(value) => value.encoded_len(),
            ExprKind::Field(_) => 4,
            ExprKind::Case { .. } => 3,
            ExprKind::Parameter(_) | ExprKind::Coalesce(_) | ExprKind::In(..) => 2,
            ExprKind::Unary(..)
            | ExprKind::Binary(..)
            | ExprKind::IsNull { .. }
            | ExprKind::Between { .. } => 1,
            ExprKind::Cast(_) | ExprKind::NullIf(..) => 0,
        };
        // The node code and the three bytes of its type.
        let children = self.children().into_iter().map(Expr::encoded_len);
        4 + payload + children.sum::<usize>()
    }

    /// The canonical stored form, preorder.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let node = match &self.kind {
            ExprKind::Literal(_) => 1,
            ExprKind::Field(_) => 2,
            ExprKind::Parameter(_) => 3,
            ExprKind::Unary(..) => 4,
            ExprKind::Binary(..) => 5,
            ExprKind::Case { .. } => 6,
            ExprKind::Cast(_) => 7,
            ExprKind::Coalesce(_) => 8,
            ExprKind::NullIf(..) => 9,
            ExprKind::In(..) => 10,
            ExprKind::IsNull { .. } => 11,
            ExprKind::Between { .. } => 12,
        };
        out.push(node);
        out.extend_from_slice(&self.data_type.code());
        match &self.kind {
            ExprKind::Literal(value) => value.encode(out),
            ExprKind::Field(field) => out.extend_from_slice(&field.0.to_le_bytes()),
            ExprKind::Parameter(number) => out.extend_from_slice(&number.to_le_bytes()),
            ExprKind::Unary(op, _) => out.push(*op as u8),
            ExprKind::Binary(op, ..) => out.push(*op as u8),
            ExprKind::Case { arms, otherwise } => {
                out.extend_from_slice(&(arms.len() as u16).to_le_bytes());
                out.push(u8::from(otherwise.is_some()));
            }
            ExprKind::Coalesce(items) | ExprKind::In(_, items) => {
                out.extend_from_slice(&(items.len() as u16).to_le_bytes());
            }
            ExprKind::IsNull { negated, .. } | ExprKind::Between { negated, .. } => {
                out.push(u8::from(*negated));
            }
            ExprKind::Cast(_) | ExprKind::NullIf(..) => {}
        }
        for child in self.children() {
            child.encode(out);
        }
    }

    /// Reads one expression within the depth and node limits.
    pub fn decode(from: &mut Reader<'_>) -> Result<Expr, Error> {
        // A stack of its own: hostile bytes must not drive the call stack.
        let mut open: Vec<Open> = Vec::new();
        for nodes in 1.. {
            if open.len() >= MAX_EXPR_DEPTH || nodes > MAX_EXPR_NODES {
                break;
            }
            let node = head(from)?;
            if node.wanted > 0 {
                open.push(node);
                continue;
            }
            let mut done = close(node);
            loop {
                let Some(parent) = open.last_mut() else {
                    return Ok(done);
                };
                parent.operands.push(done);
                if parent.operands.len() < parent.wanted {
                    break;
                }
                done = close(open.pop().expect("the parent is open"));
            }
        }
        Err(damaged("an expression passes its limit"))
    }

    /// SQL text with quoted identifiers; `name` gives the name of a field.
    pub fn render(&self, out: &mut String, name: &dyn Fn(FieldId) -> String) {
        let part = |out: &mut String, child: &Expr| child.render(out, name);
        let list = |out: &mut String, items: &[Expr]| {
            for (i, item) in items.iter().enumerate() {
                out.push_str(if i > 0 { ", " } else { "" });
                item.render(out, name);
            }
        };
        match &self.kind {
            ExprKind::Literal(value) => literal(out, value, self.data_type),
            ExprKind::Field(field) => {
                let _ = write!(out, "\"{}\"", name(*field).replace('"', "\"\""));
            }
            ExprKind::Parameter(_) => out.push('?'),
            ExprKind::Unary(op, operand) => {
                out.push_str(match op {
                    UnaryOp::Negate => "(- ",
                    UnaryOp::Not => "(NOT ",
                });
                part(out, operand);
                out.push(')');
            }
            ExprKind::Binary(op, left, right) => {
                out.push('(');
                part(out, left);
                let _ = write!(out, " {} ", op.symbol());
                part(out, right);
                out.push(')');
            }
            ExprKind::Case { arms, otherwise } => {
                out.push_str("CASE");
                for (when, then) in arms {
                    out.push_str(" WHEN ");
                    part(out, when);
                    out.push_str(" THEN ");
                    part(out, then);
                }
                if let Some(otherwise) = otherwise {
                    out.push_str(" ELSE ");
                    part(out, otherwise);
                }
                out.push_str(" END");
            }
            ExprKind::Cast(operand) => {
                out.push_str("CAST(");
                part(out, operand);
                let _ = write!(out, " AS {})", self.data_type);
            }
            ExprKind::Coalesce(items) => {
                out.push_str("COALESCE(");
                list(out, items);
                out.push(')');
            }
            ExprKind::NullIf(a, b) => {
                out.push_str("NULLIF(");
                part(out, a);
                out.push_str(", ");
                part(out, b);
                out.push(')');
            }
            ExprKind::In(operand, items) => {
                out.push('(');
                part(out, operand);
                out.push_str(" IN (");
                list(out, items);
                out.push_str("))");
            }
            ExprKind::IsNull { negated, operand } => {
                out.push('(');
                part(out, operand);
                out.push_str(if *negated {
                    " IS NOT NULL)"
                } else {
                    " IS NULL)"
                });
            }
            ExprKind::Between {
                negated,
                operand,
                low,
                high,
            } => {
                out.push('(');
                part(out, operand);
                out.push_str(if *negated {
                    " NOT BETWEEN "
                } else {
                    " BETWEEN "
                });
                part(out, low);
                out.push_str(" AND ");
                part(out, high);
                out.push(')');
            }
        }
    }
}

fn literal(out: &mut String, value: &Value, data_type: DataType) {
    let _ = match value {
        Value::Null => write!(out, "NULL"),
        Value::Boolean(true) => write!(out, "TRUE"),
        Value::Boolean(false) => write!(out, "FALSE"),
        Value::Text(text) => write!(out, "'{}'", text.replace('\'', "''")),
        Value::Bytes(_) => write!(out, "X'{value}'"),
        Value::Date(_) | Value::Timestamp(_) => write!(out, "CAST('{value}' AS {data_type})"),
        number => write!(out, "{number}"),
    };
}

fn damaged(why: &str) -> Error {
    Error::new(ErrorCode::Corrupt, why)
}

/// The fields of a node that precede its operands.
enum Head {
    Leaf(ExprKind),
    Unary(UnaryOp),
    Binary(BinaryOp),
    Case(bool),
    Cast,
    Coalesce,
    NullIf,
    In,
    IsNull(bool),
    Between(bool),
}

struct Open {
    head: Head,
    data_type: DataType,
    wanted: usize,
    operands: Vec<Expr>,
}

fn flag(from: &mut Reader<'_>) -> Result<bool, Error> {
    match from.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(damaged("a flag is not 0 or 1")),
    }
}

fn listed(from: &mut Reader<'_>) -> Result<usize, Error> {
    match from.count(MAX_EXPR_NODES)? {
        0 => Err(damaged("an empty list")),
        count => Ok(count),
    }
}

/// One node without its operands, and how many operands follow.
fn head(from: &mut Reader<'_>) -> Result<Open, Error> {
    let node = from.u8()?;
    let data_type = from.data_type()?;
    let (head, wanted) = match node {
        1 => {
            let value = Value::decode(from, data_type)?;
            (Head::Leaf(ExprKind::Literal(value)), 0)
        }
        2 => (Head::Leaf(ExprKind::Field(FieldId(from.u32()?))), 0),
        4 => match from.u8()? {
            1 => (Head::Unary(UnaryOp::Negate), 1),
            2 => (Head::Unary(UnaryOp::Not), 1),
            _ => return Err(damaged("an unknown unary operator")),
        },
        5 => {
            let code = usize::from(from.u8()?);
            let (op, _) = *code
                .checked_sub(1)
                .and_then(|at| BINARY.get(at))
                .ok_or_else(|| damaged("an unknown binary operator"))?;
            (Head::Binary(op), 2)
        }
        6 => {
            let arms = listed(from)?;
            let otherwise = flag(from)?;
            (Head::Case(otherwise), 2 * arms + usize::from(otherwise))
        }
        7 => (Head::Cast, 1),
        8 => (Head::Coalesce, listed(from)?),
        9 => (Head::NullIf, 2),
        10 => (Head::In, listed(from)? + 1),
        11 => (Head::IsNull(flag(from)?), 1),
        12 => (Head::Between(flag(from)?), 3),
        _ => return Err(damaged("an unknown expression node")),
    };
    Ok(Open {
        head,
        data_type,
        wanted,
        operands: Vec::new(),
    })
}

fn close(open: Open) -> Expr {
    let mut operands = open.operands.into_iter();
    let mut next = || Box::new(operands.next().expect("the operands were counted"));
    let kind = match open.head {
        Head::Leaf(kind) => kind,
        Head::Unary(op) => ExprKind::Unary(op, next()),
        Head::Binary(op) => {
            let left = next();
            ExprKind::Binary(op, left, next())
        }
        Head::Case(has_else) => {
            let mut all: Vec<Expr> = operands.collect();
            let otherwise = if has_else {
                all.pop().map(Box::new)
            } else {
                None
            };
            let mut arms = Vec::with_capacity(all.len() / 2);
            let mut all = all.into_iter();
            arms.extend(std::iter::from_fn(|| Some((all.next()?, all.next()?))));
            ExprKind::Case { arms, otherwise }
        }
        Head::Cast => ExprKind::Cast(next()),
        Head::Coalesce => ExprKind::Coalesce(operands.collect()),
        Head::NullIf => {
            let left = next();
            ExprKind::NullIf(left, next())
        }
        Head::In => {
            let operand = next();
            ExprKind::In(operand, operands.collect())
        }
        Head::IsNull(negated) => ExprKind::IsNull {
            negated,
            operand: next(),
        },
        Head::Between(negated) => {
            let operand = next();
            let low = next();
            ExprKind::Between {
                negated,
                operand,
                low,
                high: next(),
            }
        }
    };
    Expr::new(open.data_type, kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(value: i64) -> Expr {
        Expr::new(DataType::BigInt, ExprKind::Literal(Value::BigInt(value)))
    }

    fn every_node() -> Expr {
        let boxed = |v| Box::new(leaf(v));
        let kinds = [
            ExprKind::Field(FieldId(1)),
            ExprKind::Unary(UnaryOp::Negate, boxed(2)),
            ExprKind::Binary(BinaryOp::Or, boxed(3), boxed(4)),
            ExprKind::Case {
                arms: vec![(leaf(5), leaf(6))],
                otherwise: Some(boxed(7)),
            },
            ExprKind::Cast(boxed(8)),
            ExprKind::NullIf(boxed(9), boxed(10)),
            ExprKind::In(boxed(11), vec![leaf(12), leaf(13)]),
            ExprKind::IsNull {
                negated: true,
                operand: boxed(14),
            },
            ExprKind::Between {
                negated: false,
                operand: boxed(15),
                low: boxed(16),
                high: boxed(17),
            },
        ];
        let items = kinds.map(|kind| Expr::new(DataType::BigInt, kind));
        Expr::new(DataType::BigInt, ExprKind::Coalesce(items.into()))
    }

    #[test]
    fn stored_form_round_trips_and_is_bounded() {
        let expr = every_node();
        let mut bytes = Vec::new();
        expr.encode(&mut bytes);
        let decoded = Expr::decode(&mut Reader::new(&bytes)).unwrap();
        assert_eq!(decoded, expr);
        decoded.visit(&mut |node| {
            if let ExprKind::Case { arms, .. } = &node.kind {
                assert_eq!(arms.capacity(), arms.len());
            }
        });
        for at in 0..bytes.len() {
            assert!(
                Expr::decode(&mut Reader::new(&bytes[..at])).is_err(),
                "{at}"
            );
            let mut hostile = bytes.clone();
            hostile[at] = 0xff;
            // Any answer is fine; a panic is not.
            let _ = Expr::decode(&mut Reader::new(&hostile));
        }
        // A chain deeper than the limit, as hostile bytes.
        let negate = [4, 4, 0, 0, 1];
        let deep = negate.repeat(MAX_EXPR_DEPTH + 1);
        assert!(Expr::decode(&mut Reader::new(&deep)).is_err());
    }
}
