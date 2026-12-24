use boundsdb_catalog::Table;
use boundsdb_txn::{Transaction, Write};
use boundsdb_types::{Error, ErrorCode, Value, assign};

use crate::session::Checks;
use crate::{Outcome, Session};

pub(crate) fn load(
    session: &mut Session<'_>,
    table: &str,
    columns: &[&str],
    rows: &mut dyn Iterator<Item = Vec<Value>>,
) -> Result<Outcome, Error> {
    session.staged(|transaction, _| stage(transaction, table, columns, rows))
}

/// For each column of `table`, where a row of the source has its value.
fn sources(table: &Table, columns: &[&str]) -> Result<Vec<Option<usize>>, Error> {
    let invalid = |message: &str| Error::new(ErrorCode::InvalidArgument, message);
    if columns.is_empty() {
        return Err(invalid("a load names at least one column"));
    }
    let mut sources = vec![None; table.columns.len()];
    for (at, &name) in columns.iter().enumerate() {
        let found = table.columns.iter().position(|column| column.name == name);
        let found = found.ok_or_else(|| {
            let message = format!("table {} has no column {name}", table.name);
            Error::new(ErrorCode::UnknownColumn, message)
                .with("table", &table.name)
                .with("columns", name)
        })?;
        if sources[found].replace(at).is_some() {
            return Err(invalid(&format!("column {name} is named twice")));
        }
    }
    Ok(sources)
}

/// Stages the rows as they arrive, up to the first one that is refused.
fn stage(
    transaction: &mut Transaction,
    name: &str,
    columns: &[&str],
    rows: &mut dyn Iterator<Item = Vec<Value>>,
) -> Result<u64, Error> {
    let found = transaction.root().catalog().find(name).cloned();
    let table = found.ok_or_else(|| {
        let message = format!("no table is named {name}");
        Error::new(ErrorCode::UnknownTable, message).with("table", name)
    })?;
    let sources = sources(&table, columns)?;
    let width = columns.len();
    let mut rows = rows.map(|mut row| {
        if row.len() != width {
            let message = format!("a row has {} values for {width} columns", row.len());
            return Err(Error::new(ErrorCode::InvalidArgument, message));
        }
        let columns = table.columns.iter().zip(&sources);
        columns
            .map(|(column, source)| {
                let Some(at) = *source else {
                    return Ok(column.default.clone().unwrap_or(Value::Null));
                };
                let value = std::mem::replace(&mut row[at], Value::Null);
                assign(value, column.data_type)
                    .map_err(|e| e.with("table", &table.name).with("columns", &column.name))
            })
            .collect()
    });
    let write = Write::Rows {
        table: table.id,
        rows: &mut rows,
    };
    transaction.stage(write, &Checks)
}
