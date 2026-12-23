//! The lexer, syntax tree, statement parsers, rule parser and splitter.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod alter;
pub mod ast;
mod create;
mod cursor;
mod dml;
mod expr;
mod lexer;
mod rule;
mod select;
mod splitter;

use boundsdb_types::{Error, Span};
pub use rule::parse_rule;
pub use splitter::{Piece, Splitter};

use ast::Statement;
use cursor::Cursor;

/// Statements that other positions own; they are refused, never misread.
const UNSUPPORTED: [&str; 18] = [
    "analyze",
    "attach",
    "copy",
    "delete",
    "grant",
    "merge",
    "pragma",
    "release",
    "replace",
    "revoke",
    "savepoint",
    "set",
    "truncate",
    "update",
    "upsert",
    "vacuum",
    "values",
    "with",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub statement: Statement,
    /// The number of `?` in the statement.
    pub parameters: usize,
    /// The whole statement.
    pub span: Span,
}

/// Parses exactly one statement, with at most one terminating `;`.
pub fn parse_statement(text: &str) -> Result<Parsed, Error> {
    let mut cursor = Cursor::new(text)?;
    let c = &mut cursor;
    let start = c.start();
    let statement = if c.is("select") {
        Statement::Select(Box::new(select::select(c)?))
    } else if c.is("explain") {
        select::explain(c)?
    } else if c.is("create") {
        Statement::CreateTable(create::create_table(c)?)
    } else if c.is("alter") {
        alter::alter(c)?
    } else if c.is("drop") {
        alter::drop_table(c)?
    } else if c.is("show") {
        alter::show(c)?
    } else if c.is("describe") {
        alter::describe(c)?
    } else if c.is("insert") {
        Statement::Insert(dml::insert(c)?)
    } else if c.is("begin") {
        dml::begin(c)?
    } else if c.is("commit") {
        dml::commit(c)?
    } else if c.is("rollback") {
        dml::rollback(c)?
    } else if c.is("(") || UNSUPPORTED.iter().any(|word| c.is(word)) {
        return Err(c.unsupported("this statement"));
    } else if c.at_end() {
        return Err(c.syntax("the statement is empty"));
    } else {
        return Err(c.syntax("this does not start a statement"));
    };
    let span = c.span_from(start);
    c.eat(";");
    if !c.at_end() {
        return Err(c.syntax("unexpected text after the statement"));
    }
    Ok(Parsed {
        statement,
        parameters: c.parameters(),
        span,
    })
}
