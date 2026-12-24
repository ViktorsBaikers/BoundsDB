//! The rows of one table with every version of each, and the only four ways to read them.

use std::cmp::Ordering;
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;
#[cfg(feature = "fault-injection")]
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use boundsdb_catalog::{Catalog, Table};
use boundsdb_types::{
    DataType, Error, ErrorCode, FieldId, Revision, Row, RowId, ScanGroups, TableId, Value,
};
use boundsdb_wal::{RowBlock, Updates};

use crate::replay::LogSource;

/// A persistent ordered map: a treap, so that a change copies only the path it takes and
/// every older root keeps its own view.
pub(crate) type Map<K, V> = Option<Arc<Node<K, V>>>;

#[derive(Clone)]
pub(crate) struct Node<K, V> {
    key: K,
    value: V,
    priority: u64,
    left: Map<K, V>,
    right: Map<K, V>,
}

pub(crate) fn priority() -> u64 {
    // Every `RandomState` has its own keys, so a constant gives a fresh number.
    RandomState::new().hash_one(0)
}

pub(crate) fn get<'a, K: Ord, V>(mut tree: &'a Map<K, V>, key: &K) -> Option<&'a V> {
    while let Some(node) = tree {
        tree = match key.cmp(&node.key) {
            Ordering::Less => &node.left,
            Ordering::Greater => &node.right,
            Ordering::Equal => return Some(&node.value),
        };
    }
    None
}

