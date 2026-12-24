//! The immutable committed state, the operations that change it, and the changes a
//! transaction stages on a copy.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
#[cfg(feature = "fault-injection")]
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Weak};

use boundsdb_catalog::{Catalog, Change, Index, Table, View};
use boundsdb_types::{
    DataType, Error, ErrorCode, ExprKind, FieldId, Revision, Row, RowId, ScanBounds, TableId,
    TransactionId, Value, limit_exceeded, limits,
};
use boundsdb_wal::{HistoryOp, MAX_BATCH, Op, RowBlock, Updates, ops};

use crate::replay::LogSource;
use crate::version::{
    self, Block, Changes, Ended, Map, Reading, Rows, Scan, Stored, TableData, Target, Version,
    value_of,
};
use crate::{HistoryLimits, grant, pin, retention, verify};

/// One committed revision, newest first.
pub(crate) struct Commit {
    pub revision: Revision,
    pub transaction: TransactionId,
    /// Microseconds from 1970-01-01; `None` for a revision of format 1.0.
    pub time: Option<u64>,
    pub maintenance: bool,
    pub previous: Option<Arc<Commit>>,
}

/// Freed one by one: a long history would otherwise recurse past the stack.
impl Drop for Commit {
    fn drop(&mut self) {
        let mut next = self.previous.take();
        while let Some(mut commit) = next.and_then(Arc::into_inner) {
            next = commit.previous.take();
        }
    }
}

/// One revision as `SHOW SNAPSHOTS` lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Committed {
    pub revision: Revision,
    pub transaction: TransactionId,
    pub time: Option<u64>,
    pub maintenance: bool,
    /// Whether a pin keeps it.
    pub pinned: bool,
}

/// The committed state at one revision.
#[derive(Clone, Default)]
pub struct Root {
    pub(crate) revision: Revision,
    /// A transaction is staging, or a frame is being applied, on top of `revision`.
    pub(crate) draft: bool,
    catalog: Arc<Catalog>,
    tables: BTreeMap<TableId, Arc<TableData>>,
    /// The held charge.
    pub(crate) bytes: u64,
    /// The highest held charge that applying the log has reached.
    #[cfg(feature = "fault-injection")]
    pub(crate) peak: u64,
    /// The highest held charge that the store accepts; `None` is `MAX_HELD_BYTES`.
    pub(crate) max_bytes: Option<u64>,
    /// The charge and the count of the changes that the catalog history holds.
    catalog_bytes: u64,
    catalog_changes: u64,
    pub(crate) limits: Arc<HistoryLimits>,
    pub(crate) commits: Option<Arc<Commit>>,
    pub(crate) log: Option<Arc<LogSource>>,
    /// Rows replayed by an open: dropped columns are left out, blocks are filled, and no
    /// lowered limit is compared.
    pub(crate) loading: bool,
    /// Holds the rows of this table alone, without keys, for a read of the log.
    pub(crate) only: Option<TableId>,
    /// Updated rows whose new keys wait until every old key of their table is removed.
    pending: Vec<(TableId, Arc<Updates>)>,
    /// Tables whose unique indexes changed.
    dirty: BTreeSet<TableId>,
    /// For each block of images of a draft, by its address: the rows that still use it
    /// and its charge.
    images: Images,
    /// The charges of blocks that no row uses any more, given back once the statement
    /// that replaced their last image is done: until then the draft before it holds them.
    released: Vec<(TableId, u64)>,
    pub(crate) grants: Arc<grant::Grants>,
    pub(crate) retention: Arc<retention::Policy>,
    pub(crate) pins: Arc<pin::HeldPins>,
    pub(crate) backup: Arc<verify::Recorded>,
    #[cfg(feature = "fault-injection")]
    rows_read: Arc<AtomicU64>,
    #[cfg(feature = "fault-injection")]
    rows_converted: Arc<AtomicU64>,
}

fn violation(table: &Table, columns: &[FieldId], constraint: u32, why: &str) -> Error {
    let names: Vec<&str> = columns
        .iter()
        .filter_map(|&field| table.column_by_id(field))
        .map(|column| column.name.as_str())
        .collect();
    let names = names.join(",");
    let message = format!("table {}: {why} on {names}", table.name);
    let error = Error::new(ErrorCode::ConstraintViolation, message)
        .with("table", &table.name)
        .with("columns", names);
    match constraint {
        0 => error,
        id => error.with("constraint", id),
    }
}

/// What values cost in memory, where a NULL is as large as any other.
fn charge<'a>(values: impl Iterator<Item = &'a Value>) -> u64 {
    let one = |value: &Value| match value.heap_bytes() as u64 {
        0 => 32,
        length => 64 + length,
    };
    values.map(one).sum()
}

fn heap(value: Option<&Value>) -> u64 {
    value.map_or(0, |value| value.heap_bytes() as u64)
}

/// What the catalog entry of a table costs.
fn table_charge(table: &Table) -> u64 {
    let columns = table.columns.iter().map(|column| column.name.len());
    let names = table.name.len() + columns.sum::<usize>();
    let key_columns: usize = table.keys.iter().map(|key| key.fields.len()).sum();
    let items = 1 + table.columns.len() + table.keys.len() + key_columns + table.checks.len();
    let mut bytes = (256 * items + names) as u64;
    for column in &table.columns {
        bytes += heap(column.default.as_ref()) + heap(column.missing.as_ref());
    }
    for check in &table.checks {
        check.expr.visit(&mut |node| {
            bytes += 128;
            if let ExprKind::Literal(value) = &node.kind {
                bytes += value.heap_bytes() as u64;
            }
        });
    }
    bytes
}

fn index_charge(index: &Index) -> u64 {
    (256 * (1 + index.fields.len()) + index.name.len()) as u64
}

fn view_charge(view: &View) -> u64 {
    (256 * (1 + view.fields.len()) + view.name.len() + view.text.len()) as u64
}

/// Refuses what would take the held charge above the limit.
fn within(used: u64, added: u64, max: u64) -> Result<(), Error> {
    if added > max.saturating_sub(used) {
        return Err(limit_exceeded("MAX_HELD_BYTES", max));
    }
    Ok(())
}

/// What the entry of one key costs; a key value with a NULL has none.
fn entry_charge(fields: &[FieldId], row: Row<'_>) -> u64 {
    let values = || fields.iter().filter_map(|&field| row.get(field));
    if values().any(Value::is_null) {
        0
    } else {
        64 + charge(values())
    }
}

/// Every key entry of one row.
fn entries(targets: &[Target], row: Row<'_>) -> u64 {
    targets.iter().map(|t| entry_charge(&t.fields, row)).sum()
}

/// The `Weak` keeps the address of a block from being given to a later one.
type Images = Map<usize, (Weak<Updates>, usize, u64)>;

/// Notes that a row no longer uses its image of this draft, and returns the charge of
/// the image's block when no row does.
fn release(images: &mut Images, ended: &Ended) -> u64 {
    let Some((rows, _)) = &ended.image else {
        return 0;
    };
    let block = Arc::as_ptr(rows) as usize;
    let Some((held, used, charge)) = version::get(images, &block).cloned() else {
        return 0;
    };
    if used > 1 {
        version::set(images, block, (held, used - 1, charge));
        return 0;
    }
    version::remove(images, &block);
    charge
}

/// A stored version with exactly the columns of its table, which keys are made of.
struct Full<'a> {
    fields: Cow<'a, [FieldId]>,
    values: Cow<'a, [Value]>,
}

impl<'a> Full<'a> {
    fn new(table: &Table, found: Stored<'a>) -> Full<'a> {
        if version::matches(table, found.fields(), found.types()) {
            return Full {
                fields: found.fields().into(),
                values: found.values().into(),
            };
        }
        let columns = table.columns.iter();
        Full {
            fields: table.columns.iter().map(|column| column.id).collect(),
            values: columns
                .map(|column| value_of(found.row(), column))
                .collect(),
        }
    }

    fn row(&self) -> Row<'_> {
        Row {
            fields: &self.fields,
            values: &self.values,
        }
    }
}

fn corrupt_row() -> Error {
    damaged("a row lacks a column of its table")
}

