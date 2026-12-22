//! Looks in the shipped sources for the ways to leave the program that the
//! journey may never run: a process, a library loaded at run time, a foreign
//! function or a socket. It reads tokens, so comments and strings do not count.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::graph::Graph;

/// `(file, name)`: a foreign declaration or `extern fn` that the file may hold.
pub type Allowed = BTreeSet<(String, String)>;

/// The directories of a package that hold code which is never shipped.
const TEST_DIRS: [&str; 3] = ["tests", "benches", "examples"];

/// The socket types, and name resolution, which opens a socket too.
const SOCKETS: [&str; 8] = [
    "ToSocketAddrs",
    "to_socket_addrs",
    "TcpStream",
    "TcpListener",
    "UdpSocket",
    "UnixStream",
    "UnixListener",
    "UnixDatagram",
];

/// Scans every shipped package, and every file in `compiled`, which cargo's
/// dep-info named for the artifact. Returns how many files the packages hold and
/// how many were read.
pub fn scan(
    graph: &Graph,
    shipped: &BTreeSet<&str>,
    compiled: &BTreeSet<PathBuf>,
    allowed: &Allowed,
    findings: &mut BTreeSet<String>,
) -> (usize, usize) {
    let mut files = BTreeSet::new();
    for id in shipped {
        let package = &graph.packages[*id];
        if !package.local {
            continue;
        }
        // A source root beside or inside `tests/` could compile its neighbours.
        let mixed = package.sources.iter().any(|source| {
            source.parent() == Some(&package.dir)
                || TEST_DIRS
                    .iter()
                    .any(|d| source.starts_with(package.dir.join(d)))
        });
        walk(graph, &package.dir, !mixed, &mut files, findings);
        for source in &package.sources {
            let inside = source.strip_prefix(&package.dir);
            if inside.is_ok_and(|path| !path.components().any(|c| c.as_os_str() == "..")) {
                files.insert(source.clone());
            } else {
                findings.insert(format!(
                    "source: shipped source outside its package: {}",
                    graph.relative(source)
                ));
            }
        }
    }
    let walked = files.len();
    files.extend(compiled.iter().cloned());
    let mut used = Allowed::new();
    for path in &files {
        let name = graph.relative(path);
        match fs::read_to_string(path) {
            Ok(text) => check(&name, &text, allowed, &mut used, findings),
            // An embedded binary file is compiled, and cannot be a module.
            Err(error)
                if error.kind() == std::io::ErrorKind::InvalidData && compiled.contains(path) => {}
            Err(error) => {
                findings.insert(format!("source: not readable: {name}: {error}"));
            }
        }
    }
    for (file, name) in allowed.difference(&used) {
        findings.insert(format!(
            "source: allowed foreign function not found: {file} {name}"
        ));
    }
    (walked, files.len())
}

fn walk(
    graph: &Graph,
    dir: &Path,
    skip_tests: bool,
    files: &mut BTreeSet<PathBuf>,
    findings: &mut BTreeSet<String>,
) {
    let entries = fs::read_dir(dir).and_then(|entries| entries.collect::<Result<Vec<_>, _>>());
    let Ok(entries) = entries else {
        findings.insert(format!("source: not readable: {}", graph.relative(dir)));
        return;
    };
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        match entry.file_type() {
            // A link could bring in code from anywhere.
            Ok(kind) if kind.is_symlink() => {
                findings.insert(format!("source: symbolic link: {}", graph.relative(&path)));
            }
            Ok(kind) if kind.is_dir() => {
                // Test code is not shipped. A shipped target inside one of these
                // is still read, because its source root is listed by cargo.
                let skipped = name == "target" || TEST_DIRS.iter().any(|skip| name == *skip);
                if !(skip_tests && skipped) {
                    walk(graph, &path, false, files, findings);
                }
            }
            Ok(_) if path.extension().is_some_and(|e| e == "rs") => {
                files.insert(path);
            }
            Ok(_) => {}
            Err(_) => {
                findings.insert(format!("source: not readable: {}", graph.relative(&path)));
            }
        }
    }
}

/// Texts and their lines.
type Lines<T> = Vec<(T, usize)>;