/// `false`, and nothing replaced, when the key is already there.
pub(crate) fn insert<K: Ord + Clone, V: Clone>(
    tree: &mut Map<K, V>,
    key: K,
    value: V,
    priority: u64,
) -> bool {
    let Some(shared) = tree else {
        *tree = Some(Arc::new(Node {
            key,
            value,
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
    if !insert(child, key, value, priority) {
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

/// Sets the value of a key, new or not.
pub(crate) fn set<K: Ord + Clone, V: Clone>(tree: &mut Map<K, V>, key: K, value: V) {
    if get(tree, &key).is_none() {
        insert(tree, key, value, priority());
        return;
    }
    let mut at = tree;
    while let Some(shared) = at {
        let node = Arc::make_mut(shared);
        at = match key.cmp(&node.key) {
            Ordering::Less => &mut node.left,
            Ordering::Greater => &mut node.right,
            Ordering::Equal => {
                node.value = value;
                return;
            }
        };
    }
}

fn merge<K: Clone, V: Clone>(left: Map<K, V>, right: Map<K, V>) -> Map<K, V> {
    match (left, right) {
        (None, tree) | (tree, None) => tree,
        (Some(mut left), Some(mut right)) => Some(if left.priority > right.priority {
            let node = Arc::make_mut(&mut left);
            node.right = merge(node.right.take(), Some(right));
            left
        } else {
            let node = Arc::make_mut(&mut right);
            node.left = merge(Some(left), node.left.take());
            right
        }),
    }
}

/// Removes a key that is there.
pub(crate) fn remove<K: Ord + Clone, V: Clone>(tree: &mut Map<K, V>, key: &K) {
    let Some(shared) = tree else {
        return;
    };
    let side = key.cmp(&shared.key);
    let node = Arc::make_mut(shared);
    match side {
        Ordering::Less => remove(&mut node.left, key),
        Ordering::Greater => remove(&mut node.right, key),
        Ordering::Equal => *tree = merge(node.left.take(), node.right.take()),
    }
}

/// Calls `found` for every entry in key order.
pub(crate) fn walk<'a, K, V>(tree: &'a Map<K, V>, found: &mut impl FnMut(&'a K, &'a V)) {
    if let Some(node) = tree {
        walk(&node.left, found);
        found(&node.key, &node.value);
        walk(&node.right, found);
    }
}

/// What a commit did to a row after it was inserted, the newest first. An update holds the
/// place of its image in the rows of its operation; a delete holds none.
pub(crate) struct Ended {
    pub at: Revision,
    pub image: Option<(Arc<Updates>, u32)>,
    pub previous: Option<Arc<Ended>>,
}

/// Freed one by one: a row updated very often would otherwise recurse past the stack.
impl Drop for Ended {
    fn drop(&mut self) {
        let mut next = self.previous.take();
        while let Some(mut ended) = next.and_then(Arc::into_inner) {
            next = ended.previous.take();
        }
    }
}

/// Rows inserted together, with consecutive row IDs.
#[derive(Clone)]
pub(crate) struct Block {
    pub rows: Arc<RowBlock>,
    /// The number of rows, which may store no column.
    pub count: usize,
    /// The revision that created the rows from each place on, the places ascending from 0.
    pub created: Vec<(u32, Revision)>,
    /// Their encoded values, so that a load cuts blocks where a checkpoint does.
    pub encoded: usize,
}

impl Block {
    pub fn first(&self) -> u64 {
        self.rows.first_row_id
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn created(&self, row: usize) -> Revision {
        let after = self.created.partition_point(|&(at, _)| at as usize <= row);
        self.created[after - 1].1
    }
}

/// One version of a row where it is stored.
#[derive(Clone, Copy)]
pub(crate) enum Stored<'a> {
    Block(&'a Arc<Block>, usize),
    Image(&'a Arc<Updates>, usize, Revision),
}

impl<'a> Stored<'a> {
    pub fn fields(self) -> &'a [FieldId] {
        match self {
            Stored::Block(block, _) => &block.rows.fields,
            Stored::Image(rows, ..) => &rows.fields,
        }
    }

    pub fn types(self) -> &'a [DataType] {
        match self {
            Stored::Block(block, _) => &block.rows.types,
            Stored::Image(rows, ..) => &rows.types,
        }
    }

    pub fn values(self) -> &'a [Value] {
        let (values, width, row) = match self {
            Stored::Block(block, row) => (&block.rows.values, block.rows.fields.len(), row),
            Stored::Image(rows, row, _) => (&rows.values, rows.fields.len(), row),
        };
        &values[row * width..(row + 1) * width]
    }

    pub fn row(self) -> Row<'a> {
        Row {
            fields: self.fields(),
            values: self.values(),
        }
    }

    pub fn created(self) -> Revision {
        match self {
            Stored::Block(block, row) => block.created(row),
            Stored::Image(.., created) => created,
        }
    }

    fn place(self) -> Place {
        match self {
            Stored::Block(block, row) => Place::Block(block.clone(), row),
            Stored::Image(rows, row, created) => Place::Image(rows.clone(), row, created),
        }
    }

    fn version(self, id: u64) -> Version {
        Version {
            id: RowId(id),
            created: self.created(),
            fields: self.fields().into(),
            values: self.values().to_vec(),
        }
    }
}

/// One set of columns whose values no two rows may repeat, with the row that has each.
#[derive(Clone)]
pub(crate) struct Target {
    /// The constraint or unique index.
    pub id: u32,
    pub fields: Vec<FieldId>,
    pub keys: Map<Arc<[Value]>, u64>,
}

#[derive(Clone, Default)]
pub(crate) struct TableData {
    /// In ascending row ID; shared between roots, so a commit never copies stored rows.
    pub blocks: Vec<Arc<Block>>,
    /// What happened to each row that was updated or deleted.
    pub changed: Map<u64, Arc<Ended>>,
    pub rows: u64,
    pub next_row_id: u64,
    pub last_row_id: u64,
    /// The charge of the versions, their blocks and the key entries.
    pub bytes: u64,
    pub targets: Vec<Target>,
}

impl TableData {
    fn block(&self, id: u64) -> Option<(&Arc<Block>, usize)> {
        let after = self.blocks.partition_point(|block| block.first() <= id);
        let block = self.blocks.get(after.checked_sub(1)?)?;
        let row = usize::try_from(id - block.first()).ok()?;
        (row < block.len()).then_some((block, row))
    }

    /// The version of row `row` of `block` that revision `at` sees.
    fn seen<'a>(&'a self, block: &'a Arc<Block>, row: usize, at: Revision) -> Option<Stored<'a>> {
        let mut ended = get(&self.changed, &(block.first() + row as u64));
        while let Some(found) = ended {
            if found.at <= at {
                let image = found.image.as_ref();
                return image.map(|(rows, row)| Stored::Image(rows, *row as usize, found.at));
            }
            ended = found.previous.as_ref();
        }
        (block.created(row) <= at).then_some(Stored::Block(block, row))
    }

    /// The version of the row that revision `at` sees.
    pub fn at(&self, id: u64, at: Revision) -> Option<Stored<'_>> {
        let (block, row) = self.block(id)?;
        self.seen(block, row, at)
    }

    /// The rows that revision `at` sees, in row order.
    pub fn visible(&self, at: Revision) -> impl Iterator<Item = (u64, Stored<'_>)> {
        self.blocks.iter().flat_map(move |block| {
            (0..block.len()).filter_map(move |row| {
                let found = self.seen(block, row, at)?;
                Some((block.first() + row as u64, found))
            })
        })
    }

    /// The row that has these values in the target.
    pub fn holder(&self, target: usize, key: &[Value]) -> Option<u64> {
        get(&self.targets.get(target)?.keys, &key.into()).copied()
    }
}

/// One version of a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub id: RowId,
    /// The revision that created it.
    pub created: Revision,
    /// The columns that it holds, in ascending field ID.
    pub fields: Arc<[FieldId]>,
    pub values: Vec<Value>,
}

impl Version {
    pub fn row(&self) -> Row<'_> {
        Row {
            fields: &self.fields,
            values: &self.values,
        }
    }
}

