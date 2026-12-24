use std::collections::HashSet;
use std::sync::Arc;

use boundsdb_types::{
    DataType, Error, ErrorCode, ExprKind, FieldId, TableId, Value, limit_exceeded, limits,
};

use crate::{Catalog, ColumnDef, Index, Origin, Table, View, evolve, index, view};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    CreateTable {
        table: Table,
        next_row_id: u64,
    },
    DropTable(TableId),
    RenameTable(TableId, String),
    RenameColumn(TableId, FieldId, String),
    DropColumn(TableId, FieldId),
    AddColumn {
        table: TableId,
        column: ColumnDef,
    },
    /// The complete state of a column after the change.
    ColumnState {
        table: TableId,
        field: FieldId,
        data_type: DataType,
        nullable: bool,
        default: Option<Value>,
        missing: Option<Value>,
    },
    CreateIndex(Index),
    DropIndex(u32),
    CreateView(View),
    DropView(u32),
}

pub(crate) fn refuse(code: ErrorCode, message: String) -> Error {
    Error::new(code, message)
}

pub(crate) fn invalid(message: &str) -> Error {
    refuse(ErrorCode::InvalidArgument, message.into())
}

pub(crate) fn name_fits(name: &str) -> Result<(), Error> {
    if name.is_empty() {
        return Err(invalid("a name is empty"));
    }
    if name.len() > limits::MAX_IDENTIFIER_BYTES {
        return Err(limit_exceeded(
            "MAX_IDENTIFIER_BYTES",
            limits::MAX_IDENTIFIER_BYTES,
        ));
    }
    Ok(())
}

pub(crate) fn duplicate_table(name: &str) -> Error {
    refuse(
        ErrorCode::DuplicateName,
        format!("a table named {name} exists already"),
    )
    .with("table", name)
}

/// Checks a new table on its own and against the IDs in use.
fn check_table(catalog: &Catalog, table: &Table) -> Result<(), Error> {
    name_fits(&table.name)?;
    if catalog.find(&table.name).is_some() || catalog.find_view(&table.name).is_some() {
        return Err(duplicate_table(&table.name));
    }
    if catalog.tables.len() >= limits::MAX_TABLES {
        return Err(limit_exceeded("MAX_TABLES", limits::MAX_TABLES));
    }
    if table.columns.is_empty() {
        return Err(invalid("a table needs a column"));
    }
    for (count, max, name) in [
        (table.columns.len(), limits::MAX_COLUMNS, "MAX_COLUMNS"),
        (table.keys.len(), limits::MAX_KEYS, "MAX_KEYS"),
        (table.checks.len(), limits::MAX_CHECKS, "MAX_CHECKS"),
    ] {
        if count > max {
            return Err(limit_exceeded(name, max));
        }
    }

    let mut names = HashSet::new();
    let mut last = FieldId(0);
    for column in &table.columns {
        name_fits(&column.name)?;
        if !names.insert(&column.name) {
            let message = format!("column {} is declared twice", column.name);
            return Err(refuse(ErrorCode::DuplicateName, message).with("columns", &column.name));
        }
        if column.id <= last || column.id.0 >= table.next_field_id {
            return Err(invalid("field IDs are out of order"));
        }
        last = column.id;
    }

    // IDs only grow, so every one below the next is taken.
    let mut used = HashSet::new();
    let mut fresh = |id: u32| {
        if id < catalog.next_object_id || id == u32::MAX || !used.insert(id) {
            return Err(invalid("an object ID is not free"));
        }
        Ok(())
    };
    fresh(table.id.0)?;

    let mut primary = false;
    let mut last = 0;
    for key in &table.keys {
        fresh(key.id.0)?;
        if key.id.0 <= last {
            return Err(invalid("constraint IDs are out of order"));
        }
        last = key.id.0;
        if key.primary && std::mem::replace(&mut primary, true) {
            return Err(invalid("a table has one primary key"));
        }
        if key.fields.is_empty() {
            return Err(invalid("a key needs a column"));
        }
        if key.fields.len() > limits::MAX_KEY_COLUMNS {
            return Err(limit_exceeded("MAX_KEY_COLUMNS", limits::MAX_KEY_COLUMNS));
        }
        let mut seen = HashSet::new();
        for &field in &key.fields {
            let column = table.column_by_id(field);
            let column = column.ok_or_else(|| invalid("a key names a missing column"))?;
            if !seen.insert(field) {
                return Err(invalid("a key names a column twice"));
            }
            if key.primary && column.nullable {
                return Err(invalid("a primary key column is nullable"));
            }
        }
    }

    let mut last = 0;
    for check in &table.checks {
        fresh(check.id.0)?;
        if check.id.0 <= last {
            return Err(invalid("constraint IDs are out of order"));
        }
        last = check.id.0;
        if check.expr.data_type != DataType::Boolean {
            return Err(refuse(
                ErrorCode::TypeMismatch,
                "a CHECK is not BOOLEAN".into(),
            ));
        }
        let mut wrong = false;
        check.expr.visit(&mut |node| match node.kind {
            ExprKind::Parameter(_) => wrong = true,
            ExprKind::Field(field) => {
                let column = table.column_by_id(field);
                wrong |= column.is_none_or(|column| column.data_type != node.data_type);
            }
            _ => {}
        });
        if wrong {
            return Err(invalid("a CHECK names something the table does not have"));
        }
        // The reader refuses such a file, so it must never be written.
        if !check.expr.well_typed() {
            return Err(refuse(
                ErrorCode::TypeMismatch,
                "a CHECK is ill-typed".into(),
            ));
        }
    }
    Ok(())
}

