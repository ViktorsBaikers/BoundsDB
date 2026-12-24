//! The operations of a commit frame and of a checkpoint.

use std::sync::Arc;

use boundsdb_catalog::{Change, Check, ColumnDef, Index, Key, Table, View};
use boundsdb_types::{
    ConstraintId, DataType, Error, ErrorCode, Expr, FieldId, Reader, Revision, RowId, TableId,
    TransactionId, Value, limits,
};

use crate::history_ops::{self, HistoryOp};

/// Rows of one `InsertRows`, and identities of one `Identities`.
pub const MAX_BATCH: usize = 65_536;

/// Rows inserted together, shared by the frame and the committed state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowBlock {
    pub first_row_id: u64,
    /// In ascending field ID.
    pub fields: Vec<FieldId>,
    pub types: Vec<DataType>,
    /// Row by row, `fields.len()` to a row.
    pub values: Vec<Value>,
}

impl RowBlock {
    pub fn len(&self) -> usize {
        self.values.len() / self.fields.len().max(1)
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Bytes of the payload that precede the values.
    pub fn header_len(columns: usize) -> usize {
        4 + 1 + 8 + 2 + 7 * columns + 4
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Change(Change),
    InsertRows {
        table: TableId,
        rows: Arc<RowBlock>,
    },
    /// The complete new images of rows.
    UpdateRows {
        table: TableId,
        rows: Arc<Updates>,
    },
    DeleteRows {
        table: TableId,
        /// Ascending.
        ids: Arc<[RowId]>,
    },
    /// Tags 17 to 28.
    History(HistoryOp),
    /// Checkpoint only.
    Identities(Vec<(TransactionId, Revision)>),
    /// Checkpoint only, first operation.
    Counters {
        next_object_id: u32,
        catalog_version: u64,
    },
}

impl Op {
    /// Whether a frame of format 1.0 may hold it: the tags 1 to 8 that 1.0 knows.
    pub fn fits_format_1_0(&self) -> bool {
        match self {
            Op::Change(change) => matches!(
                change,
                Change::CreateTable { .. }
                    | Change::DropTable(_)
                    | Change::RenameTable(..)
                    | Change::RenameColumn(..)
                    | Change::DropColumn(..)
            ),
            Op::InsertRows { .. } | Op::Identities(_) | Op::Counters { .. } => true,
            _ => false,
        }
    }
}

/// New images of rows of one `UpdateRows`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Updates {
    /// Every live field, ascending.
    pub fields: Vec<FieldId>,
    pub types: Vec<DataType>,
    /// Ascending.
    pub ids: Vec<RowId>,
    /// Row by row, `fields.len()` to a row.
    pub values: Vec<Value>,
}

impl Updates {
    /// Bytes of the payload that precede the rows.
    pub fn header_len(columns: usize) -> usize {
        4 + 1 + 2 + 7 * columns + 4
    }
}

pub(crate) fn damaged(why: &str) -> Error {
    Error::new(ErrorCode::Corrupt, why)
}

pub(crate) fn put_u16(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(&(value as u16).to_le_bytes());
}

pub(crate) fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

pub(crate) fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

pub(crate) fn put_name(out: &mut Vec<u8>, name: &str) {
    put_u16(out, name.len());
    out.extend_from_slice(name.as_bytes());
}

pub(crate) fn name(from: &mut Reader<'_>) -> Result<String, Error> {
    let length = from.count(limits::MAX_IDENTIFIER_BYTES)?;
    if length == 0 {
        return Err(damaged("a name is empty"));
    }
    let bytes = from.take(length)?.to_vec();
    String::from_utf8(bytes).map_err(|_| damaged("a name is not UTF-8"))
}

fn put_table(out: &mut Vec<u8>, table: &Table, next_row_id: u64) {
    put_u32(out, table.id.0);
    put_name(out, &table.name);
    put_u32(out, table.next_field_id);
    put_u64(out, next_row_id);
    put_u16(out, table.columns.len());
    for column in &table.columns {
        put_u32(out, column.id.0);
        put_name(out, &column.name);
        out.extend_from_slice(&column.data_type.code());
        out.push(u8::from(column.nullable));
    }
    put_u16(out, table.keys.len());
    for key in &table.keys {
        put_u32(out, key.id.0);
        out.push(if key.primary { 1 } else { 2 });
        put_u16(out, key.fields.len());
        key.fields.iter().for_each(|field| put_u32(out, field.0));
    }
    put_u16(out, table.checks.len());
    for check in &table.checks {
        put_u32(out, check.id.0);
        let mut expr = Vec::new();
        check.expr.encode(&mut expr);
        put_u32(out, expr.len() as u32);
        out.extend_from_slice(&expr);
    }
}

pub(crate) fn flag(from: &mut Reader<'_>) -> Result<bool, Error> {
    match from.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(damaged("a flag is not 0 or 1")),
    }
}

