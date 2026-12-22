//! `ALTER`, `DROP`, `SHOW TABLES` and `DESCRIBE`.

use boundsdb_types::Error;

use crate::ast::Statement;
use crate::cursor::Cursor;

pub(crate) fn alter(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    Err(c.unsupported("ALTER TABLE"))
}

pub(crate) fn drop_table(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    Err(c.unsupported("DROP TABLE"))
}

pub(crate) fn show(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    Err(c.unsupported("SHOW TABLES"))
}

pub(crate) fn describe(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    Err(c.unsupported("DESCRIBE"))
}
