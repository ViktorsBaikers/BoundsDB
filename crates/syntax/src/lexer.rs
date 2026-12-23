use boundsdb_types::{Error, ErrorCode, Span, limit_exceeded, limits};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TokenKind {
    /// An unquoted identifier or keyword.
    Word,
    /// A quoted identifier.
    Quoted(String),
    Integer,
    Decimal,
    /// A number in exponent notation.
    Exponent,
    Text(String),
    Bytes(Vec<u8>),
    Question,
    Symbol,
    End,
}

#[derive(Debug, Clone)]
pub(crate) struct Token {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
}

pub(crate) struct Lexed {
    /// Ends with one `End`.
    pub tokens: Vec<Token>,
    /// The first comment.
    pub comment: Option<(usize, usize)>,
    /// The offset of every line feed.
    lines: Vec<usize>,
}

impl Lexed {
    /// Byte offsets, with the line and the byte column counted from one.
    pub fn span(&self, start: usize, end: usize) -> Span {
        let line = self.lines.partition_point(|&at| at < start);
        let from = line.checked_sub(1).map_or(0, |i| self.lines[i] + 1);
        Span {
            start: start as u64,
            end: end as u64,
            line: line as u64 + 1,
            column: (start - from) as u64 + 1,
        }
    }

    fn error(&self, start: usize, end: usize, why: &str) -> Error {
        self.spanned(Error::new(ErrorCode::SyntaxError, why), start, end)
    }

    fn later(&self, start: usize, end: usize, what: &str) -> Error {
        let message = format!("{what} is not supported");
        self.spanned(Error::new(ErrorCode::Unsupported, message), start, end)
    }

    fn spanned(&self, mut error: Error, start: usize, end: usize) -> Error {
        error.span = Some(self.span(start, end));
        error
    }
}

fn line_feeds(bytes: &[u8]) -> Vec<usize> {
    (0..bytes.len()).filter(|&i| bytes[i] == b'\n').collect()
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// An integer in base 2, 8 or 16, or digits that `_` parts, as PostgreSQL
/// writes them.
fn postgres_number(written: &[u8]) -> bool {
    if let [b'0', base, rest @ ..] = written {
        let radix = match base | 0x20 {
            b'x' => 16,
            b'o' => 8,
            b'b' => 2,
            _ => 0,
        };
        if radix > 0 {
            return !rest.is_empty()
                && rest
                    .iter()
                    .all(|&b| b == b'_' || char::from(b).is_digit(radix));
        }
    }
    let digit = |at: usize| written.get(at).is_some_and(u8::is_ascii_digit);
    written.iter().enumerate().all(|(at, &b)| {
        b.is_ascii_digit() || b == b'.' || b == b'_' && at > 0 && digit(at - 1) && digit(at + 1)
    })
}

/// The end of a quoted run that opens at `start`, and its text with each
/// doubled quote made single.
fn quoted(text: &str, start: usize, quote: char) -> Option<(usize, String)> {
    let mut out = String::new();
    let mut chars = text[start + 1..].char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if c != quote {
            out.push(c);
        } else if chars.next_if(|&(_, next)| next == quote).is_some() {
            out.push(quote);
        } else {
            return Some((start + 1 + at + 1, out));
        }
    }
    None
}

fn hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok())
        .collect()
}