impl Catalog {
    pub(crate) fn expect(&mut self, id: TableId) -> Result<&mut Table, Error> {
        let table = self.tables.get_mut(&id);
        let table = table
            .ok_or_else(|| refuse(ErrorCode::UnknownTable, format!("no table has the ID {id}")))?;
        Ok(Arc::make_mut(table))
    }

    pub(crate) fn expect_column(&self, id: TableId, field: FieldId) -> Result<usize, Error> {
        let table = self
            .table(id)
            .ok_or_else(|| refuse(ErrorCode::UnknownTable, format!("no table has the ID {id}")))?;
        let found = table.columns.iter().position(|column| column.id == field);
        found.ok_or_else(|| {
            refuse(
                ErrorCode::UnknownColumn,
                format!("table {} has no field {field}", table.name),
            )
            .with("table", &table.name)
        })
    }

    /// Applies one change and raises the version by one. A refusal changes nothing.
    pub fn apply(&mut self, change: &Change) -> Result<(), Error> {
        match change {
            Change::CreateTable { table, .. } => {
                check_table(self, table)?;
                let keys = table.keys.iter().map(|key| key.id.0);
                let checks = table.checks.iter().map(|check| check.id.0);
                let top = keys.chain(checks).fold(table.id.0, u32::max);
                self.next_object_id = self.next_object_id.max(top + 1);
                self.tables.insert(table.id, Arc::new(table.clone()));
                self.origins.insert(table.id, Origin::default());
            }
            Change::DropTable(id) => {
                self.expect(*id)?;
                view::unused(self, *id, None)?;
                self.indexes.retain(|_, index| index.table != *id);
                self.tables.remove(id);
                self.origins.remove(id);
            }
            Change::RenameTable(id, name) => {
                name_fits(name)?;
                if self.find(name).is_some() || self.find_view(name).is_some() {
                    return Err(duplicate_table(name));
                }
                view::unused(self, *id, None)?;
                self.expect(*id)?.name.clone_from(name);
            }
            Change::RenameColumn(id, field, name) => {
                name_fits(name)?;
                let at = self.expect_column(*id, *field)?;
                view::unused(self, *id, Some(*field))?;
                let table = self.expect(*id)?;
                if table.column(name).is_some() {
                    let message = format!("a column named {name} exists already");
                    return Err(refuse(ErrorCode::DuplicateName, message).with("columns", name));
                }
                table.columns[at].name.clone_from(name);
            }
            Change::DropColumn(id, field) => {
                let at = self.expect_column(*id, *field)?;
                view::unused(self, *id, Some(*field))?;
                index::unused(self, *id, *field)?;
                let table = self.expect(*id)?;
                // Refused as such, whatever uses it.
                if table.columns.len() == 1 {
                    return Err(invalid("the last column of a table cannot be dropped"));
                }
                let mut used = table.keys.iter().any(|key| key.fields.contains(field));
                for check in &table.checks {
                    check
                        .expr
                        .visit(&mut |node| used |= node.kind == ExprKind::Field(*field));
                }
                if used {
                    let name = &table.columns[at].name;
                    let message = format!("a key or CHECK uses column {name}");
                    return Err(refuse(ErrorCode::DependentObject, message)
                        .with("table", &table.name)
                        .with("columns", name));
                }
                table.columns.remove(at);
            }
            Change::AddColumn { table, column } => evolve::add(self, *table, column)?,
            Change::ColumnState {
                table,
                field,
                data_type,
                nullable,
                default,
                missing,
            } => {
                evolve::fits(default.as_ref(), *data_type)?;
                evolve::fits(missing.as_ref(), *data_type)?;
                let column = evolve::state(self, *table, *field, *data_type)?;
                column.nullable = *nullable;
                column.data_type = *data_type;
                column.default.clone_from(default);
                column.missing.clone_from(missing);
            }
            Change::CreateIndex(created) => index::create(self, created)?,
            Change::DropIndex(id) => index::drop(self, *id)?,
            Change::CreateView(created) => view::create(self, created)?,
            Change::DropView(id) => view::drop(self, *id)?,
        }
        self.version += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use boundsdb_types::{BinaryOp, ConstraintId, Expr, Value};

    use super::*;
    use crate::{Check, ColumnDef};

    #[test]
    fn ill_typed_check_is_refused_when_staged() {
        let boolean = |kind| Expr::new(DataType::Boolean, kind);
        let one = || {
            Box::new(Expr::new(
                DataType::BigInt,
                ExprKind::Literal(Value::BigInt(1)),
            ))
        };
        let x = || {
            let value = Value::Text("x".into());
            Box::new(Expr::new(DataType::Text, ExprKind::Literal(value)))
        };
        let yes = || Box::new(boolean(ExprKind::Literal(Value::Boolean(true))));
        let create = |exprs: Vec<Expr>| Change::CreateTable {
            table: Table {
                id: TableId(1),
                name: "t".into(),
                next_field_id: 2,
                columns: vec![ColumnDef {
                    id: FieldId(1),
                    name: "a".into(),
                    data_type: DataType::Boolean,
                    nullable: true,
                    default: None,
                    missing: None,
                }],
                keys: Vec::new(),
                checks: (2..)
                    .zip(exprs)
                    .map(|(id, expr)| Check {
                        id: ConstraintId(id),
                        expr,
                    })
                    .collect(),
            },
            next_row_id: 1,
        };
        let sound = boolean(ExprKind::Binary(BinaryOp::Equal, one(), one()));
        // Each ill-typed one is BOOLEAN at the top and ill-typed below.
        let mixed = boolean(ExprKind::Binary(BinaryOp::Equal, one(), x()));
        for exprs in [
            vec![boolean(ExprKind::NullIf(yes(), x()))],
            vec![mixed.clone()],
            vec![sound.clone(), mixed],
        ] {
            let mut catalog = Catalog::default();
            let error = catalog.apply(&create(exprs)).unwrap_err();
            assert_eq!(error.code, ErrorCode::TypeMismatch, "{error}");
            assert_eq!(error.message, "a CHECK is ill-typed");
            assert_eq!(catalog, Catalog::default());
        }
        Catalog::default().apply(&create(vec![sound])).unwrap();
    }

    #[test]
    fn a_table_takes_1024_columns_64_keys_and_64_checks() {
        let apply = |columns: u32, keys: u32, checks: u32| {
            let columns: Vec<ColumnDef> = (1..=columns)
                .map(|id| ColumnDef {
                    id: FieldId(id),
                    name: format!("c{id}"),
                    data_type: DataType::BigInt,
                    nullable: true,
                    default: None,
                    missing: None,
                })
                .collect();
            let next = columns.len() as u32 + 1;
            let yes = ExprKind::Literal(Value::Boolean(true));
            let table = Table {
                id: TableId(1),
                name: "t".into(),
                next_field_id: next,
                columns,
                keys: (1..=keys)
                    .map(|id| crate::Key {
                        id: ConstraintId(next + id),
                        primary: false,
                        fields: vec![FieldId(id)],
                    })
                    .collect(),
                checks: (1..=checks)
                    .map(|id| Check {
                        id: ConstraintId(next + keys + id),
                        expr: Expr::new(DataType::Boolean, yes.clone()),
                    })
                    .collect(),
            };
            let create = Change::CreateTable {
                table,
                next_row_id: 1,
            };
            let applied = Catalog::default().apply(&create);
            applied.map_err(|error| error.detail("limit").map(str::to_owned))
        };
        assert_eq!(apply(1024, 64, 64), Ok(()));
        for (refused, limit) in [
            (apply(1025, 0, 0), "MAX_COLUMNS"),
            (apply(65, 65, 0), "MAX_KEYS"),
            (apply(1, 0, 65), "MAX_CHECKS"),
        ] {
            assert_eq!(refused, Err(Some(limit.to_owned())));
        }
    }
}