/// Identifiers and punctuation with their lines; a string is `"`. Then what
/// stands outside comments and literals that rustc may read differently.
fn tokens(text: &str) -> (Lines<&str>, Lines<String>) {
    let bytes = text.as_bytes();
    // Rust's white space beyond ASCII.
    let blank = |c: char| {
        matches!(
            c,
            '\u{85}' | '\u{200e}' | '\u{200f}' | '\u{2028}' | '\u{2029}'
        )
    };
    let ident = |i: usize| {
        let c = text.get(i..).and_then(|rest| rest.chars().next());
        c.filter(|&c| c == '_' || c.is_ascii_alphanumeric() || !c.is_ascii() && !blank(c))
            .map(char::len_utf8)
    };
    let at = |i: usize| bytes.get(i).copied().unwrap_or(0);
    let (mut out, mut unsure, mut line) = (Vec::new(), Vec::new(), 1);
    // rustc drops one byte order mark, then a shebang line.
    let mut i = if text.starts_with('\u{feff}') { 3 } else { 0 };
    if text[i..].starts_with("#!") && !text[i..].starts_with("#![") {
        unsure.push(("#!".to_owned(), 1));
        i += text[i..].find('\n').unwrap_or(text.len() - i);
    }
    // The next word belongs to what stands before it: `Some(true)` after the
    // quote of a lifetime, `Some(false)` after `r#` or, as a suffix, a literal.
    let mut glued = None;
    while i < bytes.len() {
        let start = i;
        let before = glued.take();
        let (mut comment, mut literal) = (false, false);
        match bytes[i] {
            b'/' if at(i + 1) == b'/' => {
                comment = true;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if at(i + 1) == b'*' => {
                comment = true;
                let mut depth = 0;
                while i < bytes.len() {
                    if bytes[i..].starts_with(b"/*") {
                        (depth, i) = (depth + 1, i + 2);
                    } else if bytes[i..].starts_with(b"*/") {
                        (depth, i) = (depth - 1, i + 2);
                        if depth == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'"' => {
                literal = true;
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
                out.push(("\"", line));
            }
            // A character literal; otherwise the quote of a lifetime.
            b'\'' => {
                let next = text[i + 1..].chars().next().map_or(0, char::len_utf8);
                if at(i + 1) == b'\\' {
                    i += 3;
                    while i < bytes.len() && bytes[i] != b'\'' {
                        i += 1;
                    }
                    i += 1;
                    literal = true;
                } else if at(i + 1 + next) == b'\'' {
                    i += next + 2;
                    literal = true;
                } else {
                    i += 1;
                    glued = Some(true);
                }
            }
            _ if ident(i).is_some() => {
                while let Some(length) = ident(i) {
                    i += length;
                }
                let word = &text[start..i];
                let hashes = bytes[i..].iter().take_while(|&&b| b == b'#').count();
                let raw_name = word == "r" && hashes == 1 && ident(i + 1).is_some();
                if let Some(lifetime) = before {
                    // `'r#name` is one token from edition 2021 on, three before.
                    if lifetime && raw_name {
                        unsure.push(("'r#".to_owned(), line));
                    }
                    out.push((word, line));
                } else if matches!(word, "r" | "br" | "cr") && at(i + hashes) == b'"' {
                    // Before edition 2021 `cr` is a name and its string has escapes.
                    if word == "cr" {
                        unsure.push(("cr\"".to_owned(), line));
                    }
                    literal = true;
                    let end = format!("\"{}", "#".repeat(hashes));
                    let body = i + hashes + 1;
                    i = text[body..]
                        .find(&end)
                        .map_or(bytes.len(), |n| body + n + end.len());
                    out.push(("\"", line));
                } else if raw_name {
                    // `r#name` is the same item as `name`, and starts no string.
                    i += 1;
                    glued = Some(false);
                } else if !(matches!(word, "b" | "c") && at(i) == b'"'
                    || word == "b" && at(i) == b'\'')
                {
                    out.push((word, line));
                }
            }
            // rustc counts the vertical tab as white space; Rust's std does not.
            b if b.is_ascii_whitespace() || b == 0x0b => i += 1,
            _ => {
                let c = text[i..].chars().next().unwrap_or_default();
                i += c.len_utf8();
                if !blank(c) {
                    out.push((&text[start..i], line));
                }
            }
        }
        let end = i.min(bytes.len());
        if literal {
            glued = Some(false);
        } else if !comment {
            let plain = |c: char| c.is_ascii_graphic() || matches!(c, ' ' | '\t' | '\r' | '\n');
            for c in text[start..end].chars().filter(|&c| !plain(c)) {
                unsure.push((format!("U+{:04X}", u32::from(c)), line));
            }
        }
        line += bytes[start..end].iter().filter(|&&b| b == b'\n').count();
        i = end;
    }
    (out, unsure)
}

fn check(
    file: &str,
    text: &str,
    allowed: &Allowed,
    used: &mut Allowed,
    findings: &mut BTreeSet<String>,
) {
    let (tokens, unsure) = tokens(text);
    let word = |i: usize| tokens.get(i).map_or("", |t| t.0);
    let exempt = allowed.iter().any(|(f, _)| f == file);
    // A macro can move a name to where no narrow rule below sees it.
    let strict = exempt || tokens.iter().any(|t| t.0 == "macro_rules");
    let is_word =
        |i: usize| word(i).starts_with(|c: char| c == '_' || c.is_alphanumeric() || !c.is_ascii());
    let mut found = |class: &str, line: usize, what: &str| {
        findings.insert(format!("source: {class}: {file}:{line} `{what}`"));
    };
    for (what, line) in &unsure {
        found("unclear text", *line, what);
    }
    // Brackets open inside `#[...]`; the depth is zero outside an attribute.
    let mut attribute = 0usize;
    // Brackets open inside the arguments of a macro call, likewise.
    let mut argument = 0usize;
    // Between `use` and the `;` that ends it.
    let mut imported = false;
    let called = |i: usize| matches!(word(i), "(" | "[" | "{");
    for (i, &(token, line)) in tokens.iter().enumerate() {
        match token {
            "[" if attribute > 0 => attribute += 1,
            "[" if i >= 1 && word(i - 1) == "#" => attribute = 1,
            "[" if i >= 2 && word(i - 1) == "!" && word(i - 2) == "#" => attribute = 1,
            "]" => attribute = attribute.saturating_sub(1),
            // A macro can make an attribute of a name that it is passed.
            "link" | "link_name" | "link_section" | "link_ordinal" | "no_mangle"
            | "export_name"
                if attribute > 0 || strict || argument > 0 =>
            {
                found("foreign function", line, token)
            }
            "path" if attribute > 0 => found("source from elsewhere", line, token),
            _ => {}
        }
        match token {
            "(" | "[" | "{" if argument > 0 => argument += 1,
            "(" | "[" | "{" if i >= 2 && word(i - 1) == "!" && is_word(i - 2) => argument = 1,
            ")" | "]" | "}" => argument = argument.saturating_sub(1),
            _ => {}
        }
        match token {
            // `impl Trait + use<..>` imports nothing.
            "use" if word(i + 1) == "<" => {}
            "use" => imported = true,
            ";" => imported = false,
            // `$name!` hides which macro it is from the names below.
            "!" if i >= 2 && word(i - 2) == "$" && called(i + 1) => {
                found("indirect macro call", line, word(i - 1))
            }
            // A macro of another file can rewrite what it is passed, so where
            // `unsafe` is allowed no macro is defined or called.
            "!" if exempt && i >= 1 && is_word(i - 1) && called(i + 1) => {
                found("foreign function", line, &format!("{}!", word(i - 1)))
            }
            "macro_rules" if exempt => found("foreign function", line, token),
            name if SOCKETS.contains(&name) => found("socket", line, token),
            "Command" | "CommandExt" => found("process start", line, token),
            "dlopen" | "dlmopen" | "dlsym" | "libloading" | "LoadLibraryA" | "LoadLibraryW"
            | "LoadLibraryExA" | "LoadLibraryExW" => found("dynamic load", line, token),
            "asm" | "global_asm" | "naked_asm" | "include"
                if strict
                    || imported
                    || attribute > 0
                    || argument > 0
                    || word(i + 1) == "!" && word(i + 2) != "=" =>
            {
                let class = match token {
                    "include" => "source from elsewhere",
                    _ => "foreign function",
                };
                found(class, line, token)
            }
            "unsafe" if !exempt => found("unsafe code", line, token),
            "extern" => {
                let mut next = i + 1 + usize::from(word(i + 1) == "\"");
                // `extern fn(..)` is a pointer type and declares nothing. A macro
                // could make it a declaration, so only outside of macros.
                if !strict && argument == 0 && word(next) == "fn" && word(next + 1) == "(" {
                    continue;
                }
                let mut names = Vec::new();
                if word(next) == "{" {
                    let mut depth = 0;
                    while next < tokens.len() {
                        match word(next) {
                            "{" => depth += 1,
                            "}" => depth -= 1,
                            // A macro could declare any function here.
                            "!" if called(next + 1) && is_word(next - 1) => {
                                let name = format!("{}!", word(next - 1));
                                found("foreign function", tokens[next].1, &name);
                            }
                            // So could whatever a macro's caller passes in.
                            "$" => found("foreign function", tokens[next].1, "$"),
                            "fn" if word(next + 1) == "(" => {}
                            "fn" | "static" => {
                                let name = next + 1 + usize::from(word(next + 1) == "mut");
                                names.push((word(name), tokens[next].1));
                            }
                            _ => {}
                        }
                        next += 1;
                        if depth == 0 {
                            break;
                        }
                    }
                } else if word(next) == "fn" && word(next + 1) != "(" {
                    names.push((word(next + 1), line));
                }
                if names.is_empty() {
                    found("foreign function", line, token);
                }
                for (name, line) in names {
                    let entry = (file.to_owned(), name.to_owned());
                    if allowed.contains(&entry) {
                        used.insert(entry);
                    } else {
                        found("foreign function", line, name);
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn literals_and_comments_are_not_tokens() {
        let text = "a // Command\n/* /* */ Command */ \"\\\" Command\" r#\"\" Command\"# '\"' b'\\'' \
                    fn f<'a>() {} r#Command";
        let words: Vec<_> = super::tokens(text).0.iter().map(|t| t.0).collect();
        let expected = [
            "a", "\"", "\"", "fn", "f", "<", "a", ">", "(", ")", "{", "}", "Command",
        ];
        assert_eq!(words, expected);
    }

    #[test]
    fn indirect_forms_are_found() {
        let text = concat!(
            r##"#![no_std]
use std::process as p; fn a() { p::r#Command::new("x"); }
#[cfg_attr(unix, path = "../../x")] mod b;
include!(concat!(env!("A"), "/x.rs"));
#[link(name = "sqlite3")] unsafe extern { pub fn open(); static mut VERSION: u8; }
core::arch::global_asm!("");
macro_rules! m { ($n:ident) => { extern "C" { fn $n(); } } }
"##,
            "\u{200e}dlopen\u{2028}();"
        );
        let (mut used, mut findings) = Default::default();
        super::check("f", text, &Default::default(), &mut used, &mut findings);
        let found: Vec<_> = findings.iter().map(|f| &f[8..]).collect();
        let expected = [
            "dynamic load: f:8 `dlopen`",
            "foreign function: f:5 `VERSION`",
            "foreign function: f:5 `link`",
            "foreign function: f:5 `open`",
            "foreign function: f:6 `global_asm`",
            "foreign function: f:7 `$`",
            "process start: f:2 `Command`",
            "source from elsewhere: f:3 `path`",
            "source from elsewhere: f:4 `include`",
            "unclear text: f:8 `U+200E`",
            "unclear text: f:8 `U+2028`",
            "unsafe code: f:5 `unsafe`",
        ];
        assert_eq!(found, expected);

        let text = r#"unsafe extern "C" { fn signal(h: extern "C" fn(i32)); more!(); _x! {} }
type T = extern fn(); let include = 1; include != 2; use core::arch::asm as a;
macro_rules! call { ($m:ident) => { $m!("x") } } fn b(_: std::net::UdpSocket) -> ! {}
macro_rules! add { ($($t:tt)*) => { extern "C" { fn signal(); $($t)* } } }"#;
        let allowed = [("g".to_owned(), "signal".to_owned())].into();
        let (mut used, mut findings) = Default::default();
        super::check("g", text, &allowed, &mut used, &mut findings);
        let found: Vec<_> = findings.iter().map(|f| &f[8..]).collect();
        let expected = [
            "foreign function: g:1 `_x!`",
            "foreign function: g:1 `extern`",
            "foreign function: g:1 `more!`",
            "foreign function: g:2 `asm`",
            "foreign function: g:2 `extern`",
            "foreign function: g:3 `macro_rules`",
            "foreign function: g:4 `$`",
            "foreign function: g:4 `macro_rules`",
            "indirect macro call: g:3 `m`",
            "socket: g:3 `UdpSocket`",
            "source from elsewhere: g:2 `include`",
        ];
        assert_eq!(found, expected);
    }

    /// The findings of one file, without their `source: ` start. `g` is exempt.
    fn found(file: &str, text: &str) -> Vec<String> {
        let allowed = [("g".to_owned(), "signal".to_owned())].into();
        let (mut used, mut findings) = Default::default();
        super::check(file, text, &allowed, &mut used, &mut findings);
        let findings: std::collections::BTreeSet<String> = findings;
        findings.iter().map(|f| f[8..].to_owned()).collect()
    }

    #[test]
    fn a_macro_hides_no_foreign_function() {
        let macros = "macro_rules! declare { ($e:tt $f:tt ($n:ident)) => \
                      { unsafe $e \"C\" { pub $f $n(..); } } }";
        for abi in ["", "\"C\" "] {
            let call = format!("declare!(extern {abi}fn (system));");
            let here = found("g", &format!("{macros}\n{call}"));
            for line in [
                "foreign function: g:1 `macro_rules`",
                "foreign function: g:2 `extern`",
            ] {
                assert!(here.iter().any(|f| f == line), "{call}: {here:?}");
            }
            // The macro stands in another file.
            assert_eq!(
                found("g", &call),
                [
                    "foreign function: g:1 `declare!`",
                    "foreign function: g:1 `extern`"
                ]
            );
        }
        // Neither `extern` nor `unsafe` stands in the file of such a macro.
        assert_eq!(
            found("g", "declare!(unsafe extern { fn signal(); });"),
            ["foreign function: g:1 `declare!`"]
        );
        assert_eq!(
            found("g", "declare!(unsafe extern crate);"),
            [
                "foreign function: g:1 `declare!`",
                "foreign function: g:1 `extern`"
            ]
        );
        assert_eq!(
            found("f", "declare! { extern crate fn (system) }"),
            ["foreign function: f:1 `extern`"]
        );
        // The file's own `macro_rules` binds the pointer type too.
        assert_eq!(
            found("f", "macro_rules! a { () => { extern fn (system) } }"),
            ["foreign function: f:1 `extern`"]
        );
        // A combining mark is part of a name.
        assert_eq!(
            found("g", "q\u{301}!();"),
            [
                "foreign function: g:1 `q\u{301}!`",
                "unclear text: g:1 `U+0301`"
            ]
        );
        assert!(found("f", "type T = extern fn(); type U = extern \"C\" fn(i32);").is_empty());
        // Edition 2021 needs no `unsafe` here. The macro stands in another file,
        // then in this one.
        let call = "declare! { extern fn (system) }";
        assert_eq!(found("f", call), ["foreign function: f:1 `extern`"]);
        let same = "macro_rules! declare { ($e:tt $f:tt ($n:ident)) => \
                    { $e \"C\" { pub $f $n(..); } } }";
        let here = found("f", &format!("{same}\n{call}"));
        assert!(
            here.iter().any(|f| f == "foreign function: f:2 `extern`"),
            "{here:?}"
        );
    }

    #[test]
    fn text_that_rustc_may_read_differently_is_found() {
        // What rustc takes for white space hides nothing from the other rules.
        let space = [
            '\u{b}', '\u{c}', '\u{85}', '\u{200e}', '\u{200f}', '\u{2028}', '\u{2029}',
        ];
        let other = ['\0', '\u{1}', '\u{7f}', '\u{a0}', '\u{e9}', '\u{feff}'];
        for c in space.into_iter().chain(other) {
            let planted = [
                (
                    format!("\ncore::arch::global_asm{c}!(\"\");"),
                    "foreign function: f:2 `global_asm`",
                ),
                (
                    format!("\n#{c}[link_name = \"x\"] fn a() {{}}"),
                    "foreign function: f:2 `link_name`",
                ),
                (
                    format!("\nstd::process{c}::{c}Command::new();"),
                    "process start: f:2 `Command`",
                ),
            ];
            let unclear = format!("unclear text: f:2 `U+{:04X}`", u32::from(c));
            for (text, rule) in planted {
                let all = found("f", &text);
                if space.contains(&c) {
                    assert_eq!(all, [rule, unclear.as_str()], "{text:?}");
                } else {
                    assert!(all.contains(&unclear), "{text:?}: {all:?}");
                }
            }
        }
        let hidden = [
            (
                "core::arch::global_asm!(\"\");",
                "foreign function: f:2 `global_asm`",
            ),
            (
                "#[link_name = \"x\"] fn a() {}",
                "foreign function: f:2 `link_name`",
            ),
            (
                "std::process::Command::new();",
                "process start: f:2 `Command`",
            ),
            (
                "declare! { extern fn (system) }",
                "foreign function: f:2 `extern`",
            ),
        ];
        for (text, rule) in hidden {
            // rustc drops the first line, quote and all.
            for start in ["#!/ \"", "\u{feff}#!/ \""] {
                let all = found("f", &format!("{start}\n{text}"));
                assert_eq!(all, [rule, "unclear text: f:1 `#!`"], "{text}");
            }
            // A lifetime before a string is neither a raw nor a byte string.
            for start in [r#"break 'r"\"";"#, r#"x!('b"\"");"#, r#"x!('a'r"\" ");"#] {
                let all = found("f", &format!("{start}\n{text}"));
                assert_eq!(all, [rule], "{start} {text}");
            }
        }
        // Only one byte order mark is dropped.
        assert_eq!(
            found("f", "\u{feff}\u{feff}a"),
            ["unclear text: f:1 `U+FEFF`"]
        );
        // Editions before 2021 read these as other tokens.
        assert_eq!(found("f", "a(cr\"x\");"), ["unclear text: f:1 `cr\"`"]);
        assert_eq!(found("f", "a('r#b);"), ["unclear text: f:1 `'r#`"]);
        // Attributes, comments and literals may hold any character.
        for text in [
            "#![no_std]",
            "\u{feff}#![no_std]",
            "// \u{e9}\u{b}\n/* \u{85} */ a(\"\u{c}\", '\u{e9}', b\"x\", r\"\u{2028}\");",
        ] {
            assert!(found("f", text).is_empty(), "{text:?}");
        }
    }

    /// The token texts and the line of the last one, each written by hand.
    #[test]
    fn hostile_text_is_split_where_rustc_splits_it() {
        for (text, words, last) in [
            (r#"break 'r"\""; x"#, r#"break r " ; x"#, 1),
            (r#"'b"\" y" x"#, r#"b " x"#, 1),
            (r#""a"r"\" y" x"#, r#"" r " x"#, 1),
            (r#"'a'r"\" y" x"#, r#"r " x"#, 1),
            (r#"'\n'r"\" y" x"#, r#"r " x"#, 1),
            (r##"r#r"\"" x"##, r#"r " x"#, 1),
            (r##"r#br"\"" x"##, r#"br " x"#, 1),
            (r##"r#cr"\"" x"##, r#"cr " x"#, 1),
            (r##"r"a"br"\" y" x"##, r#"" br " x"#, 1),
            (r#"1r"\" y" x"#, r#"1r " x"#, 1),
            (r##"r#"a" y"# br"\" x"##, r#"" " x"#, 1),
            (r#"b"\" y" c"\" y" b'\'' x"#, r#"" " x"#, 1),
            (r#"'\'' '\\' '"' x"#, "x", 1),
            ("/* /* \" */ \" */\n// \"\nx", "x", 3),
            ("\"\n\n\"\nx", "\" x", 4),
            (r#""a"/**/r"\" x"#, r#"" " x"#, 1),
        ] {
            let tokens = super::tokens(text).0;
            let found: Vec<_> = tokens.iter().map(|t| t.0).collect();
            assert_eq!(found.join(" "), words, "{text}");
            assert_eq!(tokens.last().map(|t| t.1), Some(last), "{text}");
        }
    }

    /// A scan that lost its place in a shipped file would leave brackets open or
    /// stop before the last line of code, both counted here without the scanner.
    #[test]
    fn shipped_sources_are_split_to_their_ends() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut dirs = vec![root.join("apps"), root.join("crates")];
        let mut read = 0;
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    if !path.ends_with("tests") {
                        dirs.push(path);
                    }
                    continue;
                }
                if path.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                read += 1;
                let text = std::fs::read_to_string(&path).unwrap();
                let (tokens, unsure) = super::tokens(&text);
                assert!(unsure.is_empty(), "{path:?}: {unsure:?}");
                let code = |l: &str| !l.trim().is_empty() && !l.trim().starts_with("//");
                let last = text.lines().collect::<Vec<_>>().into_iter().rposition(code);
                assert_eq!(tokens.last().map(|t| t.1), last.map(|n| n + 1), "{path:?}");
                let mut open = Vec::new();
                for (token, line) in tokens {
                    match token {
                        "(" => open.push(")"),
                        "[" => open.push("]"),
                        "{" => open.push("}"),
                        ")" | "]" | "}" => assert_eq!(open.pop(), Some(token), "{path:?}:{line}"),
                        _ => {}
                    }
                }
                assert!(open.is_empty(), "{path:?}: {open:?}");
            }
        }
        assert!(read > 0);
    }

    #[test]
    fn a_macro_hides_no_link_attribute() {
        for name in [
            "link",
            "link_name",
            "link_section",
            "link_ordinal",
            "no_mangle",
            "export_name",
        ] {
            // The macro that makes an attribute of it stands elsewhere, or here.
            let passed = format!("declare!({name} = \"x\");");
            assert_eq!(
                found("f", &passed),
                [format!("foreign function: f:1 `{name}`")]
            );
            let here = format!("macro_rules! a {{ () => {{}} }}\nb({name});");
            assert_eq!(
                found("f", &here),
                [format!("foreign function: f:2 `{name}`")]
            );
            assert!(found("f", &format!("let {name} = 1; a!();")).is_empty());
        }
    }

    #[test]
    fn a_macro_hides_no_asm_or_include() {
        for name in ["asm", "global_asm", "naked_asm", "include"] {
            let class = match name {
                "include" => "source from elsewhere",
                _ => "foreign function",
            };
            for call in ["$($p)::+!(\"x\");", "$m! $args;"] {
                let text = format!("macro_rules! a {{ () => {{ {call} }} }}\nb(core::{name});");
                assert_eq!(found("f", &text), [format!("{class}: f:2 `{name}`")]);
            }
            // The macro stands in another file, or an attribute takes the name.
            for text in [
                format!("a!(core::arch::{name});"),
                format!("a::b! {{ [x] {name} }}"),
                format!("#[a(core::{name})] struct S;"),
            ] {
                assert_eq!(found("f", &text), [format!("{class}: f:1 `{name}`")]);
            }
            let exempt = found("g", &format!("let x = {name};"));
            assert_eq!(exempt, [format!("{class}: g:1 `{name}`")]);
            // Without `macro_rules`, the call and the import are still seen.
            for text in [
                format!("{name}!(\"x\");"),
                format!("use core::arch::{name} as a;"),
            ] {
                assert_eq!(found("f", &text), [format!("{class}: f:1 `{name}`")]);
            }
            // Elsewhere it is an ordinary name.
            let text =
                format!("a!(); let {name} = 1; {name} != 2; fn f() -> impl S + use<> {{ {name} }}");
            assert!(found("f", &text).is_empty(), "{text}");
        }
    }

    #[test]
    fn every_socket_and_process_name_is_found() {
        let sockets = [
            "TcpStream",
            "TcpListener",
            "UdpSocket",
            "UnixStream",
            "UnixListener",
            "UnixDatagram",
            "ToSocketAddrs",
            "to_socket_addrs",
        ];
        for name in sockets {
            assert_eq!(found("f", name), [format!("socket: f:1 `{name}`")]);
        }
        assert_eq!(
            found("f", "\u{feff}CommandExt"),
            ["process start: f:1 `CommandExt`"]
        );
    }
}
