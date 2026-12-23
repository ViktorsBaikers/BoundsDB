//! The immutable committed state, and the changes a transaction stages on a copy.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;
#[cfg(feature = "fault-injection")]
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use boundsdb_catalog::{Catalog, Change, Table};
use boundsdb_types::{
    DataType, Error, ErrorCode, ExprKind, FieldId, Revision, Row, TableId, Value, limit_exceeded,
    limits,
};
use boundsdb_wal::{MAX_BATCH, Op, RowBlock, ops};

/// A persistent ordered set of key tuples: a treap, so that an insert copies
/// only the path it takes and every older root keeps its own view.
type Tree = Option<Arc<Node>>;

#[derive(Clone)]
struct Node {
    key: Arc<[Value]>,
    priority: u64,
    left: Tree,
    right: Tree,
}

/// `false` when the key is already there.
fn insert_key(tree: &mut Tree, key: Arc<[Value]>, priority: u64) -> bool {
    let Some(shared) = tree else {
        *tree = Some(Arc::new(Node {
            key,
            priority,
            left: None,
            right: None,
        }));
        return true;
    };
    let side = key.cmp(&shared.key);
    if side == Ordering::Equal {
        return false;
    }
    let node = Arc::make_mut(shared);
    let less = side == Ordering::Less;
    let child = if less {
        &mut node.left
    } else {
        &mut node.right
    };
    if !insert_key(child, key, priority) {
        return false;
    }
    if child.as_ref().is_some_and(|c| c.priority > node.priority) {
        // Rotate the child above its parent.
        let mut up = child.take().expect("the child was just found");
        let pivot = Arc::make_mut(&mut up);
        *child = if less {
            pivot.right.take()
        } else {
            pivot.left.take()
        };
        let down = tree.take();
        if less {
            pivot.right = down;
        } else {
            pivot.left = down;
        }
        *tree = Some(up);
    }
    true
}

#[derive(Clone)]
struct TableData {
    /// Shared between roots; a commit never copies stored rows.
    blocks: Vec<Arc<RowBlock>>,
    rows: u64,
    next_row_id: u64,
    last_row_id: u64,
    /// The charge of the live rows and their blocks, values of dropped columns included.
    bytes: u64,
    /// One for each key of the table, in the same order.
    indexes: Vec<Tree>,
}

