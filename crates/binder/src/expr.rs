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
    /// Where each collected aggregate is written.
    pub aggregate_spans: Vec<Span>,
    /// Set while the outputs of an aggregate query are bound.
    pub grouped: bool,
    /// The grouping keys and their types. A grouped expression that is written
    /// as one of them is read from the group.
    pub keys: Vec<(&'a ast::Expr, DataType)>,
    /// Whether `?` is allowed; a stored or inserted expression takes none.
    pub parameters: bool,
    nodes: usize,
    /// The `TEXT` and `BYTES` literal bytes of the whole statement or comparison.
    literals: &'a mut usize,
}

fn limited(name: &'static str, max: usize, span: Span) -> Error {
    let mut error = limit_exceeded(name, max);
    error.span = Some(span);
    error
}

fn mismatch(message: String, span: Span) -> Error {
    at(ErrorCode::TypeMismatch, message, span)
}

fn untyped_parameter(span: Span) -> Error {
    let message = "a parameter without a type is not supported; write CAST(? AS type)";
    at(ErrorCode::Unsupported, message, span)
}

fn is_mark(expr: &ast::Expr) -> bool {
    matches!(expr.kind, Ast::Parameter(_))
}

/// Untyped: a bare mark or `NULL`, or a `CASE`, `COALESCE` or `NULLIF` whose
/// results are all untyped and none a mark. It takes its type from its place;
/// every other expression has the type of its own operation.
fn untyped(expr: &ast::Expr) -> bool {
    match &expr.kind {
        Ast::Literal(Value::Null) | Ast::Parameter(_) => true,
        Ast::Case {
            arms, otherwise, ..
        } => {
            let results = arms.iter().map(|(_, then)| then);
            results.chain(otherwise.as_deref()).all(blank)
        }
        Ast::Coalesce(items) => items.iter().all(blank),
        Ast::NullIf(first, _) => blank(first),
        _ => false,
    }
}

/// Untyped and always `NULL`.
fn blank(expr: &ast::Expr) -> bool {
    !is_mark(expr) && untyped(expr)
}

/// The type that a mark takes in a group of `data_type`.
fn widened(data_type: DataType) -> DataType {
    match data_type {
        t if t.is_integer() => DataType::HugeInt,
        DataType::Decimal { scale, .. } => DataType::Decimal {
            precision: MAX_DECIMAL_DIGITS,
            scale,
        },
        t => t,
    }
}

