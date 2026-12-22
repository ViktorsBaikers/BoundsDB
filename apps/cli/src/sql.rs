use std::io::{ErrorKind, IsTerminal, Read};
use std::path::Path;
use std::process::ExitCode;

use boundsdb::{
    Database, Error, ErrorCode, Outcome, Piece, Revision, Rows, Session, Splitter, StatementKind,
    TransactionId,
};

use crate::json::Json;

/// Why a statement did not finish. A lost output ends the run in any mode.
struct Failure {
    error: Error,
    output: bool,
}

impl From<Error> for Failure {
    fn from(error: Error) -> Failure {
        Failure {
            error,
            output: false,
        }
    }
}

/// The output of a commit failed, so the statement must not be repeated.
fn after_commit(mut failure: Failure, transaction: TransactionId, revision: Revision) -> Failure {
    failure.error.transaction = Some(transaction);
    failure.error.revision = Some(revision);
    failure.error.message += "; the transaction committed; do not run it again";
    failure
}

struct Script<'a> {
    database: &'a Database,
    session: Session<'a>,
    splitter: Splitter,
    /// A terminal session goes on after an error.
    terminal: bool,
    /// The rows written so far in the open `BEGIN`.
    written: Option<u64>,
    last: u64,
}

fn stop(error: &Error, statement: Option<u64>) -> ExitCode {
    crate::print_error(error, statement);
    ExitCode::from(error.code.exit())
}

/// Moves a span from the statement to the whole input.
fn rebase(mut error: Error, piece: &Piece) -> Error {
    if let Some(span) = &mut error.span {
        span.start += piece.offset;
        span.end += piece.offset;
        if span.line == 1 {
            span.column += piece.column - 1;
        }
        span.line += piece.line - 1;
    }
    error
}