fn put_optional(out: &mut Vec<u8>, value: Option<&Value>) {
    value.unwrap_or(&Value::Null).encode(out);
}

fn optional(from: &mut Reader<'_>, data_type: DataType) -> Result<Option<Value>, Error> {
    let value = Value::decode(from, data_type)?;
    Ok((!value.is_null()).then_some(value))
}

fn optional_len(value: Option<&Value>) -> usize {
    value.map_or(1, Value::encoded_len)
}

/// Field IDs with a count; `ascending` where their order says nothing.
fn put_fields(out: &mut Vec<u8>, fields: &[FieldId]) {
    put_u16(out, fields.len());
    fields.iter().for_each(|field| put_u32(out, field.0));
}

fn fields(from: &mut Reader<'_>, max: usize, ascending: bool) -> Result<Vec<FieldId>, Error> {
    let mut fields: Vec<FieldId> = Vec::new();
    for _ in 0..from.count(max)? {
        let field = FieldId(from.u32()?);
        if ascending && fields.last().is_some_and(|&last| last >= field) {
            return Err(damaged("fields are out of order"));
        }
        fields.push(field);
    }
    if fields.is_empty() {
        return Err(damaged("a field list is empty"));
    }
    Ok(fields)
}

/// The tag of a catalog operation.
fn change_tag(change: &Change) -> u8 {
    match change {
        Change::CreateTable { .. } => 1,
        Change::DropTable(_) => 2,
        Change::RenameTable(..) => 3,
        Change::RenameColumn(..) => 4,
        Change::DropColumn(..) => 5,
        Change::AddColumn { .. } => 11,
        Change::ColumnState { .. } => 12,
        Change::CreateIndex(_) => 13,
        Change::DropIndex(_) => 14,
        Change::CreateView(_) => 15,
        Change::DropView(_) => 16,
    }
}

pub(crate) fn change_len(change: &Change) -> usize {
    match change {
        Change::CreateTable { table, .. } => table_len(table),
        Change::DropTable(_) | Change::DropIndex(_) | Change::DropView(_) => 4,
        Change::RenameTable(_, name) => 6 + name.len(),
        Change::RenameColumn(_, _, name) => 10 + name.len(),
        Change::DropColumn(..) => 8,
        Change::AddColumn { column, .. } => {
            14 + column.name.len() + optional_len(column.default.as_ref())
        }
        Change::ColumnState {
            default, missing, ..
        } => 12 + optional_len(default.as_ref()) + optional_len(missing.as_ref()),
        Change::CreateIndex(index) => 13 + index.name.len() + 4 * index.fields.len(),
        Change::CreateView(view) => 16 + view.name.len() + 4 * view.fields.len() + view.text.len(),
    }
}