/// Refuses a row that its columns cannot hold, and returns its stored length.
fn stored_size(table: &Table, row: Row<'_>) -> Result<usize, Error> {
    let mut size = 0;
    for column in &table.columns {
        let value = row.get(column.id).ok_or_else(corrupt_row)?;
        if !value.fits(column.data_type) {
            let message = format!("column {} needs {}", column.name, column.data_type);
            return Err(Error::new(ErrorCode::TypeMismatch, message)
                .with("table", &table.name)
                .with("columns", &column.name));
        }
        if value.is_null() && !column.nullable {
            return Err(violation(table, &[column.id], 0, "NULL is not allowed"));
        }
        let length = value.encoded_len();
        if matches!(column.data_type, DataType::Text | DataType::Bytes)
            && length > limits::MAX_VALUE_BYTES + 5
        {
            return Err(limit_exceeded("MAX_VALUE_BYTES", limits::MAX_VALUE_BYTES));
        }
        size += length;
    }
    if size > limits::MAX_ROW_BYTES {
        return Err(limit_exceeded("MAX_ROW_BYTES", limits::MAX_ROW_BYTES));
    }
    Ok(size)
}

/// Enters the keys of one row, or says which one repeats.
fn enter(table: &Table, targets: &mut [Target], id: u64, row: Row<'_>) -> Result<(), Error> {
    for target in targets {
        let tuple = target.fields.iter().map(|&field| row.get(field).cloned());
        let tuple: Option<Vec<Value>> = tuple.collect();
        let tuple = tuple.ok_or_else(|| damaged("a row lacks a column of a key"))?;
        // Nulls are distinct from each other.
        if tuple.iter().any(Value::is_null) {
            continue;
        }
        if !version::insert(&mut target.keys, tuple.into(), id, version::priority()) {
            let why = "a key value repeats";
            return Err(violation(table, &target.fields, target.id, why));
        }
    }
    Ok(())
}

fn leave(targets: &mut [Target], id: u64, row: Row<'_>) {
    for target in targets {
        let tuple = target.fields.iter().map(|&field| row.get(field).cloned());
        if let Some(tuple) = tuple.collect::<Option<Vec<Value>>>()
            && !tuple.iter().any(Value::is_null)
        {
            let tuple = tuple.into();
            // A key of this row that waits in `pending` can be another row's until `flush`.
            if version::get(&target.keys, &tuple) == Some(&id) {
                version::remove(&mut target.keys, &tuple);
            }
        }
    }
}

