//! The lexer, syntax tree, statement parsers, rule parser and splitter.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod alter;
pub mod ast;
mod create;
mod cursor;
mod dml;
mod evolve;
mod expr;
mod index;
mod lexer;
mod rule;
mod select;
mod snapshot;
mod splitter;
mod update;
mod view;

use boundsdb_types::{Error, Span};
pub use rule::parse_rule;
pub use splitter::{Piece, Splitter};

use ast::Statement;
use cursor::Cursor;
use lexer::TokenKind;

/// Statements that other positions own; they are refused, never misread.
const UNSUPPORTED: [&str; 41] = [
    "abort",
    "analyze",
    "attach",
    "call",
    "checkpoint",
    "close",
    "cluster",
    "comment",
    "copy",
    "deallocate",
    "declare",
    "detach",
    "discard",
    "do",
    "execute",
    "fetch",
    "grant",
    "import",
    "listen",
    "load",
    "lock",
    "merge",
    "move",
    "notify",
    "pragma",
    "prepare",
    "reassign",
    "refresh",
    "reindex",
    "release",
    "replace",
    "reset",
    "revoke",
    "savepoint",
    "security",
    "set",
    "start",
    "truncate",
    "unlisten",
    "upsert",
    "use",
];

/// Whether a statement of another position stands here that opens with `VALUES`,
/// `WITH`, `VACUUM` or with a word of this grammar, which what follows tells from
/// mistyped text.
fn later_statement(c: &Cursor<'_>) -> bool {
    let ends = |at| matches!(c.kind_at(at), TokenKind::End) || c.ahead_is(at, ";");
    ["vacuum", "values", "with"].iter().any(|word| c.is(word))
        || c.is("end") && (ends(1) || ["and", "transaction", "work"].iter().any(|w| c.next_is(w)))
        || c.is("desc") && c.name_at(1) && ends(2)
        || c.is("table")
            && c.name_at(1)
            && (ends(2)
                || [
                    "except",
                    "fetch",
                    "intersect",
                    "limit",
                    "offset",
                    "order",
                    "union",
                ]
                .iter()
                .any(|w| c.ahead_is(2, w)))
}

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
        if c.next_is("index") || c.next_is("unique") && c.ahead_is(2, "index") {
            index::create(c)?
        } else if c.next_is("view") {
            view::create(c)?
        } else {
            Statement::CreateTable(create::create_table(c)?)
        }
    } else if c.is("alter") {
        alter::alter(c)?
    } else if c.is("drop") {
        if c.next_is("index") {
            index::drop(c)?
        } else if c.next_is("view") {
            view::drop(c)?
        } else {
            alter::drop_table(c)?
        }
    } else if c.is("show") {
        match c.next_is("snapshots") {
            true => snapshot::show(c)?,
            false => alter::show(c)?,
        }
    } else if c.is("describe") {
        alter::describe(c)?
    } else if c.is("insert") {
        Statement::Insert(dml::insert(c)?)
    } else if c.is("update") {
        Statement::Update(update::update(c)?)
    } else if c.is("delete") {
        Statement::Delete(update::delete(c)?)
    } else if c.is("begin") {
        dml::begin(c)?
    } else if c.is("commit") {
        dml::commit(c)?
    } else if c.is("rollback") {
        dml::rollback(c)?
    } else if c.is("(") || UNSUPPORTED.iter().any(|word| c.is(word)) || later_statement(c) {
        return Err(c.unsupported("this statement"));
    } else if c.at_end() {
        return Err(c.syntax("the statement is empty"));
    } else {
        return Err(c.syntax("this does not start a statement"));
    };
    let span = c.span_from(start);
    // A historical read may follow a table, a later clause or `BEGIN`.
    if c.follows(&["as", "of", "snapshot"]) {
        return Err(c.unsupported_words("AS OF SNAPSHOT", 0, 2));
    }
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