/// Appends the payload of a catalog operation.
fn put_change(out: &mut Vec<u8>, change: &Change) {
    match change {
        Change::CreateTable { table, next_row_id } => put_table(out, table, *next_row_id),
        Change::DropTable(id) => put_u32(out, id.0),
        Change::RenameTable(id, name) => {
            put_u32(out, id.0);
            put_name(out, name);
        }
        Change::RenameColumn(id, field, name) => {
            put_u32(out, id.0);
            put_u32(out, field.0);
            put_name(out, name);
        }
        Change::DropColumn(id, field) => {
            put_u32(out, id.0);
            put_u32(out, field.0);
        }
        Change::AddColumn { table, column } => {
            put_u32(out, table.0);
            put_u32(out, column.id.0);
            put_name(out, &column.name);
            out.extend_from_slice(&column.data_type.code());
            out.push(u8::from(column.nullable));
            put_optional(out, column.default.as_ref());
        }
        Change::ColumnState {
            table,
            field,
            data_type,
            nullable,
            default,
            missing,
        } => {
            put_u32(out, table.0);
            put_u32(out, field.0);
            out.extend_from_slice(&data_type.code());
            out.push(u8::from(*nullable));
            put_optional(out, default.as_ref());
            put_optional(out, missing.as_ref());
        }
        Change::CreateIndex(index) => {
            put_u32(out, index.id);
            put_u32(out, index.table.0);
            out.push(u8::from(index.unique));
            put_name(out, &index.name);
            put_fields(out, &index.fields);
        }
        Change::DropIndex(id) | Change::DropView(id) => put_u32(out, *id),
        Change::CreateView(view) => {
            put_u32(out, view.id);
            put_name(out, &view.name);
            put_u32(out, view.table.0);
            put_fields(out, &view.fields);
            put_u32(out, view.text.len() as u32);
            out.extend_from_slice(view.text.as_bytes());
        }
    }
}

/// Reads the payload of the catalog operation of `tag`.
fn change(tag: u8, from: &mut Reader<'_>) -> Result<Change, Error> {
    Ok(match tag {
        1 => table(from)?,
        2 => Change::DropTable(TableId(from.u32()?)),
        3 => {
            let id = TableId(from.u32()?);
            Change::RenameTable(id, name(from)?)
        }
        4 => {
            let id = TableId(from.u32()?);
            let field = FieldId(from.u32()?);
            Change::RenameColumn(id, field, name(from)?)
        }
        5 => {
            let id = TableId(from.u32()?);
            Change::DropColumn(id, FieldId(from.u32()?))
        }
        11 => {
            let table = TableId(from.u32()?);
            let id = FieldId(from.u32()?);
            let name = name(from)?;
            let data_type = from.data_type()?;
            let nullable = flag(from)?;
            let default = optional(from, data_type)?;
            let column = ColumnDef {
                id,
                name,
                data_type,
                nullable,
                missing: default.clone(),
                default,
            };
            Change::AddColumn { table, column }
        }
        12 => {
            let table = TableId(from.u32()?);
            let field = FieldId(from.u32()?);
            let data_type = from.data_type()?;
            Change::ColumnState {
                table,
                field,
                data_type,
                nullable: flag(from)?,
                default: optional(from, data_type)?,
                missing: optional(from, data_type)?,
            }
        }
        13 => Change::CreateIndex(Index {
            id: from.u32()?,
            table: TableId(from.u32()?),
            unique: flag(from)?,
            name: name(from)?,
            fields: fields(from, limits::MAX_KEY_COLUMNS, false)?,
        }),
        14 => Change::DropIndex(from.u32()?),
        15 => {
            let id = from.u32()?;
            let view_name = name(from)?;
            let table = TableId(from.u32()?);
            let fields = fields(from, limits::MAX_COLUMNS, true)?;
            let length = from.u32()? as usize;
            if length > limits::MAX_STATEMENT_BYTES {
                return Err(damaged("the text of a view passes its limit"));
            }
            let text = String::from_utf8(from.take(length)?.to_vec())
                .map_err(|_| damaged("the text of a view is not UTF-8"))?;
            Change::CreateView(View {
                id,
                name: view_name,
                table,
                fields,
                text,
            })
        }
        16 => Change::DropView(from.u32()?),
        _ => return Err(damaged("an unknown operation")),
    })
}

/// Appends a catalog operation as `tag, length, payload`.
pub(crate) fn encode_change(change: &Change, out: &mut Vec<u8>) {
    framed(change_tag(change), out, |out| put_change(out, change));
}

