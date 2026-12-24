use std::collections::BTreeSet;

use boundsdb_catalog::{Check, Table};
use boundsdb_types::{Error, ErrorCode, Expr, ExprKind, Row, Value};

/// Evaluates a CHECK expression over one row. The caller supplies it, so that
/// storage never depends on the query engine.
pub trait RowCheck {
    fn eval(&self, expr: &Expr, row: Row<'_>) -> Result<Value, Error>;
}

/// Names the table, the constraint and the columns that the CHECK reads.
fn refused(table: &Table, constraint: &Check, error: Error) -> Error {
    let mut fields = BTreeSet::new();
    constraint.expr.visit(&mut |node| {
        if let ExprKind::Field(field) = node.kind {
            fields.insert(field);
        }
    });
    let columns = fields.into_iter().filter_map(|id| table.column_by_id(id));
    let columns: Vec<&str> = columns.map(|column| column.name.as_str()).collect();
    let mut error = error.with("table", &table.name);
    // The columns are named here, so the facade has none to add.
    error.unnamed_column = None;
    let error = match columns.is_empty() {
        true => error,
        false => error.with("columns", columns.join(",")),
    };
    error.with("constraint", constraint.id.0)
}

/// Refuses a row for which a CHECK of `table` is false; `NULL` passes.
pub(crate) fn hold(table: &Table, check: &dyn RowCheck, row: Row<'_>) -> Result<(), Error> {
    for constraint in &table.checks {
        let holds = check.eval(&constraint.expr, row);
        if holds.map_err(|error| refused(table, constraint, error))? == Value::Boolean(false) {
            let message = format!("table {}: a check is false", table.name);
            let error = Error::new(ErrorCode::ConstraintViolation, message);
            return Err(refused(table, constraint, error));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use boundsdb_types::{ColumnAt, ConstraintId, DataType, FieldId, TableId};

    use super::*;

    struct FailedCast;

    impl RowCheck for FailedCast {
        fn eval(&self, _: &Expr, _: Row<'_>) -> Result<Value, Error> {
            let mut error = Error::new(ErrorCode::TypeMismatch, "");
            error.unnamed_column = Some(ColumnAt::Field(FieldId(1)));
            Err(error)
        }
    }

    #[test]
    fn a_failed_check_leaves_no_column_to_name() {
        let kind = ExprKind::Field(FieldId(1));
        let data_type = DataType::Text;
        let check = Check {
            id: ConstraintId(2),
            expr: Expr { data_type, kind },
        };
        let table = Table {
            id: TableId(1),
            name: "t".into(),
            next_field_id: 2,
            columns: Vec::new(),
            keys: Vec::new(),
            checks: vec![check],
        };
        let row = Row {
            fields: &[],
            values: &[],
        };
        let error = hold(&table, &FailedCast, row).unwrap_err();
        assert_eq!(error.unnamed_column, None);
    }
}