/// The committed state at one revision.
#[derive(Clone, Default)]
pub struct Root {
    pub(crate) revision: Revision,
    catalog: Arc<Catalog>,
    tables: BTreeMap<TableId, Arc<TableData>>,
    bytes: u64,
    /// The highest charge that the store accepts; `None` is `MAX_STORE_BYTES`.
    pub(crate) max_bytes: Option<u64>,
    #[cfg(feature = "fault-injection")]
    rows_read: Arc<AtomicU64>,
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

/// What the catalog entry of a table costs.
fn table_charge(table: &Table) -> u64 {
    let columns = table.columns.iter().map(|column| column.name.len());
    let names = table.name.len() + columns.sum::<usize>();
    let key_columns: usize = table.keys.iter().map(|key| key.fields.len()).sum();
    let items = 1 + table.columns.len() + table.keys.len() + key_columns + table.checks.len();
    let mut bytes = (256 * items + names) as u64;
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

/// Refuses what would take the charge above the limit, for a row and a catalog change alike.
fn within(used: u64, added: u64, max: u64) -> Result<(), Error> {
    if added > max.saturating_sub(used) {
        return Err(limit_exceeded("MAX_STORE_BYTES", max));
    }
    Ok(())
}

/// What the entry of one key index costs; a key value with a NULL has none.
fn entry_charge(fields: &[FieldId], row: Row<'_>) -> u64 {
    let values = || fields.iter().filter_map(|&field| row.get(field));
    if values().any(Value::is_null) {
        0
    } else {
        64 + charge(values())
    }
}

/// Takes one row into the indexes if it holds, and returns its stored length and charge.
/// The row that `begins` a block pays for the block too.
fn admit(
    table: &Table,
    indexes: &mut [Tree],
    (row, begins): (Row<'_>, bool),
    check: &mut dyn FnMut(Row<'_>) -> Result<(), Error>,
    used: u64,
    max: u64,
) -> Result<(u64, u64), Error> {
    let mut size = 0;
    for column in &table.columns {
        let value = row
            .get(column.id)
            .ok_or_else(|| Error::new(ErrorCode::Corrupt, "a row lacks a column of its table"))?;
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
    // Before any copy of the row is made.
    let entries = table.keys.iter().map(|key| entry_charge(&key.fields, row));
    let block = u64::from(begins) * (320 + 16 * row.fields.len() as u64);
    let held = block + charge(row.values.iter()) + entries.sum::<u64>();
    within(used, held, max)?;
    check(row)?;
    for (key, index) in table.keys.iter().zip(indexes) {
        let tuple = key.fields.iter().map(|&field| row.get(field).cloned());
        let tuple: Option<Vec<Value>> = tuple.collect();
        let tuple =
            tuple.ok_or_else(|| Error::new(ErrorCode::Corrupt, "a row lacks a column of a key"))?;
        // Nulls are distinct from each other.
        if tuple.iter().any(Value::is_null) {
            continue;
        }
        // Every `RandomState` has its own keys, so a constant gives a fresh number.
        let priority = RandomState::new().hash_one(0);
        if !insert_key(index, tuple.into(), priority) {
            let why = "a key value repeats";
            return Err(violation(table, &key.fields, key.id.0, why));
        }
    }
    Ok((size as u64, held))
}

fn unknown(table: TableId) -> Error {
    let message = format!("no table has the ID {table}");
    Error::new(ErrorCode::UnknownTable, message)
}

fn damaged(why: &str) -> Error {
    Error::new(ErrorCode::Corrupt, why)
}

/// Where replayed rows come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Log,
    /// The table already holds its final next row ID.
    Checkpoint,
}

impl Root {
    pub fn revision(&self) -> Revision {
        self.revision
    }

    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// The charge of the catalog and the live rows: what they cost in memory.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    fn max_bytes(&self) -> u64 {
        self.max_bytes.unwrap_or(limits::MAX_STORE_BYTES)
    }

    pub fn row_count(&self, table: TableId) -> u64 {
        self.tables.get(&table).map_or(0, |data| data.rows)
    }

    pub(crate) fn blocks(&self, table: TableId) -> &[Arc<RowBlock>] {
        self.tables.get(&table).map_or(&[], |data| &data.blocks)
    }

    pub(crate) fn next_row_id(&self, table: TableId) -> u64 {
        self.tables.get(&table).map_or(1, |data| data.next_row_id)
    }

    /// The rows of a table in insertion order. Each may still hold dropped fields.
    pub fn rows(&self, table: TableId) -> impl Iterator<Item = Row<'_>> {
        let blocks = self.tables.get(&table).map(|data| &data.blocks[..]);
        let rows = blocks.unwrap_or_default().iter().flat_map(|block| {
            let width = block.fields.len();
            block.values.chunks_exact(width).map(|values| Row {
                fields: &block.fields,
                values,
            })
        });
        #[cfg(feature = "fault-injection")]
        let rows = rows.inspect(|_| {
            self.rows_read.fetch_add(1, Relaxed);
        });
        rows
    }

    /// How many rows have been read from this database.
    #[cfg(feature = "fault-injection")]
    pub fn rows_read(&self) -> u64 {
        self.rows_read.load(Relaxed)
    }

    pub(crate) fn set_counters(&mut self, next_object_id: u32, version: u64) {
        Arc::make_mut(&mut self.catalog).set_counters(next_object_id, version);
    }

    pub(crate) fn apply_change(&mut self, change: &Change) -> Result<(), Error> {
        // What the change frees and adds, charged before it is applied.
        let table = |id: &TableId| self.catalog.table(*id);
        let column = |id, field: &FieldId| table(id)?.column_by_id(*field);
        let (freed, added) = match change {
            Change::CreateTable { table, .. } => (0, table_charge(table)),
            Change::DropTable(id) => {
                let entry = table(id).map_or(0, |table| table_charge(table));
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
                let entry = column(id, field).map_or(0, |column| 256 + column.name.len());
                (entry as u64, 0)
            }
        };
        within(self.bytes, added.saturating_sub(freed), self.max_bytes())?;
        Arc::make_mut(&mut self.catalog).apply(change)?;
        // What an applied change frees is part of the total.
        self.bytes = self.bytes - freed + added;
        match change {
            Change::CreateTable { table, next_row_id } => {
                let data = TableData {
                    blocks: Vec::new(),
                    rows: 0,
                    next_row_id: *next_row_id,
                    last_row_id: 0,
                    bytes: 0,
                    indexes: vec![None; table.keys.len()],
                };
                self.tables.insert(table.id, Arc::new(data));
            }
            Change::DropTable(id) => {
                self.tables.remove(id);
            }
            Change::DropColumn(..) | Change::RenameTable(..) | Change::RenameColumn(..) => {}
        }
        Ok(())
    }

    /// Adds the rows of a stored operation, which keys and types must hold for.
    /// A refusal leaves the root unfit for use.
    pub(crate) fn replay_rows(
        &mut self,
        id: TableId,
        block: Arc<RowBlock>,
        source: Source,
    ) -> Result<(), Error> {
        let table = self.catalog.table(id).ok_or_else(|| unknown(id))?.clone();
        let max = self.max_bytes();
        let data = self.tables.get_mut(&id).ok_or_else(|| unknown(id))?;
        let data = Arc::make_mut(data);
        let live = table.columns.iter().map(|c| (c.id, c.data_type));
        if !live.eq(block
            .fields
            .iter()
            .copied()
            .zip(block.types.iter().copied()))
        {
            return Err(damaged("row fields are not the columns of the table"));
        }
        let count = block.len() as u64;
        let first = block.first_row_id;
        let end = first
            .checked_add(count)
            .ok_or_else(|| damaged("a row ID is out of range"))?;
        let in_order = match source {
            Source::Log => first == data.next_row_id,
            Source::Checkpoint => first > data.last_row_id && end <= data.next_row_id,
        };
        if !in_order {
            return Err(damaged("row IDs are out of order"));
        }
        let mut bytes = 0;
        for (at, values) in block.values.chunks_exact(block.fields.len()).enumerate() {
            let row = Row {
                fields: &block.fields,
                values,
            };
            let used = self.bytes + bytes;
            let indexes = &mut data.indexes;
            bytes += admit(&table, indexes, (row, at == 0), &mut |_| Ok(()), used, max)?.1;
        }
        if source == Source::Log {
            data.next_row_id = end;
        }
        data.last_row_id = end - 1;
        data.rows += count;
        data.bytes += bytes;
        data.blocks.push(block);
        self.bytes += bytes;
        Ok(())
    }
}

/// The changes of one transaction, applied to a copy of the root it pinned.
pub struct Staged {
    base: Revision,
    root: Root,
    ops: Vec<Op>,
    /// The frame body so far.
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

impl Staged {
    pub fn new(base: &Root) -> Staged {
        Staged {
            base: base.revision,
            root: base.clone(),
            ops: Vec::new(),
            body: 0,
        }
    }

    /// The pinned revision.
    pub fn base(&self) -> Revision {
        self.base
    }

    /// The pinned state with the staged changes.
    pub fn root(&self) -> &Root {
        &self.root
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub(crate) fn into_parts(self) -> (Root, Vec<Op>) {
        (self.root, self.ops)
    }

    /// Stages a catalog change, or nothing.
    pub fn change(&mut self, change: Change) -> Result<(), Error> {
        op_limit(self.ops.len() + 1)?;
        let op = Op::Change(change);
        let length = ops::encoded_len(&op);
        body_limit(self.body + length)?;
        let Op::Change(change) = &op else {
            unreachable!("built above");
        };
        let mut root = self.root.clone();
        root.apply_change(change)?;
        self.root = root;
        self.body += length;
        self.ops.push(op);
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
        // The counters and indexes are worked on apart, so that a refusal leaves
        // the table alone and no statement copies the block list to try.
        let (mut indexes, first_row_id) = (old.indexes.clone(), old.next_row_id);
        let fields: Vec<FieldId> = table.columns.iter().map(|c| c.id).collect();
        let types: Vec<DataType> = table.columns.iter().map(|c| c.data_type).collect();
        let empty = |first_row_id| RowBlock {
            first_row_id,
            fields: fields.clone(),
            types: types.clone(),
            values: Vec::new(),
        };
        // Without spare capacity, which the charge does not count.
        let finished = |mut block: RowBlock| {
            block.values.shrink_to_fit();
            Arc::new(block)
        };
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
                op_limit(self.ops.len() + blocks.len() + 1).map_err(at_row)?;
                body += 5 + RowBlock::header_len(fields.len());
            }
            let row = Row {
                fields: &fields,
                values: &values,
            };
            let used = self.root.bytes + bytes;
            let max = self.root.max_bytes();
            let row = (row, block.values.is_empty());
            let (size, held) =
                admit(&table, &mut indexes, row, check, used, max).map_err(at_row)?;
            bytes += held;
            body += size as usize;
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
        data.blocks.extend(blocks.iter().cloned());
        data.indexes = indexes;
        data.rows += count;
        data.next_row_id += count;
        data.last_row_id = data.next_row_id - 1;
        data.bytes += bytes;
        self.root.bytes += bytes;
        self.body = body;
        let inserted = blocks
            .into_iter()
            .map(|rows| Op::InsertRows { table: id, rows });
        self.ops.extend(inserted);
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_tree_keeps_its_own_keys() {
        let key = |n: i64| -> Arc<[Value]> { vec![Value::BigInt(n), Value::Null].into() };
        let priority = |n: i64| RandomState::new().hash_one(n);
        let mut tree = None;
        for n in (0..2000).step_by(2) {
            assert!(insert_key(&mut tree, key(n), priority(n)));
        }
        let old = tree.clone();
        for n in (1..2000).step_by(2) {
            assert!(insert_key(&mut tree, key(n), priority(n)));
        }
        let mut older = old.clone();
        for n in 0..2000 {
            assert!(!insert_key(&mut tree.clone(), key(n), priority(n)), "{n}");
            assert_eq!(
                insert_key(&mut older, key(n), priority(n)),
                n % 2 == 1,
                "{n}"
            );
        }
        // Still without the keys that went into the copies.
        assert!(insert_key(&mut old.clone(), key(1), 0));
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
            let staged = (staged.root.bytes, staged.body, staged.ops.len());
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
}
