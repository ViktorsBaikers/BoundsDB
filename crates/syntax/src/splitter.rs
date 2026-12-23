use boundsdb_types::{Error, Span, limit_exceeded, limits};

/// One statement of a longer text, without its `;`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    /// Counted from one; empty statements have no number.
    pub number: u64,
    pub text: String,
    /// Where `text` starts in the whole input: the byte offset, and the line
    /// and byte column counted from one.
    pub offset: u64,
    pub line: u64,
    pub column: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Code,
    Dash,
    Slash,
    Single,
    Double,
    LineComment,
    Block,
    BlockStar,
}

/// Cuts streamed text into statements at each `;` outside quotes and comments.
#[derive(Debug)]
pub struct Splitter {
    buffer: String,
    /// The start of the pending statement in `buffer`, and how far it is read.
    start: usize,
    read: usize,
    state: State,
    /// Whether the pending text holds more than space and comments.
    content: bool,
    finished: bool,
    number: u64,
    offset: u64,
    line: u64,
    column: u64,
}

impl Default for Splitter {
    fn default() -> Splitter {
        Splitter {
            buffer: String::new(),
            start: 0,
            read: 0,
            state: State::Code,
            content: false,
            finished: false,
            number: 0,
            offset: 0,
            line: 1,
            column: 1,
        }
    }
}

impl Splitter {
    pub fn new() -> Splitter {
        Splitter::default()
    }

    /// Adds text. Call `next` until it returns `None` before adding more.
    pub fn push(&mut self, text: &str) {
        self.buffer.drain(..self.start);
        self.read -= self.start;
        self.start = 0;
        self.buffer.push_str(text);
    }

    /// Marks the end of the input, so that `next` returns an unterminated statement.
    pub fn finish(&mut self) {
        self.finished = true;
    }

    /// Moves the position past `end` bytes of the pending text.
    fn consume(&mut self, end: usize) {
        for byte in self.buffer[self.start..end].bytes() {
            self.offset += 1;
            if byte == b'\n' {
                self.line += 1;
                self.column = 1;
            } else {
                self.column += 1;
            }
        }
        self.start = end;
    }

    fn piece(&mut self, end: usize) -> Piece {
        let pending = &self.buffer[self.start..end];
        let space = pending.len()
            - pending
                .trim_start_matches(|c: char| c.is_ascii_whitespace())
                .len();
        self.consume(self.start + space);
        self.number += 1;
        let piece = Piece {
            number: self.number,
            text: self.buffer[self.start..end].to_owned(),
            offset: self.offset,
            line: self.line,
            column: self.column,
        };
        self.consume(end);
        piece
    }

    /// Takes one byte; `true` when it ends a statement.
    fn take(&mut self, byte: u8) -> bool {
        // A lone `-` or `/` was not the start of a comment.
        if matches!(self.state, State::Dash | State::Slash) {
            let opens = if self.state == State::Dash {
                b'-'
            } else {
                b'*'
            };
            if byte == opens {
                self.state = if opens == b'-' {
                    State::LineComment
                } else {
                    State::Block
                };
                return false;
            }
            self.content = true;
            self.state = State::Code;
        }
        self.state = match (self.state, byte) {
            (State::Code, b';') => return true,
            (State::Code, b'\'') => State::Single,
            (State::Code, b'"') => State::Double,
            (State::Code, b'-') => State::Dash,
            (State::Code, b'/') => State::Slash,
            (State::Code, _) => {
                self.content |= !byte.is_ascii_whitespace();
                State::Code
            }
            (State::Single, b'\'') | (State::Double, b'"') => State::Code,
            (State::LineComment, b'\n') | (State::BlockStar, b'/') => State::Code,
            (State::Block | State::BlockStar, b'*') => State::BlockStar,
            (State::BlockStar, _) => State::Block,
            (state, _) => state,
        };
        if matches!(self.state, State::Single | State::Double) {
            self.content = true;
        }
        false
    }

