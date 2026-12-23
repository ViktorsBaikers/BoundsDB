//! The operations of a commit frame and of a checkpoint.

use std::sync::Arc;

use boundsdb_catalog::{Change, Check, ColumnDef, Key, Table};
use boundsdb_types::{
    ConstraintId, DataType, Error, ErrorCode, Expr, FieldId, Reader, Revision, TableId,
    TransactionId, Value, limits,
};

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
    /// Checkpoint only.
    Identities(Vec<(TransactionId, Revision)>),
    /// Checkpoint only, first operation.
    Counters {
        next_object_id: u32,
        catalog_version: u64,
    },
}

fn damaged(why: &str) -> Error {
    Error::new(ErrorCode::Corrupt, why)
}

fn put_u16(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(&(value as u16).to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_name(out: &mut Vec<u8>, name: &str) {
    put_u16(out, name.len());
    out.extend_from_slice(name.as_bytes());
}

fn name(from: &mut Reader<'_>) -> Result<String, Error> {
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
            nullable: match from.u8()? {
                0 => false,
                1 => true,
                _ => return Err(damaged("a flag is not 0 or 1")),
            },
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
        Op::Change(Change::CreateTable { table, .. }) => table_len(table),
        Op::Change(Change::DropTable(_)) => 4,
        Op::Change(Change::RenameTable(_, name)) => 6 + name.len(),
        Op::Change(Change::RenameColumn(_, _, name)) => 10 + name.len(),
        Op::Change(Change::DropColumn(..)) => 8,
        Op::InsertRows { rows, .. } => {
            let values = rows.values.iter().map(Value::encoded_len);
            RowBlock::header_len(rows.fields.len()) + values.sum::<usize>()
        }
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
    let tag = match op {
        Op::Change(Change::CreateTable { .. }) => 1,
        Op::Change(Change::DropTable(_)) => 2,
        Op::Change(Change::RenameTable(..)) => 3,
        Op::Change(Change::RenameColumn(..)) => 4,
        Op::Change(Change::DropColumn(..)) => 5,
        Op::InsertRows { table, rows } => {
            let values = rows.values.iter().map(Value::encoded_len).sum();
            let columns = rows.fields.iter().copied().zip(rows.types.iter().copied());
            encode_rows_prefix(*table, rows.first_row_id, columns, rows.len(), values, out);
            return rows.values.iter().for_each(|value| value.encode(out));
        }
        Op::Identities(_) => 7,
        Op::Counters { .. } => 8,
    };
    out.push(tag);
    let start = out.len();
    put_u32(out, 0);
    match op {
        Op::Change(Change::CreateTable { table, next_row_id }) => {
            put_table(out, table, *next_row_id);
        }
        Op::Change(Change::DropTable(id)) => put_u32(out, id.0),
        Op::Change(Change::RenameTable(id, name)) => {
            put_u32(out, id.0);
            put_name(out, name);
        }
        Op::Change(Change::RenameColumn(id, field, name)) => {
            put_u32(out, id.0);
            put_u32(out, field.0);
            put_name(out, name);
        }
        Op::Change(Change::DropColumn(id, field)) => {
            put_u32(out, id.0);
            put_u32(out, field.0);
        }
        Op::InsertRows { .. } => unreachable!("written above"),
        Op::Identities(pairs) => {
            put_u32(out, pairs.len() as u32);
            for (id, revision) in pairs {
                out.extend_from_slice(&id.0);
                put_u64(out, revision.0);
            }
        }
        Op::Counters {
            next_object_id,
            catalog_version,
        } => {
            put_u32(out, *next_object_id);
            put_u64(out, *catalog_version);
        }
    }
    let length = (out.len() - start - 4) as u32;
    out[start..start + 4].copy_from_slice(&length.to_le_bytes());
}

fn insert_rows(from: &mut Reader<'_>) -> Result<Op, Error> {
    let table = TableId(from.u32()?);
    if from.u8()? != 0 {
        return Err(damaged("an unknown row codec"));
    }
    let first_row_id = from.u64()?;
    let columns = from.count(limits::MAX_COLUMNS)?;
    let mut fields: Vec<FieldId> = Vec::new();
    let mut types = Vec::new();
    for _ in 0..columns {
        let field = FieldId(from.u32()?);
        if fields.last().is_some_and(|&last| last >= field) {
            return Err(damaged("row fields are out of order"));
        }
        fields.push(field);
        types.push(from.data_type()?);
    }
    let count = from.u32()? as usize;
    if count > MAX_BATCH || count == 0 || columns == 0 {
        return Err(damaged("a row or field count is out of range"));
    }
    // A stored value costs 32 bytes or more (A4), so no commit wrote more in one operation: a
    // NULL is one byte here, and replay charges one operation before it decodes the next.
    if (count * columns) as u64 > limits::MAX_STORE_BYTES / 32 {
        return Err(damaged("more values than a store can hold"));
    }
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
        1 => Op::Change(table(from)?),
        2 => Op::Change(Change::DropTable(TableId(from.u32()?))),
        3 => {
            let id = TableId(from.u32()?);
            Op::Change(Change::RenameTable(id, name(from)?))
        }
        4 => {
            let id = TableId(from.u32()?);
            let field = FieldId(from.u32()?);
            Op::Change(Change::RenameColumn(id, field, name(from)?))
        }
        5 => {
            let id = TableId(from.u32()?);
            Op::Change(Change::DropColumn(id, FieldId(from.u32()?)))
        }
        6 => insert_rows(from)?,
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
    let mut payload = Reader::new(from.bytes(limits::MAX_TRANSACTION_BYTES)?);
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
