use boundsdb_catalog::Table;
use boundsdb_types::{Error, ErrorCode, Expr, Row, Value};

/// Evaluates a CHECK expression over one row. The caller supplies it, so that
/// storage never depends on the query engine.
pub trait RowCheck {
    fn eval(&self, expr: &Expr, row: Row<'_>) -> Result<Value, Error>;
}

/// Refuses a row for which a CHECK of `table` is false; `NULL` passes.
pub(crate) fn hold(table: &Table, check: &dyn RowCheck, row: Row<'_>) -> Result<(), Error> {
    for constraint in &table.checks {
        if check.eval(&constraint.expr, row)? == Value::Boolean(false) {
            let message = format!("table {}: a check is false", table.name);
            return Err(Error::new(ErrorCode::ConstraintViolation, message)
                .with("table", &table.name)
                .with("constraint", constraint.id.0));
        }
    }
    Ok(())
}
