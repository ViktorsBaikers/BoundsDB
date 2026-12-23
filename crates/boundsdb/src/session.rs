use std::sync::atomic::{AtomicU64, Ordering};

use boundsdb_binder::{InsertPlan, Plan};
use boundsdb_catalog::Table;
use boundsdb_store::Root;
use boundsdb_syntax::{Parsed, parse_statement};
use boundsdb_txn::{RowCheck, Transaction, Write, aborted};
use boundsdb_types::{
    Column, ColumnAt, Error, ErrorCode, Expr, Revision, Row, TransactionId, Value, assign,
};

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
                boundsdb_runtime::eval(source, empty, params)
                    .and_then(|value| assign(value, column.data_type))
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

/// Fills the `columns` detail of an error that could not name its column.
pub(crate) fn named(table: Option<&Table>, mut error: Error) -> Error {
    let column = match (error.unnamed_column.take(), table) {
        (Some(ColumnAt::Position(at)), Some(table)) => table.columns.get(at),
        (Some(ColumnAt::Field(id)), Some(table)) => table.column_by_id(id),
        _ => None,
    };
    match column {
        Some(column) => error.with("columns", &column.name),
        None => error,
    }
}

/// Answers a read from `root`, which its plan was bound or checked against.
fn read(root: &Root, plan: &Plan, params: &[Value], uncommitted: bool) -> Result<Outcome, Error> {
    let (columns, rows) = match plan {
        Plan::Query(query) => {
            let rows = boundsdb_runtime::run(query, root.rows(query.table), params)
                .map_err(|error| named(root.catalog().table(query.table).map(|t| &**t), error))?;
            (query.columns.clone(), rows)
        }
        Plan::Explain(query) => boundsdb_binder::explain(query, root.catalog())?,
        Plan::ShowTables => crate::catalog::show_tables(root)?,
        Plan::Describe(table) => crate::catalog::describe(root, *table)?,
        _ => return Err(Error::new(ErrorCode::InvalidArgument, "not a read")),
    };
    Ok(Outcome::Rows(Rows {
        revision: root.revision(),
        uncommitted,
        columns,
        rows,
    }))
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
        match &self.transaction {
            Some(transaction) if transaction.failed() => return Err(aborted()),
            Some(_) => return Err(state("a transaction is open already")),
            None => {}
        }
        let transaction = match id {
            Some(id) => Transaction::begin(&self.database.store, id)?,
            None => self.begin_announced()?,
        };
        let id = transaction.id();
        self.transaction = Some(transaction);
        self.scope = scope();
        if id == self.next {
            self.next = TransactionId::random();
        }
        Ok(id)
    }

    /// Begins under the announced identity. One that another session has
    /// committed is refused this once, and the session draws a new one.
    fn begin_announced(&mut self) -> Result<Transaction, Error> {
        let begun = Transaction::begin(&self.database.store, self.next);
        if begun.is_err() {
            self.next = TransactionId::random();
        }
        begun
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

    /// Refuses in a failed transaction all but `COMMIT` and `ROLLBACK`, which
    /// answer for themselves. A statement that has no kind did not parse.
    fn usable(&self, kind: Option<StatementKind>) -> Result<(), Error> {
        let ends = matches!(kind, Some(StatementKind::Commit | StatementKind::Rollback));
        match &self.transaction {
            Some(transaction) if transaction.failed() && !ends => Err(aborted()),
            _ => Ok(()),
        }
    }

    /// Names the column that a parse error gives by position: that of a value in
    /// an `INSERT` row without a column list.
    fn name_column(&self, error: Error) -> Error {
        if error.unnamed_column.is_none() {
            return error;
        }
        let pinned;
        let catalog = match &self.transaction {
            Some(transaction) => transaction.root().catalog(),
            None => {
                pinned = self.database.store.root();
                pinned.catalog()
            }
        };
        let table = error.detail("table").and_then(|name| catalog.find(name));
        named(table.map(|t| &**t), error)
    }

    /// Parses a statement; refuses it in a failed transaction unless it ends it.
    fn parse(&mut self, sql: &str) -> Result<Parsed, Error> {
        let parsed = parse_statement(sql).map_err(|error| self.name_column(error));
        let kind = parsed.as_ref().ok();
        self.usable(kind.map(|parsed| StatementKind::of(&parsed.statement)))?;
        self.fail(parsed)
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
    ///
    /// A `?` in a `SELECT`, also under `EXPLAIN`, stands where a value does and
    /// takes the type of its place; where nothing around it gives one, write
    /// `CAST(? AS type)`. The marks take the values in the order in which they
    /// are written: there is no `?1`. No other statement takes a mark, so none
    /// stands in `VALUES`.
    ///
    /// ```
    /// # use boundsdb::{Database, ErrorCode, Outcome, Value};
    /// # fn main() -> Result<(), boundsdb::Error> {
    /// # let name = format!("boundsdb-marks-{}", std::process::id());
    /// # let path = std::env::temp_dir().join(name);
    /// # let database = Database::init(&path)?;
    /// let mut session = database.session();
    /// session.execute("CREATE TABLE t (a BIGINT, b TEXT)", &[])?;
    /// session.execute("INSERT INTO t VALUES (7, 'x')", &[])?;
    /// let found = session.execute(
    ///     "SELECT b, CAST(? AS TEXT) FROM t WHERE a = ?",
    ///     &[Value::Text("y".into()), Value::BigInt(7)],
    /// )?;
    /// let Outcome::Rows(found) = found else { panic!() };
    /// assert_eq!(found.rows, [[Value::Text("x".into()), Value::Text("y".into())]]);
    /// for refused in [
    ///     "SELECT ? FROM t",
    ///     "SELECT a FROM t WHERE a = ?1",
    ///     "INSERT INTO t VALUES (?, 'x')",
    /// ] {
    ///     let error = session.prepare(refused).map_err(|e| e.code).err();
    ///     assert_eq!(error, Some(ErrorCode::Unsupported), "{refused}");
    /// }
    /// # drop(session);
    /// # database.close()?;
    /// # std::fs::remove_dir_all(&path).expect("remove the example database");
    /// # Ok(())
    /// # }
    /// ```
    pub fn prepare(&mut self, sql: &str) -> Result<Prepared, Error> {
        let parsed = self.parse(sql)?;
        let result = match &self.transaction {
            Some(transaction) => self.bind(sql, &parsed, transaction.root()),
            None => self.bind(sql, &parsed, &self.database.store.root()),
        };
        self.fail(result)
    }

    /// Runs one statement. A write outside a transaction commits on success.
    /// `params` gives one value for each `?`; see [`Session::prepare`] for where
    /// one may stand.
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
                let mut transaction = self.begin_announced()?;
                let bound = self.bind(sql, &parsed, transaction.root())?;
                check_count(&bound, params)?;
                let plan = bound.plan_for(transaction.root().catalog(), None)?;
                let rows = stage(&mut transaction, &plan, params)?;
                self.autocommit(transaction, rows)
            }
            None => {
                let root = self.database.store.root();
                let bound = self.bind(sql, &parsed, &root)?;
                if bound.kind() != StatementKind::Read {
                    return self.execute_prepared(&bound, params);
                }
                // Read where it was bound: the newest root can have another schema.
                check_count(&bound, params)?;
                let plan = bound.plan_for(root.catalog(), None)?;
                read(&root, &plan, params, false)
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
    /// `params` gives one value for each `?`, as [`Session::prepare`] describes.
    pub fn execute_prepared(
        &mut self,
        prepared: &Prepared,
        params: &[Value],
    ) -> Result<Outcome, Error> {
        self.usable(Some(prepared.kind()))?;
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
        self.staged(|transaction, scope| {
            let plan = prepared.plan_for(transaction.root().catalog(), scope)?;
            stage(transaction, &plan, params)
        })
    }

    /// Stages one write into the open transaction, or commits it on its own.
    /// The second argument of `write` names the schema of the open transaction.
    pub(crate) fn staged(
        &mut self,
        write: impl FnOnce(&mut Transaction, Option<u64>) -> Result<u64, Error>,
    ) -> Result<Outcome, Error> {
        let scope = self.scope;
        if let Some(transaction) = &mut self.transaction {
            if transaction.failed() {
                return Err(aborted());
            }
            let scope = transaction.changed_catalog().then_some(scope);
            let result = write(transaction, scope);
            return Ok(Outcome::Changed {
                rows: self.fail(result)?,
                committed: None,
            });
        }
        let mut transaction = self.begin_announced()?;
        let rows = write(&mut transaction, None)?;
        self.autocommit(transaction, rows)
    }

    fn answer(&self, prepared: &Prepared, params: &[Value]) -> Result<Outcome, Error> {
        let pinned;
        let (root, scope, uncommitted) = match &self.transaction {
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
        read(root, &plan, params, uncommitted)
    }

    /// Adds rows from a source, each with one value for each named column, in
    /// the order of `columns`. A column that is not named is null. Names are
    /// matched exactly as the catalog stores them, and at least one is needed.
    ///
    /// The load is whole or absent. Outside a transaction it commits on success;
    /// inside one it is staged, and a refusal fails the transaction. A value is
    /// converted only between numeric types and only without loss. A refused
    /// row is named by its number, counted from one, and no later row is taken.
    /// A source that can fail ends the batch early, so load inside `BEGIN` and
    /// roll back when it did.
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
