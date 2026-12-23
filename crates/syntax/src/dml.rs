use boundsdb_types::{Error, limits};

use crate::alter::name;
use crate::ast::{Insert, Name, Statement};
use crate::cursor::Cursor;
use crate::expr::expression;
use crate::lexer::TokenKind;

/// The items between parentheses, at most `MAX_COLUMNS`.
fn list<T>(
    c: &mut Cursor<'_>,
    mut item: impl FnMut(&mut Cursor<'_>) -> Result<T, Error>,
) -> Result<Vec<T>, Error> {
    c.expect("(")?;
    let mut items = Vec::new();
    loop {
        if items.len() == limits::MAX_COLUMNS {
            return Err(c.limit("MAX_COLUMNS", limits::MAX_COLUMNS));
        }
        items.push(item(c)?);
        if !c.eat(",") {
            c.expect(")")?;
            return Ok(items);
        }
    }
}

/// Names the row of a value that could not be parsed, and its column. Without a
/// column list only the catalog knows the name, so the error takes the
/// position, which the session replaces.
fn in_row(mut error: Error, row: u64, at: usize, table: &Name, columns: &[Name]) -> Error {
    error.row = Some(row);
    let error = error.with("table", &table.text);
    match columns.get(at) {
        Some(column) => error.with("columns", &column.text),
        None if columns.is_empty() => error.with("position", at),
        None => error,
    }
}

pub(crate) fn insert(c: &mut Cursor<'_>) -> Result<Insert, Error> {
    c.expect("insert")?;
    c.expect("into")?;
    let table = name(c)?;
    let columns = match c.is("(") {
        true => list(c, name)?,
        false => Vec::new(),
    };
    if ["select", "with", "default"].iter().any(|word| c.is(word)) {
        return Err(c.unsupported("INSERT without VALUES"));
    }
    c.expect("values")?;
    let (mut rows, mut row_spans) = (Vec::new(), Vec::new());
    loop {
        let start = c.start();
        let (number, mut at) = (rows.len() as u64 + 1, 0);
        rows.push(list(c, |c| {
            let value = expression(c);
            let value = value.map_err(|error| in_row(error, number, at, &table, &columns));
            at += 1;
            value
        })?);
        row_spans.push(c.span_from(start));
        if !c.eat(",") {
            break;
        }
    }
    if c.is("on") || c.is("returning") {
        return Err(c.unsupported("this INSERT clause"));
    }
    Ok(Insert {
        table,
        columns,
        rows,
        row_spans,
    })
}

pub(crate) fn begin(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.expect("begin")?;
    if c.eat("transaction") && c.is("id") {
        return supplied_identity(c);
    }
    Ok(Statement::Begin { id: None })
}

/// `BEGIN TRANSACTION ID '<32 hex digits>'`.
fn supplied_identity(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.expect("id")?;
    let TokenKind::Text(text) = c.kind() else {
        return Err(c.syntax("expected the identity as a string"));
    };
    let id = text.parse().map_err(|mut error: Error| {
        error.span = Some(c.span());
        error
    })?;
    c.advance();
    Ok(Statement::Begin { id: Some(id) })
}

pub(crate) fn commit(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.expect("commit")?;
    c.eat("transaction");
    Ok(Statement::Commit)
}

pub(crate) fn rollback(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.expect("rollback")?;
    c.eat("transaction");
    Ok(Statement::Rollback)
}
