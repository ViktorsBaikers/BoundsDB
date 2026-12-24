//! `ALTER`, `DROP`, `SHOW TABLES` and `DESCRIBE`.

use boundsdb_types::Error;

use crate::ast::{Name, Statement};
use crate::cursor::Cursor;
use crate::evolve;

/// Refuses a form that this dialect does not have; a statement that stops short
/// is a syntax error.
pub(crate) fn other(c: &Cursor<'_>, form: &str, expected: &str) -> Error {
    // No statement goes to `TO` or `COLUMN` directly here.
    match c.at_end() || c.is(";") || c.is("to") || c.is("column") || c.doubled() {
        true => c.syntax(expected),
        false => c.unsupported(form),
    }
}

/// A name on its own: no `IF EXISTS` before it and no qualifier.
pub(crate) fn name(c: &mut Cursor<'_>) -> Result<Name, Error> {
    if c.is("if") && c.next_is("exists") {
        return Err(c.unsupported_words("IF EXISTS", 0, 1));
    }
    let name = c.name()?;
    if c.is(".") {
        return Err(c.unsupported("a qualified name"));
    }
    Ok(name)
}

/// `TABLE name` after `ALTER` or `DROP`.
fn table_name(c: &mut Cursor<'_>, form: &str) -> Result<Name, Error> {
    c.advance();
    if !c.eat("table") {
        return Err(other(c, form, "expected TABLE"));
    }
    name(c)
}

pub(crate) fn alter(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    let statement = action(c)?;
    if c.is(",") {
        return Err(c.unsupported("a second ALTER TABLE action"));
    }
    Ok(statement)
}

fn action(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    let table = table_name(c, "this ALTER form")?;
    if c.eat("rename") {
        if c.eat("to") {
            let to = name(c)?;
            return Ok(Statement::RenameTable { table, to });
        }
        if c.eat("column") {
            let column = name(c)?;
            c.expect("to")?;
            let to = name(c)?;
            return Ok(Statement::RenameColumn { table, column, to });
        }
    } else if c.is("add") && c.next_is("column") {
        c.advance();
        c.advance();
        return evolve::add_column(c, table);
    } else if c.is("alter") && c.next_is("column") {
        c.advance();
        c.advance();
        return evolve::alter_column(c, table);
    } else if c.eat("drop") && c.eat("column") {
        let column = name(c)?;
        if c.is("cascade") || c.is("restrict") {
            return Err(c.unsupported("this DROP clause"));
        }
        return Ok(Statement::DropColumn { table, column });
    }
    let form = "this ALTER TABLE form";
    Err(other(c, form, "expected RENAME or DROP COLUMN"))
}

pub(crate) fn drop_table(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    let table = table_name(c, "this DROP form")?;
    if c.is(",") || c.is("cascade") || c.is("restrict") {
        return Err(c.unsupported("this DROP clause"));
    }
    Ok(Statement::DropTable { table })
}

pub(crate) fn show(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.advance();
    if !c.eat("tables") {
        return Err(other(c, "this SHOW form", "expected TABLES"));
    }
    if ["from", "in", "like", "where"]
        .iter()
        .any(|word| c.is(word))
    {
        return Err(c.unsupported("this SHOW TABLES clause"));
    }
    Ok(Statement::ShowTables)
}

pub(crate) fn describe(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.advance();
    if c.is("select") || (c.is("view") || c.is("table")) && c.name_at(1) {
        return Err(c.unsupported("this DESCRIBE form"));
    }
    let table = name(c)?;
    Ok(Statement::Describe { table })
}
