use std::fmt::{self, Write};

/// One JSON value. Object keys keep their order.
pub enum Json {
    Null,
    Bool(bool),
    Number(u64),
    Text(String),
    Array(Vec<Json>),
    Object(Vec<(&'static str, Json)>),
}

impl Json {
    pub fn text(value: impl ToString) -> Json {
        Json::Text(value.to_string())
    }
}

fn string(f: &mut fmt::Formatter<'_>, text: &str) -> fmt::Result {
    f.write_char('"')?;
    for c in text.chars() {
        match c {
            '"' => f.write_str("\\\"")?,
            '\\' => f.write_str("\\\\")?,
            '\n' => f.write_str("\\n")?,
            '\r' => f.write_str("\\r")?,
            '\t' => f.write_str("\\t")?,
            // Controls and the marks that reorder text would act on a terminal.
            c if c.is_control()
                || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
            {
                write!(f, "\\u{:04x}", u32::from(c))?
            }
            c => f.write_char(c)?,
        }
    }
    f.write_char('"')
}

impl fmt::Display for Json {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Json::Null => f.write_str("null"),
            Json::Bool(value) => write!(f, "{value}"),
            Json::Number(value) => write!(f, "{value}"),
            Json::Text(text) => string(f, text),
            Json::Array(items) => {
                f.write_char('[')?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        f.write_char(',')?;
                    }
                    item.fmt(f)?;
                }
                f.write_char(']')
            }
            Json::Object(fields) => {
                f.write_char('{')?;
                for (i, (key, value)) in fields.iter().enumerate() {
                    if i > 0 {
                        f.write_char(',')?;
                    }
                    string(f, key)?;
                    f.write_char(':')?;
                    value.fmt(f)?;
                }
                f.write_char('}')
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Json;

    #[test]
    fn escapes_everything_that_acts_on_a_terminal() {
        let acting =
            "\u{7f}\u{80}\u{9b}\u{9f}\u{61c}\u{200e}\u{200f}\u{202a}\u{202e}\u{2066}\u{2069}";
        let written = Json::text(acting).to_string();
        let escaped = r"\u007f\u0080\u009b\u009f\u061c\u200e\u200f\u202a\u202e\u2066\u2069";
        assert_eq!(written, format!("\"{escaped}\""));
        // Their neighbours are text.
        let text = "\u{a0}\u{200d}\u{2029}\u{202f}\u{2065}\u{206a}";
        assert_eq!(Json::text(text).to_string(), format!("\"{text}\""));
    }

    #[test]
    fn escapes_text_and_nests_values() {
        let value = Json::Object(vec![(
            "a",
            Json::Array(vec![
                Json::Null,
                Json::Bool(true),
                Json::Number(7),
                Json::text("q\"\\\n\r\t\u{1}é"),
            ]),
        )]);
        assert_eq!(
            value.to_string(),
            r#"{"a":[null,true,7,"q\"\\\n\r\t\u0001é"]}"#
        );
    }
}
