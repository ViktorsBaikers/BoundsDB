//! `ALTER TABLE ... ADD COLUMN` and `ALTER COLUMN`.

use boundsdb_types::Error;

use crate::alter::{name, other};
use crate::ast::{ColumnAction, ColumnDef, Name, Statement};
use crate::create::data_type;
use crate::cursor::Cursor;
use crate::expr::expression;

/// `name type [NOT NULL] [DEFAULT constant]` after `ADD COLUMN`.
pub(crate) fn add_column(c: &mut Cursor<'_>, table: Name) -> Result<Statement, Error> {
    if c.is("if") && c.next_is("not") {
        return Err(c.unsupported_words("IF NOT EXISTS", 0, 2));
    }
    let name = name(c)?;
    let data_type = data_type(c)?;
    let (mut nullability, mut default) = (None, None);
    loop {
        if c.is("not") || c.is("null") {
            if nullability.is_some() {
                return Err(c.syntax("nullability is stated twice"));
            }
            let not_null = c.eat("not");
            c.expect("null")?;
            nullability = Some(not_null);
        } else if c.is("default") {
            if default.is_some() {
                return Err(c.syntax("a default is stated twice"));
            }
            c.advance();
            default = Some(expression(c)?);
        } else if c.at_end() || c.is(";") || c.is(",") {
            break;
        } else {
            return Err(c.unsupported("this column clause"));
        }
    }
    let column = ColumnDef {
        name,
        data_type,
        not_null: nullability == Some(true),
        default,
    };
    Ok(Statement::AddColumn { table, column })
}

/// What follows `ALTER COLUMN`.
pub(crate) fn alter_column(c: &mut Cursor<'_>, table: Name) -> Result<Statement, Error> {
    let column = name(c)?;
    let form = "this ALTER COLUMN form";
    let action = if c.eat("set") {
        if c.eat("not") {
            c.expect("null")?;
            ColumnAction::SetNotNull
        } else if c.eat("default") {
            ColumnAction::SetDefault(expression(c)?)
        } else {
            return Err(other(c, form, "expected NOT NULL or DEFAULT"));
        }
    } else if c.eat("drop") {
        if !c.eat("default") {
            return Err(other(c, form, "expected DEFAULT"));
        }
        ColumnAction::DropDefault
    } else if c.eat("type") {
        ColumnAction::SetType(data_type(c)?)
    } else {
        return Err(other(c, form, "expected SET, DROP DEFAULT or TYPE"));
    };
    Ok(Statement::AlterColumn {
        table,
        column,
        action,
    })
}