/// The value of one column of `table` in a stored row: what it holds, widened to the type
/// of the column, or else what a row from before the column reads as.
pub(crate) fn value_of(row: Row<'_>, column: &boundsdb_catalog::ColumnDef) -> Value {
    match row.get(column.id) {
        Some(value) => {
            // A stored type is the column's or a narrower one, which always converts.
            let held = value.clone();
            held.widen(column.data_type)
                .unwrap_or_else(|_| value.clone())
        }
        None => column.missing.clone().unwrap_or(Value::Null),
    }
}

/// `version` with exactly the columns of `table`.
pub fn project(version: &Version, table: &Table) -> Version {
    Version {
        id: version.id,
        created: version.created,
        fields: table.columns.iter().map(|column| column.id).collect(),
        values: table
            .columns
            .iter()
            .map(|column| value_of(version.row(), column))
            .collect(),
    }
}

/// Whether rows of these columns already are rows of `table`.
pub(crate) fn matches(table: &Table, fields: &[FieldId], types: &[DataType]) -> bool {
    let columns = table.columns.iter().map(|c| (c.id, c.data_type));
    columns.eq(fields.iter().copied().zip(types.iter().copied()))
}

/// What a commit changed in one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub id: RowId,
    /// The revision of the commit.
    pub revision: Revision,
    pub before: Option<Version>,
    pub after: Option<Version>,
}

enum Held {
    Block(Arc<RowBlock>),
    Image(Arc<Updates>),
}

#[derive(Clone, Copy)]
struct Picked {
    id: u64,
    source: u32,
    row: u32,
}

/// Rows that one scan read together.
pub struct RowGroup {
    sources: Vec<Held>,
    picked: Vec<Picked>,
    #[cfg(feature = "fault-injection")]
    rows_converted: Arc<AtomicU64>,
}

impl RowGroup {
    pub fn len(&self) -> usize {
        self.picked.len()
    }

    pub fn is_empty(&self) -> bool {
        self.picked.is_empty()
    }

    fn source(&self, at: u32) -> (&[FieldId], &[DataType], &[Value]) {
        match &self.sources[at as usize] {
            Held::Block(rows) => (&rows.fields, &rows.types, &rows.values),
            Held::Image(rows) => (&rows.fields, &rows.types, &rows.values),
        }
    }

    /// The rows in row order.
    pub fn rows(&self) -> impl Iterator<Item = (RowId, Row<'_>)> {
        self.picked.iter().map(|picked| {
            let (fields, _, values) = self.source(picked.source);
            let at = picked.row as usize * fields.len();
            let row = Row {
                fields,
                values: &values[at..at + fields.len()],
            };
            (RowId(picked.id), row)
        })
    }