pub(crate) fn lex(text: &str) -> Result<Lexed, Error> {
    let bytes = text.as_bytes();
    let mut lexed = Lexed {
        tokens: Vec::new(),
        comment: None,
        lines: Vec::new(),
    };
    if text.len() > limits::MAX_STATEMENT_BYTES {
        // The character at the limit. Nothing past it is read, however long the text.
        let start = text.floor_char_boundary(limits::MAX_STATEMENT_BYTES);
        let end = start + text[start..].chars().next().map_or(0, char::len_utf8);
        lexed.lines = line_feeds(&bytes[..start]);
        let error = limit_exceeded("MAX_STATEMENT_BYTES", limits::MAX_STATEMENT_BYTES);
        return Err(lexed.spanned(error, start, end));
    }
    lexed.lines = line_feeds(bytes);
    let run = |from: usize, keep: fn(u8) -> bool| {
        from + bytes[from..].iter().take_while(|&&b| keep(b)).count()
    };
    let digits = |from| run(from, |b| b.is_ascii_digit());
    let mut at = 0;
    while at < bytes.len() {
        let start = at;
        let byte = bytes[at];
        let next = bytes.get(at + 1).copied().unwrap_or(0);
        let (end, kind) = if byte.is_ascii_whitespace() {
            at += 1;
            continue;
        } else if byte == b'-' && next == b'-' {
            at = run(at, |b| b != b'\n');
            lexed.comment.get_or_insert((start, at));
            continue;
        } else if byte == b'/' && next == b'*' {
            let close = text[at + 2..].find("*/");
            let close = close
                .ok_or_else(|| lexed.error(start, bytes.len(), "the comment is not closed"))?;
            at += close + 4;
            lexed.comment.get_or_insert((start, at));
            continue;
        } else if byte == b'\'' || byte == b'"' {
            let found = quoted(text, at, char::from(byte));
            let (end, value) =
                found.ok_or_else(|| lexed.error(start, bytes.len(), "the quote is not closed"))?;
            if byte == b'"' && value.is_empty() {
                return Err(lexed.error(start, end, "a name is empty"));
            }
            match byte {
                b'\'' => (end, TokenKind::Text(value)),
                _ => (end, TokenKind::Quoted(value)),
            }
        } else if (byte | 0x20) == b'x' && next == b'\'' {
            let found = quoted(text, at + 1, '\'').and_then(|(end, v)| Some((end, hex(&v)?)));
            let (end, value) =
                found.ok_or_else(|| lexed.error(start, start + 2, "a bad hex string"))?;
            (end, TokenKind::Bytes(value))
        } else if byte.is_ascii_digit() || (byte == b'.' && next.is_ascii_digit()) {
            let mut end = digits(at);
            let mut kind = TokenKind::Integer;
            if bytes.get(end) == Some(&b'.') {
                end = digits(end + 1);
                kind = TokenKind::Decimal;
            }
            if bytes.get(end).is_some_and(|&b| (b | 0x20) == b'e') {
                let sign = matches!(bytes.get(end + 1), Some(b'+' | b'-'));
                let from = end + 1 + usize::from(sign);
                if digits(from) > from {
                    end = digits(from);
                    kind = TokenKind::Exponent;
                }
            }
            if bytes.get(end).is_some_and(|&b| is_word(b)) {
                let last = run(start, |b| is_word(b) || b == b'.');
                return Err(match postgres_number(&bytes[start..last]) {
                    true => lexed.later(start, last, "this way to write a number"),
                    false => lexed.error(start, end + 1, "a bad number"),
                });
            }
            (end, kind)
        } else if is_word(byte) {
            (run(at, is_word), TokenKind::Word)
        } else if byte == b'?' {
            (at + 1, TokenKind::Question)
        } else if matches!(
            (byte, next),
            (b'<', b'>' | b'=') | (b'>' | b'!', b'=') | (b'|', b'|')
        ) {
            (at + 2, TokenKind::Symbol)
        } else if b"(),.;+-*/%=<>".contains(&byte) {
            (at + 1, TokenKind::Symbol)
        } else {
            let found = text[at..].chars().next().unwrap_or_default();
            let end = at + found.len_utf8();
            // PostgreSQL has these in operators, casts, arrays and parameters,
            // and takes any letter in a name.
            let known = "~!@#^&|$:[]".contains(found) || !found.is_ascii() && found.is_alphabetic();
            return Err(match known {
                true => lexed.later(start, end, "this character"),
                false => lexed.error(start, end, "an unexpected character"),
            });
        };
        if lexed.tokens.len() == limits::MAX_TOKENS {
            let error = limit_exceeded("MAX_TOKENS", limits::MAX_TOKENS);
            return Err(lexed.spanned(error, start, end));
        }
        lexed.tokens.push(Token { kind, start, end });
        at = end;
    }
    // The end marker must not double a buffer that holds `MAX_TOKENS`.
    lexed.tokens.reserve_exact(1);
    lexed.tokens.push(Token {
        kind: TokenKind::End,
        start: bytes.len(),
        end: bytes.len(),
    });
    Ok(lexed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_limit_spans_the_first_text_past_it() {
        const BYTES: usize = limits::MAX_STATEMENT_BYTES;
        const TOKENS: usize = limits::MAX_TOKENS;
        let refused = |text: String| {
            let error = lex(&text).err().unwrap();
            let span = error.span.unwrap();
            (span.start, span.end, span.line, span.column)
        };
        // A two-byte character lies across the limit.
        let across = format!("\n{}\n", "é".repeat(BYTES / 2));
        let expected = (BYTES - 1, BYTES + 1, 2, BYTES - 1);
        assert_eq!(refused(across), spanned(expected));
        let at = format!("{}€\n", "a".repeat(BYTES));
        assert_eq!(refused(at), spanned((BYTES, BYTES + 3, 1, BYTES + 1)));
        let tokens = format!("\n{}'é€' x", "(".repeat(TOKENS));
        let expected = (TOKENS + 1, TOKENS + 8, 2, TOKENS + 1);
        assert_eq!(refused(tokens), spanned(expected));
    }

    fn spanned((a, b, c, d): (usize, usize, usize, usize)) -> (u64, u64, u64, u64) {
        (a as u64, b as u64, c as u64, d as u64)
    }

    #[test]
    fn the_end_marker_does_not_double_a_full_buffer() {
        let lexed = lex(&"(".repeat(limits::MAX_TOKENS)).unwrap();
        assert!(lexed.tokens.capacity() <= limits::MAX_TOKENS + 1);
    }
}
