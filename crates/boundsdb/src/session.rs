use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use boundsdb_binder::{InsertPlan, Plan, QueryPlan};
use boundsdb_catalog::{Catalog, Change, Index, Table};
use boundsdb_store::{Hold, PinKind, Root};
use boundsdb_syntax::{Parsed, parse_statement};
use boundsdb_txn::{RowCheck, Transaction, Write, aborted};
use boundsdb_types::{
    Column, ColumnAt, Error, ErrorCode, Expr, Revision, Row, TransactionId, Value, assign,
};

use crate::database::{View, rows};
use crate::{Access, Comparison, ComparisonResult, Database, Prepared, Reader, StatementKind};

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
        /// How many rows were added, changed or removed.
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
    /// `ROLLBACK`, with the revision that the transaction had pinned; also
    /// `COMMIT` of a session that reads an old snapshot.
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
    open: Option<Open>,
    next: TransactionId,
    /// Tells the open transaction apart from every other one.
    scope: u64,
    access: Access,
}

struct Open {
    state: State,
    hold: Hold,
}

enum State {
    Write(Box<Transaction>),
    Past(Box<Past>),
}

/// `BEGIN AS OF SNAPSHOT`: reads one old revision and takes no write.
struct Past {
    root: Arc<Root>,
    catalog: Catalog,
    revision: Revision,
    failed: bool,
}

impl Open {
    fn failed(&self) -> bool {
        match &self.state {
            State::Write(transaction) => transaction.failed(),
            State::Past(past) => past.failed,
        }
    }

