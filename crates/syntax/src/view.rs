//! `CREATE VIEW` and `DROP VIEW`.

use boundsdb_types::Error;

use crate::alter::name;
use crate::ast::Statement;
use crate::cursor::Cursor;
use crate::select::select;

pub(crate) fn create(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.expect("create")?;
    c.expect("view")?;
    if c.is("if") && c.next_is("not") {
        return Err(c.unsupported_words("IF NOT EXISTS", 0, 2));
    }
    let view = name(c)?;
    if c.is("(") {
        return Err(c.unsupported("a view column list"));
    }
    c.expect("as")?;
    let start = c.start();
    let query = select(c)?;
    Ok(Statement::CreateView {
        name: view,
        query: Box::new(query),
        text: c.text_from(start).into(),
    })
}

pub(crate) fn drop(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.expect("drop")?;
    c.expect("view")?;
    let name = name(c)?;
    if c.is(",") || c.is("cascade") || c.is("restrict") {
        return Err(c.unsupported("this DROP clause"));
    }
    Ok(Statement::DropView { name })
}
