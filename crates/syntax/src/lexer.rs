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
        let mut error = Error::new(ErrorCode::SyntaxError, why);
        error.span = Some(self.span(start, end));
        error
    }
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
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
    if text.len() > limits::MAX_STATEMENT_BYTES {
        return Err(limit_exceeded(
            "MAX_STATEMENT_BYTES",
            limits::MAX_STATEMENT_BYTES,
        ));
    }
    let bytes = text.as_bytes();
    let mut lexed = Lexed {
        tokens: Vec::new(),
        comment: None,
        lines: (0..bytes.len()).filter(|&i| bytes[i] == b'\n').collect(),
    };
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
                return Err(lexed.error(start, end + 1, "a bad number"));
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
            let width = text[at..].chars().next().map_or(1, char::len_utf8);
            return Err(lexed.error(start, at + width, "an unexpected character"));
        };
        if lexed.tokens.len() == limits::MAX_TOKENS {
            return Err(limit_exceeded("MAX_TOKENS", limits::MAX_TOKENS));
        }
        lexed.tokens.push(Token { kind, start, end });
        at = end;
    }
    lexed.tokens.push(Token {
        kind: TokenKind::End,
        start: bytes.len(),
        end: bytes.len(),
    });
    Ok(lexed)
}