/// Whether a `CAST` loses nothing by its two types.
fn castable(from: DataType, to: DataType) -> bool {
    from == to
        || (from.is_numeric() && to.is_numeric() && to.scale() >= from.scale())
        || (from == DataType::Text && to != DataType::Bytes)
        || (to == DataType::Text && from != DataType::Bytes)
        || (from == DataType::Date && to == DataType::Timestamp)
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
            aggregate_spans: Vec::new(),
            grouped: false,
            keys: Vec::new(),
            parameters: false,
            nodes: 0,
            literals,
        }
    }

    /// Binds one expression. `hint` is the type that an untyped one takes from
    /// its place; a lone `NULL` without it is `TEXT`.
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
                bytes += value.heap_bytes();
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
        if self.grouped
            && !matches!(source.kind, Ast::Literal(_))
            && let Some(at) = self.keys.iter().position(|(k, _)| self.same(k, source))
        {
            let field = FieldId(at as u32 + 1);
            let own = self.keys[at].1;
            let data_type = hint.filter(|_| untyped(source)).unwrap_or(own);
            return self.node(data_type, ExprKind::Field(field), span);
        }
        match &source.kind {
            Ast::Literal(value) => {
                let data_type = literal_type(value).or(hint).unwrap_or(DataType::Text);
                self.hold(value.heap_bytes(), span)?;
                self.node(data_type, ExprKind::Literal(value.clone()), span)
            }
            Ast::Column { table, name } => self.column(table.as_ref(), name, span),
            Ast::Unary { op, operand } => match op {
                UnaryOp::Negate => self.negate(operand, span),
                UnaryOp::Not => self.not(operand, span),
            },
            Ast::Binary { op, left, right } => match op {
                BinaryOp::And | BinaryOp::Or => self.logic(*op, left, right, span),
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
            Ast::Parameter(number) => self.parameter(*number, hint, span),
            Ast::Cast { operand, data_type } => self.cast(operand, *data_type, span),
            Ast::Coalesce(items) => self.coalesce(items, hint, span),
            Ast::NullIf(first, second) => self.nullif(first, second, hint, span),
            Ast::In {
                negated,
                operand,
                items,
            } => self.in_list(*negated, operand, items, span),
            Ast::IsNull { negated, operand } => self.null_test(*negated, operand, span),
            Ast::Between {
                negated,
                operand,
                low,
                high,
            } => self.between(*negated, [operand, low, high], span),
        }
    }

    /// Whether two expressions of one query are written alike, so that a
    /// column named with its table is the column named without it.
    fn same(&self, a: &ast::Expr, b: &ast::Expr) -> bool {
        if a.depth != b.depth || std::mem::discriminant(&a.kind) != std::mem::discriminant(&b.kind)
        {
            return false;
        }
        let ours = |table: &Option<Name>| {
            let table = table.as_ref();
            table.is_none_or(|t| self.qualifier == Some(t.text.as_str()))
        };
        let node = match (&a.kind, &b.kind) {
            (Ast::Literal(a), Ast::Literal(b)) => a == b,
            (Ast::Column { table, name }, Ast::Column { table: t, name: n }) => {
                ours(table) && ours(t) && name.text == n.text
            }
            (Ast::Parameter(a), Ast::Parameter(b)) => a == b,
            (Ast::Unary { op, .. }, Ast::Unary { op: o, .. }) => op == o,
            (Ast::Binary { op, .. }, Ast::Binary { op: o, .. }) => op == o,
            (
                Ast::Case {
                    operand,
                    arms,
                    otherwise,
                },
                Ast::Case {
                    operand: p,
                    arms: r,
                    otherwise: e,
                },
            ) => {
                operand.is_some() == p.is_some()
                    && arms.len() == r.len()
                    && otherwise.is_some() == e.is_some()
            }
            (Ast::Cast { data_type, .. }, Ast::Cast { data_type: t, .. }) => data_type == t,
            (Ast::In { negated, .. }, Ast::In { negated: n, .. })
            | (Ast::IsNull { negated, .. }, Ast::IsNull { negated: n, .. })
            | (Ast::Between { negated, .. }, Ast::Between { negated: n, .. }) => negated == n,
            (Ast::Aggregate { function, .. }, Ast::Aggregate { function: f, .. }) => function == f,
            _ => true,
        };
        if !node {
            return false;
        }
        let (a, b) = (a.children(), b.children());
        a.len() == b.len() && a.iter().zip(b).all(|(a, b)| self.same(a, b))
    }

    /// Binds the operands of one group: the typed ones first, whose types are
    /// unified. A mark then takes that type widened, and any other untyped
    /// operand takes it as it is, or else `hint`. Also gives the unified type.
    /// A mismatch is reported at `span`, or else at the operand that differs.
    fn group(
        &mut self,
        sources: &[&ast::Expr],
        hint: Option<DataType>,
        span: Option<Span>,
        form: &str,
    ) -> Result<(Vec<Expr>, Option<DataType>), Error> {
        let mut bound: Vec<Option<Expr>> = vec![None; sources.len()];
        for (slot, source) in bound.iter_mut().zip(sources) {
            if !untyped(source) {
                *slot = Some(self.bind(source, None)?);
            }
        }
        // A typed operand's own errors come before that of the group, an
        // untyped one's after it; A8 does not fix which of them is reported.
        let mut common: Option<DataType> = None;
        for (found, source) in bound.iter().zip(sources) {
            let Some(found) = found else {
                continue;
            };
            common = Some(match common {
                None => found.data_type,
                Some(common) => unify(common, found.data_type).ok_or_else(|| {
                    let message = format!("{common} {form} {} is not defined", found.data_type);
                    mismatch(message, span.unwrap_or(source.span))
                })?,
            });
        }
        if common.is_none()
            && let Some(mark) = sources.iter().find(|source| is_mark(source))
        {
            return Err(untyped_parameter(mark.span));
        }
        let beside = common.or(hint);
        let rest = bound.into_iter().zip(sources);
        let bound = rest.map(|(bound, source)| match bound {
            Some(bound) => Ok(bound),
            None if is_mark(source) => self.bind(source, beside.map(widened)),
            None => self.bind(source, beside),
        });
        Ok((bound.collect::<Result<_, Error>>()?, common))
    }

    /// Operands of which one is the result, and the type of that result.
    fn results(
        &mut self,
        sources: &[&ast::Expr],
        hint: Option<DataType>,
        form: &str,
    ) -> Result<(Vec<Expr>, DataType), Error> {
        let (bound, common) = self.group(sources, hint, None, form)?;
        let data_type = match common {
            Some(common) if sources.iter().any(|source| is_mark(source)) => widened(common),
            common => common.or(hint).unwrap_or(DataType::Text),
        };
        Ok((bound, data_type))
    }

    /// An expression that must be a `BOOLEAN`.
    pub fn condition(&mut self, source: &ast::Expr, form: &str) -> Result<Expr, Error> {
        let condition = self.bind(source, Some(DataType::Boolean))?;
        if condition.data_type != DataType::Boolean {
            let message = format!("{form} needs BOOLEAN, not {}", condition.data_type);
            return Err(mismatch(message, source.span));
        }
        Ok(condition)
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
        // A mark or `NULL` under the sign is `HUGEINT`, whatever stands outside.
        let operand = self.bind(operand, Some(DataType::HugeInt))?;
        let data_type = sum_type(operand.data_type)
            .ok_or_else(|| mismatch(format!("{} cannot be negated", operand.data_type), span))?;
        let kind = ExprKind::Unary(UnaryOp::Negate, Box::new(operand));
        self.node(data_type, kind, span)
    }

    fn binary(
        &mut self,
        op: BinaryOp,
        left: &ast::Expr,
        right: &ast::Expr,
        span: Span,
    ) -> Result<Expr, Error> {
        let nulls = op.is_arithmetic().then_some(DataType::HugeInt);
        let (mut bound, _) = self.group(&[left, right], nulls, Some(span), op.symbol())?;
        let (Some(right), Some(left)) = (bound.pop(), bound.pop()) else {
            unreachable!("two operands were bound");
        };
        let (a, b) = (left.data_type, right.data_type);
        let data_type = if !op.is_arithmetic() {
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
            let message = format!("{a} {} {b} is not defined", op.symbol());
            return Err(mismatch(message, span));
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
        let results = arms.iter().map(|(_, then)| then).chain(otherwise);
        let results: Vec<&ast::Expr> = results.collect();
        let (mut results, data_type) = self.results(&results, hint, "CASE")?;
        let last = otherwise.and_then(|_| results.pop()).map(Box::new);
        let conditions = match operand {
            None => arms
                .iter()
                .map(|(when, _)| self.condition(when, "WHEN"))
                .collect::<Result<Vec<_>, _>>()?,
            Some(operand) => self.matches(operand, arms)?,
        };
        let mut bound_arms = Vec::with_capacity(arms.len());
        bound_arms.extend(conditions.into_iter().zip(results));
        let kind = ExprKind::Case {
            arms: bound_arms,
            otherwise: last,
        };
        self.node(data_type, kind, span)
    }

    /// The conditions of a `CASE` with an operand, each `operand = value`.
    fn matches(
        &mut self,
        operand: &ast::Expr,
        arms: &[(ast::Expr, ast::Expr)],
    ) -> Result<Vec<Expr>, Error> {
        let sources = std::iter::once(operand).chain(arms.iter().map(|(when, _)| when));
        let sources: Vec<&ast::Expr> = sources.collect();
        let mut bound = self.group(&sources, None, None, "WHEN")?.0.into_iter();
        let Some(left) = bound.next() else {
            unreachable!("the operand was bound");
        };
        // Only the copies of the operand are kept, and each is counted below.
        self.nodes -= left.measure().1;
        left.visit(&mut |node| {
            if let ExprKind::Literal(value) = &node.kind {
                *self.literals -= value.heap_bytes();
            }
        });
        let mut conditions = Vec::with_capacity(arms.len());
        for ((when, _), right) in arms.iter().zip(bound) {
            self.count(left.measure().1, when.span)?;
            let copy = self.copy(&left, when.span)?;
            let kind = ExprKind::Binary(BinaryOp::Equal, Box::new(copy), Box::new(right));
            conditions.push(self.node(DataType::Boolean, kind, when.span)?);
        }
        Ok(conditions)
    }

    /// An aggregate becomes a field of the row of its group, after the keys.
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
        let beside = (function == AggregateFunction::Sum).then_some(DataType::HugeInt);
        let argument = argument.map(|a| self.bind(a, beside));
        self.grouped = grouped;
        let argument = argument.transpose()?;
        if argument
            .as_ref()
            .is_some_and(|a| a.measure().0 > limits::MAX_EXPR_DEPTH)
        {
            return Err(limited("MAX_EXPR_DEPTH", limits::MAX_EXPR_DEPTH, span));
        }
        let of = argument.as_ref().map(|a| a.data_type);
        let data_type = match (function, of) {
            (AggregateFunction::Count, _) => DataType::BigInt,
            (AggregateFunction::Sum, Some(of)) => sum_type(of)
                .ok_or_else(|| mismatch(format!("SUM needs a number, not {of}"), span))?,
            (_, Some(of)) => of,
            _ => return Err(unsupported("this aggregate", span)),
        };
        found.push(Aggregate {
            function,
            argument,
            data_type,
        });
        self.aggregate_spans.push(span);
        let field = FieldId((self.keys.len() + found.len()) as u32);
        self.aggregates = Some(found);
        self.node(data_type, ExprKind::Field(field), span)
    }

    fn not(&mut self, operand: &ast::Expr, span: Span) -> Result<Expr, Error> {
        let operand = self.condition(operand, "NOT")?;
        let kind = ExprKind::Unary(UnaryOp::Not, Box::new(operand));
        self.node(DataType::Boolean, kind, span)
    }

    fn logic(
        &mut self,
        op: BinaryOp,
        left: &ast::Expr,
        right: &ast::Expr,
        span: Span,
    ) -> Result<Expr, Error> {
        let left = self.condition(left, op.symbol())?;
        let right = self.condition(right, op.symbol())?;
        let kind = ExprKind::Binary(op, Box::new(left), Box::new(right));
        self.node(DataType::Boolean, kind, span)
    }

    fn parameter(
        &mut self,
        number: u16,
        hint: Option<DataType>,
        span: Span,
    ) -> Result<Expr, Error> {
        if !self.parameters {
            return Err(unsupported("a parameter here", span));
        }
        let data_type = hint.ok_or_else(|| untyped_parameter(span))?;
        self.node(data_type, ExprKind::Parameter(number), span)
    }

    fn cast(&mut self, operand: &ast::Expr, to: DataType, span: Span) -> Result<Expr, Error> {
        let operand = self.bind(operand, Some(to))?;
        let from = operand.data_type;
        if !castable(from, to) {
            return Err(unsupported(&format!("CAST from {from} to {to}"), span));
        }
        self.node(to, ExprKind::Cast(Box::new(operand)), span)
    }

    fn coalesce(
        &mut self,
        items: &[ast::Expr],
        hint: Option<DataType>,
        span: Span,
    ) -> Result<Expr, Error> {
        let sources: Vec<&ast::Expr> = items.iter().collect();
        let (items, data_type) = self.results(&sources, hint, "COALESCE")?;
        self.node(data_type, ExprKind::Coalesce(items), span)
    }

    fn nullif(
        &mut self,
        first: &ast::Expr,
        second: &ast::Expr,
        hint: Option<DataType>,
        span: Span,
    ) -> Result<Expr, Error> {
        // An untyped `NULLIF` is always `NULL`, of the type of its place.
        let hint = hint.filter(|_| blank(first));
        let (mut bound, _) = self.group(&[first, second], None, Some(span), "NULLIF")?;
        let (Some(second), Some(first)) = (bound.pop(), bound.pop()) else {
            unreachable!("two operands were bound");
        };
        let data_type = hint.unwrap_or(first.data_type);
        let kind = ExprKind::NullIf(Box::new(first), Box::new(second));
        self.node(data_type, kind, span)
    }

    fn in_list(
        &mut self,
        negated: bool,
        operand: &ast::Expr,
        items: &[ast::Expr],
        span: Span,
    ) -> Result<Expr, Error> {
        let sources: Vec<&ast::Expr> = std::iter::once(operand).chain(items).collect();
        let mut bound = self.group(&sources, None, Some(span), "IN")?.0.into_iter();
        let Some(operand) = bound.next() else {
            unreachable!("the operand was bound");
        };
        let items: Vec<Expr> = bound.collect();
        let found = self.node(
            DataType::Boolean,
            ExprKind::In(Box::new(operand), items),
            span,
        )?;
        if !negated {
            return Ok(found);
        }
        let kind = ExprKind::Unary(UnaryOp::Not, Box::new(found));
        self.node(DataType::Boolean, kind, span)
    }

    fn null_test(&mut self, negated: bool, operand: &ast::Expr, span: Span) -> Result<Expr, Error> {
        let operand = Box::new(self.bind(operand, None)?);
        self.node(
            DataType::Boolean,
            ExprKind::IsNull { negated, operand },
            span,
        )
    }

    fn between(
        &mut self,
        negated: bool,
        sources: [&ast::Expr; 3],
        span: Span,
    ) -> Result<Expr, Error> {
        let (bound, _) = self.group(&sources, None, Some(span), "BETWEEN")?;
        let mut bound = bound.into_iter().map(Box::new);
        let (Some(operand), Some(low), Some(high)) = (bound.next(), bound.next(), bound.next())
        else {
            unreachable!("three operands were bound");
        };
        let kind = ExprKind::Between {
            negated,
            operand,
            low,
            high,
        };
        self.node(DataType::Boolean, kind, span)
    }
}
