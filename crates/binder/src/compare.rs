use boundsdb_catalog::{Catalog, Table};
use boundsdb_syntax::{ast, parse_rule};
use boundsdb_types::expr::unify;
use boundsdb_types::{DataType, Error, ErrorCode, Expr, Span};

use crate::expr::Binder;
use crate::plan::{QueryPlan, Spans};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComparisonPlan {
    /// One row: the baseline total and the candidate total.
    pub query: QueryPlan,
    /// The type of both totals and of the difference.
    pub data_type: DataType,
}

/// Binds one input of a comparison, and gives where it stands in its text.
fn input(
    table: &Table,
    text: &str,
    literals: &mut usize,
    bind: impl FnOnce(&mut Binder<'_>, &ast::Expr) -> Result<Expr, Error>,
) -> Result<(Expr, Span), Error> {
    let source = parse_rule(text)?;
    let mut binder = Binder::new(Some(table), Some(&table.name), literals);
    Ok((bind(&mut binder, &source)?, source.span))
}

/// A compared expression.
fn number(binder: &mut Binder<'_>, source: &ast::Expr) -> Result<Expr, Error> {
    let expr = binder.expression(source, Some(DataType::BigInt))?;
    if !expr.data_type.is_numeric() {
        let message = format!("a compared expression is {}, not a number", expr.data_type);
        let mut error = Error::new(ErrorCode::TypeMismatch, message);
        error.span = Some(source.span);
        return Err(error);
    }
    Ok(expr)
}

/// Binds `SUM(baseline)` and `SUM(candidate)` over the rows of one table. An
/// error in an input carries the `input` detail that names it.
pub fn bind_comparison(
    catalog: &Catalog,
    table: &str,
    baseline: &str,
    candidate: &str,
    filter: Option<&str>,
) -> Result<ComparisonPlan, Error> {
    let table = catalog.find(table).ok_or_else(|| {
        let message = format!("there is no table {table}");
        Error::new(ErrorCode::UnknownTable, message).with("table", table)
    })?;
    let mut literals = 0;
    let mut spans = Spans::default();
    let mut side = |name: &str, text| {
        let bound = input(table, text, &mut literals, number);
        let (expr, span) = bound.map_err(|e| e.with("input", name))?;
        spans.aggregates.push(span);
        Ok::<_, Error>((name.to_owned(), expr))
    };
    let terms = vec![side("baseline", baseline)?, side("candidate", candidate)?];
    // The row filter that both sides share.
    let filter = filter
        .map(|text| {
            let bound = input(table, text, &mut literals, |binder, source| {
                binder.clause(source, "a comparison filter")
            });
            bound.map_err(|e| e.with("input", "filter"))
        })
        .transpose()?;
    let filter = filter.map(|(expr, span)| {
        spans.filter = Some(span);
        expr
    });
    let mut query = QueryPlan::totals(table.id, filter, terms)?;
    // The types of the two sums, which `totals` has given.
    let [a, b] = [0, 1].map(|at| query.aggregates[at].data_type);
    let data_type = unify(a, b).ok_or_else(|| {
        let message = format!("{a} and {b} have no common type");
        Error::new(ErrorCode::TypeMismatch, message)
    })?;
    query.spans = spans;
    Ok(ComparisonPlan { query, data_type })
}
