#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod catalog;
mod compare;
mod doctor;
mod help;
mod init;
mod interrupt;
mod json;
mod sql;

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use boundsdb::{Database, Error, ErrorCode, Notice, NoticeKind, Value};
use json::Json;

fn main() -> ExitCode {
    interrupt::install();
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    run(&args).unwrap_or_else(|error| {
        print_error(&error, None);
        ExitCode::from(error.code.exit())
    })
}

fn usage() -> Error {
    let message = "expected `init PATH`, `sql PATH [-c SQL]`, `compare PATH --table T \
                   --baseline EXPR --candidate EXPR [--where EXPR]`, `catalog PATH`, \
                   `doctor PATH [--transaction ID]`, `help [TOPIC]` or `--version`";
    Error::new(ErrorCode::InvalidArgument, message)
}

fn run(args: &[OsString]) -> Result<ExitCode, Error> {
    // A leading hyphen is an unknown option, not a directory to create.
    let is_path = |path: &OsString| !path.as_encoded_bytes().starts_with(b"-");
    let done = |()| ExitCode::SUCCESS;
    match args {
        [] => help::run(None).map(done),
        [flag] if flag == "--help" || flag == "help" => help::run(None).map(done),
        [command, topic] if command == "help" => help::run(Some(topic)).map(done),
        [flag] if flag == "--version" => {
            emit(format_args!("boundsdb {}", env!("CARGO_PKG_VERSION"))).map(done)
        }
        [command, path, rest @ ..] if is_path(path) => {
            let path = Path::new(path);
            match (command.to_str(), rest) {
                (Some("init"), []) => init::run(path).map(done),
                (Some("sql"), []) => sql::run(path, None),
                (Some("sql"), [flag, script]) if flag == "-c" => {
                    sql::run(path, Some(text(script)?))
                }
                (Some("compare"), options) => compare::run(path, options).map(done),
                (Some("catalog"), []) => catalog::run(path).map(done),
                (Some("doctor"), []) => doctor::run(path, None).map(done),
                (Some("doctor"), [flag, id]) if flag == "--transaction" => {
                    doctor::run(path, Some(text(id)?)).map(done)
                }
                _ => Err(usage()),
            }
        }
        _ => Err(usage()),
    }
}

fn text(argument: &OsStr) -> Result<&str, Error> {
    argument.to_str().ok_or_else(|| {
        let message = "an argument is not UTF-8";
        Error::new(ErrorCode::InvalidArgument, message)
    })
}

/// Opens a database and reports what opening found.
fn open(path: &Path) -> Result<Database, Error> {
    let database = Database::open(path)?;
    for notice in database.notices() {
        report(notice);
    }
    Ok(database)
}

fn report(notice: &Notice) {
    let (message, action) = match notice.kind {
        NoticeKind::FrontierRecordDamaged => (
            "a frontier record was damaged",
            "Keep a copy of the database.",
        ),
        NoticeKind::TailDiscarded => (
            "an unacknowledged end of the log was discarded",
            "Look up the identity of the last transaction before retrying it.",
        ),
        NoticeKind::NoticesDamaged => (
            "the record of earlier notices is damaged",
            "No action is needed for the data.",
        ),
        _ => (
            "opening found something to report",
            "Run `boundsdb doctor`.",
        ),
    };
    let fields = vec![
        ("slot", Json::text(notice.slot)),
        ("revision", Json::text(notice.revision)),
        ("offset", Json::text(notice.offset)),
        ("length", Json::text(notice.length)),
    ];
    warn(message, action, notice.kind.as_str(), fields);
}

/// Writes one notice to standard error.
fn warn(message: &str, action: &str, kind: &str, more: Vec<(&'static str, Json)>) {
    let mut fields = vec![
        ("schema", Json::text("boundsdb.notice/1")),
        ("message", Json::text(message)),
        ("action", Json::text(action)),
        ("kind", Json::text(kind)),
    ];
    fields.extend(more);
    // A notice that cannot be written does not fail the command.
    let _ = writeln!(std::io::stderr(), "{}", Json::Object(fields));
}

/// A stored value as JSON: exact values are strings.
fn value(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Boolean(flag) => Json::Bool(*flag),
        other => Json::text(other),
    }
}

/// Writes one line to standard output and flushes it.
fn emit(line: impl std::fmt::Display) -> Result<(), Error> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}")
        .and_then(|()| out.flush())
        .map_err(|error| {
            let message = format!("cannot write standard output: {error}");
            Error::new(ErrorCode::IoError, message)
        })
}

fn print_error(error: &Error, statement: Option<u64>) {
    // A failed write to standard error leaves only the exit code.
    let _ = writeln!(std::io::stderr(), "{}", error_line(error, statement));
}

fn error_line(error: &Error, statement: Option<u64>) -> Json {
    let mut fields = vec![
        ("schema", Json::text("boundsdb.error/1")),
        ("code", Json::text(error.code.as_str())),
        ("message", Json::text(&error.message)),
        ("action", Json::text(error.action())),
    ];
    if let Some(statement) = statement {
        fields.push(("statement", Json::Number(statement)));
    }
    if let Some(span) = error.span {
        let span = vec![
            ("start", Json::text(span.start)),
            ("end", Json::text(span.end)),
            ("line", Json::text(span.line)),
            ("column", Json::text(span.column)),
        ];
        fields.push(("span", Json::Object(span)));
    }
    if let Some(row) = error.row {
        fields.push(("row", Json::text(row)));
    }
    if !error.details.is_empty() {
        let details = error.details.iter();
        let details = details.map(|(key, value)| (*key, Json::text(value)));
        fields.push(("details", Json::Object(details.collect())));
    }
    if let Some(transaction) = error.transaction {
        fields.push(("transaction", Json::text(transaction)));
    }
    if let Some(revision) = error.revision {
        fields.push(("revision", Json::text(revision)));
    }
    Json::Object(fields)
}