    /// Gives every row exactly the columns of `table`. The rows of an update share a
    /// block with rows that this group did not pick, so only the picked ones are read.
    pub fn project(&mut self, table: &Table) {
        let as_stored = (0..self.sources.len() as u32).all(|at| {
            let (fields, types, _) = self.source(at);
            matches(table, fields, types)
        });
        if as_stored {
            return;
        }
        let mut values = Vec::with_capacity(self.picked.len() * table.columns.len());
        for (_, row) in self.rows() {
            values.extend(table.columns.iter().map(|column| value_of(row, column)));
        }
        #[cfg(feature = "fault-injection")]
        self.rows_converted
            .fetch_add(self.picked.len() as u64, Relaxed);
        self.sources = vec![Held::Block(Arc::new(RowBlock {
            first_row_id: 0,
            fields: table.columns.iter().map(|c| c.id).collect(),
            types: table.columns.iter().map(|c| c.data_type).collect(),
            values,
        }))];
        for (at, picked) in self.picked.iter_mut().enumerate() {
            (picked.source, picked.row) = (0, at as u32);
        }
    }
}

enum Source {
    /// The next block of data in memory.
    Memory(Arc<TableData>, usize),
    /// A table or column that was dropped, which the log still holds.
    Log(Arc<LogSource>),
    Done,
}

/// One read of a table at a revision.
pub struct Scan {
    table: TableId,
    revision: Revision,
    source: Source,
    #[cfg(feature = "fault-injection")]
    rows_read: Arc<AtomicU64>,
    #[cfg(feature = "fault-injection")]
    rows_converted: Arc<AtomicU64>,
}

impl Scan {
    /// The next rows, or `None` after the last.
    pub fn next_group(&mut self) -> Result<Option<RowGroup>, Error> {
        loop {
            let (data, at) = match &mut self.source {
                Source::Memory(data, at) => (data, at),
                Source::Log(log) => {
                    let data = log.table_at(self.table, self.revision)?;
                    self.source = Source::Memory(data, 0);
                    continue;
                }
                Source::Done => return Ok(None),
            };
            let Some(block) = data.blocks.get(*at) else {
                self.source = Source::Done;
                return Ok(None);
            };
            *at += 1;
            let mut group = RowGroup {
                sources: vec![Held::Block(block.rows.clone())],
                picked: Vec::with_capacity(block.len()),
                #[cfg(feature = "fault-injection")]
                rows_converted: self.rows_converted.clone(),
            };
            for row in 0..block.len() {
                let id = block.first() + row as u64;
                let (source, row) = match data.seen(block, row, self.revision) {
                    None => continue,
                    Some(Stored::Block(_, row)) => (0, row),
                    Some(Stored::Image(rows, row, _)) => {
                        let last = group.sources.last();
                        if !matches!(last, Some(Held::Image(held)) if Arc::ptr_eq(held, rows)) {
                            group.sources.push(Held::Image(rows.clone()));
                        }
                        (group.sources.len() as u32 - 1, row)
                    }
                };
                group.picked.push(Picked {
                    id,
                    source,
                    row: row as u32,
                });
            }
            if group.is_empty() {
                continue;
            }
            #[cfg(feature = "fault-injection")]
            self.rows_read.fetch_add(group.len() as u64, Relaxed);
            return Ok(Some(group));
        }
    }

    /// The row groups that the scan reads; `None` without data files.
    pub fn groups(&self) -> Result<Option<ScanGroups>, Error> {
        Ok(None)
    }
}

fn missing(id: RowId) -> Error {
    Error::new(
        ErrorCode::Corrupt,
        format!("row {id} has no current version"),
    )
    .with("row", id)
}

/// The current versions of chosen rows.
pub struct Rows {
    data: Option<Arc<TableData>>,
    head: Revision,
    /// Descending, so that the next one is the last.
    ids: Vec<RowId>,
}

impl Rows {
    /// The next version; an ID without a current one is an error.
    #[expect(
        clippy::should_implement_trait,
        reason = "a failed read ends it, so it is no iterator"
    )]
    pub fn next(&mut self) -> Result<Option<Version>, Error> {
        let Some(id) = self.ids.pop() else {
            return Ok(None);
        };
        let found = self.data.as_ref().and_then(|data| data.at(id.0, self.head));
        found
            .map(|row| Some(row.version(id.0)))
            .ok_or_else(|| missing(id))
    }
}

