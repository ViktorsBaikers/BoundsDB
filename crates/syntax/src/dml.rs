use boundsdb_types::{Error, limits};

use crate::ast::{Insert, Statement};
use crate::cursor::Cursor;
use crate::expr::expression;

/// The items between parentheses, at most `MAX_COLUMNS`.
fn list<T>(
    c: &mut Cursor<'_>,
    item: fn(&mut Cursor<'_>) -> Result<T, Error>,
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

pub(crate) fn insert(c: &mut Cursor<'_>) -> Result<Insert, Error> {
    c.expect("insert")?;
    c.expect("into")?;
    let table = c.name()?;
    let columns = match c.is("(") {
        true => list(c, |c| c.name())?,
        false => Vec::new(),
    };
    if ["select", "with", "default"].iter().any(|word| c.is(word)) {
        return Err(c.unsupported("INSERT without VALUES"));
    }
    c.expect("values")?;
    let (mut rows, mut row_spans) = (Vec::new(), Vec::new());
    loop {
        let start = c.start();
        rows.push(list(c, expression)?);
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
    Err(c.unsupported("a supplied transaction identity"))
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
