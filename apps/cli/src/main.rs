#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod backup;
mod catalog;
mod check;
mod checkpoint;
mod compact;
mod compare;
mod doctor;
mod help;
mod init;
mod interrupt;
mod json;
mod pins;
mod repair;
mod retention;
mod snapshots;
mod sql;

use std::ffi::{OsStr, OsString};
use std::io::{BufWriter, Write};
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

/// Refuses the arguments with the accepted forms, after `fault` when one is known.
fn usage(fault: Option<String>) -> Error {
    let mut message = "expected `init PATH`, `sql PATH [-c SQL]`, `compare PATH --table T \
                       --baseline EXPR --candidate EXPR [--where EXPR] [--snapshot N]`, \
                       `catalog PATH`, `doctor PATH [--transaction ID]`, \
                       `snapshots PATH [--limit N] [--offset N]`, `checkpoint PATH`, \
                       `retention set|clear|preview PATH`, `compact PATH [--preview ID]`, \
                       `pins PATH`, `backup PATH DEST`, `check PATH`, \
                       `repair PATH --from COPY --to NEW`, `help [TOPIC]` or `--version`"
        .to_string();
    if let Some(fault) = fault {
        message = format!("{fault}; {message}");
    }
    Error::new(ErrorCode::InvalidArgument, message)
}

/// Refuses the argument at `unused`, the first without a use, when one is there.
fn refuse(args: &[OsString], unused: usize) -> Error {
    let argument = args.get(unused);
    usage(argument.map(|argument| format!("`{}` was not understood", argument.display())))
}

/// Whether `command` takes `argument` as an option, which stands after PATH.
fn is_option(command: &str, argument: &OsStr) -> bool {
    let options: &[&str] = match command {
        "sql" => &["-c"],
        "compare" => &compare::NAMES,
        "doctor" => &["--transaction"],
        "snapshots" => &snapshots::NAMES,
        _ => &[],
    };
    options.iter().any(|option| argument == *option)
}

fn run(args: &[OsString]) -> Result<ExitCode, Error> {
    let done = |()| ExitCode::SUCCESS;
    let Some((command, rest)) = args.split_first() else {
        return help::run(None).map(done);
    };
    match (command.to_str(), rest) {
        (Some("--help" | "help"), []) => help::run(None).map(done),
        (Some("help"), [topic]) => help::run(Some(topic)).map(done),
        (Some("help"), _) => Err(refuse(args, 2)),
        (Some("--version"), []) => {
            emit(format_args!("boundsdb {}", env!("CARGO_PKG_VERSION"))).map(done)
        }
        (Some("--help" | "--version"), _) => Err(refuse(args, 1)),
        (Some("retention"), _) => retention::run(rest).map(done),
        (
            Some(
                name @ ("init" | "sql" | "compare" | "catalog" | "doctor" | "snapshots"
                | "checkpoint" | "compact" | "pins" | "backup" | "check" | "repair"),
            ),
            _,
        ) => match rest {
            // A leading hyphen is an unknown option, not a directory to create.
            [path, rest @ ..] if !path.as_encoded_bytes().starts_with(b"-") => {
                let path = Path::new(path);
                match (name, rest) {
                    ("init", []) => init::run(path).map(done),
                    ("sql", []) => sql::run(path, None),
                    ("sql", [flag, script]) if flag == "-c" => sql::run(path, Some(text(script)?)),
                    ("compare", options) => compare::run(path, options).map(done),
                    ("snapshots", options) => snapshots::run(path, options).map(done),
                    ("checkpoint", options) => checkpoint::run(path, options).map(done),
                    ("compact", options) => compact::run(path, options).map(done),
                    ("pins", options) => pins::run(path, options).map(done),
                    ("backup", options) => backup::run(path, options).map(done),
                    ("check", options) => check::run(path, options).map(done),
                    ("repair", options) => repair::run(path, options).map(done),
                    ("catalog", []) => catalog::run(path).map(done),
                    ("doctor", []) => doctor::run(path, None).map(done),
                    ("doctor", [flag, id]) if flag == "--transaction" => {
                        doctor::run(path, Some(text(id)?)).map(done)
                    }
                    ("sql" | "doctor", [option]) if is_option(name, option) => {
                        let fault = format!("`{}` lacks its value", option.display());
                        Err(usage(Some(fault)))
                    }
                    ("sql" | "doctor", [flag, ..]) if is_option(name, flag) => Err(refuse(args, 4)),
                    _ => Err(refuse(args, 2)),
                }
            }
            [option, ..] if is_option(name, option) => {
                let fault = format!("PATH is missing before `{}`", option.display());
                Err(usage(Some(fault)))
            }
            _ => Err(refuse(args, 1)),
        },
        _ => Err(refuse(args, 0)),
    }
}

/// The answer of a command that this build does not run yet.
fn unsupported(command: &str) -> Error {
    let message = format!("`{command}` is not supported");
    Error::new(ErrorCode::Unsupported, message)
}

/// The number that the option `name` takes.
fn count(name: &str, value: &str) -> Result<u64, Error> {
    value.parse().map_err(|_| {
        let message = format!("{name} takes a number, not `{value}`");
        Error::new(ErrorCode::InvalidArgument, message)
    })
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
        NoticeKind::FormatUpgraded => (
            "the database was upgraded to format 1.1, which builds of the first release refuse",
            "A 1.0 copy is a file copy of the directory made before the upgrade, while nothing \
             had it open; see `boundsdb help history`.",
        ),
        NoticeKind::NoBackup => (
            "no backup of the database is recorded",
            "Run `boundsdb backup PATH DEST`, which makes repair possible and lets the log \
             shrink; this upgrades a 1.0 store to format 1.1.",
        ),
        NoticeKind::ManyFiles => (
            "the database names many data files",
            "Run `boundsdb compact PATH`; this upgrades a 1.0 store to format 1.1.",
        ),
        NoticeKind::KeepBackup => (
            "older backups may no longer roll forward",
            "Keep this copy until a newer one has passed `boundsdb check`.",
        ),
        NoticeKind::RemovalIsPermanent => (
            "the listed revisions are removed for good, and no command reads them again",
            "Remove them with `boundsdb compact PATH --preview ID` only when nobody needs \
             them; this upgrades a 1.0 store to format 1.1.",
        ),
        NoticeKind::StoreReplaced => (
            "the repaired copy replaces the damaged database",
            "Point every client at NEW, never write to PATH again, and back up NEW, which is \
             in format 1.1 and which builds of the first release refuse; this upgrades a 1.0 \
             store to format 1.1.",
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
    // Standard output alone would write a large result about one KiB at a time.
    let mut out = BufWriter::with_capacity(1 << 16, std::io::stdout().lock());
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