    fn fail(&mut self) {
        match &mut self.state {
            State::Write(transaction) => transaction.fail(),
            State::Past(past) => past.failed = true,
        }
    }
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
                    return Ok(column.default.clone().unwrap_or(Value::Null));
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
        Plan::Change(change) => {
            match change {
                Change::AddColumn { .. } | Change::ColumnState { .. } => {
                    crate::evolve::check(transaction, change)?;
                }
                Change::CreateIndex(_) => crate::index::check(transaction, change)?,
                _ => {}
            }
            transaction.stage(Write::Change(change.clone()), &Checks)
        }
        Plan::Update(update) => crate::dml::update(transaction, update, params),
        Plan::Delete(scan) => crate::dml::delete(transaction, scan, params),
        Plan::Insert(insert) if insert.query.is_some() || insert.conflict.is_some() => {
            crate::dml::insert(transaction, insert, params)
        }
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

/// The result rows of a query of this view.
fn query(view: &View<'_>, plan: &QueryPlan, params: &[Value]) -> Result<Vec<Vec<Value>>, Error> {
    if plan.source.is_some() {
        return crate::view::run(view, plan, params);
    }
    let groups = view.groups(plan, &plan.fields(), params)?;
    boundsdb_runtime::run(plan, rows(&groups), params)
        .map_err(|error| named(view.catalog.table(plan.table).map(|t| &**t), error))
}

/// `EXPLAIN`, whose scan step names the access path once the store has data files.
fn explain(
    view: &View<'_>,
    plan: &QueryPlan,
    params: &[Value],
) -> Result<(Vec<Column>, Vec<Vec<Value>>), Error> {
    let (columns, mut steps) = boundsdb_binder::explain(plan, view.catalog)?;
    if let Some(table) = view.catalog.table(plan.table) {
        let indexes = view.catalog.indexes().filter(|i| i.table == plan.table);
        let indexes: Vec<Index> = indexes.map(|index| (**index).clone()).collect();
        let bounds = boundsdb_binder::access::path(plan, params);
        let scan = view.root.scan(plan.table, view.at, &plan.fields(), &bounds);
        let groups = scan.groups()?;
        let found = boundsdb_binder::access::describe(&bounds, table, &indexes, groups.as_ref());
        if let (Some(found), Some(Value::Text(detail))) =
            (found, steps.first_mut().and_then(|step| step.last_mut()))
        {
            detail.push_str("; ");
            detail.push_str(&found);
        }
    }
    Ok((columns, steps))
}

/// Answers a read from the view that its plan was bound or checked against.
fn read(view: &View<'_>, plan: &Plan, params: &[Value]) -> Result<Outcome, Error> {
    let (columns, rows) = match plan {
        Plan::Query(plan) => (plan.columns.clone(), query(view, plan, params)?),
        Plan::Explain(plan) => explain(view, plan, params)?,
        Plan::ShowTables => crate::catalog::show_tables(view.catalog)?,
        Plan::Describe(table) => crate::catalog::describe(view.catalog, *table)?,
        Plan::ShowSnapshots { limit, offset } => {
            let count = |bound: &Option<Expr>, absent| match bound {
                Some(bound) => boundsdb_runtime::row_count(bound, params, None)
                    .map(|n| u64::try_from(n).unwrap_or(u64::MAX)),
                None => Ok(absent),
            };
            let (limit, offset) = (count(limit, u64::MAX)?, count(offset, 0)?);
            crate::snapshot::show(view.root, limit, offset)?
        }
        _ => return Err(Error::new(ErrorCode::InvalidArgument, "not a read")),
    };
    Ok(Outcome::Rows(Rows {
        revision: view.revision,
        uncommitted: view.uncommitted,
        columns,
        rows,
    }))
}

impl<'a> Session<'a> {
    pub(crate) fn new(database: &'a Database) -> Session<'a> {
        Session {
            database,
            open: None,
            next: TransactionId::random(),
            scope: scope(),
            access: Access::default(),
        }
    }

    /// The identity that the next transaction takes unless one is given.
    pub fn next_transaction_id(&self) -> TransactionId {
        self.next
    }

    /// Withdraws this session, also while another thread uses it.
    pub fn access(&self) -> Access {
        self.access.clone()
    }

    /// Refuses a withdrawn session, and fails the open transaction whose pin ended.
    fn allowed(&mut self) -> Result<(), Error> {
        self.access.check()?;
        if let Some(open) = &mut self.open
            && !open.failed()
            && let Err(error) = open.hold.check()
        {
            open.fail();
            return Err(error);
        }
        Ok(())
    }

    /// Refuses a second `BEGIN`.
    fn idle(&self) -> Result<(), Error> {
        match &self.open {
            Some(open) if open.failed() => Err(aborted()),
            Some(_) => Err(state("a transaction is open already")),
            None => Ok(()),
        }
    }

    fn enter(&mut self, state: State, revision: Revision) -> Result<(), Error> {
        let hold = self
            .database
            .store
            .pins()
            .open(revision, PinKind::Session)?;
        self.open = Some(Open { state, hold });
        self.scope = scope();
        Ok(())
    }

    /// Opens a transaction on the newest revision. An identity that is committed
    /// already is refused with its revision.
    pub fn begin(&mut self, id: Option<TransactionId>) -> Result<TransactionId, Error> {
        self.allowed()?;
        self.idle()?;
        let transaction = match id {
            Some(id) => Transaction::begin(&self.database.store, id)?,
            None => self.begin_announced()?,
        };
        let id = transaction.id();
        let revision = transaction.base();
        self.enter(State::Write(Box::new(transaction)), revision)?;
        if id == self.next {
            self.next = TransactionId::random();
        }
        Ok(id)
    }

    /// Opens a transaction that reads the retained revision `revision` and takes
    /// no write; [`Session::commit`] and [`Session::rollback`] both end it.
    pub fn begin_at(&mut self, revision: Revision) -> Result<TransactionId, Error> {
        self.allowed()?;
        self.idle()?;
        let root = self.database.store.root();
        if revision.0 == 0 || revision > root.revision() {
            let message = format!("there is no snapshot {}", revision.0);
            let error = Error::new(ErrorCode::UnknownObject, message);
            return Err(error.with("object", revision.0));
        }
        if !root.commits().any(|commit| commit.revision == revision) {
            let message = format!("the revision {} was removed", revision.0);
            return Err(Error::new(ErrorCode::SnapshotExpired, message));
        }
        let past = Past {
            catalog: root.catalog().at(revision)?,
            root,
            revision,
            failed: false,
        };
        self.enter(State::Past(Box::new(past)), revision)?;
        let id = self.next;
        self.next = TransactionId::random();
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

    /// Makes the open transaction the next revision, durably, which upgrades a
    /// 1.0 store to format 1.1. A transaction that reads an old snapshot ends
    /// without a write and returns that revision.
    pub fn commit(&mut self) -> Result<Revision, Error> {
        self.allowed()?;
        match self.open.take() {
            None => Err(state("no transaction is open")),
            Some(failed) if failed.failed() => {
                self.open = Some(failed);
                Err(aborted())
            }
            Some(open) => match open.state {
                State::Write(transaction) => transaction.commit(&self.database.store),
                State::Past(past) => Ok(past.revision),
            },
        }
    }

    /// Discards the open transaction and returns the revision it had pinned.
    pub fn rollback(&mut self) -> Result<Revision, Error> {
        self.allowed()?;
        match self.open.take() {
            None => Err(state("no transaction is open")),
            Some(open) => Ok(match open.state {
                State::Write(transaction) => transaction.base(),
                State::Past(past) => past.revision,
            }),
        }
    }

    fn fail<T>(&mut self, result: Result<T, Error>) -> Result<T, Error> {
        if result.is_err()
            && let Some(open) = &mut self.open
        {
            open.fail();
        }
        result
    }

    /// Refuses a write in a transaction that reads an old snapshot, which fails it.
    fn writable(&mut self) -> Result<(), Error> {
        match &self.open {
            Some(Open {
                state: State::Past(past),
                ..
            }) => {
                let message = format!(
                    "this historical session reads revision {} and is read-only",
                    past.revision.0
                );
                self.fail(Err(Error::new(ErrorCode::HistoricalSession, message)))
            }
            _ => Ok(()),
        }
    }

    /// Refuses in a failed transaction all but `COMMIT` and `ROLLBACK`, which
    /// answer for themselves. A statement that has no kind did not parse.
    fn usable(&self, kind: Option<StatementKind>) -> Result<(), Error> {
        let ends = matches!(kind, Some(StatementKind::Commit | StatementKind::Rollback));
        match &self.open {
            Some(open) if open.failed() && !ends => Err(aborted()),
            _ => Ok(()),
        }
    }

    /// Runs `with` on what the next statement reads.
    fn with_view<T>(&self, with: impl FnOnce(&View<'_>, Option<u64>) -> T) -> T {
        match self.open.as_ref().map(|open| &open.state) {
            Some(State::Write(transaction)) => {
                let view = View {
                    uncommitted: transaction.has_writes(),
                    revision: transaction.base(),
                    ..View::current(transaction.root())
                };
                with(&view, transaction.changed_catalog().then_some(self.scope))
            }
            Some(State::Past(past)) => {
                let view = View {
                    root: &past.root,
                    catalog: &past.catalog,
                    at: past.revision,
                    revision: past.revision,
                    uncommitted: false,
                };
                with(&view, None)
            }
            None => with(&View::current(&self.database.store.root()), None),
        }
    }

    /// Names the column that a parse error gives by position: that of a value in
    /// an `INSERT` row without a column list.
    fn name_column(&self, error: Error) -> Error {
        if error.unnamed_column.is_none() {
            return error;
        }
        self.with_view(|view, _| {
            let table = error
                .detail("table")
                .and_then(|name| view.catalog.find(name));
            let table = table.cloned();
            named(table.as_deref(), error)
        })
    }

    /// Parses a statement; refuses it in a failed transaction unless it ends it.
    fn parse(&mut self, sql: &str) -> Result<Parsed, Error> {
        self.allowed()?;
        let parsed = parse_statement(sql).map_err(|error| self.name_column(error));
        let kind = parsed.as_ref().ok();
        self.usable(kind.map(|parsed| StatementKind::of(&parsed.statement)))?;
        self.fail(parsed)
    }

    fn bind(
        &self,
        sql: &str,
        parsed: &Parsed,
        catalog: &Catalog,
        scope: Option<u64>,
    ) -> Result<Prepared, Error> {
        let plan = boundsdb_binder::bind(parsed, catalog)?;
        Ok(Prepared::new(
            self.database.open,
            sql,
            parsed,
            catalog,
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
        // An old snapshot takes no write, so none is prepared on it either.
        if StatementKind::of(&parsed.statement) == StatementKind::Write {
            self.writable()?;
        }
        let result = self.with_view(|view, scope| self.bind(sql, &parsed, view.catalog, scope));
        self.fail(result)
    }

    /// Runs one statement. A write outside a transaction commits on success,
    /// which upgrades a 1.0 store to format 1.1.
    /// `params` gives one value for each `?`; see [`Session::prepare`] for where
    /// one may stand.
    pub fn execute(&mut self, sql: &str, params: &[Value]) -> Result<Outcome, Error> {
        let parsed = self.parse(sql)?;
        let writes = StatementKind::of(&parsed.statement) == StatementKind::Write;
        if self.open.is_some() {
            // A write on an old snapshot is refused whatever it names.
            if writes {
                self.writable()?;
            }
            let bound = self.with_view(|view, scope| self.bind(sql, &parsed, view.catalog, scope));
            let bound = self.fail(bound)?;
            return self.execute_prepared(&bound, params);
        }
        if writes {
            // Bound against the snapshot that the write commits on.
            let mut transaction = self.begin_announced()?;
            transaction.make_room(&self.database.store)?;
            let catalog = transaction.root().catalog();
            let bound = self.bind(sql, &parsed, catalog, None)?;
            check_count(&bound, params)?;
            let plan = bound.plan_for(catalog, None)?;
            let rows = stage(&mut transaction, &plan, params)?;
            return self.autocommit(transaction, rows);
        }
        let root = self.database.store.root();
        let bound = self.bind(sql, &parsed, root.catalog(), None)?;
        if bound.kind() != StatementKind::Read {
            return self.execute_prepared(&bound, params);
        }
        // Read where it was bound: the newest root can have another schema.
        check_count(&bound, params)?;
        let plan = bound.plan_for(root.catalog(), None)?;
        read(&View::current(&root), &plan, params)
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

    /// Runs a prepared statement of this open database. A write outside a
    /// transaction commits on success, which upgrades a 1.0 store to format 1.1.
    /// `params` gives one value for each `?`, as [`Session::prepare`] describes.
    pub fn execute_prepared(
        &mut self,
        prepared: &Prepared,
        params: &[Value],
    ) -> Result<Outcome, Error> {
        self.allowed()?;
        self.usable(Some(prepared.kind()))?;
        if prepared.open != self.database.open {
            let message = "the statement was prepared for another database";
            return self.fail(Err(Error::new(ErrorCode::InvalidArgument, message)));
        }
        self.fail(check_count(prepared, params))?;
        match prepared.kind() {
            StatementKind::Begin => {
                let plan = prepared.plan_for(self.database.store.root().catalog(), None)?;
                match *plan {
                    Plan::Begin(id) => self.begin(id),
                    Plan::BeginAt(revision) => self.begin_at(revision),
                    _ => Err(state("not a BEGIN")),
                }
                .map(Outcome::Begun)
            }
            StatementKind::Commit => {
                match self.open.as_ref().map(|open| (&open.state, open.failed())) {
                    Some((State::Write(transaction), _)) => {
                        let transaction = transaction.id();
                        let revision = self.commit()?;
                        Ok(Outcome::Committed {
                            transaction,
                            revision,
                        })
                    }
                    // Publishes nothing, so it answers as `ROLLBACK` does.
                    Some((State::Past(_), false)) => self.rollback().map(Outcome::RolledBack),
                    Some(_) => Err(aborted()),
                    None => Err(state("no transaction is open")),
                }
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
        self.usable(Some(StatementKind::Write))?;
        self.writable()?;
        if let Some(Open {
            state: State::Write(transaction),
            ..
        }) = &mut self.open
        {
            let scope = transaction.changed_catalog().then_some(scope);
            let result = transaction
                .make_room(&self.database.store)
                .and_then(|()| write(transaction, scope));
            return Ok(Outcome::Changed {
                rows: self.fail(result)?,
                committed: None,
            });
        }
        let mut transaction = self.begin_announced()?;
        transaction.make_room(&self.database.store)?;
        let rows = write(&mut transaction, None)?;
        self.autocommit(transaction, rows)
    }

    fn answer(&self, prepared: &Prepared, params: &[Value]) -> Result<Outcome, Error> {
        self.with_view(|view, scope| {
            let plan = prepared.plan_for(view.catalog, scope)?;
            read(view, &plan, params)
        })
    }

    /// Compares two expressions over what this session reads: its own draft, its
    /// old snapshot or the newest revision.
    pub fn compare(&mut self, request: &Comparison<'_>) -> Result<ComparisonResult, Error> {
        self.allowed()?;
        self.usable(Some(StatementKind::Read))?;
        let result = self.with_view(|view, _| crate::compare::compare(view, request));
        self.fail(result)
    }

    /// The rows of a query, batch by batch.
    pub fn read(&mut self, sql: &str, params: &[Value]) -> Result<Reader<'_>, Error> {
        self.allowed()?;
        crate::reader::open(self, sql, params)
    }

    /// Stores where a source was read up to with the next commit, which upgrades
    /// a 1.0 store to format 1.1.
    pub fn set_source(&mut self, name: &str, position: &[u8]) -> Result<(), Error> {
        self.allowed()?;
        self.usable(Some(StatementKind::Write))?;
        self.writable()?;
        crate::grant::set_source(self, name, position)
    }

    /// Adds rows from a source, each with one value for each named column, in
    /// the order of `columns`. A column that is not named takes its default, or
    /// null. Names are matched exactly as the catalog stores them, and at least
    /// one is needed.
    ///
    /// The load is whole or absent. Outside a transaction it commits on success,
    /// which upgrades a 1.0 store to format 1.1;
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
        self.allowed()?;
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