fn framed(tag: u8, out: &mut Vec<u8>, payload: impl FnOnce(&mut Vec<u8>)) {
    out.push(tag);
    let start = out.len();
    put_u32(out, 0);
    payload(out);
    let length = (out.len() - start - 4) as u32;
    out[start..start + 4].copy_from_slice(&length.to_le_bytes());
}

/// Reads one catalog operation of `tag, length, payload`.
pub(crate) fn decode_change(from: &mut Reader<'_>) -> Result<Change, Error> {
    let tag = from.u8()?;
    let mut payload = Reader::new(from.bytes(limits::MAX_TRANSACTION_BYTES)?);
    let found = change(tag, &mut payload)?;
    if !payload.is_empty() {
        return Err(damaged("an operation is longer than its fields"));
    }
    Ok(found)
}

fn table(from: &mut Reader<'_>) -> Result<Change, Error> {
    let id = TableId(from.u32()?);
    let table_name = name(from)?;
    let next_field_id = from.u32()?;
    let next_row_id = from.u64()?;
    let mut columns = Vec::new();
    for _ in 0..from.count(limits::MAX_COLUMNS)? {
        columns.push(ColumnDef {
            id: FieldId(from.u32()?),
            name: name(from)?,
            data_type: from.data_type()?,
            nullable: flag(from)?,
            default: None,
            missing: None,
        });
    }
    let mut keys = Vec::new();
    for _ in 0..from.count(limits::MAX_KEYS)? {
        let id = ConstraintId(from.u32()?);
        let primary = match from.u8()? {
            1 => true,
            2 => false,
            _ => return Err(damaged("an unknown key kind")),
        };
        let mut fields = Vec::new();
        for _ in 0..from.count(limits::MAX_KEY_COLUMNS)? {
            fields.push(FieldId(from.u32()?));
        }
        keys.push(Key {
            id,
            primary,
            fields,
        });
    }
    let mut checks = Vec::new();
    for _ in 0..from.count(limits::MAX_CHECKS)? {
        let id = ConstraintId(from.u32()?);
        let mut bytes = Reader::new(from.bytes(limits::MAX_TRANSACTION_BYTES)?);
        let expr = Expr::decode(&mut bytes)?;
        if !bytes.is_empty() {
            return Err(damaged("bytes follow an expression"));
        }
        if !expr.well_typed() {
            return Err(damaged("an expression is ill-typed"));
        }
        checks.push(Check { id, expr });
    }
    Ok(Change::CreateTable {
        table: Table {
            id,
            name: table_name,
            next_field_id,
            columns,
            keys,
            checks,
        },
        next_row_id,
    })
}

fn table_len(table: &Table) -> usize {
    let columns = table.columns.iter().map(|c| 10 + c.name.len());
    let keys = table.keys.iter().map(|key| 7 + 4 * key.fields.len());
    let checks = table.checks.iter().map(|c| 8 + c.expr.encoded_len());
    24 + table.name.len() + columns.sum::<usize>() + keys.sum::<usize>() + checks.sum::<usize>()
}

/// The length of what `encode_op` appends, without writing it.
pub fn encoded_len(op: &Op) -> usize {
    5 + match op {
        Op::Change(change) => change_len(change),
        Op::InsertRows { rows, .. } => {
            let values = rows.values.iter().map(Value::encoded_len);
            RowBlock::header_len(rows.fields.len()) + values.sum::<usize>()
        }
        Op::UpdateRows { rows, .. } => {
            let values = rows.values.iter().map(Value::encoded_len);
            Updates::header_len(rows.fields.len()) + 8 * rows.ids.len() + values.sum::<usize>()
        }
        Op::DeleteRows { ids, .. } => 8 + 8 * ids.len(),
        Op::History(history) => history_ops::encoded_len(history),
        Op::Identities(pairs) => 4 + 24 * pairs.len(),
        Op::Counters { .. } => 12,
    }
}

