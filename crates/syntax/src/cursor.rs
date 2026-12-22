use boundsdb_types::{Error, ErrorCode, Span, limit_exceeded, limits};

use crate::ast::{Expr, ExprKind, Name};
use crate::lexer::{Lexed, Token, TokenKind, lex};

/// Words that are never an identifier unless quoted.
const RESERVED: [&str; 67] = [
    "all",
    "alter",
    "and",
    "as",
    "asc",
    "begin",
    "between",
    "by",
    "case",
    "cast",
    "check",
    "commit",
    "constraint",
    "create",
    "cross",
    "default",
    "delete",
    "desc",
    "describe",
    "distinct",
    "drop",
    "else",
    "end",
    "except",
    "exists",
    "explain",
    "false",
    "for",
    "foreign",
    "from",
    "full",
    "group",
    "having",
    "in",
    "inner",
    "insert",
    "intersect",
    "into",
    "is",
    "join",
    "left",
    "like",
    "limit",
    "natural",
    "not",
    "null",
    "offset",
    "on",
    "or",
    "order",
    "outer",
    "primary",
    "references",
    "right",
    "rollback",
    "select",
    "show",
    "table",
    "then",
    "true",
    "union",
    "unique",
    "update",
    "using",
    "values",
    "when",
    "where",
];

/// The parser position, with the depth, node and parameter counters.
pub(crate) struct Cursor<'a> {
    text: &'a str,
    lexed: Lexed,
    at: usize,
    depth: usize,
    nodes: usize,
    parameters: usize,
}

impl<'a> Cursor<'a> {
    pub fn new(text: &'a str) -> Result<Cursor<'a>, Error> {
        Ok(Cursor {
            text,
            lexed: lex(text)?,
            at: 0,
            depth: 0,
            nodes: 0,
            parameters: 0,
        })
    }

    fn token(&self) -> &Token {
        &self.lexed.tokens[self.at]
    }

    pub fn kind(&self) -> &TokenKind {
        &self.token().kind
    }

    /// The source text of the current token.
    pub fn raw(&self) -> &'a str {
        &self.text[self.token().start..self.token().end]
    }

    pub fn start(&self) -> usize {
        self.token().start
    }

    pub fn at_end(&self) -> bool {
        *self.kind() == TokenKind::End
    }

    pub fn advance(&mut self) {
        if !self.at_end() {
            self.at += 1;
        }
    }

    fn matches(&self, index: usize, wanted: &str) -> bool {
        let token = &self.lexed.tokens[index];
        matches!(token.kind, TokenKind::Word | TokenKind::Symbol)
            && self.text[token.start..token.end].eq_ignore_ascii_case(wanted)
    }

    /// Whether the current token is this keyword or symbol.
    pub fn is(&self, wanted: &str) -> bool {
        self.matches(self.at, wanted)
    }

    /// Whether the token after the current one is this keyword or symbol.
    pub fn next_is(&self, wanted: &str) -> bool {
        self.matches((self.at + 1).min(self.lexed.tokens.len() - 1), wanted)
    }

    pub fn eat(&mut self, wanted: &str) -> bool {
        let found = self.is(wanted);
        if found {
            self.advance();
        }
        found
    }

    pub fn expect(&mut self, wanted: &str) -> Result<(), Error> {
        if self.eat(wanted) {
            return Ok(());
        }
        Err(self.syntax(&format!("expected {}", wanted.to_uppercase())))
    }

    /// The span of the current token.
    pub fn span(&self) -> Span {
        self.lexed.span(self.token().start, self.token().end)
    }

    /// From `start` to the end of the last token read.
    pub fn span_from(&self, start: usize) -> Span {
        let end = self
            .at
            .checked_sub(1)
            .map_or(start, |last| self.lexed.tokens[last].end.max(start));
        self.lexed.span(start, end)
    }

    /// The first comment of the text.
    pub fn comment(&self) -> Option<Span> {
        self.lexed
            .comment
            .map(|(start, end)| self.lexed.span(start, end))
    }

    fn here(&self, code: ErrorCode, message: String) -> Error {
        let mut error = Error::new(code, message);
        error.span = Some(self.span());
        error
    }

