mod doctor;
mod init;
mod json;

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use boundsdb::{Error, ErrorCode};
use json::Json;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // A failed write to standard error leaves only the exit code.
            let _ = writeln!(std::io::stderr(), "{}", error_line(&error));
            ExitCode::from(error.code.exit())
        }
    }
}

fn run(args: &[OsString]) -> Result<(), Error> {
    // A leading hyphen is an unknown option, not a directory to create.
    let is_path = |path: &OsString| !path.as_encoded_bytes().starts_with(b"-");
    match args {
        [flag] if flag == "--version" => {
            emit(format_args!("boundsdb {}", env!("CARGO_PKG_VERSION")))
        }
        [command, path] if command == "init" && is_path(path) => init::run(Path::new(path)),
        [command, path] if command == "doctor" && is_path(path) => doctor::run(Path::new(path)),
        _ => Err(Error::new(
            ErrorCode::InvalidArgument,
            "expected `init PATH`, `doctor PATH` or `--version`",
        )),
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

fn error_line(error: &Error) -> Json {
    let mut fields = vec![
        ("schema", Json::text("boundsdb.error/1")),
        ("code", Json::text(error.code.as_str())),
        ("message", Json::text(&error.message)),
        ("action", Json::text(error.action())),
    ];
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
