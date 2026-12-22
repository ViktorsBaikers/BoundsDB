use std::sync::atomic::{AtomicU64, Ordering};

use boundsdb_binder::{InsertPlan, Plan};
use boundsdb_store::Root;
use boundsdb_syntax::{Parsed, parse_statement};
use boundsdb_txn::{RowCheck, Transaction, Write};
use boundsdb_types::{Column, Error, ErrorCode, Expr, Revision, Row, TransactionId, Value, assign};

use crate::{Database, Prepared, StatementKind};

/// The result of one statement or load.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    /// The result of a read.
    Rows(Rows),
    /// `BEGIN`, with the identity of the transaction.
    Begun(TransactionId),
    /// A write.
    Changed {
        /// How many rows were added.
        rows: u64,
        /// The commit of a write outside `BEGIN`.
        committed: Option<(TransactionId, Revision)>,
    },
    /// `COMMIT`.
    Committed {
        /// The identity that is now stored.
        transaction: TransactionId,
        /// The revision it published.
        revision: Revision,
    },
    /// `ROLLBACK`, with the revision that the transaction had pinned.
    RolledBack(Revision),
}

/// Result rows from one revision.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Rows {
    /// The committed revision that was read.
    pub revision: Revision,
    /// Whether the rows include changes of the open transaction.
    pub uncommitted: bool,
    /// The names and types of the values.
    pub columns: Vec<Column>,
    /// One value for each column.
    pub rows: Vec<Vec<Value>>,
}

/// One sequence of statements, with at most one open transaction. Dropping it
/// rolls the transaction back.
pub struct Session<'a> {
    database: &'a Database,
    transaction: Option<Transaction>,
    next: TransactionId,
    /// Tells the open transaction apart from every other one.
    scope: u64,
}

pub(crate) struct Checks;

impl RowCheck for Checks {
    fn eval(&self, expr: &Expr, row: Row<'_>) -> Result<Value, Error> {
        boundsdb_runtime::eval(expr, row, &[])
    }
}

fn state(message: &str) -> Error {
    Error::new(ErrorCode::TxnState, message)
}

fn aborted() -> Error {
    let message = "an earlier statement of this transaction failed";
    Error::new(ErrorCode::TxnAborted, message)
}

pub(crate) fn scope() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The assigned values of each row, in column order. Columns without a value are null.
fn values<'a>(
    root: &Root,
    insert: &'a InsertPlan,
    params: &'a [Value],
) -> Result<impl Iterator<Item = Result<Vec<Value>, Error>> + use<'a>, Error> {
    let table = root.catalog().table(insert.table).cloned();
    let table = table.ok_or_else(|| Error::new(ErrorCode::UnknownTable, "the table is gone"))?;
    let empty = Row {
        fields: &[],
        values: &[],
    };
    Ok(insert.rows.iter().map(move |row| {
        let columns = table.columns.iter();
        columns
            .map(|column| {
                let at = insert.targets.iter().position(|&t| t == column.id);
                let Some(source) = at.map(|at| &row[at]) else {
                    return Ok(Value::Null);
                };
                let value = boundsdb_runtime::eval(source, empty, params)?;
                assign(value, column.data_type)
                    .map_err(|e| e.with("table", &table.name).with("columns", &column.name))
            })
            .collect()
    }))
}

/// Stages the change that a write plan describes and returns its row count.
fn stage(transaction: &mut Transaction, plan: &Plan, params: &[Value]) -> Result<u64, Error> {
    match plan {
        Plan::Change(change) => transaction.stage(Write::Change(change.clone()), &Checks),
        Plan::Insert(insert) => {
            let mut rows = values(transaction.root(), insert, params)?;
            let write = Write::Rows {
                table: insert.table,
                rows: &mut rows,
            };
            transaction.stage(write, &Checks).map_err(|mut error| {
                let row = error.row.and_then(|row| usize::try_from(row - 1).ok());
                error.span = error
                    .span
                    .or(row.and_then(|at| insert.spans.get(at).copied()));
                error
            })
        }
        _ => Err(Error::new(ErrorCode::InvalidArgument, "not a write")),
    }
}

