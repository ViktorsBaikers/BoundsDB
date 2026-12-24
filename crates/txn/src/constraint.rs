use std::collections::{BTreeMap, BTreeSet};

use boundsdb_catalog::{Check, Table};
use boundsdb_types::{
    Error, ErrorCode, Expr, ExprKind, FieldId, Row, RowId, ScanBounds, TableId, Value,
};

use crate::Transaction;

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

/// Gives `each` current row of a table as the transaction sees it, staged rows included,
/// with exactly the columns of the draft table, until it returns `false`.
fn every(
    transaction: &Transaction,
    table: TableId,
    fields: &[FieldId],
    mut each: impl FnMut(RowId, Row<'_>) -> bool,
) -> Result<(), Error> {
    let root = transaction.root();
    let draft = root.catalog().table(table).ok_or_else(|| {
        Error::new(
            ErrorCode::UnknownTable,
            format!("no table has the ID {table}"),
        )
    })?;
    let mut scan = root.scan(table, root.head(), fields, &ScanBounds::default());
    while let Some(mut group) = scan.next_group()? {
        group.project(draft);
        if !group.rows().all(|(id, row)| each(id, row)) {
            break;
        }
    }
    Ok(())
}

/// The first row without a value in the column.
pub fn first_null(
    transaction: &Transaction,
    table: TableId,
    field: FieldId,
) -> Result<Option<RowId>, Error> {
    let mut found = None;
    every(transaction, table, &[field], |id, row| {
        if row.get(field).is_none_or(Value::is_null) {
            found = Some(id);
        }
        found.is_none()
    })?;
    Ok(found)
}

/// The first two rows with the same values in `fields`; a row with a NULL there is
/// equal to none.
pub fn first_duplicate(
    transaction: &Transaction,
    table: TableId,
    fields: &[FieldId],
) -> Result<Option<(RowId, RowId)>, Error> {
    let mut seen = BTreeMap::new();
    let mut found = None;
    every(transaction, table, fields, |id, row| {
        let tuple = fields.iter().map(|&field| row.get(field).cloned());
        let tuple: Option<Vec<Value>> = tuple.collect();
        if let Some(tuple) = tuple.filter(|tuple| !tuple.iter().any(Value::is_null)) {
            found = seen.insert(tuple, id).map(|first| (first, id));
        }
        found.is_none()
    })?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use boundsdb_catalog::{Change, ColumnDef};
    use boundsdb_store::{StdVfs, Store};
    use boundsdb_types::{ColumnAt, ConstraintId, DataType, DatabaseId, TransactionId};

    use super::*;
    use crate::Write;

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

    #[test]
    fn row_checks_see_stored_and_staged_rows() {
        let column = |id: u32| ColumnDef {
            id: FieldId(id),
            name: format!("c{id}"),
            data_type: DataType::BigInt,
            nullable: true,
            default: None,
            missing: None,
        };
        let table = Table {
            id: TableId(1),
            name: "t".into(),
            next_field_id: 3,
            columns: vec![column(1), column(2)],
            keys: Vec::new(),
            checks: Vec::new(),
        };
        let name = format!("boundsdb-txn-row-checks-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&path);
        let id = DatabaseId([1; 16]);
        let store = Store::init(Arc::new(StdVfs), &path, Default::default(), id).unwrap();
        let stage = |transaction: &mut Transaction, rows: &[[Option<i64>; 2]]| {
            let value = |n: &Option<i64>| n.map_or(Value::Null, Value::BigInt);
            let mut rows = rows.iter().map(|row| Ok(row.iter().map(value).collect()));
            let write = Write::Rows {
                table: TableId(1),
                rows: &mut rows,
            };
            transaction.stage(write, &FailedCast).unwrap();
        };
        let begin = |n| Transaction::begin(&store, TransactionId([n; 16])).unwrap();
        let mut first = begin(1);
        let create = Change::CreateTable {
            table,
            next_row_id: 1,
        };
        first.stage(Write::Change(create), &FailedCast).unwrap();
        stage(&mut first, &[[Some(1), None], [Some(2), Some(5)]]);
        first.commit(&store).unwrap();

        let mut second = begin(2);
        let found = |t: &Transaction| {
            let null = first_null(t, TableId(1), FieldId(1)).unwrap();
            let both = [FieldId(1), FieldId(2)];
            let twice = first_duplicate(t, TableId(1), &both).unwrap();
            let one = first_duplicate(t, TableId(1), &both[..1]).unwrap();
            (null, twice, one)
        };
        assert_eq!(found(&second), (None, None, None));
        // Only a stored row has no value in the second column.
        let null = first_null(&second, TableId(1), FieldId(2)).unwrap();
        assert_eq!(null, Some(RowId(1)));
        // Equal values beside a NULL make no rows equal.
        let mut third = begin(3);
        stage(&mut third, &[[Some(9), None], [Some(9), None]]);
        let both = [FieldId(1), FieldId(2)];
        assert_eq!(first_duplicate(&third, TableId(1), &both).unwrap(), None);
        drop(third);
        stage(&mut second, &[[Some(2), Some(5)], [None, Some(1)]]);
        let pair = Some((RowId(2), RowId(3)));
        assert_eq!(found(&second), (Some(RowId(4)), pair, pair));
        drop(second);
        drop(store);
        std::fs::remove_dir_all(&path).unwrap();
    }
}