    /// The next complete statement, or `None` until more text arrives. A
    /// pending statement past `MAX_STATEMENT_BYTES` is refused.
    #[allow(clippy::should_implement_trait, reason = "the public name")]
    pub fn next(&mut self) -> Result<Option<Piece>, Error> {
        while let Some(&byte) = self.buffer.as_bytes().get(self.read) {
            self.read += 1;
            if !self.take(byte) {
                continue;
            }
            let found = std::mem::take(&mut self.content);
            let piece = found.then(|| self.piece(self.read - 1));
            self.consume(self.read);
            if piece.is_some() {
                return Ok(piece);
            }
        }
        if self.finished {
            // An unclosed comment is kept so that the parser reports it.
            let open = matches!(
                self.state,
                State::Dash | State::Slash | State::Block | State::BlockStar
            );
            self.state = State::Code;
            let found = std::mem::take(&mut self.content) || open;
            let piece = found.then(|| self.piece(self.read));
            self.consume(self.read);
            return Ok(piece);
        }
        if self.buffer.len() - self.start > limits::MAX_STATEMENT_BYTES {
            return Err(self.oversized());
        }
        Ok(None)
    }

    /// The refusal of a pending statement past the limit, with the span of the
    /// character at it. The position of the splitter stays as it is.
    fn oversized(&self) -> Error {
        let pending = &self.buffer[self.start..];
        let at = pending.floor_char_boundary(limits::MAX_STATEMENT_BYTES);
        let before = &pending[..at];
        let start = self.offset + at as u64;
        let width = pending[at..].chars().next().map_or(0, char::len_utf8);
        let column = match before.rfind('\n') {
            Some(feed) => (at - feed) as u64,
            None => self.column + at as u64,
        };
        let mut error = limit_exceeded("MAX_STATEMENT_BYTES", limits::MAX_STATEMENT_BYTES);
        error.span = Some(Span {
            start,
            end: start + width as u64,
            line: self.line + before.matches('\n').count() as u64,
            column,
        });
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminators_in_quotes_and_comments_do_not_split_at_any_cut() {
        let text = "a ';''' \"b;\";\n -- ; \n ; /* ; **/ c - d / e;f--";
        let expected = [
            (1, "a ';''' \"b;\"", 0, 1, 1),
            (2, "/* ; **/ c - d / e", 24, 3, 4),
            (3, "f--", 43, 3, 23),
        ];
        for cut in 0..=text.len() {
            let mut splitter = Splitter::new();
            let mut found = Vec::new();
            for part in [&text[..cut], &text[cut..]] {
                splitter.push(part);
                found.extend(std::iter::from_fn(|| splitter.next().unwrap()));
            }
            splitter.finish();
            found.extend(std::iter::from_fn(|| splitter.next().unwrap()));
            let found: Vec<_> = found
                .iter()
                .map(|p| (p.number, p.text.as_str(), p.offset, p.line, p.column))
                .collect();
            assert_eq!(found, expected, "cut at {cut}");
        }
    }

    #[test]
    fn oversized_statement_has_a_span() {
        let limit = limits::MAX_STATEMENT_BYTES;
        let first = "a;\nbb; ";
        let long = "x\n".repeat(limit / 2) + "yz";
        // The character at the limit, the same wherever the input is cut.
        for cut in [0, 5, limit / 2] {
            let mut splitter = Splitter::new();
            splitter.push(first);
            while splitter.next().unwrap().is_some() {}
            splitter.push(&long[..cut]);
            assert_eq!(splitter.next(), Ok(None));
            splitter.push(&long[cut..]);
            let error = splitter.next().unwrap_err();
            assert_eq!(error.detail("limit"), Some("MAX_STATEMENT_BYTES"));
            // The pending text starts after `bb;`, with the space before `long`.
            let start = (first.len() - 1 + limit) as u64;
            let expected = boundsdb_types::Span {
                start,
                end: start + 1,
                line: 1 + (limit / 2) as u64,
                column: 2,
            };
            assert_eq!(error.span, Some(expected), "cut at {cut}");
        }
        // On one line the column counts from the start of the input.
        let mut splitter = Splitter::new();
        splitter.push("a; ");
        assert!(splitter.next().unwrap().is_some());
        splitter.push(&"x".repeat(limit + 1));
        let span = splitter.next().unwrap_err().span.unwrap();
        let at = limit as u64 + 2;
        assert_eq!((span.start, span.line, span.column), (at, 1, at + 1));
    }
}