/// Where one version of a row is stored, kept apart from the table that holds it.
enum Place {
    Block(Arc<Block>, usize),
    Image(Arc<Updates>, usize, Revision),
}

impl Place {
    fn image(ended: &Ended) -> Option<Place> {
        let (rows, row) = ended.image.as_ref()?;
        Some(Place::Image(rows.clone(), *row as usize, ended.at))
    }

    fn version(&self, id: u64) -> Version {
        match self {
            Place::Block(block, row) => Stored::Block(block, *row),
            Place::Image(rows, row, created) => Stored::Image(rows, *row, *created),
        }
        .version(id)
    }
}

/// One change not yet returned: the row, the revision and its two versions.
struct Found {
    id: u64,
    revision: Revision,
    before: Option<Place>,
    after: Option<Place>,
}

/// What the commits after `from`, up to `to`, changed in the rows of `data`; each
/// version of a row is visited once.
fn changed(data: &TableData, from: Revision, to: Revision, found: &mut Vec<Found>) {
    let within = |at: Revision| at > from && at <= to;
    for block in &data.blocks {
        for row in 0..block.len() {
            let id = block.first() + row as u64;
            let created = block.created(row);
            let origin = || Place::Block(block.clone(), row);
            // Whether a later version is of the revision that created the row.
            let mut replaced = false;
            let mut next = get(&data.changed, &id);
            while let Some(ended) = next {
                next = ended.previous.as_ref();
                replaced |= ended.at == created;
                if !within(ended.at) {
                    continue;
                }
                let before = match next {
                    Some(previous) => Place::image(previous),
                    None => (created < ended.at).then(origin),
                };
                let after = Place::image(ended);
                // A row that a draft inserted and removed was never there.
                if before.is_some() || after.is_some() {
                    found.push(Found {
                        id,
                        revision: ended.at,
                        before,
                        after,
                    });
                }
            }
            if within(created) && !replaced {
                found.push(Found {
                    id,
                    revision: created,
                    before: None,
                    after: Some(origin()),
                });
            }
        }
    }
}

/// The changes of rows between two revisions.
pub struct Changes {
    table: TableId,
    from: Revision,
    to: Revision,
    /// The newest revision of the log; what a draft holds above it is in memory.
    base: Revision,
    catalog: Arc<Catalog>,
    data: Option<Arc<TableData>>,
    log: Option<Arc<LogSource>>,
    /// The changes not yet returned, the next one last.
    found: Option<Vec<Found>>,
}

impl Changes {
    fn find(&self) -> Result<Vec<Found>, Error> {
        let mut found = Vec::new();
        let (table, from, to) = (self.table, self.from, self.to);
        let Some((created, dropped)) = self.catalog.lifetime(table) else {
            return Ok(found);
        };
        // Memory lacks the rows of a dropped table and the values of a dropped column.
        let lost = dropped.is_some() || self.catalog.dropped_column(table, from, to);
        let mut logged = from;
        if let Some(log) = self.log.as_ref().filter(|_| lost) {
            let ended = dropped.filter(|&at| from < at && at <= to);
            let before_drop = dropped.map_or(to, |at| Revision(at.0 - 1));
            let upto = to.min(self.base).min(before_drop);
            if created <= upto && (from < upto || ended.is_some()) {
                let data = log.table_at(table, upto)?;
                changed(&data, from, upto, &mut found);
                // The drop ends every row that was there before it.
                if let Some(revision) = ended {
                    let rows = data.visible(Revision(revision.0 - 1));
                    found.extend(rows.map(|(id, row)| Found {
                        id,
                        revision,
                        before: Some(row.place()),
                        after: None,
                    }));
                }
            }
            logged = from.max(self.base);
        }
        if let Some(data) = &self.data {
            changed(data, logged, to, &mut found);
        }
        found.sort_unstable_by_key(|change| std::cmp::Reverse((change.id, change.revision)));
        Ok(found)
    }

