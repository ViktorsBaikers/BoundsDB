use boundsdb_catalog::Table;
use boundsdb_syntax::ast::{self, ExprKind as Ast, Name};
use boundsdb_types::value::{MAX_DECIMAL_DIGITS, pow10};
use boundsdb_types::{
    AggregateFunction, BinaryOp, DataType, Error, ErrorCode, Expr, ExprKind, FieldId, Span,
    UnaryOp, Value, limit_exceeded, limits,
};

use crate::plan::{Aggregate, sum_type};
use crate::{at, unsupported};

/// What an expression may refer to, and the bound size so far.
pub(crate) struct Binder<'a> {
    table: Option<&'a Table>,
    /// The name that may qualify a column.
    qualifier: Option<&'a str>,
    /// Where aggregates are collected; `None` where they are not allowed.
    pub aggregates: Option<Vec<Aggregate>>,
    /// Set while the outputs of an aggregate query are bound.
    pub grouped: bool,
    nodes: usize,
    /// The `TEXT` and `BYTES` literal bytes of the whole statement or comparison.
    literals: &'a mut usize,
}

fn literal_bytes(value: &Value) -> usize {
    match value {
        Value::Text(text) => text.len(),
        Value::Bytes(bytes) => bytes.len(),
        _ => 0,
    }
}

fn limited(name: &'static str, max: usize, span: Span) -> Error {
    let mut error = limit_exceeded(name, max);
    error.span = Some(span);
    error
}

fn mismatch(message: String, span: Span) -> Error {
    at(ErrorCode::TypeMismatch, message, span)
}

fn is_null(expr: &ast::Expr) -> bool {
    matches!(expr.kind, Ast::Literal(Value::Null))
}

/// The type that holds values of both.
fn unify(a: DataType, b: DataType) -> Option<DataType> {
    if a == b {
        return Some(a);
    }
    if a.is_integer() && b.is_integer() {
        return Some(DataType::HugeInt);
    }
    (a.is_numeric() && b.is_numeric()).then(|| DataType::Decimal {
        precision: MAX_DECIMAL_DIGITS,
        scale: a.scale().max(b.scale()),
    })
}