    pub fn syntax(&self, why: &str) -> Error {
        let found = match self.at_end() {
            true => "the end of the text".to_string(),
            false => format!("`{}`", self.raw().chars().take(40).collect::<String>()),
        };
        self.here(ErrorCode::SyntaxError, format!("{why} at {found}"))
    }

    pub fn unsupported(&self, what: &str) -> Error {
        self.here(ErrorCode::Unsupported, format!("{what} is not supported"))
    }

    pub fn limit(&self, name: &'static str, max: usize) -> Error {
        let mut error = limit_exceeded(name, max);
        error.span = Some(self.span());
        error
    }

    /// Whether the current token can be an identifier.
    pub fn at_name(&self) -> bool {
        match self.kind() {
            TokenKind::Quoted(_) => true,
            TokenKind::Word => {
                !RESERVED.iter().any(|word| self.is(word))
                    && !self.raw().starts_with(|c: char| c.is_ascii_digit())
            }
            _ => false,
        }
    }

    pub fn name(&mut self) -> Result<Name, Error> {
        if !self.at_name() {
            return Err(self.syntax("expected a name"));
        }
        // Checked before the copy.
        let length = match self.kind() {
            TokenKind::Quoted(text) => text.len(),
            _ => self.raw().len(),
        };
        if length > limits::MAX_IDENTIFIER_BYTES {
            return Err(self.limit("MAX_IDENTIFIER_BYTES", limits::MAX_IDENTIFIER_BYTES));
        }
        let text = match self.kind() {
            TokenKind::Quoted(text) => text.clone(),
            _ => self.raw().to_ascii_lowercase(),
        };
        let span = self.span();
        self.advance();
        Ok(Name { text, span })
    }

    /// Numbers the current `?`.
    #[allow(dead_code, reason = "the parameter form is still refused")]
    pub fn parameter(&mut self) -> Result<u16, Error> {
        if self.parameters == limits::MAX_PARAMETERS {
            return Err(self.limit("MAX_PARAMETERS", limits::MAX_PARAMETERS));
        }
        self.advance();
        self.parameters += 1;
        Ok(self.parameters as u16 - 1)
    }

    pub fn parameters(&self) -> usize {
        self.parameters
    }

    /// Guards one level of recursion. Every `Ok` is paired with `leave`, unless
    /// the parse fails as a whole.
    pub fn enter(&mut self) -> Result<(), Error> {
        if self.depth == 0 {
            self.nodes = 0;
        }
        if self.depth == limits::MAX_EXPR_DEPTH {
            return Err(self.limit("MAX_EXPR_DEPTH", limits::MAX_EXPR_DEPTH));
        }
        self.depth += 1;
        Ok(())
    }

    pub fn leave(&mut self) {
        self.depth -= 1;
    }

    /// A new expression node from `start`, within the depth and node limits.
    pub fn node(&mut self, kind: ExprKind, start: usize) -> Result<Expr, Error> {
        let mut expr = Expr {
            kind,
            span: self.span_from(start),
            depth: 1,
        };
        let below = expr.children().iter().map(|child| child.depth).max();
        expr.depth += below.unwrap_or(0);
        self.nodes += 1;
        if expr.depth > limits::MAX_EXPR_DEPTH {
            return Err(self.limit("MAX_EXPR_DEPTH", limits::MAX_EXPR_DEPTH));
        }
        if self.nodes > limits::MAX_EXPR_NODES {
            return Err(self.limit("MAX_EXPR_NODES", limits::MAX_EXPR_NODES));
        }
        Ok(expr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_stop_at_their_limit() {
        let text = "?".repeat(limits::MAX_PARAMETERS + 1);
        let mut c = Cursor::new(&text).unwrap();
        for number in 0..limits::MAX_PARAMETERS {
            assert_eq!(usize::from(c.parameter().unwrap()), number);
        }
        let error = c.parameter().unwrap_err();
        assert_eq!(error.detail("limit"), Some("MAX_PARAMETERS"));
        assert_eq!(error.span.unwrap().start, limits::MAX_PARAMETERS as u64);
    }
}