    /// The next change.
    #[expect(
        clippy::should_implement_trait,
        reason = "a failed read ends it, so it is no iterator"
    )]
    pub fn next(&mut self) -> Result<Option<Change>, Error> {
        if self.found.is_none() {
            self.found = Some(self.find()?);
        }
        let change = self.found.as_mut().and_then(Vec::pop);
        Ok(change.map(|change| Change {
            id: RowId(change.id),
            revision: change.revision,
            before: change.before.map(|place| place.version(change.id)),
            after: change.after.map(|place| place.version(change.id)),
        }))
    }
}

/// What the reads of one root are made of.
pub(crate) struct Reading<'a> {
    pub data: Option<&'a Arc<TableData>>,
    pub catalog: &'a Arc<Catalog>,
    pub log: Option<&'a Arc<LogSource>>,
    pub head: Revision,
    /// The newest committed revision, which the log ends at.
    pub base: Revision,
    #[cfg(feature = "fault-injection")]
    pub rows_read: &'a Arc<AtomicU64>,
    #[cfg(feature = "fault-injection")]
    pub rows_converted: &'a Arc<AtomicU64>,
}

impl Reading<'_> {
    /// The log, when what a read asks for is no longer in memory.
    fn dropped(&self, table: TableId, fields: &[FieldId]) -> Option<&Arc<LogSource>> {
        let gone = match self.catalog.table(table) {
            Some(table) => fields.iter().any(|&f| table.column_by_id(f).is_none()),
            None => true,
        };
        self.log.filter(|_| gone)
    }

    pub fn scan(&self, table: TableId, revision: Revision, fields: &[FieldId]) -> Scan {
        let source = match (self.dropped(table, fields), self.data) {
            (Some(log), _) => Source::Log(log.clone()),
            (None, Some(data)) => Source::Memory(data.clone(), 0),
            (None, None) => Source::Done,
        };
        Scan {
            table,
            revision,
            source,
            #[cfg(feature = "fault-injection")]
            rows_read: self.rows_read.clone(),
            #[cfg(feature = "fault-injection")]
            rows_converted: self.rows_converted.clone(),
        }
    }

    pub fn rows(&self, ids: &[RowId]) -> Rows {
        let mut ids = ids.to_vec();
        ids.sort_unstable_by(|a, b| b.cmp(a));
        Rows {
            data: self.data.cloned(),
            head: self.head,
            ids,
        }
    }

    pub fn changes(&self, table: TableId, from: Revision, to: Revision) -> Changes {
        Changes {
            table,
            from,
            to,
            base: self.base,
            catalog: self.catalog.clone(),
            data: self.data.cloned(),
            log: self.log.cloned(),
            found: None,
        }
    }

    /// The row at `revision` whose `fields` hold `values`.
    pub fn lookup(
        &self,
        table: TableId,
        fields: &[FieldId],
        values: &[Value],
        revision: Revision,
    ) -> Result<Option<Version>, Error> {
        // A NULL equals nothing.
        if values.iter().any(Value::is_null) {
            return Ok(None);
        }
        // The key entries hold the current rows.
        if revision == self.head
            && let Some(data) = self.data
            && let Some(target) = data.targets.iter().position(|t| t.fields == fields)
        {
            let found = data.holder(target, values);
            return Ok(found.and_then(|id| data.at(id, self.head).map(|row| row.version(id))));
        }
        let then = self.catalog.at(revision)?;
        let Some(then) = then.table(table) else {
            return Ok(None);
        };
        // A row has every column that it had then, also one that has been dropped.
        let lost = self.catalog.table(table).is_none()
            || self.catalog.dropped_column(table, revision, revision);
        let data = match (self.log.filter(|_| lost), self.data) {
            (Some(log), _) => log.table_at(table, revision)?,
            (None, Some(data)) => data.clone(),
            (None, None) => return Ok(None),
        };
        let equal = |row: Row<'_>| {
            fields.iter().zip(values).all(|(&field, value)| {
                then.column_by_id(field)
                    .is_some_and(|c| value_of(row, c).compare(value) == Some(Ordering::Equal))
            })
        };
        let mut rows = data.visible(revision);
        let found = rows.find(|(_, row)| equal(row.row()));
        Ok(found.map(|(id, row)| row.version(id)))
    }
}
