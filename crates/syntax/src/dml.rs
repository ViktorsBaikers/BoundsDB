use boundsdb_types::{ColumnAt, Error, limits};

use crate::alter::name;
use crate::ast::{Insert, Name, Statement};
use crate::cursor::Cursor;
use crate::expr::expression;
use crate::lexer::TokenKind;

/// The items between parentheses, at most `max`, the limit of this `name`.
pub(crate) fn list<'a, T>(
    c: &mut Cursor<'a>,
    name: &'static str,
    max: usize,
    item: impl FnMut(&mut Cursor<'a>) -> Result<T, Error>,
) -> Result<Vec<T>, Error> {
    c.expect("(")?;
    let items = c.separated(name, max, item)?;
    c.expect(")")?;
    Ok(items)
}

/// Names the row of a value that could not be parsed, and its column. Without a
/// column list only the catalog knows the name, so the error takes the
/// position, which the session names.
fn in_row(mut error: Error, row: u64, at: usize, table: &Name, columns: &[Name]) -> Error {
    error.row = Some(row);
    let mut error = error.with("table", &table.text);
    match columns.get(at) {
        Some(column) => error.with("columns", &column.text),
        None => {
            if columns.is_empty() {
                error.unnamed_column = Some(ColumnAt::Position(at));
            }
            error
        }
    }
}

pub(crate) fn insert(c: &mut Cursor<'_>) -> Result<Insert, Error> {
    c.expect("insert")?;
    if c.is("or") {
        return Err(c.unsupported_words("INSERT OR", 1, 0));
    }
    c.expect("into")?;
    let table = name(c)?;
    if c.is("as") {
        return Err(c.unsupported("an INSERT alias"));
    }
    let columns = match c.is("(") && !c.at_query() {
        true => list(c, "MAX_COLUMNS", limits::MAX_COLUMNS, name)?,
        false => Vec::new(),
    };
    if c.at_query() || ["select", "with", "default"].iter().any(|word| c.is(word)) {
        return Err(c.unsupported("INSERT without VALUES"));
    }
    c.expect("values")?;
    let (mut rows, mut row_spans) = (Vec::new(), Vec::new());
    loop {
        let start = c.start();
        let (number, mut at) = (rows.len() as u64 + 1, 0);
        rows.push(list(c, "MAX_COLUMNS", limits::MAX_COLUMNS, |c| {
            let value = match c.is("default") {
                true => Err(c.unsupported("DEFAULT")),
                false => expression(c),
            };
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
    if c.follows(&["not", "deferrable"]) {
        return Err(c.unsupported("a transaction mode"));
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

/// What may follow `COMMIT` or `ROLLBACK`; `AND [NO] CHAIN` is refused.
fn end_of_transaction(c: &mut Cursor<'_>) -> Result<(), Error> {
    c.eat("transaction");
    if c.is("and") && (c.next_is("chain") || c.next_is("no")) {
        return Err(c.unsupported("a chained transaction"));
    }
    Ok(())
}

pub(crate) fn commit(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.expect("commit")?;
    end_of_transaction(c)?;
    Ok(Statement::Commit)
}

pub(crate) fn rollback(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.expect("rollback")?;
    // Whether `TO` stands beside `ROLLBACK`, so that the refusal covers both.
    let beside = usize::from(c.is("to"));
    end_of_transaction(c)?;
    if c.is("to") && c.value_at(1) {
        return Err(c.unsupported_words("ROLLBACK TO", beside, 0));
    }
    Ok(Statement::Rollback)
}
