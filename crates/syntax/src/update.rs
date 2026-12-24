//! `UPDATE` and `DELETE`.

use boundsdb_types::{Error, limits};

use crate::alter::name;
use crate::ast::{Delete, Expr, Name, Update};
use crate::cursor::Cursor;
use crate::expr::expression;

/// `SET column = expression, ...` without the `SET`.
pub(crate) fn assignments(c: &mut Cursor<'_>) -> Result<Vec<(Name, Expr)>, Error> {
    c.separated("MAX_COLUMNS", limits::MAX_COLUMNS, |c| {
        let column = name(c)?;
        c.expect("=")?;
        if c.is("default") {
            return Err(c.unsupported("DEFAULT"));
        }
        Ok((column, expression(c)?))
    })
}

/// The table of an `UPDATE` or a `DELETE`: no `ONLY` before it and no alias after it.
fn table(c: &mut Cursor<'_>) -> Result<Name, Error> {
    // `only` is also a name, as in `UPDATE only SET ...`.
    if c.is("only") && c.name_at(1) && !c.next_is("set") {
        return Err(c.unsupported("ONLY"));
    }
    let table = name(c)?;
    if c.is("as") {
        return Err(c.unsupported("a table alias"));
    }
    Ok(table)
}

fn filter(c: &mut Cursor<'_>) -> Result<Option<Expr>, Error> {
    let filter = match c.eat("where") {
        true => Some(expression(c)?),
        false => None,
    };
    if c.is("returning") {
        return Err(c.unsupported("RETURNING"));
    }
    Ok(filter)
}

pub(crate) fn update(c: &mut Cursor<'_>) -> Result<Update, Error> {
    c.expect("update")?;
    let table = table(c)?;
    c.expect("set")?;
    let assignments = assignments(c)?;
    if c.is("from") {
        return Err(c.unsupported("UPDATE FROM"));
    }
    Ok(Update {
        table,
        assignments,
        filter: filter(c)?,
    })
}

pub(crate) fn delete(c: &mut Cursor<'_>) -> Result<Delete, Error> {
    c.expect("delete")?;
    c.expect("from")?;
    let table = table(c)?;
    if c.is("using") {
        return Err(c.unsupported("DELETE USING"));
    }
    Ok(Delete {
        table,
        filter: filter(c)?,
    })
}
