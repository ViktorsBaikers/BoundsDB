use std::fmt::{self, Display, Formatter};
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
    /// A terminal session goes on after a refused statement. It does not where the
    /// splitter refuses one over `MAX_STATEMENT_BYTES` whose end it has not read:
    /// that ends the session and its open transaction.
    terminal: bool,
    /// A refused statement held `BEGIN` and no `ROLLBACK` has followed. The
    /// statements after it would otherwise commit on their own.
    refused: bool,
    /// The rows written so far in the open `BEGIN`.
    written: Option<u64>,
    last: u64,
    /// The revision that the input began at.
    began: Revision,
    /// How many notices of the database are reported.
    noticed: usize,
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

fn head(statement: u64, kind: &str, more: Vec<(&'static str, Json)>) -> Json {
    let mut fields = vec![
        ("schema", Json::text("boundsdb.sql/1")),
        ("statement", Json::Number(statement)),
        ("kind", Json::text(kind)),
    ];
    fields.extend(more);
    Json::Object(fields)
}

fn emit(line: impl Display) -> Result<(), Failure> {
    crate::emit(line).map_err(|error| Failure {
        error,
        output: true,
    })
}

fn line(statement: u64, kind: &str, more: Vec<(&'static str, Json)>) -> Result<(), Failure> {
    emit(head(statement, kind, more))
}

/// The line of a result, written row by row, so that no second copy of the
/// result is built.
struct RowsLine<'a> {
    statement: u64,
    rows: &'a Rows,
}

impl Display for RowsLine<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let rows = self.rows;
        let columns = rows.columns.iter().map(|column| {
            Json::Object(vec![
                ("name", Json::text(&column.name)),
                ("type", Json::text(column.data_type)),
            ])
        });
        let head = head(
            self.statement,
            "rows",
            vec![
                ("revision", Json::text(rows.revision)),
                ("uncommitted", Json::Bool(rows.uncommitted)),
                ("columns", Json::Array(columns.collect())),
            ],
        );
        // The object stays open for the rows.
        let head = head.to_string();
        let head = head.strip_suffix('}').ok_or(fmt::Error)?;
        write!(f, "{head},\"rows\":[")?;
        for (i, row) in rows.rows.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            Json::Array(row.iter().map(crate::value).collect()).fmt(f)?;
        }
        f.write_str("]}")
    }
}

impl Script<'_> {
    /// Prints a refusal. One that ends the run after a commit of this input says not
    /// to run that again, because its action may ask to correct or split the input.
    fn stop(&self, mut error: Error, statement: Option<u64>, ends: bool) -> ExitCode {
        let exit = error.code.exit();
        if ends
            && exit == 2
            && self.database.revision() > self.began
            && !error
                .action()
                .contains("run again only what was not reported as committed")
        {
            error.message += "; do not run again in this database what was reported as committed";
        }
        crate::print_error(&error, statement);
        ExitCode::from(exit)
    }

    /// Reports what a statement found, such as the upgrade of a 1.0 store.
    fn announce(&mut self) {
        let notices = self.database.notices();
        for notice in notices.iter().skip(self.noticed) {
            crate::report(notice);
        }
        self.noticed = notices.len();
    }

    fn statement(&mut self, piece: &Piece) -> Result<(), Failure> {
        let number = piece.number;
        if self.refused {
            // As in a failed transaction, only ROLLBACK runs.
            let prepared = self.session.prepare(&piece.text);
            if !prepared.is_ok_and(|prepared| prepared.kind() == StatementKind::Rollback) {
                let message = "an earlier refused statement held BEGIN";
                return Err(Error::new(ErrorCode::TxnAborted, message).into());
            }
            self.refused = false;
            // A BEGIN refused outside a transaction left nothing to discard.
            let revision = self.session.rollback();
            let revision = revision.unwrap_or_else(|_| self.database.revision());
            return self.rolled_back(number, revision);
        }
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
            Outcome::Rows(rows) => emit(RowsLine {
                statement: number,
                rows: &rows,
            }),
            Outcome::Begun(transaction) => {
                self.written = Some(0);
                let revision = prepared.snapshot();
                let revision = revision.unwrap_or_else(|| self.database.revision());
                let fields = vec![
                    ("transaction", Json::text(transaction)),
                    ("revision", Json::text(revision)),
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
            Outcome::RolledBack(revision) => self.rolled_back(number, revision),
            _ => Err(Error::new(ErrorCode::Unsupported, "an outcome without output").into()),
        }
    }

    fn rolled_back(&mut self, number: u64, revision: Revision) -> Result<(), Failure> {
        self.written = None;
        let fields = vec![("revision", Json::text(revision))];
        line(number, "rollback", fields)
    }

    /// Runs every complete statement. `Err` ends the run with that exit code.
    fn drain(&mut self) -> Result<(), ExitCode> {
        loop {
            let piece = match self.splitter.next() {
                Ok(Some(piece)) => piece,
                Ok(None) => return Ok(()),
                Err(error) => return Err(self.stop(error, Some(self.last + 1), true)),
            };
            self.last = piece.number;
            let result = self.statement(&piece);
            let failed = result.err().map(|Failure { error, output }| {
                let ends = output || !self.terminal;
                let code = self.stop(rebase(error, &piece), Some(piece.number), ends);
                (code, ends)
            });
            // Also when the statement then failed: the store is upgraded for good.
            self.announce();
            if let Some((code, ends)) = failed {
                if ends {
                    return Err(code);
                }
                // Anywhere in the text: a pasted BEGIN can be merged into what
                // stands before it (A10).
                self.refused |= piece.text.to_ascii_lowercase().contains("begin");
            }
        }
    }

    fn standard_input(&mut self) -> Result<(), ExitCode> {
        let not_text = || Error::new(ErrorCode::InvalidArgument, "standard input is not UTF-8");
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
                    let error = Error::new(ErrorCode::IoError, message);
                    return Err(self.stop(error, None, true));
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
                return Err(self.stop(not_text(), None, true));
            }
        }
        match held.is_empty() {
            true => Ok(()),
            false => Err(self.stop(not_text(), None, true)),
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
            let error = Error::new(ErrorCode::TxnState, message);
            let code = self.stop(error, None, !self.terminal);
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
        // No test has a terminal, so a debug build lets one ask for its session.
        terminal: command.is_none()
            && (std::io::stdin().is_terminal()
                || cfg!(debug_assertions) && std::env::var_os("BOUNDSDB_TEST_TERMINAL").is_some()),
        refused: false,
        written: None,
        last: 0,
        began: database.revision(),
        noticed: database.notices().len(),
    };
    // After an error the database is dropped, which writes no checkpoint.
    if let Err(code) = script.run(command) {
        return Ok(code);
    }
    // The message says whether the reported commits are saved in the directory; none is refused.
    if let Err(error) = database.close() {
        let kind = "CHECKPOINT_FAILED";
        let action = "Follow the message if it names a step, and fix the cause before the next \
                      command.";
        crate::warn(&error.message, action, kind, Vec::new());
    }
    Ok(ExitCode::SUCCESS)
}