/// Takes one new row into the keys if it holds, and returns its stored length and charge.
/// The row that `begins` a block pays for the block too.
fn admit(
    table: &Table,
    targets: &mut [Target],
    (id, row, begins): (u64, Row<'_>, bool),
    check: &mut dyn FnMut(Row<'_>) -> Result<(), Error>,
    used: u64,
    max: u64,
) -> Result<(usize, u64), Error> {
    let size = stored_size(table, row)?;
    // Before any copy of the row is made.
    let block = u64::from(begins) * (320 + 16 * row.fields.len() as u64);
    let held = block + charge(row.values.iter()) + entries(targets, row);
    within(used, held, max)?;
    check(row)?;
    enter(table, targets, id, row)?;
    Ok((size, held))
}

fn unknown(table: TableId) -> Error {
    let message = format!("no table has the ID {table}");
    Error::new(ErrorCode::UnknownTable, message)
}

fn damaged(why: &str) -> Error {
    Error::new(ErrorCode::Corrupt, why)
}

fn gone(id: RowId) -> Error {
    damaged(&format!("row {id} is not there to change"))
}

/// Where applied rows come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    /// A frame of format 1.0: new rows take the next row IDs.
    Log,
    /// A frame of format 1.1, which holds net changes: a row ID can be left out.
    Net,
}

impl Root {
    /// An empty state that an open fills, refused above `max_bytes`.
    pub(crate) fn loader(max_bytes: u64) -> Root {
        Root {
            max_bytes: Some(max_bytes),
            loading: true,
            ..Root::default()
        }
    }

    /// An empty state that a read of the log fills with one table.
    pub(crate) fn reader(table: TableId) -> Root {
        Root {
            only: Some(table),
            max_bytes: Some(u64::MAX),
            ..Root::default()
        }
    }

    /// The load is over: the limits of new writes apply.
    pub(crate) fn loaded(&mut self) {
        self.loading = false;
        self.max_bytes = None;
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }

    /// The revision to read at for what this root holds: the staged changes of a
    /// transaction stand one above the revision that it pinned.
    pub fn head(&self) -> Revision {
        Revision(self.revision.0 + u64::from(self.draft))
    }

    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// The held charge: the catalog and the rows that are in memory.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    fn max_bytes(&self) -> u64 {
        self.max_bytes.unwrap_or(limits::MAX_HELD_BYTES)
    }

    /// The highest held charge between two operations of the log that the open applied.
    #[cfg(feature = "fault-injection")]
    pub fn peak_bytes(&self) -> u64 {
        self.peak
    }

    pub fn row_count(&self, table: TableId) -> u64 {
        self.tables.get(&table).map_or(0, |data| data.rows)
    }

    /// The current rows of a table.
    #[cfg(test)]
    pub(crate) fn live(&self, table: TableId) -> impl Iterator<Item = Row<'_>> {
        let data = self.tables.get(&table).into_iter();
        data.flat_map(|data| data.visible(self.head()))
            .map(|(_, row)| row.row())
    }

    #[cfg(test)]
    pub(crate) fn blocks(&self, table: TableId) -> Vec<Arc<RowBlock>> {
        let blocks = self.tables.get(&table).map(|data| data.blocks.iter());
        let blocks = blocks.into_iter().flatten();
        blocks.map(|block| block.rows.clone()).collect()
    }

    pub(crate) fn data(&self, table: TableId) -> Option<&Arc<TableData>> {
        self.tables.get(&table)
    }

    pub(crate) fn next_row_id(&self, table: TableId) -> u64 {
        self.tables.get(&table).map_or(1, |data| data.next_row_id)
    }

    fn reading(&self, table: TableId) -> Reading<'_> {
        Reading {
            data: self.tables.get(&table),
            catalog: &self.catalog,
            log: self.log.as_ref(),
            head: self.head(),
            base: self.revision,
            #[cfg(feature = "fault-injection")]
            rows_read: &self.rows_read,
            #[cfg(feature = "fault-injection")]
            rows_converted: &self.rows_converted,
        }
    }

    /// The current versions of these rows; each row group is read once.
    pub fn rows(&self, table: TableId, ids: &[RowId]) -> Rows {
        self.reading(table).rows(ids)
    }

    /// What the commits after `from`, up to `to`, changed in the table.
    pub fn changes_between(&self, table: TableId, from: Revision, to: Revision) -> Changes {
        self.reading(table).changes(table, from, to)
    }

    /// The rows of the table at `revision`, in row order, with `fields` where that
    /// revision has them.
    pub fn scan(
        &self,
        table: TableId,
        revision: Revision,
        fields: &[FieldId],
        _bounds: &ScanBounds,
    ) -> Scan {
        self.reading(table).scan(table, revision, fields)
    }

    /// The row at `revision` whose `fields` hold `values`.
    pub fn lookup(
        &self,
        table: TableId,
        fields: &[FieldId],
        values: &[Value],
        revision: Revision,
    ) -> Result<Option<Version>, Error> {
        self.reading(table).lookup(table, fields, values, revision)
    }

    /// The committed revisions, newest first.
    pub fn commits(&self) -> impl Iterator<Item = Committed> + '_ {
        let mut next = self.commits.as_deref();
        std::iter::from_fn(move || {
            let commit = next?;
            next = commit.previous.as_deref();
            Some(Committed {
                revision: commit.revision,
                transaction: commit.transaction,
                time: commit.time,
                maintenance: commit.maintenance,
                pinned: pin::pinned(self, commit.revision),
            })
        })
    }

    /// The newest revision that a session committed.
    pub(crate) fn last_transaction(&self) -> Revision {
        let found = self.commits().find(|commit| !commit.maintenance);
        found.map_or(Revision(0), |commit| commit.revision)
    }

    /// The commit time of the newest revision that has one.
    pub(crate) fn last_time(&self) -> u64 {
        self.commits().find_map(|commit| commit.time).unwrap_or(0)
    }

    /// Records the applied frame as the newest revision.
    pub(crate) fn seal(
        &mut self,
        revision: Revision,
        transaction: TransactionId,
        time: Option<u64>,
        maintenance: bool,
    ) {
        let previous = self.commits.take();
        self.commits = Some(Arc::new(Commit {
            revision,
            transaction,
            time,
            maintenance,
            previous,
        }));
        self.revision = revision;
        self.draft = false;
        // A committed image is never replaced, only ended.
        self.images = None;
    }

    /// How many rows have been read from this database.
    #[cfg(feature = "fault-injection")]
    pub fn rows_read(&self) -> u64 {
        self.rows_read.load(Relaxed)
    }

    /// How many rows reads of this database have rebuilt with other columns.
    #[cfg(feature = "fault-injection")]
    pub fn rows_converted(&self) -> u64 {
        self.rows_converted.load(Relaxed)
    }

    pub(crate) fn set_counters(&mut self, next_object_id: u32, version: u64) {
        Arc::make_mut(&mut self.catalog).set_counters(next_object_id, version);
    }

    /// What a change frees and adds in the held charge.
    fn change_charge(&self, change: &Change) -> (u64, u64) {
        let table = |id: &TableId| self.catalog.table(*id);
        let column = |id, field: &FieldId| table(id)?.column_by_id(*field);
        let index = |id: u32| self.catalog.indexes().find(|index| index.id == id);
        match change {
            Change::CreateTable { table, .. } => (0, table_charge(table)),
            Change::DropTable(id) => {
                let mut entry = table(id).map_or(0, |table| table_charge(table));
                let indexes = self.catalog.indexes().filter(|index| index.table == *id);
                entry += indexes.map(|index| index_charge(index)).sum::<u64>();
                (entry + self.tables.get(id).map_or(0, |data| data.bytes), 0)
            }
            Change::RenameTable(id, name) => {
                let old = table(id).map_or(0, |table| table.name.len());
                (old as u64, name.len() as u64)
            }
            Change::RenameColumn(id, field, name) => {
                let old = column(id, field).map_or(0, |column| column.name.len());
                (old as u64, name.len() as u64)
            }
            // The rows keep the values of a dropped column, so only its entry goes.
            Change::DropColumn(id, field) => {
                let entry = column(id, field).map_or(0, |column| {
                    let values = heap(column.default.as_ref()) + heap(column.missing.as_ref());
                    256 + column.name.len() as u64 + values
                });
                (entry, 0)
            }
            Change::AddColumn { column, .. } => {
                let values = heap(column.default.as_ref()) + heap(column.missing.as_ref());
                (0, 256 + column.name.len() as u64 + values)
            }
            Change::ColumnState {
                table: id,
                field,
                default,
                missing,
                ..
            } => {
                let old = column(id, field).map_or(0, |column| {
                    heap(column.default.as_ref()) + heap(column.missing.as_ref())
                });
                (old, heap(default.as_ref()) + heap(missing.as_ref()))
            }
            Change::CreateIndex(created) => (0, index_charge(created)),
            Change::DropIndex(id) => (index(*id).map_or(0, |i| index_charge(i)), 0),
            Change::CreateView(created) => (0, view_charge(created)),
            Change::DropView(id) => {
                let found = self.catalog.views().find(|view| view.id == *id);
                (found.map_or(0, |view| view_charge(view)), 0)
            }
        }
    }

    pub(crate) fn apply_change(&mut self, change: &Change) -> Result<(), Error> {
        // What the change frees and adds, charged before it is applied.
        let (freed, added) = self.change_charge(change);
        let catalog_bytes = self.catalog_bytes + added.max(256);
        // A log read holds one table and must not refuse what the store accepted.
        if self.only.is_none() {
            within(self.bytes, added.saturating_sub(freed), self.max_bytes())?;
        }
        if !self.loading && self.only.is_none() {
            let bytes = self.limits.max_catalog_bytes;
            if catalog_bytes > bytes {
                return Err(limit_exceeded("MAX_CATALOG_BYTES", bytes));
            }
            let changes = self.limits.max_catalog_changes;
            if self.catalog_changes >= changes {
                return Err(limit_exceeded("MAX_CATALOG_CHANGES", changes));
            }
            if let Change::CreateIndex(index) = change {
                let held = self.catalog.indexes().filter(|i| i.table == index.table);
                if held.count() >= self.limits.max_indexes {
                    return Err(limit_exceeded("MAX_INDEXES", self.limits.max_indexes));
                }
            }
            if let Change::CreateView(_) = change
                && self.catalog.views().count() >= self.limits.max_views
            {
                return Err(limit_exceeded("MAX_VIEWS", self.limits.max_views));
            }
        }
        // The table as it was, when what its rows read as in a column changes: the type,
        // or the missing value of the rows that lack the column.
        let reread = match change {
            Change::ColumnState {
                table,
                field,
                data_type,
                missing,
                ..
            } => self.catalog.table(*table).filter(|table| {
                let column = table.column_by_id(*field);
                column.is_some_and(|c| c.data_type != *data_type || c.missing != *missing)
            }),
            _ => None,
        };
        let reread = reread.cloned();
        let mut catalog = Arc::clone(&self.catalog);
        let changed = Arc::make_mut(&mut catalog);
        changed.apply(change)?;
        changed.record(self.head(), change.clone());
        self.catalog = catalog;
        self.catalog_bytes = catalog_bytes;
        self.catalog_changes += 1;
        // What an applied change frees is part of the total.
        self.bytes = (self.bytes + added).saturating_sub(freed);
        match change {
            Change::CreateTable { table, next_row_id } => {
                let targets = table.keys.iter().map(|key| Target {
                    id: key.id.0,
                    fields: key.fields.clone(),
                    keys: None,
                });
                let data = TableData {
                    next_row_id: *next_row_id,
                    targets: targets.collect(),
                    ..TableData::default()
                };
                self.tables.insert(table.id, Arc::new(data));
            }
            Change::DropTable(id) => {
                self.tables.remove(id);
                self.dirty.remove(id);
            }
            Change::DropColumn(table, field) if self.loading => self.strip(*table, *field),
            // A key equals only one of its own type and holds what its row read as;
            // `finish` builds the maps again from the rows as they now read.
            Change::ColumnState { field, .. } => {
                if let Some(old) = reread
                    && self.unkey(&old, |target| target.fields.contains(field))
                {
                    self.dirty.insert(old.id);
                }
            }
            Change::CreateIndex(index) if index.unique => {
                self.dirty.insert(index.table);
            }
            // At once: it binds no later row, and its columns can be dropped next.
            Change::DropIndex(id) => {
                let mut tables = self.tables.iter();
                let holding = tables.find(|(_, data)| data.targets.iter().any(|t| t.id == *id));
                let table = holding.and_then(|(&table, _)| self.catalog.table(table));
                if let Some(table) = table.cloned() {
                    self.unkey(&table, |target| target.id == *id);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Removes the key maps of `table` that `stale` picks and gives back their entries,
    /// with the columns that `table` has. Returns whether there was one.
    fn unkey(&mut self, table: &Table, stale: impl Fn(&Target) -> bool) -> bool {
        let head = self.head();
        let Some(data) = self.tables.get_mut(&table.id) else {
            return false;
        };
        if !data.targets.iter().any(&stale) {
            return false;
        }
        let data = Arc::make_mut(data);
        let targets = std::mem::take(&mut data.targets).into_iter();
        let (stale, kept): (Vec<_>, Vec<_>) = targets.partition(stale);
        data.targets = kept;
        let rows = data.visible(head);
        let freed = rows
            .map(|(_, row)| entries(&stale, Full::new(table, row).row()))
            .sum::<u64>();
        data.bytes = data.bytes.saturating_sub(freed);
        self.bytes = self.bytes.saturating_sub(freed);
        true
    }

    /// Leaves a dropped column out of the rows of a load; a read of an older revision
    /// takes them from the log.
    fn strip(&mut self, table: TableId, field: FieldId) {
        let Some(data) = self.tables.get_mut(&table) else {
            return;
        };
        let data = Arc::make_mut(data);
        let mut freed = 0;
        for block in &mut data.blocks {
            let Ok(at) = block.rows.fields.binary_search(&field) else {
                continue;
            };
            let block = Arc::make_mut(block);
            let width = block.rows.fields.len();
            let rows = Arc::make_mut(&mut block.rows);
            let dropped = rows.values.iter().skip(at).step_by(width);
            freed += 16 + charge(dropped.clone());
            block.encoded -= dropped.map(Value::encoded_len).sum::<usize>();
            rows.fields.remove(at);
            rows.types.remove(at);
            let mut place = 0;
            rows.values.retain(|_| {
                place += 1;
                (place - 1) % width != at
            });
            rows.values.shrink_to_fit();
        }
        // The images of one update share their rows, so each operation is rewritten once.
        let mut stripped: HashMap<*const Updates, Arc<Updates>> = HashMap::new();
        let mut ids = Vec::new();
        let holds = |ended: &Ended| {
            let image = ended.image.as_ref();
            image.is_some_and(|(rows, _)| rows.fields.binary_search(&field).is_ok())
        };
        version::walk(&data.changed, &mut |&id, head| {
            let mut older = std::iter::successors(Some(head), |ended| ended.previous.as_ref());
            if older.any(|ended| holds(ended)) {
                ids.push((id, head.clone()));
            }
        });
        for (id, head) in ids {
            let mut chain = Vec::new();
            let mut next = Some(&head);
            while let Some(ended) = next {
                chain.push((ended.at, ended.image.clone()));
                next = ended.previous.as_ref();
            }
            let mut rebuilt: Option<Arc<Ended>> = None;
            for (at_revision, image) in chain.into_iter().rev() {
                let image = image.map(|(rows, row)| {
                    let Ok(at) = rows.fields.binary_search(&field) else {
                        return (rows, row);
                    };
                    let key = Arc::as_ptr(&rows);
                    if let Some(new) = stripped.get(&key) {
                        return (new.clone(), row);
                    }
                    let width = rows.fields.len();
                    let mut new = Updates::clone(&rows);
                    let dropped = new.values.iter().skip(at).step_by(width);
                    let gone = 16 + charge(dropped);
                    freed += gone;
                    new.fields.remove(at);
                    new.types.remove(at);
                    let mut place = 0;
                    new.values.retain(|_| {
                        place += 1;
                        (place - 1) % width != at
                    });
                    new.values.shrink_to_fit();
                    let new = Arc::new(new);
                    // What a draft still has to give back for this block goes with it.
                    if let Some(&(_, used, held)) = version::get(&self.images, &(key as usize)) {
                        version::remove(&mut self.images, &(key as usize));
                        let moved = (Arc::downgrade(&new), used, held - gone);
                        version::set(&mut self.images, Arc::as_ptr(&new) as usize, moved);
                    }
                    stripped.insert(key, new.clone());
                    (new, row)
                });
                rebuilt = Some(Arc::new(Ended {
                    at: at_revision,
                    image,
                    previous: rebuilt,
                }));
            }
            if let Some(head) = rebuilt {
                version::set(&mut data.changed, id, head);
            }
        }
        data.bytes = data.bytes.saturating_sub(freed);
        self.bytes = self.bytes.saturating_sub(freed);
    }

    /// Adds the rows of a stored operation, which keys and types must hold for.
    /// A refusal leaves the root unfit for use.
    pub(crate) fn apply_insert(
        &mut self,
        id: TableId,
        block: Arc<RowBlock>,
        source: Source,
    ) -> Result<(), Error> {
        if self.only.is_some_and(|only| only != id) {
            return Ok(());
        }
        self.flush(id)?;
        let table = self.catalog.table(id).ok_or_else(|| unknown(id))?.clone();
        let max = self.max_bytes();
        let created = self.head();
        let (loading, only) = (self.loading, self.only.is_some());
        let data = self.tables.get_mut(&id).ok_or_else(|| unknown(id))?;
        let data = Arc::make_mut(data);
        if !version::matches(&table, &block.fields, &block.types) {
            return Err(damaged("row fields are not the columns of the table"));
        }
        let count = block.len() as u64;
        let first = block.first_row_id;
        let end = first
            .checked_add(count)
            .ok_or_else(|| damaged("a row ID is out of range"))?;
        let in_order = match source {
            Source::Log => first == data.next_row_id,
            Source::Net => first >= data.next_row_id && first > 0,
        };
        if !in_order {
            return Err(damaged("row IDs are out of order"));
        }
        let encoded: usize = block.values.iter().map(Value::encoded_len).sum();
        let merges = loading
            && data.blocks.last().is_some_and(|last| {
                last.first() + last.len() as u64 == first
                    && last.len() + block.len() <= MAX_BATCH
                    && last.encoded + encoded <= limits::MAX_TRANSACTION_BYTES
                    && (&last.rows.fields, &last.rows.types) == (&block.fields, &block.types)
            });
        let mut bytes = 0;
        for (at, values) in block.values.chunks_exact(block.fields.len()).enumerate() {
            let row = Row {
                fields: &block.fields,
                values,
            };
            let used = self.bytes + bytes;
            let targets: &mut [Target] = if only { &mut [] } else { &mut data.targets };
            let row = (first + at as u64, row, at == 0 && !merges);
            let used = if only { 0 } else { used };
            bytes += admit(&table, targets, row, &mut |_| Ok(()), used, max)?.1;
        }
        data.next_row_id = end;
        data.last_row_id = end - 1;
        data.rows += count;
        data.bytes += bytes;
        match data.blocks.last_mut() {
            Some(last) if merges => {
                let last = Arc::make_mut(last);
                let held = last.len() as u32;
                if last.created.last().is_none_or(|&(_, by)| by != created) {
                    last.created.push((held, created));
                }
                last.count += block.len();
                last.encoded += encoded;
                let rows = Arc::make_mut(&mut last.rows);
                rows.values.reserve_exact(block.values.len());
                rows.values.extend_from_slice(&block.values);
            }
            _ => data.blocks.push(Arc::new(Block {
                count: block.len(),
                rows: block,
                created: vec![(0, created)],
                encoded,
            })),
        }
        self.bytes += bytes;
        Ok(())
    }

    /// Ends the current version of each row and begins the new image. The new keys wait
    /// for `flush`, so that keys can move from row to row.
    pub(crate) fn apply_update(
        &mut self,
        id: TableId,
        rows: Arc<Updates>,
        check: &mut dyn FnMut(Row<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.only.is_some_and(|only| only != id) {
            return Ok(());
        }
        let table = self.catalog.table(id).ok_or_else(|| unknown(id))?.clone();
        if !version::matches(&table, &rows.fields, &rows.types) {
            return Err(damaged("row fields are not the columns of the table"));
        }
        let max = self.max_bytes();
        let head = self.head();
        let only = self.only.is_some();
        let mut held = self.bytes;
        let data = self.tables.get_mut(&id).ok_or_else(|| unknown(id))?;
        let data = Arc::make_mut(data);
        // Apart, because the old version is borrowed from the data. A refusal drops the root.
        let mut targets = std::mem::take(&mut data.targets);
        let mut block = 320 + 16 * rows.fields.len() as u64;
        let (mut own, mut freed) = (0, 0);
        for (at, (&row_id, values)) in rows
            .ids
            .iter()
            .zip(rows.values.chunks_exact(rows.fields.len()))
            .enumerate()
        {
            let row = Row {
                fields: &rows.fields,
                values,
            };
            stored_size(&table, row).map_err(|mut error| {
                error.row = Some(at as u64 + 1);
                error
            })?;
            check(row).map_err(|mut error| {
                error.row = Some(at as u64 + 1);
                error
            })?;
            let old = data.at(row_id.0, head).ok_or_else(|| gone(row_id))?;
            let old = Full::new(&table, old);
            let old_keys = entries(&targets, old.row());
            let mut previous = version::get(&data.changed, &row_id.0).cloned();
            // A second change of one commit replaces the first.
            if let Some(last) = previous.clone().filter(|last| last.at == head) {
                previous = last.previous.clone();
                freed += release(&mut self.images, &last);
            }
            let image = block + 64 + charge(values.iter());
            let added = image + entries(&targets, row);
            if !only {
                within(held.saturating_sub(old_keys), added, max)?;
                leave(&mut targets, row_id.0, old.row());
            }
            (block, own) = (0, own + image);
            held = (held + added).saturating_sub(old_keys);
            data.bytes = (data.bytes + added).saturating_sub(old_keys);
            let ended = Arc::new(Ended {
                at: head,
                image: Some((rows.clone(), at as u32)),
                previous,
            });
            version::set(&mut data.changed, row_id.0, ended);
        }
        data.targets = targets;
        self.bytes = held;
        if !only {
            let block = Arc::as_ptr(&rows) as usize;
            let used = (Arc::downgrade(&rows), rows.ids.len(), own);
            version::set(&mut self.images, block, used);
            self.released.push((id, freed));
            self.pending.push((id, rows));
        }
        Ok(())
    }

    /// Ends the current version of each row.
    pub(crate) fn apply_delete(&mut self, id: TableId, ids: &[RowId]) -> Result<(), Error> {
        if self.only.is_some_and(|only| only != id) {
            return Ok(());
        }
        let max = self.max_bytes();
        let head = self.head();
        let only = self.only.is_some();
        let table = self.catalog.table(id).ok_or_else(|| unknown(id))?.clone();
        let data = self.tables.get_mut(&id).ok_or_else(|| unknown(id))?;
        let data = Arc::make_mut(data);
        let mut targets = std::mem::take(&mut data.targets);
        let mut freed = 0;
        for &row_id in ids {
            let old = data.at(row_id.0, head).ok_or_else(|| gone(row_id))?;
            let old = Full::new(&table, old);
            let old_keys = entries(&targets, old.row());
            if !only {
                within(self.bytes.saturating_sub(old_keys), 64, max)?;
                leave(&mut targets, row_id.0, old.row());
            }
            let mut previous = version::get(&data.changed, &row_id.0).cloned();
            // No revision sees an image that this draft made and now removes.
            let drafted = |last: &Arc<Ended>| last.at == head && last.image.is_some();
            if let Some(last) = previous.clone().filter(drafted) {
                previous = last.previous.clone();
                freed += release(&mut self.images, &last);
            }
            self.bytes = (self.bytes + 64).saturating_sub(old_keys);
            data.bytes = (data.bytes + 64).saturating_sub(old_keys);
            data.rows -= 1;
            let ended = Arc::new(Ended {
                at: head,
                image: None,
                previous,
            });
            version::set(&mut data.changed, row_id.0, ended);
        }
        data.targets = targets;
        self.released.push((id, freed));
        Ok(())
    }

    /// Enters the new keys of the updated rows of a table.
    fn flush(&mut self, id: TableId) -> Result<(), Error> {
        if !self.pending.iter().any(|(table, _)| *table == id) {
            return Ok(());
        }
        let table = self.catalog.table(id).ok_or_else(|| unknown(id))?.clone();
        let head = self.head();
        let data = self.tables.get_mut(&id).ok_or_else(|| unknown(id))?;
        let data = Arc::make_mut(data);
        let mut at = 0;
        while at < self.pending.len() {
            if self.pending[at].0 != id {
                at += 1;
                continue;
            }
            let (_, rows) = self.pending.remove(at);
            for &row_id in &rows.ids {
                let row = data.at(row_id.0, head).ok_or_else(|| gone(row_id))?;
                let values = row.values().to_vec();
                let fields = row.fields().to_vec();
                let row = Row {
                    fields: &fields,
                    values: &values,
                };
                enter(&table, &mut data.targets, row_id.0, row)?;
            }
        }
        Ok(())
    }

    /// Ends the operations of one frame or statement: every key is entered, and the keys of
    /// new unique indexes are built over the rows as they now are.
    pub(crate) fn finish(&mut self) -> Result<(), Error> {
        while let Some(&(table, _)) = self.pending.first() {
            self.flush(table)?;
        }
        for (id, freed) in std::mem::take(&mut self.released) {
            // A table that is gone took all its charges with it.
            if freed > 0
                && let Some(data) = self.tables.get_mut(&id)
            {
                Arc::make_mut(data).bytes -= freed;
                self.bytes -= freed;
            }
        }
        for id in std::mem::take(&mut self.dirty) {
            if self.only.is_some() {
                continue;
            }
            let table = self.catalog.table(id).ok_or_else(|| unknown(id))?.clone();
            let targets: Vec<(u32, Vec<FieldId>)> = self
                .catalog
                .unique_targets(&table)
                .map(|(target, fields)| (target, fields.to_vec()))
                .collect();
            let head = self.head();
            let max = self.max_bytes();
            let data = self.tables.get_mut(&id).ok_or_else(|| unknown(id))?;
            let data = Arc::make_mut(data);
            let mut old = std::mem::take(&mut data.targets);
            for (target, fields) in targets {
                if let Some(at) = old.iter().position(|t| t.id == target) {
                    data.targets.push(old.swap_remove(at));
                    continue;
                }
                let rows = data.visible(head);
                let added = rows
                    .map(|(_, row)| entry_charge(&fields, Full::new(&table, row).row()))
                    .sum::<u64>();
                within(self.bytes, added, max)?;
                let mut built = [Target {
                    id: target,
                    fields,
                    keys: None,
                }];
                for (row_id, row) in data.visible(head) {
                    let row = Full::new(&table, row);
                    enter(&table, &mut built, row_id, row.row())?;
                }
                data.targets.extend(built);
                data.bytes += added;
                self.bytes += added;
            }
            debug_assert!(old.is_empty(), "a dropped index left its key map");
        }
        Ok(())
    }

    pub(crate) fn apply_history(&mut self, op: &HistoryOp) -> Result<(), Error> {
        match op {
            HistoryOp::SetSource { .. }
            | HistoryOp::RegisterGrant { .. }
            | HistoryOp::FenceGrants(_) => grant::apply(self, op),
            HistoryOp::SetRetention { .. }
            | HistoryOp::RetentionPreview { .. }
            | HistoryOp::Compacted { .. } => retention::apply(self, op),
            HistoryOp::OpenPin { .. } | HistoryOp::ClosePin { .. } => pin::apply(self, op),
            HistoryOp::BackupCompleted { .. } => verify::apply(self, op),
            HistoryOp::CatalogAt { .. } | HistoryOp::State(_) | HistoryOp::FileRef(_) => {
                Err(damaged("a checkpoint operation is in the log"))
            }
        }
    }
}

/// The changes of one transaction, applied to a copy of the root it pinned.
pub struct Staged {
    base: Root,
    root: Root,
    /// The catalog changes, in statement order.
    ops: Vec<Op>,
    /// The rows of the base that were updated or deleted.
    touched: BTreeMap<TableId, BTreeSet<u64>>,
    /// The source positions, after the rows in the frame.
    sources: Vec<(String, Vec<u8>)>,
    /// The frame body so far, at least.
    body: usize,
}

fn body_limit(body: usize) -> Result<(), Error> {
    if body > limits::MAX_TRANSACTION_BYTES {
        return Err(limit_exceeded(
            "MAX_TRANSACTION_BYTES",
            limits::MAX_TRANSACTION_BYTES,
        ));
    }
    Ok(())
}

fn op_limit(count: usize) -> Result<(), Error> {
    if count > limits::MAX_OPS {
        return Err(limit_exceeded("MAX_OPS", limits::MAX_OPS));
    }
    Ok(())
}

/// The operation `CreateTable` has no place for a default or a missing value: one
/// `ColumnState` follows for each column that has one, as in a manifest.
fn plain(change: Change) -> Vec<Change> {
    let Change::CreateTable {
        mut table,
        next_row_id,
    } = change
    else {
        return vec![change];
    };
    let id = table.id;
    let mut states = Vec::new();
    for column in &mut table.columns {
        let default = column.default.take().filter(|value| !value.is_null());
        let missing = column.missing.take().filter(|value| !value.is_null());
        if default.is_some() || missing.is_some() {
            states.push(Change::ColumnState {
                table: id,
                field: column.id,
                data_type: column.data_type,
                nullable: column.nullable,
                default,
                missing,
            });
        }
    }
    let mut changes = vec![Change::CreateTable { table, next_row_id }];
    changes.extend(states);
    changes
}

impl Staged {
    pub fn new(base: &Root) -> Staged {
        let mut root = base.clone();
        root.draft = true;
        Staged {
            base: base.clone(),
            root,
            ops: Vec::new(),
            touched: BTreeMap::new(),
            sources: Vec::new(),
            body: 0,
        }
    }

    /// The pinned revision.
    pub fn base(&self) -> Revision {
        self.base.revision
    }

    /// The pinned state with the staged changes; read it at `Root::head`.
    pub fn root(&self) -> &Root {
        &self.root
    }

    fn first_new(&self, table: TableId) -> usize {
        self.base
            .tables
            .get(&table)
            .map_or(0, |data| data.blocks.len())
    }

    /// How many operations the frame has, at least.
    fn count(&self) -> usize {
        let blocks = self.root.tables.iter();
        let blocks = blocks.map(|(&id, data)| data.blocks.len().saturating_sub(self.first_new(id)));
        self.ops.len() + blocks.sum::<usize>() + 2 * self.touched.len()
    }

    pub fn is_empty(&self) -> bool {
        self.count() == 0 && self.sources.is_empty()
    }

    /// Stages a catalog change, or nothing.
    pub fn change(&mut self, change: Change) -> Result<(), Error> {
        let changes: Vec<Op> = plain(change).into_iter().map(Op::Change).collect();
        op_limit(self.count() + changes.len())?;
        let length = changes.iter().map(ops::encoded_len).sum::<usize>();
        body_limit(self.body + length)?;
        let mut root = self.root.clone();
        for op in &changes {
            if let Op::Change(change) = op {
                root.apply_change(change)?;
            }
        }
        root.finish()?;
        if let Some(Op::Change(Change::DropTable(id))) = changes.first() {
            self.touched.remove(id);
        }
        self.root = root;
        self.body += length;
        self.ops.extend(changes);
        Ok(())
    }

    /// Stages the rows of one statement or load, or none of them, and returns
    /// their count. Each row holds one assigned value for every column, in
    /// column order. An error carries the number of the offending row.
    pub fn insert(
        &mut self,
        id: TableId,
        rows: &mut dyn Iterator<Item = Result<Vec<Value>, Error>>,
        check: &mut dyn FnMut(Row<'_>) -> Result<(), Error>,
    ) -> Result<u64, Error> {
        let table = self.root.catalog.table(id);
        let table = table.ok_or_else(|| unknown(id))?.clone();
        let old = self.root.tables.get(&id).ok_or_else(|| unknown(id))?;
        // The counters and keys are worked on apart, so that a refusal leaves
        // the table alone and no statement copies the block list to try.
        let (mut targets, first_row_id) = (old.targets.clone(), old.next_row_id);
        let fields: Vec<FieldId> = table.columns.iter().map(|c| c.id).collect();
        let types: Vec<DataType> = table.columns.iter().map(|c| c.data_type).collect();
        let empty = |first_row_id| RowBlock {
            first_row_id,
            fields: fields.clone(),
            types: types.clone(),
            values: Vec::new(),
        };
        let created = self.root.head();
        // Without spare capacity, which the charge does not count.
        let finished = |mut block: RowBlock| {
            block.values.shrink_to_fit();
            let encoded = block.values.iter().map(Value::encoded_len).sum();
            Arc::new(Block {
                count: block.len(),
                rows: Arc::new(block),
                created: vec![(0, created)],
                encoded,
            })
        };
        let count_before = self.count();
        let mut blocks = Vec::new();
        let mut block = empty(first_row_id);
        let (mut body, mut bytes, mut count) = (self.body, 0, 0);
        for values in rows {
            let number = count + 1;
            let at_row = |mut error: Error| {
                error.row = Some(number);
                error
            };
            let values = values.map_err(at_row)?;
            if values.len() != fields.len() {
                let message = "a row does not have one value for each column";
                return Err(at_row(Error::new(ErrorCode::InvalidArgument, message)));
            }
            if block.values.is_empty() {
                op_limit(count_before + blocks.len() + 1).map_err(at_row)?;
                body += 5 + RowBlock::header_len(fields.len());
            }
            let row = Row {
                fields: &fields,
                values: &values,
            };
            let used = self.root.bytes + bytes;
            let max = self.root.max_bytes();
            let row = (first_row_id + count, row, block.values.is_empty());
            let (size, held) =
                admit(&table, &mut targets, row, check, used, max).map_err(at_row)?;
            bytes += held;
            body += size;
            body_limit(body).map_err(at_row)?;
            block.values.extend(values);
            count = number;
            if block.len() == MAX_BATCH {
                let next = block.first_row_id + MAX_BATCH as u64;
                blocks.push(finished(std::mem::replace(&mut block, empty(next))));
            }
        }
        if !block.values.is_empty() {
            blocks.push(finished(block));
        }
        // The first statement copies what the pinned root shares; a later one
        // extends the list of the staged root in place.
        let data = self.root.tables.get_mut(&id).ok_or_else(|| unknown(id))?;
        let data = Arc::make_mut(data);
        data.blocks.extend(blocks);
        data.targets = targets;
        data.rows += count;
        data.next_row_id += count;
        data.last_row_id = data.next_row_id - 1;
        data.bytes += bytes;
        self.root.bytes += bytes;
        self.body = body;
        Ok(count)
    }

    /// Whether this transaction inserted the row.
    fn inserted(&self, table: TableId, row: u64) -> bool {
        row >= self.base.next_row_id(table)
    }

    /// Stages the new images of current rows, or none of them: each with one assigned
    /// value for every column, in column order, and ascending by row. Keys are checked
    /// once every image is in place.
    pub fn update(
        &mut self,
        id: TableId,
        images: Vec<(RowId, Vec<Value>)>,
        check: &mut dyn FnMut(Row<'_>) -> Result<(), Error>,
    ) -> Result<u64, Error> {
        let table = self.root.catalog.table(id);
        let table = table.ok_or_else(|| unknown(id))?.clone();
        let count = images.len() as u64;
        let data = self
            .root
            .tables
            .get(&id)
            .ok_or_else(|| unknown(id))?
            .clone();
        let head = self.root.head();
        let touched = self.touched.get(&id);
        let mut body = self.body;
        for (row, values) in &images {
            if values.len() != table.columns.len() {
                let message = "a row does not have one value for each column";
                return Err(Error::new(ErrorCode::InvalidArgument, message));
            }
            let old = data.at(row.0, head).ok_or_else(|| gone(*row))?;
            let size = |values: &[Value]| values.iter().map(Value::encoded_len).sum::<usize>();
            let counted =
                self.inserted(id, row.0) || touched.is_some_and(|rows| rows.contains(&row.0));
            body += size(values);
            match counted {
                true => body -= size(old.values()).min(body),
                false => body += 8,
            }
        }
        body_limit(body)?;
        op_limit(self.count() + 2)?;
        drop(data);
        let mut root = self.root.clone();
        let fields: Vec<FieldId> = table.columns.iter().map(|c| c.id).collect();
        let types: Vec<DataType> = table.columns.iter().map(|c| c.data_type).collect();
        let mut images = images.into_iter().peekable();
        let mut changed = Vec::with_capacity(count as usize);
        while images.peek().is_some() {
            let mut rows = Updates {
                fields: fields.clone(),
                types: types.clone(),
                ids: Vec::new(),
                values: Vec::new(),
            };
            for (row, values) in images.by_ref().take(MAX_BATCH) {
                if rows.ids.last().is_some_and(|&last| last >= row) {
                    let message = "a statement changes a row twice";
                    return Err(Error::new(ErrorCode::InvalidArgument, message));
                }
                changed.push(row.0);
                rows.ids.push(row);
                rows.values.extend(values);
            }
            rows.ids.shrink_to_fit();
            rows.values.shrink_to_fit();
            root.apply_update(id, Arc::new(rows), check)?;
        }
        root.finish()?;
        self.root = root;
        self.body = body;
        let base = self.base.next_row_id(id);
        let touched = changed.into_iter().filter(|&row| row < base);
        let mut touched = touched.peekable();
        if touched.peek().is_some() {
            self.touched.entry(id).or_default().extend(touched);
        }
        Ok(count)
    }

    /// Stages the removal of current rows, ascending, or of none of them.
    pub fn delete(&mut self, id: TableId, rows: &[RowId]) -> Result<u64, Error> {
        if rows.is_empty() {
            return Ok(0);
        }
        op_limit(self.count() + 2)?;
        let body = self.body + 8 * rows.len();
        body_limit(body)?;
        if rows.windows(2).any(|pair| pair[0] >= pair[1]) {
            let message = "a statement changes a row twice";
            return Err(Error::new(ErrorCode::InvalidArgument, message));
        }
        let mut root = self.root.clone();
        root.apply_delete(id, rows)?;
        root.finish()?;
        self.root = root;
        self.body = body;
        let base = self.base.next_row_id(id);
        let mut touched = rows
            .iter()
            .map(|row| row.0)
            .filter(|&row| row < base)
            .peekable();
        if touched.peek().is_some() {
            self.touched.entry(id).or_default().extend(touched);
        }
        Ok(rows.len() as u64)
    }

    /// Stages the source position of this commit.
    pub fn set_source(&mut self, name: &str, position: &[u8]) -> Result<(), Error> {
        grant::check_source(&self.root, name, position)?;
        self.sources.retain(|(held, _)| held != name);
        self.sources.push((name.to_owned(), position.to_vec()));
        Ok(())
    }

    /// The operations of the frame: the net changes, the catalog first and then each table
    /// in ascending ID with its removed, changed and new rows.
    pub(crate) fn into_ops(mut self) -> Vec<Op> {
        let mut ops = std::mem::take(&mut self.ops);
        let head = self.root.head();
        for (&id, data) in &self.root.tables {
            let Some(table) = self.root.catalog.table(id) else {
                continue;
            };
            let fields: Vec<FieldId> = table.columns.iter().map(|c| c.id).collect();
            let types: Vec<DataType> = table.columns.iter().map(|c| c.data_type).collect();
            let image = |row: Stored<'_>| -> Vec<Value> {
                let columns = table.columns.iter();
                columns.map(|column| value_of(row.row(), column)).collect()
            };
            if let Some(touched) = self.touched.get(&id) {
                let mut deleted = Vec::new();
                let mut changed = Vec::new();
                for &row in touched {
                    match data.at(row, head) {
                        None => deleted.push(RowId(row)),
                        Some(found) => changed.push((RowId(row), found)),
                    }
                }
                for ids in deleted.chunks(MAX_BATCH) {
                    let ids = ids.into();
                    ops.push(Op::DeleteRows { table: id, ids });
                }
                for chunk in changed.chunks(MAX_BATCH) {
                    // Without spare capacity, which no charge counts.
                    let mut values = Vec::with_capacity(chunk.len() * fields.len());
                    values.extend(chunk.iter().flat_map(|&(_, row)| image(row)));
                    let rows = Updates {
                        fields: fields.clone(),
                        types: types.clone(),
                        ids: chunk.iter().map(|&(row, _)| row).collect(),
                        values,
                    };
                    let rows = Arc::new(rows);
                    ops.push(Op::UpdateRows { table: id, rows });
                }
            }
            for block in data.blocks.iter().skip(self.first_new(id)) {
                let untouched = version::matches(table, &block.rows.fields, &block.rows.types)
                    && (data.changed.is_none()
                        || (0..block.len()).all(|row| {
                            version::get(&data.changed, &(block.first() + row as u64)).is_none()
                        }));
                if untouched {
                    let rows = block.rows.clone();
                    ops.push(Op::InsertRows { table: id, rows });
                    continue;
                }
                let empty = |first_row_id| RowBlock {
                    first_row_id,
                    fields: fields.clone(),
                    types: types.clone(),
                    values: Vec::new(),
                };
                let sealed = |mut run: RowBlock| {
                    run.values.shrink_to_fit();
                    Op::InsertRows {
                        table: id,
                        rows: Arc::new(run),
                    }
                };
                // A removed row ends a run of row IDs.
                let mut run = empty(0);
                for row in 0..block.len() {
                    let row_id = block.first() + row as u64;
                    let found = data.at(row_id, head);
                    if (found.is_none() || run.len() == MAX_BATCH) && !run.is_empty() {
                        ops.push(sealed(std::mem::replace(&mut run, empty(0))));
                    }
                    if let Some(found) = found {
                        if run.is_empty() {
                            run.first_row_id = row_id;
                        }
                        run.values.extend(image(found));
                    }
                }
                if !run.is_empty() {
                    ops.push(sealed(run));
                }
            }
        }
        let sources = self.sources.into_iter();
        ops.extend(
            sources.map(|(name, position)| Op::History(HistoryOp::SetSource { name, position })),
        );
        ops
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_tree_keeps_its_own_keys() {
        use crate::version::Map;

        let key = |n: i64| -> Arc<[Value]> { vec![Value::BigInt(n), Value::Null].into() };
        let insert = |tree: &mut Map<Arc<[Value]>, u64>, n: i64| {
            version::insert(tree, key(n), n as u64, version::priority())
        };
        let mut tree = None;
        for n in (0..2000).step_by(2) {
            assert!(insert(&mut tree, n));
        }
        let old = tree.clone();
        for n in (1..2000).step_by(2) {
            assert!(insert(&mut tree, n));
        }
        let mut older = old.clone();
        for n in 0..2000 {
            assert!(!insert(&mut tree.clone(), n), "{n}");
            assert_eq!(insert(&mut older, n), n % 2 == 1, "{n}");
        }
        // Still without the keys that went into the copies.
        assert!(insert(&mut old.clone(), 1));
        for n in 0..2000 {
            version::remove(&mut tree, &key(n));
            assert!(version::get(&tree, &key(n)).is_none(), "{n}");
        }
        assert!(tree.is_none());
        assert_eq!(version::get(&older, &key(3)), Some(&3));
    }

    /// A staged root with a table `t` of one column with these keys.
    fn one_column(keys: Vec<boundsdb_catalog::Key>) -> Staged {
        let mut staged = Staged::new(&Root::default());
        let table = Table {
            id: TableId(1),
            name: "t".into(),
            next_field_id: 2,
            columns: vec![boundsdb_catalog::ColumnDef {
                id: FieldId(1),
                name: "a".into(),
                data_type: DataType::BigInt,
                nullable: true,
                default: None,
                missing: None,
            }],
            keys,
            checks: Vec::new(),
        };
        let create = Change::CreateTable {
            table,
            next_row_id: 1,
        };
        staged.change(create).unwrap();
        staged
    }

    #[test]
    fn a_later_statement_extends_the_table_in_place() {
        let unique = boundsdb_catalog::Key {
            id: boundsdb_types::ConstraintId(2),
            primary: false,
            fields: vec![FieldId(1)],
        };
        let mut staged = one_column(vec![unique]);
        let insert = |staged: &mut Staged, keys: &[i64]| {
            let mut rows = keys.iter().map(|&k| Ok(vec![Value::BigInt(k)]));
            staged.insert(TableId(1), &mut rows, &mut |_| Ok(()))
        };
        let address = |staged: &Staged| Arc::as_ptr(&staged.root.tables[&TableId(1)]);
        let held = |staged: &Staged| {
            let data = &staged.root.tables[&TableId(1)];
            let counters = (data.rows, data.next_row_id, data.last_row_id, data.bytes);
            let staged = (staged.root.bytes, staged.body, staged.count());
            (data.blocks.len(), counters, staged)
        };
        insert(&mut staged, &[1]).unwrap();
        let first = address(&staged);
        insert(&mut staged, &[2]).unwrap();
        assert_eq!(address(&staged), first);
        let before = held(&staged);
        // The first of the refused rows had passed its key already.
        assert!(insert(&mut staged, &[3, 2]).is_err());
        assert_eq!((address(&staged), held(&staged)), (first, before));
        insert(&mut staged, &[3]).unwrap();
    }

    /// Checks that each listed charge holds the block at its address, and returns how
    /// many rows use each.
    fn charged_rows(root: &Root) -> Vec<usize> {
        let mut used = Vec::new();
        version::walk(&root.images, &mut |&address, (block, rows, _)| {
            assert_eq!(block.as_ptr() as usize, address);
            used.push(*rows);
        });
        used.sort_unstable();
        used
    }

    /// The charge of a block that a draft dropped with its table stays listed by its
    /// address, so no later block may get that address and be taken for it.
    #[test]
    fn no_later_block_gets_an_address_that_still_has_a_charge() {
        let mut staged = one_column(Vec::new());
        let mut rows = [Ok(vec![Value::Null]), Ok(vec![Value::Null])].into_iter();
        staged
            .insert(TableId(1), &mut rows, &mut |_| Ok(()))
            .unwrap();
        let image = |row| (RowId(row), vec![Value::BigInt(1)]);
        let both = vec![image(1), image(2)];
        staged.update(TableId(1), both, &mut |_| Ok(())).unwrap();
        let first = vec![image(1)];
        staged.update(TableId(1), first, &mut |_| Ok(())).unwrap();
        staged.change(Change::DropTable(TableId(1))).unwrap();
        assert_eq!(charged_rows(&staged.root), [1, 1]);
    }

    #[test]
    fn a_row_past_the_operation_limit_is_named() {
        let mut staged = one_column(Vec::new());
        let drop = Op::Change(Change::DropTable(TableId(2)));
        staged.ops.resize(limits::MAX_OPS, drop);
        let mut rows = [Ok(vec![Value::Null])].into_iter();
        let error = staged.insert(TableId(1), &mut rows, &mut |_| Ok(()));
        let error = error.unwrap_err();
        assert_eq!(
            (error.detail("limit"), error.row),
            (Some("MAX_OPS"), Some(1))
        );
    }

    /// Committed images are charged by their values, so none keeps spare room: not as
    /// committed, not as loaded and not with a dropped column left out.
    #[test]
    fn committed_and_stripped_images_have_no_spare_capacity() {
        use std::path::Path;

        use boundsdb_types::DatabaseId;

        use crate::Store;
        use crate::sim::Sim;

        let sim = Sim::new();
        let path = Path::new("/db");
        let open = || Store::open(Arc::new(sim.clone()), path, Default::default()).unwrap();
        let id = DatabaseId([1; 16]);
        drop(Store::init(Arc::new(sim.clone()), path, Default::default(), id).unwrap());
        let commit = |store: &Store, n: u8, stage: &dyn Fn(&mut Staged)| {
            let mut staged = Staged::new(&store.root());
            stage(&mut staged);
            store.commit(TransactionId([n; 16]), staged).unwrap();
        };
        let exact = |store: &Store, case: &str| {
            let root = store.root();
            let data = root.data(TableId(1)).unwrap();
            let exact = |values: &Vec<Value>| assert_eq!(values.capacity(), values.len(), "{case}");
            for block in &data.blocks {
                exact(&block.rows.values);
            }
            version::walk(&data.changed, &mut |_, head| {
                if let Some((rows, _)) = &head.image {
                    exact(&rows.values);
                }
            });
        };
        let row = |n: i64| vec![Value::BigInt(n), Value::BigInt(n)];
        let store = open();
        commit(&store, 1, &|staged| {
            let column = |id, name: &str| boundsdb_catalog::ColumnDef {
                id: FieldId(id),
                name: name.into(),
                data_type: DataType::BigInt,
                nullable: true,
                default: None,
                missing: None,
            };
            let table = Table {
                id: TableId(1),
                name: "t".into(),
                next_field_id: 3,
                columns: vec![column(1, "a"), column(2, "b")],
                keys: Vec::new(),
                checks: Vec::new(),
            };
            let next_row_id = 1;
            staged
                .change(Change::CreateTable { table, next_row_id })
                .unwrap();
        });
        // Updated and removed rows in the insert of their own transaction, which cuts
        // it into runs of changed rows.
        commit(&store, 2, &|staged| {
            let mut rows = (0..101).map(|n| Ok(row(n)));
            staged
                .insert(TableId(1), &mut rows, &mut |_| Ok(()))
                .unwrap();
            let images = vec![(RowId(1), row(7))];
            staged.update(TableId(1), images, &mut |_| Ok(())).unwrap();
            staged.delete(TableId(1), &[RowId(70)]).unwrap();
        });
        commit(&store, 3, &|staged| {
            let images = (1..40).map(|n| (RowId(n), row(n as i64))).collect();
            staged.update(TableId(1), images, &mut |_| Ok(())).unwrap();
        });
        exact(&store, "committed");
        drop(store);
        exact(&open(), "loaded");
        commit(&open(), 4, &|staged| {
            staged
                .change(Change::DropColumn(TableId(1), FieldId(2)))
                .unwrap();
        });
        exact(&open(), "stripped");
    }

    #[test]
    fn a_drop_rewrites_only_the_chains_that_hold_the_column() {
        const T: TableId = TableId(1);
        let column = |id| boundsdb_catalog::ColumnDef {
            id: FieldId(id),
            name: format!("c{id}"),
            data_type: DataType::BigInt,
            nullable: true,
            default: None,
            missing: None,
        };
        let updates = |row, fields: &[u32]| {
            Arc::new(Updates {
                fields: fields.iter().map(|&id| FieldId(id)).collect(),
                types: vec![DataType::BigInt; fields.len()],
                ids: vec![RowId(row)],
                values: vec![Value::Null; fields.len()],
            })
        };
        let mut root = Root::loader(u64::MAX);
        let table = Table {
            id: T,
            name: "t".into(),
            next_field_id: 2,
            columns: vec![column(1)],
            keys: Vec::new(),
            checks: Vec::new(),
        };
        let next_row_id = 1;
        let create = Change::CreateTable { table, next_row_id };
        root.apply_change(&create).unwrap();
        let rows = Arc::new(RowBlock {
            first_row_id: 1,
            fields: vec![FieldId(1)],
            types: vec![DataType::BigInt],
            values: vec![Value::Null; 2],
        });
        root.apply_insert(T, rows, Source::Net).unwrap();
        root.apply_update(T, updates(1, &[1]), &mut |_| Ok(()))
            .unwrap();
        let add = Change::AddColumn {
            table: T,
            column: column(2),
        };
        root.apply_change(&add).unwrap();
        root.apply_update(T, updates(2, &[1, 2]), &mut |_| Ok(()))
            .unwrap();
        root.finish().unwrap();
        let chain = |root: &Root, row| {
            let ended = version::get(&root.tables[&T].changed, &row).unwrap();
            (
                Arc::as_ptr(ended),
                ended.image.as_ref().unwrap().0.fields.len(),
            )
        };
        let (kept, rewritten) = (chain(&root, 1), chain(&root, 2));
        let drop = Change::DropColumn(T, FieldId(2));
        root.apply_change(&drop).unwrap();
        // The charge of the rewritten block moved with it.
        assert_eq!(charged_rows(&root), [1, 1]);
        assert_eq!(chain(&root, 1), kept);
        assert_ne!(chain(&root, 2), rewritten);
        assert_eq!(chain(&root, 2).1, 1);
    }

    #[test]
    fn a_fence_and_a_preview_range_are_charged_64_bytes_each() {
        use std::path::Path;

        use boundsdb_types::{DatabaseId, Fence, FenceReason, Grant, GrantId, PreviewId};

        let sim = crate::sim::Sim::new();
        let path = Path::new("/db");
        let open = || crate::Store::open(Arc::new(sim.clone()), path, Default::default());
        let id = DatabaseId([1; 16]);
        let store =
            crate::Store::init(Arc::new(sim.clone()), path, Default::default(), id).unwrap();
        let grant = |n| Grant::new(GrantId([n; 32]), Revision(0), Vec::new());
        let fence = Fence {
            fenced_at: Revision(1),
            cause: Revision(1),
            reason: FenceReason::Key,
            sequence: 1,
        };
        let preview = |ranges: u64| HistoryOp::RetentionPreview {
            preview: PreviewId([1; 16]),
            revision: Revision(1),
            ranges: (0..ranges)
                .map(|n| (Revision(3 * n), Revision(3 * n + 1)))
                .collect(),
        };
        let register = |n, fence| HistoryOp::RegisterGrant {
            grant: grant(n),
            fence,
        };
        let cases = [
            (register(1, None), 0),
            (register(2, Some(fence)), 64),
            (
                HistoryOp::FenceGrants(vec![(GrantId([1; 32]), FenceReason::Range)]),
                128,
            ),
            (preview(2), 256),
            (preview(1), 192),
        ];
        for (n, (op, held)) in cases.into_iter().enumerate() {
            let mut staged = Staged::new(&store.root());
            staged.ops.push(Op::History(op));
            store
                .commit(TransactionId([n as u8 + 1; 16]), staged)
                .unwrap();
            assert_eq!(store.root().bytes(), held, "operation {n}");
        }
        drop(store);
        assert_eq!(open().unwrap().root().bytes(), 192);
    }
}
