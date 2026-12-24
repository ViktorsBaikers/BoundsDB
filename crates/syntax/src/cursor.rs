use boundsdb_types::{Error, ErrorCode, Span, limit_exceeded, limits};

use crate::ast::{Expr, ExprKind, Name};
use crate::lexer::{Lexed, Token, TokenKind, lex};

/// Words that the SQL standard or PostgreSQL goes on with and this dialect does
/// not know. A word of this grammar is not among them, so that mistyped text
/// stays a syntax error.
const LATER: [&str; 46] = [
    "any",
    "array",
    "at",
    "cascade",
    "chain",
    "collate",
    "deferrable",
    "except",
    "fetch",
    "filter",
    "for",
    "ilike",
    "include",
    "inherits",
    "initially",
    "intersect",
    "isnull",
    "isolation",
    "match",
    "no",
    "notnull",
    "on",
    "only",
    "over",
    "overlaps",
    "overriding",
    "partition",
    "prepared",
    "qualify",
    "read",
    "restrict",
    "returning",
    "row",
    "rows",
    "sets",
    "share",
    "similar",
    "tablesample",
    "tablespace",
    "union",
    "using",
    "window",
    "with",
    "within",
    "without",
    "work",
];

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

    /// The token `ahead` places after the current one, or the end.
    fn index(&self, ahead: usize) -> usize {
        (self.at + ahead).min(self.lexed.tokens.len() - 1)
    }

    /// Whether the current token is this keyword or symbol.
    pub fn is(&self, wanted: &str) -> bool {
        self.matches(self.at, wanted)
    }

    /// Whether the token `ahead` places on is this keyword or symbol.
    pub fn ahead_is(&self, ahead: usize, wanted: &str) -> bool {
        self.matches(self.index(ahead), wanted)
    }

    /// Whether the token after the current one is this keyword or symbol.
    pub fn next_is(&self, wanted: &str) -> bool {
        self.ahead_is(1, wanted)
    }

    /// Whether these keywords and symbols stand here, one after another.
    pub fn follows(&self, wanted: &[&str]) -> bool {
        let mut wanted = wanted.iter().enumerate();
        wanted.all(|(ahead, word)| self.ahead_is(ahead, word))
    }

    pub fn kind_at(&self, ahead: usize) -> &TokenKind {
        &self.lexed.tokens[self.index(ahead)].kind
    }

    /// Whether a query in parentheses starts here. A column may be named
    /// `with`, so only a name after it makes it a query.
    pub fn at_query(&self) -> bool {
        self.is("(")
            && (self.next_is("select")
                || self.next_is("values") && self.ahead_is(2, "(")
                || self.next_is("with") && self.name_at(2))
    }

    pub fn at_later_word(&self) -> bool {
        LATER.iter().any(|word| self.is(word))
    }

    /// Whether the token `ahead` places on is a name, a string or a number.
    pub fn value_at(&self, ahead: usize) -> bool {
        self.name_at(ahead)
            || matches!(
                self.kind_at(ahead),
                TokenKind::Text(_) | TokenKind::Integer | TokenKind::Decimal
            )
    }

    /// Whether no space parts the current token from the next.
    pub fn touches_next(&self) -> bool {
        self.token().end == self.lexed.tokens[self.index(1)].start
    }

    /// Whether the tokens at `index` and after it write an operator of
    /// PostgreSQL that this dialect reads in two parts.
    fn joined(&self, index: usize) -> bool {
        let pair = self.lexed.tokens.get(index..index + 2);
        pair.is_some_and(|p| {
            p[0].end == p[1].start && matches!(&self.text[p[0].start..p[1].end], "<<" | ">>" | "->")
        })
    }

    pub fn at_reserved(&self) -> bool {
        RESERVED.iter().any(|word| self.is(word))
    }

    /// Whether a keyword stands twice, as `DROP DROP TABLE`; no reader of SQL
    /// goes on from the second one to what follows it.
    pub fn doubled(&self) -> bool {
        let before = self.at.checked_sub(1).map(|at| &self.lexed.tokens[at]);
        before.is_some_and(|b| self.raw().eq_ignore_ascii_case(&self.text[b.start..b.end]))
            && ["column", "select", "table", "tables"]
                .iter()
                .any(|word| self.next_is(word))
    }

    /// Whether every parenthesis of the text has its partner.
    pub fn balanced(&self) -> bool {
        let count = |wanted: &str| {
            let tokens = 0..self.lexed.tokens.len();
            tokens.filter(|&at| self.matches(at, wanted)).count()
        };
        count("(") == count(")")
    }

    /// Whether the standard or PostgreSQL knows what stands here and this
    /// dialect does not, so that a refusal here is no mistake of the text.
    fn at_later(&self) -> bool {
        match self.kind() {
            TokenKind::Word => self.at_later_word(),
            TokenKind::Symbol => {
                self.joined(self.at) || self.at.checked_sub(1).is_some_and(|at| self.joined(at))
            }
            // A string on a later line continues the string before it.
            TokenKind::Text(_) => self.at.checked_sub(1).is_some_and(|at| {
                let before = &self.lexed.tokens[at];
                matches!(before.kind, TokenKind::Text(_))
                    && self.text[before.end..self.start()].contains('\n')
            }),
            _ => false,
        }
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

    /// Items parted by `,`, at most `max`, the limit of this `name`.
    pub fn separated<T>(
        &mut self,
        name: &'static str,
        max: usize,
        mut item: impl FnMut(&mut Cursor<'a>) -> Result<T, Error>,
    ) -> Result<Vec<T>, Error> {
        let mut items = Vec::new();
        loop {
            if items.len() == max {
                return Err(self.limit(name, max));
            }
            items.push(item(self)?);
            if !self.eat(",") {
                return Ok(items);
            }
        }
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

    /// The source text from `start` to the end of the last token read.
    pub fn text_from(&self, start: usize) -> &'a str {
        let last = self
            .at
            .checked_sub(1)
            .map(|last| self.lexed.tokens[last].end);
        &self.text[start..last.map_or(start, |end| end.max(start))]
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

    /// Refuses the current token, which the parser cannot take: as unsupported
    /// when another reader of SQL could, and else as a mistake of the text.
    pub fn syntax(&self, why: &str) -> Error {
        if self.at_later() {
            return self.unsupported(&self.found());
        }
        self.mistake(why)
    }

    /// The current token, as a message names it.
    fn found(&self) -> String {
        match self.at_end() {
            true => "the end of the text".to_string(),
            false => format!("`{}`", self.raw().chars().take(40).collect::<String>()),
        }
    }

    fn mistake(&self, why: &str) -> Error {
        let message = format!("{why} at {}", self.found());
        self.here(ErrorCode::SyntaxError, message)
    }

    pub fn unsupported(&self, what: &str) -> Error {
        self.here(ErrorCode::Unsupported, format!("{what} is not supported"))
    }

    /// `unsupported` over the words that the message names, from `before`
    /// tokens back to `ahead` tokens on.
    pub fn unsupported_words(&self, what: &str, before: usize, ahead: usize) -> Error {
        let start = self.lexed.tokens[self.at - before].start;
        let end = self.lexed.tokens[self.index(ahead)].end;
        let mut error = self.unsupported(what);
        error.span = Some(self.lexed.span(start, end));
        error
    }

    pub fn limit(&self, name: &'static str, max: usize) -> Error {
        let mut error = limit_exceeded(name, max);
        error.span = Some(self.span());
        error
    }

    /// Whether the current token can be an identifier.
    pub fn at_name(&self) -> bool {
        self.name_at(0)
    }

    /// Whether the token `ahead` places on can be an identifier.
    pub fn name_at(&self, ahead: usize) -> bool {
        let token = &self.lexed.tokens[self.index(ahead)];
        match token.kind {
            TokenKind::Quoted(_) => true,
            TokenKind::Word => {
                !RESERVED.iter().any(|word| self.ahead_is(ahead, word))
                    && !self.text[token.start..].starts_with(|c: char| c.is_ascii_digit())
            }
            _ => false,
        }
    }

    pub fn name(&mut self) -> Result<Name, Error> {
        // A reserved word here is a mistake, also one that `LATER` holds: no reader
        // of SQL takes it as a name, so the text is mistyped.
        if self.at_reserved() {
            return Err(self.mistake("expected a name"));
        }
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

    #[test]
    fn a_reserved_word_as_a_name_is_mistyped() {
        for (sql, word) in [
            ("CREATE TABLE union (a BIGINT)", "union"),
            ("CREATE TABLE z (using BIGINT)", "using"),
            ("CREATE TABLE z (except BIGINT)", "except"),
            ("CREATE TABLE z (on BIGINT)", "on"),
            ("SELECT i AS using FROM t", "using"),
            ("SELECT i AS for FROM t", "for"),
            ("SELECT t.union FROM t", "union"),
            ("SELECT i FROM intersect", "intersect"),
        ] {
            let error = crate::parse_statement(sql).unwrap_err();
            assert_eq!(error.code, ErrorCode::SyntaxError, "{sql}: {error}");
            let span = error.span.unwrap();
            assert_eq!(&sql[span.start as usize..span.end as usize], word, "{sql}");
        }
    }

    /// Each list takes as many items as its limit, and refuses the next one.
    #[test]
    fn lists_stop_at_their_limit() {
        use limits::{MAX_COLUMNS, MAX_KEY_COLUMNS, MAX_SELECT_ITEMS};
        for (before, after, name, max) in [
            ("SELECT ", " FROM t", "MAX_SELECT_ITEMS", MAX_SELECT_ITEMS),
            (
                "SELECT a FROM t GROUP BY ",
                "",
                "MAX_SELECT_ITEMS",
                MAX_SELECT_ITEMS,
            ),
            (
                "SELECT a FROM t ORDER BY ",
                "",
                "MAX_SELECT_ITEMS",
                MAX_SELECT_ITEMS,
            ),
            (
                "CREATE TABLE t (a BIGINT, UNIQUE (",
                "))",
                "MAX_KEY_COLUMNS",
                MAX_KEY_COLUMNS,
            ),
            (
                "INSERT INTO t (",
                ") VALUES (1)",
                "MAX_COLUMNS",
                MAX_COLUMNS,
            ),
            ("INSERT INTO t VALUES (", ")", "MAX_COLUMNS", MAX_COLUMNS),
        ] {
            let sql = |items| format!("{before}{}{after}", vec!["a"; items].join(","));
            crate::parse_statement(&sql(max)).unwrap();
            let error = crate::parse_statement(&sql(max + 1)).unwrap_err();
            let span = error.span.unwrap();
            let past = (before.len() + 2 * max) as u64;
            assert_eq!(
                (error.code, error.detail("limit"), span.start, span.end),
                (ErrorCode::LimitExceeded, Some(name), past, past + 1),
                "{before}"
            );
        }
    }
}