fn literal_type(value: &Value) -> Option<DataType> {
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

impl<'a> Binder<'a> {
    pub fn new(
        table: Option<&'a Table>,
        qualifier: Option<&'a str>,
        literals: &'a mut usize,
    ) -> Binder<'a> {
        Binder {
            table,
            qualifier,
            aggregates: None,
            grouped: false,
            nodes: 0,
            literals,
        }
    }

    /// Binds one expression. A lone `NULL` takes `hint`, or `TEXT`.
    pub fn expression(
        &mut self,
        source: &ast::Expr,
        hint: Option<DataType>,
    ) -> Result<Expr, Error> {
        self.nodes = 0;
        let bound = self.bind(source, hint)?;
        // Stored expressions are read back within these limits.
        if bound.measure().0 > limits::MAX_EXPR_DEPTH {
            return Err(limited(
                "MAX_EXPR_DEPTH",
                limits::MAX_EXPR_DEPTH,
                source.span,
            ));
        }
        Ok(bound)
    }

    fn count(&mut self, nodes: usize, span: Span) -> Result<(), Error> {
        self.nodes += nodes;
        if self.nodes > limits::MAX_EXPR_NODES {
            return Err(limited("MAX_EXPR_NODES", limits::MAX_EXPR_NODES, span));
        }
        Ok(())
    }

    /// Counts literal bytes before they are copied.
    fn hold(&mut self, bytes: usize, span: Span) -> Result<(), Error> {
        *self.literals += bytes;
        if *self.literals > limits::MAX_STATEMENT_BYTES {
            let max = limits::MAX_STATEMENT_BYTES;
            return Err(limited("MAX_STATEMENT_BYTES", max, span));
        }
        Ok(())
    }

    /// A copy of a bound expression.
    pub fn copy(&mut self, expr: &Expr, span: Span) -> Result<Expr, Error> {
        let mut bytes = 0;
        expr.visit(&mut |node| {
            if let ExprKind::Literal(value) = &node.kind {
                bytes += literal_bytes(value);
            }
        });
        self.hold(bytes, span)?;
        Ok(expr.clone())
    }

    fn node(&mut self, data_type: DataType, kind: ExprKind, span: Span) -> Result<Expr, Error> {
        self.count(1, span)?;
        Ok(Expr::new(data_type, kind))
    }

    fn bind(&mut self, source: &ast::Expr, hint: Option<DataType>) -> Result<Expr, Error> {
        let span = source.span;
        match &source.kind {
            Ast::Literal(value) => {
                let data_type = literal_type(value).or(hint).unwrap_or(DataType::Text);
                self.hold(literal_bytes(value), span)?;
                self.node(data_type, ExprKind::Literal(value.clone()), span)
            }
            Ast::Column { table, name } => self.column(table.as_ref(), name, span),
            Ast::Unary { op, operand } => match op {
                UnaryOp::Negate => self.negate(operand, span),
                UnaryOp::Not => self.not(span),
            },
            Ast::Binary { op, left, right } => match op {
                BinaryOp::And | BinaryOp::Or => self.logic(span),
                _ => self.binary(*op, left, right, span),
            },
            Ast::Case {
                operand,
                arms,
                otherwise,
            } => self.case(operand.as_deref(), arms, otherwise.as_deref(), hint, span),
            Ast::Aggregate { function, argument } => {
                self.aggregate(*function, argument.as_deref(), span)
            }
            Ast::Parameter(_) => self.parameter(span),
            Ast::Cast { .. } => self.cast(span),
            Ast::Coalesce(_) => self.coalesce(span),
            Ast::NullIf(..) => self.nullif(span),
            Ast::In { .. } | Ast::IsNull { .. } | Ast::Between { .. } => self.predicate(span),
        }
    }

    fn column(&mut self, table: Option<&Name>, name: &Name, span: Span) -> Result<Expr, Error> {
        let Some(scope) = self.table else {
            let message = "a column cannot be named here";
            return Err(at(ErrorCode::InvalidArgument, message, span));
        };
        if let Some(table) = table.filter(|t| self.qualifier != Some(t.text.as_str())) {
            let message = format!("{} is not the table of this query", table.text);
            return Err(at(ErrorCode::UnknownTable, message, table.span).with("table", &table.text));
        }
        let column = scope.column(&name.text).ok_or_else(|| {
            let message = format!("table {} has no column {}", scope.name, name.text);
            at(ErrorCode::UnknownColumn, message, name.span)
                .with("table", &scope.name)
                .with("columns", &name.text)
        })?;
        if self.grouped {
            let message = format!("column {} is outside an aggregate", name.text);
            return Err(at(ErrorCode::InvalidArgument, message, span));
        }
        self.node(column.data_type, ExprKind::Field(column.id), span)
    }

    fn negate(&mut self, operand: &ast::Expr, span: Span) -> Result<Expr, Error> {
        let operand = self.bind(operand, Some(DataType::BigInt))?;
        let data_type = sum_type(operand.data_type)
            .ok_or_else(|| mismatch(format!("{} cannot be negated", operand.data_type), span))?;
        let kind = ExprKind::Unary(UnaryOp::Negate, Box::new(operand));
        self.node(data_type, kind, span)
    }

    /// Both operands, where a `NULL` takes the type of the other one.
    fn pair(
        &mut self,
        left: &ast::Expr,
        right: &ast::Expr,
        fallback: Option<DataType>,
    ) -> Result<(Expr, Expr), Error> {
        if is_null(left) {
            let right = self.bind(right, fallback)?;
            let left = self.bind(left, Some(right.data_type))?;
            return Ok((left, right));
        }
        let left = self.bind(left, fallback)?;
        let right = self.bind(right, Some(left.data_type))?;
        Ok((left, right))
    }

    fn binary(
        &mut self,
        op: BinaryOp,
        left: &ast::Expr,
        right: &ast::Expr,
        span: Span,
    ) -> Result<Expr, Error> {
        let fallback = op.is_arithmetic().then_some(DataType::BigInt);
        let (left, right) = self.pair(left, right, fallback)?;
        let (a, b) = (left.data_type, right.data_type);
        let wrong = || mismatch(format!("{a} {} {b} is not defined", op.symbol()), span);
        let data_type = if !op.is_arithmetic() {
            if a != b && !(a.is_numeric() && b.is_numeric()) {
                return Err(wrong());
            }
            DataType::Boolean
        } else if a.is_integer() && b.is_integer() {
            DataType::HugeInt
        } else if a.is_numeric() && b.is_numeric() {
            let scale = match op {
                BinaryOp::Multiply => a.scale() + b.scale(),
                _ => a.scale().max(b.scale()),
            };
            if scale > MAX_DECIMAL_DIGITS {
                return Err(unsupported("a result scale above 38", span));
            }
            DataType::Decimal {
                precision: MAX_DECIMAL_DIGITS,
                scale,
            }
        } else {
            return Err(wrong());
        };
        let kind = ExprKind::Binary(op, Box::new(left), Box::new(right));
        self.node(data_type, kind, span)
    }

    fn case(
        &mut self,
        operand: Option<&ast::Expr>,
        arms: &[(ast::Expr, ast::Expr)],
        otherwise: Option<&ast::Expr>,
        hint: Option<DataType>,
        span: Span,
    ) -> Result<Expr, Error> {
        // The result type comes from the arms that are not a lone `NULL`.
        let results = arms.iter().map(|(_, then)| then).chain(otherwise);
        let mut typed = Vec::new();
        let mut data_type: Option<DataType> = None;
        for result in results.clone() {
            if is_null(result) {
                typed.push(None);
                continue;
            }
            let bound = self.bind(result, hint)?;
            data_type = Some(match data_type {
                None => bound.data_type,
                Some(found) => unify(found, bound.data_type).ok_or_else(|| {
                    let message = format!("CASE mixes {found} and {}", bound.data_type);
                    mismatch(message, result.span)
                })?,
            });
            typed.push(Some(bound));
        }
        let data_type = data_type.or(hint).unwrap_or(DataType::Text);
        let mut bound_results = Vec::new();
        for (bound, result) in typed.into_iter().zip(results) {
            bound_results.push(match bound {
                Some(bound) => bound,
                None => self.bind(result, Some(data_type))?,
            });
        }
        let last = otherwise.and_then(|_| bound_results.pop()).map(Box::new);

        // With an operand, each condition becomes `operand = value`.
        let operand = match operand {
            Some(operand) => {
                let (nodes, literals) = (self.nodes, *self.literals);
                let bound = self.bind(operand, None)?;
                // Only its copies are kept, and each one is counted below.
                (self.nodes, *self.literals) = (nodes, literals);
                Some((operand, bound))
            }
            None => None,
        };
        let mut bound_arms = Vec::with_capacity(arms.len());
        for ((when, _), then) in arms.iter().zip(bound_results) {
            let condition = match &operand {
                None => {
                    let condition = self.bind(when, Some(DataType::Boolean))?;
                    if condition.data_type != DataType::Boolean {
                        let message = format!("WHEN needs BOOLEAN, not {}", condition.data_type);
                        return Err(mismatch(message, when.span));
                    }
                    condition
                }
                Some((source, left)) => {
                    let right = self.bind(when, Some(left.data_type))?;
                    let (a, b) = (left.data_type, right.data_type);
                    if a != b && !(a.is_numeric() && b.is_numeric()) {
                        let message = format!("{a} = {b} is not defined");
                        return Err(mismatch(message, when.span));
                    }
                    self.count(left.measure().1, when.span)?;
                    let mut copy = self.copy(left, when.span)?;
                    if is_null(source) {
                        copy.data_type = right.data_type;
                    }
                    let kind = ExprKind::Binary(BinaryOp::Equal, Box::new(copy), Box::new(right));
                    self.node(DataType::Boolean, kind, when.span)?
                }
            };
            bound_arms.push((condition, then));
        }
        let kind = ExprKind::Case {
            arms: bound_arms,
            otherwise: last,
        };
        self.node(data_type, kind, span)
    }

    /// An aggregate becomes a field of the row of aggregate results.
    fn aggregate(
        &mut self,
        function: AggregateFunction,
        argument: Option<&ast::Expr>,
        span: Span,
    ) -> Result<Expr, Error> {
        let Some(mut found) = self.aggregates.take() else {
            let message = "an aggregate is not allowed here";
            return Err(at(ErrorCode::InvalidArgument, message, span));
        };
        let grouped = std::mem::replace(&mut self.grouped, false);
        let argument = argument.map(|a| self.bind(a, Some(DataType::BigInt)));
        self.grouped = grouped;
        let argument = argument.transpose()?;
        if argument
            .as_ref()
            .is_some_and(|a| a.measure().0 > limits::MAX_EXPR_DEPTH)
        {
            return Err(limited("MAX_EXPR_DEPTH", limits::MAX_EXPR_DEPTH, span));
        }
        let data_type = match (function, &argument) {
            (AggregateFunction::Count, None) => DataType::BigInt,
            (AggregateFunction::Sum, Some(argument)) => {
                sum_type(argument.data_type).ok_or_else(|| {
                    mismatch(
                        format!("SUM needs a number, not {}", argument.data_type),
                        span,
                    )
                })?
            }
            _ => return self.other_aggregate(span),
        };
        found.push(Aggregate {
            function,
            argument,
            data_type,
        });
        let field = FieldId(found.len() as u32);
        self.aggregates = Some(found);
        self.node(data_type, ExprKind::Field(field), span)
    }

    fn other_aggregate(&mut self, span: Span) -> Result<Expr, Error> {
        Err(unsupported("this aggregate", span))
    }

    fn not(&mut self, span: Span) -> Result<Expr, Error> {
        Err(unsupported("NOT", span))
    }

    fn logic(&mut self, span: Span) -> Result<Expr, Error> {
        Err(unsupported("AND and OR", span))
    }

    fn parameter(&mut self, span: Span) -> Result<Expr, Error> {
        Err(unsupported("a parameter", span))
    }

    fn cast(&mut self, span: Span) -> Result<Expr, Error> {
        Err(unsupported("CAST", span))
    }

    fn coalesce(&mut self, span: Span) -> Result<Expr, Error> {
        Err(unsupported("COALESCE", span))
    }

    fn nullif(&mut self, span: Span) -> Result<Expr, Error> {
        Err(unsupported("NULLIF", span))
    }

    fn predicate(&mut self, span: Span) -> Result<Expr, Error> {
        Err(unsupported("this predicate", span))
    }
}