/// Appends an `InsertRows` up to its values: tag, payload length, table, codec,
/// first row ID, the columns and the row count. The `rows` rows of
/// `value_bytes` encoded bytes have to follow.
pub fn encode_rows_prefix(
    table: TableId,
    first_row_id: u64,
    columns: impl ExactSizeIterator<Item = (FieldId, DataType)>,
    rows: usize,
    value_bytes: usize,
    out: &mut Vec<u8>,
) {
    out.push(6);
    put_u32(
        out,
        (RowBlock::header_len(columns.len()) + value_bytes) as u32,
    );
    put_u32(out, table.0);
    out.push(0);
    put_u64(out, first_row_id);
    put_u16(out, columns.len());
    for (field, data_type) in columns {
        put_u32(out, field.0);
        out.extend_from_slice(&data_type.code());
    }
    put_u32(out, rows as u32);
}

/// Appends `tag, length, payload`.
pub fn encode_op(op: &Op, out: &mut Vec<u8>) {
    match op {
        Op::Change(change) => encode_change(change, out),
        Op::InsertRows { table, rows } => {
            let values = rows.values.iter().map(Value::encoded_len).sum();
            let columns = rows.fields.iter().copied().zip(rows.types.iter().copied());
            encode_rows_prefix(*table, rows.first_row_id, columns, rows.len(), values, out);
            rows.values.iter().for_each(|value| value.encode(out));
        }
        Op::UpdateRows { table, rows } => framed(9, out, |out| {
            put_u32(out, table.0);
            out.push(0);
            put_u16(out, rows.fields.len());
            for (field, data_type) in rows.fields.iter().zip(&rows.types) {
                put_u32(out, field.0);
                out.extend_from_slice(&data_type.code());
            }
            put_u32(out, rows.ids.len() as u32);
            let width = rows.fields.len();
            for (id, values) in rows.ids.iter().zip(rows.values.chunks_exact(width)) {
                put_u64(out, id.0);
                values.iter().for_each(|value| value.encode(out));
            }
        }),
        Op::DeleteRows { table, ids } => framed(10, out, |out| {
            put_u32(out, table.0);
            put_u32(out, ids.len() as u32);
            ids.iter().for_each(|id| put_u64(out, id.0));
        }),
        Op::History(history) => framed(history_ops::tag(history), out, |out| {
            history_ops::put(out, history);
        }),
        Op::Identities(pairs) => framed(7, out, |out| {
            put_u32(out, pairs.len() as u32);
            for (id, revision) in pairs {
                out.extend_from_slice(&id.0);
                put_u64(out, revision.0);
            }
        }),
        Op::Counters {
            next_object_id,
            catalog_version,
        } => framed(8, out, |out| {
            put_u32(out, *next_object_id);
            put_u64(out, *catalog_version);
        }),
    }
}

/// The table and the columns of rows.
fn columns(from: &mut Reader<'_>, count: usize) -> Result<(Vec<FieldId>, Vec<DataType>), Error> {
    let mut fields: Vec<FieldId> = Vec::new();
    let mut types = Vec::new();
    for _ in 0..count {
        let field = FieldId(from.u32()?);
        if fields.last().is_some_and(|&last| last >= field) {
            return Err(damaged("row fields are out of order"));
        }
        fields.push(field);
        types.push(from.data_type()?);
    }
    Ok((fields, types))
}

/// Refuses a count of rows that no commit writes, before a value is decoded.
fn row_bound(count: usize, columns: usize) -> Result<(), Error> {
    if count > MAX_BATCH || count == 0 || columns == 0 {
        return Err(damaged("a row or field count is out of range"));
    }
    // A stored value costs 32 bytes or more (A4), so no commit wrote more in one operation: a
    // NULL is one byte here, and replay charges one operation before it decodes the next.
    if (count * columns) as u64 > limits::MAX_HELD_BYTES / 32 {
        return Err(damaged("more values than a store can hold"));
    }
    Ok(())
}

