use boundsdb_catalog::{Catalog, Table};
use boundsdb_syntax::parse_rule;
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

fn term(table: &Table, text: &str, literals: &mut usize) -> Result<(Expr, Span), Error> {
    let source = parse_rule(text)?;
    let mut binder = Binder::new(Some(table), Some(&table.name), literals);
    let expr = binder.expression(&source, Some(DataType::BigInt))?;
    if !expr.data_type.is_numeric() {
        let message = format!("a compared expression is {}, not a number", expr.data_type);
        let mut error = Error::new(ErrorCode::TypeMismatch, message);
        error.span = Some(source.span);
        return Err(error);
    }
    Ok((expr, source.span))
}

/// The row filter shared by both sides.
fn shared_filter(table: &Table, text: &str, literals: &mut usize) -> Result<(Expr, Span), Error> {
    let source = parse_rule(text)?;
    let mut binder = Binder::new(Some(table), Some(&table.name), literals);
    let expr = binder.expression(&source, Some(DataType::Boolean))?;
    if expr.data_type != DataType::Boolean {
        let message = format!("a comparison filter is {}, not BOOLEAN", expr.data_type);
        let mut error = Error::new(ErrorCode::TypeMismatch, message);
        error.span = Some(source.span);
        return Err(error);
    }
    Ok((expr, source.span))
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
    let mut side = |input: &str, text| {
        let (expr, span) = term(table, text, &mut literals).map_err(|e| e.with("input", input))?;
        spans.aggregates.push(span);
        Ok::<_, Error>((input.to_owned(), expr))
    };
    let terms = vec![side("baseline", baseline)?, side("candidate", candidate)?];
    let filter = filter
        .map(|text| {
            shared_filter(table, text, &mut literals).map_err(|e| e.with("input", "filter"))
        })
        .transpose()?;
    let filter = filter.map(|(expr, span)| {
        spans.filter = Some(span);
        expr
    });
    let (a, b) = (terms[0].1.data_type, terms[1].1.data_type);
    let data_type = if a.is_integer() && b.is_integer() {
        DataType::HugeInt
    } else {
        let scale = a.scale().max(b.scale());
        DataType::Decimal {
            precision: 38,
            scale,
        }
    };
    let mut query = QueryPlan::totals(table.id, filter, terms)?;
    query.spans = spans;
    Ok(ComparisonPlan { query, data_type })
}
