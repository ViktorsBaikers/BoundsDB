use boundsdb_types::{Error, ErrorCode, Span};

use crate::ast::{Expr, ExprKind};
use crate::cursor::Cursor;
use crate::expr::expression;

fn refuse(code: ErrorCode, message: &str, span: Span) -> Error {
    let mut error = Error::new(code, message);
    error.span = Some(span);
    error
}

/// A rule is one expression to the end of its text, without comments,
/// terminators, parameters or aggregates.
pub fn parse_rule(text: &str) -> Result<Expr, Error> {
    let mut c = Cursor::new(text)?;
    if let Some(span) = c.comment() {
        let message = "a rule cannot hold a comment";
        return Err(refuse(ErrorCode::SyntaxError, message, span));
    }
    let expr = expression(&mut c)?;
    if !c.at_end() {
        return Err(c.syntax("a rule is one expression"));
    }
    let mut open = vec![&expr];
    while let Some(node) = open.pop() {
        if matches!(
            node.kind,
            ExprKind::Aggregate { .. } | ExprKind::Parameter(_)
        ) {
            let message = "a rule cannot hold an aggregate or a parameter";
            return Err(refuse(ErrorCode::Unsupported, message, node.span));
        }
        open.extend(node.children());
    }
    Ok(expr)
}
