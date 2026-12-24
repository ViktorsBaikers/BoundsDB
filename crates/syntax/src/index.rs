//! `CREATE INDEX` and `DROP INDEX`.

use boundsdb_types::{Error, limits};

use crate::alter::name;
use crate::ast::Statement;
use crate::cursor::Cursor;
use crate::dml::list;

pub(crate) fn create(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.expect("create")?;
    let unique = c.eat("unique");
    c.expect("index")?;
    if c.is("if") && c.next_is("not") {
        return Err(c.unsupported("IF NOT EXISTS"));
    }
    let index = name(c)?;
    c.expect("on")?;
    let table = name(c)?;
    let columns = list(c, "MAX_KEY_COLUMNS", limits::MAX_KEY_COLUMNS, |c| {
        let column = name(c)?;
        if c.is("asc") || c.is("desc") || c.is("nulls") || c.is("collate") {
            return Err(c.unsupported("an index column order"));
        }
        Ok(column)
    })?;
    if c.is("where") || c.is("include") || c.is("using") {
        return Err(c.unsupported("this CREATE INDEX clause"));
    }
    Ok(Statement::CreateIndex {
        unique,
        name: index,
        table,
        columns,
    })
}

pub(crate) fn drop(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.expect("drop")?;
    c.expect("index")?;
    let name = name(c)?;
    if c.is(",") || c.is("cascade") || c.is("restrict") {
        return Err(c.unsupported("this DROP clause"));
    }
    Ok(Statement::DropIndex { name })
}