fn line(statement: u64, kind: &str, more: Vec<(&'static str, Json)>) -> Result<(), Failure> {
    let mut fields = vec![
        ("schema", Json::text("boundsdb.sql/1")),
        ("statement", Json::Number(statement)),
        ("kind", Json::text(kind)),
    ];
    fields.extend(more);
    crate::emit(Json::Object(fields)).map_err(|error| Failure {
        error,
        output: true,
    })
}

fn rows_line(statement: u64, rows: &Rows) -> Result<(), Failure> {
    let columns = rows.columns.iter().map(|column| {
        Json::Object(vec![
            ("name", Json::text(&column.name)),
            ("type", Json::text(column.data_type)),
        ])
    });
    let values = rows.rows.iter();
    let values = values.map(|row| Json::Array(row.iter().map(crate::value).collect()));
    line(
        statement,
        "rows",
        vec![
            ("revision", Json::text(rows.revision)),
            ("uncommitted", Json::Bool(rows.uncommitted)),
            ("columns", Json::Array(columns.collect())),
            ("rows", Json::Array(values.collect())),
        ],
    )
}

impl Script<'_> {
    fn statement(&mut self, piece: &Piece) -> Result<(), Failure> {
        let number = piece.number;
        let prepared = self.session.prepare(&piece.text)?;
        let kind = prepared.kind();
        if kind == StatementKind::Write && self.written.is_none() {
            // Printed before the commit writes, so that an outcome can be looked up.
            let fields = vec![
                (
                    "transaction",
                    Json::text(self.session.next_transaction_id()),
                ),
                ("revision", Json::text(self.database.revision())),
                ("implicit", Json::Bool(true)),
            ];
            line(number, "begin", fields)?;
        }
        let outcome = self.session.execute_prepared(&prepared, &[]);
        // A commit ends the transaction unless it was aborted before.
        let ended = kind == StatementKind::Commit
            && !matches!(&outcome, Err(e) if e.code == ErrorCode::TxnAborted);
        let written = match ended {
            true => self.written.take(),
            false => None,
        };
        match outcome? {
            Outcome::Rows(rows) => rows_line(number, &rows),
            Outcome::Begun(transaction) => {
                self.written = Some(0);
                let fields = vec![
                    ("transaction", Json::text(transaction)),
                    ("revision", Json::text(self.database.revision())),
                    ("implicit", Json::Bool(false)),
                ];
                line(number, "begin", fields)
            }
            Outcome::Changed { rows, committed } => {
                let write = line(number, "write", vec![("rows", Json::text(rows))]);
                let Some((transaction, revision)) = committed else {
                    self.written = self.written.map(|before| before + rows);
                    return write;
                };
                write
                    .and_then(|()| {
                        let fields = vec![
                            ("transaction", Json::text(transaction)),
                            ("revision", Json::text(revision)),
                            ("rows", Json::text(rows)),
                        ];
                        line(number, "commit", fields)
                    })
                    .map_err(|failure| after_commit(failure, transaction, revision))
            }
            Outcome::Committed {
                transaction,
                revision,
            } => {
                let fields = vec![
                    ("transaction", Json::text(transaction)),
                    ("revision", Json::text(revision)),
                    ("rows", Json::text(written.unwrap_or(0))),
                ];
                line(number, "commit", fields)
                    .map_err(|failure| after_commit(failure, transaction, revision))
            }
            Outcome::RolledBack(revision) => {
                self.written = None;
                let fields = vec![("revision", Json::text(revision))];
                line(number, "rollback", fields)
            }
            _ => Err(Error::new(ErrorCode::Unsupported, "an outcome without output").into()),
        }
    }

    /// Runs every complete statement. `Err` ends the run with that exit code.
    fn drain(&mut self) -> Result<(), ExitCode> {
        loop {
            let piece = match self.splitter.next() {
                Ok(Some(piece)) => piece,
                Ok(None) => return Ok(()),
                Err(error) => return Err(stop(&error, Some(self.last + 1))),
            };
            self.last = piece.number;
            if let Err(Failure { error, output }) = self.statement(&piece) {
                let code = stop(&rebase(error, &piece), Some(piece.number));
                if output || !self.terminal {
                    return Err(code);
                }
            }
        }
    }

    fn standard_input(&mut self) -> Result<(), ExitCode> {
        let failed = |code, message: String| stop(&Error::new(code, message), None);
        let not_text = || {
            let message = "standard input is not UTF-8".to_string();
            failed(ErrorCode::InvalidArgument, message)
        };
        let mut input = std::io::stdin().lock();
        // Bytes of a character that is not complete yet.
        let mut held = Vec::new();
        let mut chunk = [0; 8192];
        loop {
            let length = match input.read(&mut chunk) {
                Ok(0) => break,
                Ok(length) => length,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => {
                    let message = format!("cannot read standard input: {error}");
                    return Err(failed(ErrorCode::IoError, message));
                }
            };
            held.extend_from_slice(&chunk[..length]);
            let (valid, invalid) = match std::str::from_utf8(&held) {
                Ok(text) => (text.len(), false),
                Err(error) => (error.valid_up_to(), error.error_len().is_some()),
            };
            let text = std::str::from_utf8(&held[..valid]).expect("checked above");
            self.splitter.push(text);
            held.drain(..valid);
            self.drain()?;
            if invalid {
                return Err(not_text());
            }
        }
        match held.is_empty() {
            true => Ok(()),
            false => Err(not_text()),
        }
    }

    /// `Err` is a script that did not reach a clean end.
    fn run(mut self, command: Option<&str>) -> Result<(), ExitCode> {
        let read = match command {
            Some(text) => {
                self.splitter.push(text);
                Ok(())
            }
            None => self.standard_input(),
        };
        read?;
        self.splitter.finish();
        self.drain()?;
        if self.session.rollback().is_ok() {
            let message = "the input ended inside a transaction, which was rolled back";
            let code = stop(&Error::new(ErrorCode::TxnState, message), None);
            if !self.terminal {
                return Err(code);
            }
        }
        Ok(())
    }
}

pub fn run(path: &Path, command: Option<&str>) -> Result<ExitCode, Error> {
    let database = crate::open(path)?;
    let script = Script {
        database: &database,
        session: database.session(),
        splitter: Splitter::new(),
        terminal: command.is_none() && std::io::stdin().is_terminal(),
        written: None,
        last: 0,
    };
    // After an error the database is dropped, which writes no checkpoint.
    if let Err(code) = script.run(command) {
        return Ok(code);
    }
    // The data is durable already, so a failed checkpoint only slows the next open.
    if let Err(error) = database.close() {
        let kind = "CHECKPOINT_FAILED";
        crate::warn(&error.message, error.action(), kind, Vec::new());
    }
    Ok(ExitCode::SUCCESS)
}
