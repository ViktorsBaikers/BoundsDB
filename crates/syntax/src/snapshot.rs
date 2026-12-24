//! `BEGIN AS OF SNAPSHOT` and `SHOW SNAPSHOTS`.

use boundsdb_types::{Error, Revision};

use crate::ast::Statement;
use crate::cursor::Cursor;
use crate::expr::expression;
use crate::lexer::TokenKind;

/// `AS OF SNAPSHOT n` after `BEGIN`.
pub(crate) fn begin_at(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.expect("as")?;
    c.expect("of")?;
    c.expect("snapshot")?;
    if *c.kind() != TokenKind::Integer {
        return Err(c.syntax("expected a revision number"));
    }
    // A number past every revision is refused as an unknown one.
    let revision = Revision(c.raw().parse().unwrap_or(u64::MAX));
    c.advance();
    Ok(Statement::BeginAt { revision })
}

/// `SHOW SNAPSHOTS [LIMIT n] [OFFSET m]`.
pub(crate) fn show(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.expect("show")?;
    c.expect("snapshots")?;
    let mut limit = None;
    if c.eat("limit") {
        if c.is("all") {
            return Err(c.unsupported_words("LIMIT ALL", 1, 0));
        }
        limit = Some(expression(c)?);
    }
    let mut offset = None;
    if c.eat("offset") {
        offset = Some(expression(c)?);
    }
    Ok(Statement::ShowSnapshots { limit, offset })
}