/// Answers a read from one snapshot.
fn read(
    root: &Root,
    plan: &Plan,
    params: &[Value],
) -> Result<(Vec<Column>, Vec<Vec<Value>>), Error> {
    match plan {
        Plan::Query(query) => {
            let rows = boundsdb_runtime::run(query, root.rows(query.table), params)?;
            Ok((query.columns.clone(), rows))
        }
        Plan::Explain(query) => boundsdb_binder::explain(query, root.catalog()),
        Plan::ShowTables => crate::catalog::show_tables(root),
        Plan::Describe(table) => crate::catalog::describe(root, *table),
        _ => Err(Error::new(ErrorCode::InvalidArgument, "not a read")),
    }
}

impl<'a> Session<'a> {
    pub(crate) fn new(database: &'a Database) -> Session<'a> {
        Session {
            database,
            transaction: None,
            next: TransactionId::random(),
            scope: scope(),
        }
    }

    /// The identity that the next transaction takes unless one is given.
    pub fn next_transaction_id(&self) -> TransactionId {
        self.next
    }

    /// Opens a transaction on the newest revision. An identity that is committed
    /// already is refused with its revision.
    pub fn begin(&mut self, id: Option<TransactionId>) -> Result<TransactionId, Error> {
        if self.transaction.is_some() {
            return Err(state("a transaction is open already"));
        }
        let id = id.unwrap_or(self.next);
        self.transaction = Some(Transaction::begin(&self.database.store, id)?);
        self.scope = scope();
        if id == self.next {
            self.next = TransactionId::random();
        }
        Ok(id)
    }

    /// Makes the open transaction the next revision, durably.
    pub fn commit(&mut self) -> Result<Revision, Error> {
        match self.transaction.take() {
            None => Err(state("no transaction is open")),
            Some(failed) if failed.failed() => {
                self.transaction = Some(failed);
                Err(aborted())
            }
            Some(transaction) => transaction.commit(&self.database.store),
        }
    }

    /// Discards the open transaction and returns the revision it had pinned.
    pub fn rollback(&mut self) -> Result<Revision, Error> {
        let transaction = self.transaction.take();
        transaction
            .map(|transaction| transaction.base())
            .ok_or_else(|| state("no transaction is open"))
    }

    fn fail<T>(&mut self, result: Result<T, Error>) -> Result<T, Error> {
        if result.is_err()
            && let Some(transaction) = &mut self.transaction
        {
            transaction.fail();
        }
        result
    }

    /// Parses a statement; refuses it in a failed transaction unless it ends it.
    fn parse(&mut self, sql: &str) -> Result<Parsed, Error> {
        let parsed = self.fail(parse_statement(sql))?;
        let ends = matches!(
            StatementKind::of(&parsed.statement),
            StatementKind::Commit | StatementKind::Rollback
        );
        match &self.transaction {
            Some(transaction) if transaction.failed() && !ends => Err(aborted()),
            _ => Ok(parsed),
        }
    }

    fn bind(&self, sql: &str, parsed: &Parsed, root: &Root) -> Result<Prepared, Error> {
        let plan = boundsdb_binder::bind(parsed, root.catalog())?;
        let scope = self
            .transaction
            .as_ref()
            .filter(|transaction| transaction.changed_catalog())
            .map(|_| self.scope);
        Ok(Prepared::new(
            self.database.open,
            sql,
            parsed,
            root.catalog(),
            scope,
            plan,
        ))
    }

    /// Parses and binds one statement so that it can be run again.
    pub fn prepare(&mut self, sql: &str) -> Result<Prepared, Error> {
        let parsed = self.parse(sql)?;
        let result = match &self.transaction {
            Some(transaction) => self.bind(sql, &parsed, transaction.root()),
            None => self.bind(sql, &parsed, &self.database.store.root()),
        };
        self.fail(result)
    }

    /// Runs one statement. A write outside a transaction commits on success.
    pub fn execute(&mut self, sql: &str, params: &[Value]) -> Result<Outcome, Error> {
        let parsed = self.parse(sql)?;
        match &self.transaction {
            Some(transaction) => {
                let bound = self.bind(sql, &parsed, transaction.root());
                let bound = self.fail(bound)?;
                self.execute_prepared(&bound, params)
            }
            None if StatementKind::of(&parsed.statement) == StatementKind::Write => {
                // Bound against the snapshot that the write commits on.
                let mut transaction = Transaction::begin(&self.database.store, self.next)?;
                let bound = self.bind(sql, &parsed, transaction.root())?;
                check_count(&bound, params)?;
                let plan = bound.plan_for(transaction.root().catalog(), None)?;
                let rows = stage(&mut transaction, &plan, params)?;
                self.autocommit(transaction, rows)
            }
            None => {
                let root = self.database.store.root();
                let bound = self.bind(sql, &parsed, &root)?;
                self.execute_prepared(&bound, params)
            }
        }
    }

    fn autocommit(&mut self, transaction: Transaction, rows: u64) -> Result<Outcome, Error> {
        let id = transaction.id();
        let committed = transaction.commit(&self.database.store);
        self.next = TransactionId::random();
        Ok(Outcome::Changed {
            rows,
            committed: Some((id, committed?)),
        })
    }

    /// Runs a prepared statement of this open database.
    pub fn execute_prepared(
        &mut self,
        prepared: &Prepared,
        params: &[Value],
    ) -> Result<Outcome, Error> {
        if prepared.open != self.database.open {
            let message = "the statement was prepared for another database";
            return self.fail(Err(Error::new(ErrorCode::InvalidArgument, message)));
        }
        self.fail(check_count(prepared, params))?;
        match prepared.kind() {
            StatementKind::Begin => {
                let plan = prepared.plan_for(self.database.store.root().catalog(), None)?;
                let Plan::Begin(id) = *plan else {
                    return Err(state("not a BEGIN"));
                };
                self.begin(id).map(Outcome::Begun)
            }
            StatementKind::Commit => {
                let id = self.transaction.as_ref().map(Transaction::id);
                let revision = self.commit()?;
                let transaction = id.ok_or_else(|| state("no transaction is open"))?;
                Ok(Outcome::Committed {
                    transaction,
                    revision,
                })
            }
            StatementKind::Rollback => self.rollback().map(Outcome::RolledBack),
            StatementKind::Write => self.write(prepared, params),
            _ => {
                let result = self.answer(prepared, params);
                self.fail(result)
            }
        }
    }

    fn write(&mut self, prepared: &Prepared, params: &[Value]) -> Result<Outcome, Error> {
        let scope = self.scope;
        if let Some(transaction) = &mut self.transaction {
            if transaction.failed() {
                return Err(aborted());
            }
            let scope = transaction.changed_catalog().then_some(scope);
            let result = prepared
                .plan_for(transaction.root().catalog(), scope)
                .and_then(|plan| stage(transaction, &plan, params));
            return Ok(Outcome::Changed {
                rows: self.fail(result)?,
                committed: None,
            });
        }
        let mut transaction = Transaction::begin(&self.database.store, self.next)?;
        let plan = prepared.plan_for(transaction.root().catalog(), None)?;
        let rows = stage(&mut transaction, &plan, params)?;
        self.autocommit(transaction, rows)
    }

    fn answer(&self, prepared: &Prepared, params: &[Value]) -> Result<Outcome, Error> {
        let pinned;
        let (root, scope, uncommitted) = match &self.transaction {
            Some(transaction) if transaction.failed() => return Err(aborted()),
            Some(transaction) => (
                transaction.root(),
                transaction.changed_catalog().then_some(self.scope),
                transaction.has_writes(),
            ),
            None => {
                pinned = self.database.store.root();
                (&*pinned, None, false)
            }
        };
        let plan = prepared.plan_for(root.catalog(), scope)?;
        let (columns, rows) = read(root, &plan, params)?;
        Ok(Outcome::Rows(Rows {
            revision: root.revision(),
            uncommitted,
            columns,
            rows,
        }))
    }

    /// Adds rows from a source, each with one value for each named column.
    pub fn load(
        &mut self,
        table: &str,
        columns: &[&str],
        rows: &mut dyn Iterator<Item = Vec<Value>>,
    ) -> Result<Outcome, Error> {
        crate::load::load(self, table, columns, rows)
    }
}

fn check_count(prepared: &Prepared, params: &[Value]) -> Result<(), Error> {
    if params.len() == prepared.parameters {
        return Ok(());
    }
    let message = format!(
        "the statement takes {} parameters, not {}",
        prepared.parameters,
        params.len()
    );
    Err(Error::new(ErrorCode::InvalidArgument, message))
}