fn update_rows(from: &mut Reader<'_>) -> Result<Op, Error> {
    let table = TableId(from.u32()?);
    if from.u8()? != 0 {
        return Err(damaged("an unknown row codec"));
    }
    let width = from.count(limits::MAX_COLUMNS)?;
    let (fields, types) = columns(from, width)?;
    let count = from.u32()? as usize;
    row_bound(count, width)?;
    let mut ids: Vec<RowId> = Vec::new();
    let mut values = Vec::new();
    for _ in 0..count {
        let id = RowId(from.u64()?);
        if ids.last().is_some_and(|&last| last >= id) {
            return Err(damaged("row IDs are out of order"));
        }
        ids.push(id);
        for &data_type in &types {
            values.push(Value::decode(from, data_type)?);
        }
    }
    ids.shrink_to_fit();
    values.shrink_to_fit();
    let rows = Arc::new(Updates {
        fields,
        types,
        ids,
        values,
    });
    Ok(Op::UpdateRows { table, rows })
}

fn delete_rows(from: &mut Reader<'_>) -> Result<Op, Error> {
    let table = TableId(from.u32()?);
    let count = from.u32()? as usize;
    if count > MAX_BATCH || count == 0 {
        return Err(damaged("a row count is out of range"));
    }
    let mut ids: Vec<RowId> = Vec::new();
    for _ in 0..count {
        let id = RowId(from.u64()?);
        if ids.last().is_some_and(|&last| last >= id) {
            return Err(damaged("row IDs are out of order"));
        }
        ids.push(id);
    }
    let ids = ids.into();
    Ok(Op::DeleteRows { table, ids })
}

fn insert_rows(from: &mut Reader<'_>) -> Result<Op, Error> {
    let table = TableId(from.u32()?);
    if from.u8()? != 0 {
        return Err(damaged("an unknown row codec"));
    }
    let first_row_id = from.u64()?;
    let width = from.count(limits::MAX_COLUMNS)?;
    let (fields, types) = columns(from, width)?;
    let count = from.u32()? as usize;
    row_bound(count, width)?;
    let mut values = Vec::new();
    for _ in 0..count {
        for &data_type in &types {
            values.push(Value::decode(from, data_type)?);
        }
    }
    // The committed state keeps this vector, and its charge counts no spare capacity.
    values.shrink_to_fit();
    let rows = Arc::new(RowBlock {
        first_row_id,
        fields,
        types,
        values,
    });
    Ok(Op::InsertRows { table, rows })
}

fn op(tag: u8, from: &mut Reader<'_>) -> Result<Op, Error> {
    Ok(match tag {
        1..=5 | 11..=16 => Op::Change(change(tag, from)?),
        6 => insert_rows(from)?,
        9 => update_rows(from)?,
        10 => delete_rows(from)?,
        17..=28 => Op::History(history_ops::decode(tag, from)?),
        7 => {
            let count = from.u32()? as usize;
            if count > MAX_BATCH {
                return Err(damaged("a count passes its limit"));
            }
            let mut pairs = Vec::new();
            for _ in 0..count {
                let id = TransactionId(from.array()?);
                pairs.push((id, Revision(from.u64()?)));
            }
            Op::Identities(pairs)
        }
        8 => Op::Counters {
            next_object_id: from.u32()?,
            catalog_version: from.u64()?,
        },
        _ => return Err(damaged("an unknown operation")),
    })
}

/// Reads exactly `count` operations that fill `body`, one at a time, so that
/// each can be applied before the next is decoded. It ends at its first error.
pub fn read_ops(body: &[u8], count: usize) -> impl Iterator<Item = Result<Op, Error>> {
    let mut from = Reader::new(body);
    let mut left = Some(count);
    std::iter::from_fn(move || match left? {
        0 => {
            left = None;
            (!from.is_empty()).then(|| Err(damaged("bytes follow the last operation")))
        }
        more => {
            let found = next(&mut from);
            left = found.is_ok().then(|| more - 1);
            Some(found)
        }
    })
}

fn next(from: &mut Reader<'_>) -> Result<Op, Error> {
    let tag = from.u8()?;
    let mut payload = Reader::new(from.bytes(limits::MAX_FRAME_BYTES)?);
    let found = op(tag, &mut payload)?;
    if !payload.is_empty() {
        return Err(damaged("an operation is longer than its fields"));
    }
    Ok(found)
}

/// Reads exactly `count` operations that fill `body`.
pub fn decode_ops(body: &[u8], count: usize) -> Result<Vec<Op>, Error> {
    read_ops(body, count).collect()
}
