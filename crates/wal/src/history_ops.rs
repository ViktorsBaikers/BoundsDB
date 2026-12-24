//! The operations of format 1.1 that change neither rows nor the catalog, tags 17 to 28.

use boundsdb_catalog::Change;
use boundsdb_types::{
    Bound, ConstraintId, Dependency, Digest, Error, Fence, FenceReason, FieldId, Grant, GrantId,
    PinId, PreviewId, Reader, Revision, TableId, Value, limits,
};

use crate::ops::{
    change_len, damaged, decode_change, encode_change, flag, name, put_name, put_u16, put_u32,
    put_u64,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryOp {
    /// 17
    SetSource { name: String, position: Vec<u8> },
    /// 18; `fence` is `None` while the grant is current.
    RegisterGrant { grant: Grant, fence: Option<Fence> },
    /// 19, ascending by grant.
    FenceGrants(Vec<(GrantId, FenceReason)>),
    /// 20; 0 means no such limit, and `age` is in microseconds.
    SetRetention { revisions: u64, age: u64 },
    /// 21; `expires_at` is in microseconds from 1970-01-01.
    OpenPin {
        pin: PinId,
        revision: Revision,
        expires_at: u64,
    },
    /// 22
    ClosePin { pin: PinId, expired: bool },
    /// 23
    RetentionPreview {
        preview: PreviewId,
        revision: Revision,
        ranges: Vec<(Revision, Revision)>,
    },
    /// 24
    Compacted {
        preview: Option<PreviewId>,
        ranges: Vec<(Revision, Revision)>,
    },
    /// 25
    BackupCompleted { revision: Revision, digest: Digest },
    /// 26, checkpoint only.
    CatalogAt { revision: Revision, change: Change },
    /// 27, checkpoint only.
    State(State),
    /// 28, checkpoint only.
    FileRef(FileRef),
}

/// The second operation of a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub last_transaction_revision: Revision,
    pub catalog_base: Revision,
    /// 0 without a backup.
    pub backup_revision: Revision,
    pub retention_revisions: u64,
    pub retention_age: u64,
    pub next_file_id: u64,
    pub next_sequence: u64,
    pub live_bytes: u64,
    pub removed: Vec<(Revision, Revision)>,
}

/// One data file that a manifest names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileRef {
    pub file_id: u64,
    pub kind: u16,
    pub object_id: u32,
    pub source_file_id: u64,
    pub length: u64,
    pub digest: Digest,
}

pub(crate) fn tag(op: &HistoryOp) -> u8 {
    match op {
        HistoryOp::SetSource { .. } => 17,
        HistoryOp::RegisterGrant { .. } => 18,
        HistoryOp::FenceGrants(_) => 19,
        HistoryOp::SetRetention { .. } => 20,
        HistoryOp::OpenPin { .. } => 21,
        HistoryOp::ClosePin { .. } => 22,
        HistoryOp::RetentionPreview { .. } => 23,
        HistoryOp::Compacted { .. } => 24,
        HistoryOp::BackupCompleted { .. } => 25,
        HistoryOp::CatalogAt { .. } => 26,
        HistoryOp::State(_) => 27,
        HistoryOp::FileRef(_) => 28,
    }
}

/// The bytes of a grant as it is stored: what `MAX_GRANT_BYTES` counts.
pub fn grant_len(grant: &Grant) -> usize {
    let value = |value: &Value| match value.data_type() {
        None => 1,
        Some(_) => 3 + value.encoded_len(),
    };
    let bound = |bound: &Option<Bound>| 1 + bound.as_ref().map_or(1, |b| value(&b.value));
    let dependency = |dependency: &Dependency| match dependency {
        Dependency::KeyPresent { values, .. } | Dependency::KeyAbsent { values, .. } => {
            11 + values.iter().map(value).sum::<usize>()
        }
        Dependency::Range { low, high, .. } => 9 + bound(low) + bound(high),
        _ => 0,
    };
    32 + 8 + 2 + grant.dependencies.iter().map(dependency).sum::<usize>() + 26
}

/// The length of the payload.
pub(crate) fn encoded_len(op: &HistoryOp) -> usize {
    match op {
        HistoryOp::SetSource { name, position } => 4 + name.len() + position.len(),
        HistoryOp::RegisterGrant { grant, .. } => grant_len(grant),
        HistoryOp::FenceGrants(entries) => 4 + 34 * entries.len(),
        HistoryOp::SetRetention { .. } => 16,
        HistoryOp::OpenPin { .. } => 32,
        HistoryOp::ClosePin { .. } => 17,
        HistoryOp::RetentionPreview { ranges, .. } => 28 + 16 * ranges.len(),
        HistoryOp::Compacted { ranges, .. } => 20 + 16 * ranges.len(),
        HistoryOp::BackupCompleted { .. } => 40,
        HistoryOp::CatalogAt { change, .. } => 13 + change_len(change),
        HistoryOp::State(state) => 68 + 16 * state.removed.len(),
        HistoryOp::FileRef(_) => 62,
    }
}

fn put_value(out: &mut Vec<u8>, value: &Value) {
    // Its type first, so that a later widening does not change how a grant reads. No
    // type code is 0, which stands for NULL.
    match value.data_type() {
        None => out.push(0),
        Some(data_type) => {
            out.extend_from_slice(&data_type.code());
            value.encode(out);
        }
    }
}

fn put_bound(out: &mut Vec<u8>, bound: Option<&Bound>) {
    out.push(u8::from(bound.is_some_and(|b| b.inclusive)));
    put_value(out, bound.map_or(&Value::Null, |b| &b.value));
}

fn put_grant(out: &mut Vec<u8>, grant: &Grant, fence: Option<&Fence>) {
    out.extend_from_slice(&grant.id.0);
    put_u64(out, grant.revision.0);
    put_u16(out, grant.dependencies.len());
    for dependency in &grant.dependencies {
        match dependency {
            Dependency::KeyPresent {
                table,
                constraint,
                values,
            }
            | Dependency::KeyAbsent {
                table,
                constraint,
                values,
            } => {
                out.push(match dependency {
                    Dependency::KeyPresent { .. } => 1,
                    _ => 2,
                });
                put_u32(out, table.0);
                put_u32(out, constraint.0);
                put_u16(out, values.len());
                values.iter().for_each(|value| put_value(out, value));
            }
            Dependency::Range {
                table,
                field,
                low,
                high,
            } => {
                out.push(3);
                put_u32(out, table.0);
                put_u32(out, field.0);
                put_bound(out, low.as_ref());
                put_bound(out, high.as_ref());
            }
            // A kind that this build does not know cannot be built in it.
            _ => {}
        }
    }
    match fence {
        None => out.extend_from_slice(&[0; 26]),
        Some(fence) => {
            put_u64(out, fence.fenced_at.0);
            put_u64(out, fence.cause.0);
            put_u16(out, fence.reason as usize);
            put_u64(out, fence.sequence);
        }
    }
}

fn put_ranges(out: &mut Vec<u8>, ranges: &[(Revision, Revision)]) {
    put_u32(out, ranges.len() as u32);
    for (first, last) in ranges {
        put_u64(out, first.0);
        put_u64(out, last.0);
    }
}

/// Appends the payload.
pub(crate) fn put(out: &mut Vec<u8>, op: &HistoryOp) {
    match op {
        HistoryOp::SetSource { name, position } => {
            put_name(out, name);
            put_u16(out, position.len());
            out.extend_from_slice(position);
        }
        HistoryOp::RegisterGrant { grant, fence } => put_grant(out, grant, fence.as_ref()),
        HistoryOp::FenceGrants(entries) => {
            put_u32(out, entries.len() as u32);
            for (id, reason) in entries {
                out.extend_from_slice(&id.0);
                put_u16(out, *reason as usize);
            }
        }
        HistoryOp::SetRetention { revisions, age } => {
            put_u64(out, *revisions);
            put_u64(out, *age);
        }
        HistoryOp::OpenPin {
            pin,
            revision,
            expires_at,
        } => {
            out.extend_from_slice(&pin.0);
            put_u64(out, revision.0);
            put_u64(out, *expires_at);
        }
        HistoryOp::ClosePin { pin, expired } => {
            out.extend_from_slice(&pin.0);
            out.push(1 + u8::from(*expired));
        }
        HistoryOp::RetentionPreview {
            preview,
            revision,
            ranges,
        } => {
            out.extend_from_slice(&preview.0);
            put_u64(out, revision.0);
            put_ranges(out, ranges);
        }
        HistoryOp::Compacted { preview, ranges } => {
            out.extend_from_slice(&preview.map_or([0; 16], |id| id.0));
            put_ranges(out, ranges);
        }
        HistoryOp::BackupCompleted { revision, digest } => {
            put_u64(out, revision.0);
            out.extend_from_slice(digest);
        }
        HistoryOp::CatalogAt { revision, change } => {
            put_u64(out, revision.0);
            encode_change(change, out);
        }
        HistoryOp::State(state) => {
            for number in [
                state.last_transaction_revision.0,
                state.catalog_base.0,
                state.backup_revision.0,
                state.retention_revisions,
                state.retention_age,
                state.next_file_id,
                state.next_sequence,
                state.live_bytes,
            ] {
                put_u64(out, number);
            }
            put_ranges(out, &state.removed);
        }
        HistoryOp::FileRef(file) => {
            put_u64(out, file.file_id);
            put_u16(out, usize::from(file.kind));
            put_u32(out, file.object_id);
            put_u64(out, file.source_file_id);
            put_u64(out, file.length);
            out.extend_from_slice(&file.digest);
        }
    }
}

fn revision(from: &mut Reader<'_>) -> Result<Revision, Error> {
    Ok(Revision(from.u64()?))
}

fn value(from: &mut Reader<'_>) -> Result<Value, Error> {
    let first = from.u8()?;
    if first == 0 {
        return Ok(Value::Null);
    }
    let code = [first, from.u8()?, from.u8()?];
    let data_type = Reader::new(&code).data_type()?;
    let value = Value::decode(from, data_type)?;
    if value.is_null() {
        return Err(damaged("a typed value is NULL"));
    }
    Ok(value)
}

fn bound(from: &mut Reader<'_>) -> Result<Option<Bound>, Error> {
    let inclusive = flag(from)?;
    let value = value(from)?;
    if value.is_null() {
        return match inclusive {
            false => Ok(None),
            true => Err(damaged("an open bound is inclusive")),
        };
    }
    Ok(Some(Bound { value, inclusive }))
}

fn dependency(from: &mut Reader<'_>) -> Result<Dependency, Error> {
    let kind = from.u8()?;
    let table = TableId(from.u32()?);
    Ok(match kind {
        1 | 2 => {
            let constraint = ConstraintId(from.u32()?);
            let mut values = Vec::new();
            for _ in 0..from.count(limits::MAX_KEY_COLUMNS)? {
                values.push(value(from)?);
            }
            match kind {
                1 => Dependency::KeyPresent {
                    table,
                    constraint,
                    values,
                },
                _ => Dependency::KeyAbsent {
                    table,
                    constraint,
                    values,
                },
            }
        }
        3 => Dependency::Range {
            table,
            field: FieldId(from.u32()?),
            low: bound(from)?,
            high: bound(from)?,
        },
        _ => return Err(damaged("an unknown dependency kind")),
    })
}

fn reason(from: &mut Reader<'_>) -> Result<FenceReason, Error> {
    let code = u16::from_le_bytes(from.array()?);
    FenceReason::from_code(code).ok_or_else(|| damaged("an unknown fence reason"))
}

fn grant(from: &mut Reader<'_>) -> Result<HistoryOp, Error> {
    let id = GrantId(from.array()?);
    let computed = revision(from)?;
    let count = usize::from(u16::from_le_bytes(from.array()?));
    if count > limits::MAX_DEPENDENCIES {
        return Err(damaged("a count passes its limit"));
    }
    let mut dependencies = Vec::new();
    for _ in 0..count {
        dependencies.push(dependency(from)?);
    }
    let grant = Grant::new(id, computed, dependencies);
    let stored: [u8; 26] = from.array()?;
    let fence = if stored == [0; 26] {
        None
    } else {
        let from = &mut Reader::new(&stored);
        Some(Fence {
            fenced_at: revision(from)?,
            cause: revision(from)?,
            reason: reason(from)?,
            sequence: from.u64()?,
        })
    };
    Ok(HistoryOp::RegisterGrant { grant, fence })
}

/// Ascending, disjoint, and joined where they are adjacent.
fn ranges(from: &mut Reader<'_>) -> Result<Vec<(Revision, Revision)>, Error> {
    let count = from.u32()?;
    let mut ranges: Vec<(Revision, Revision)> = Vec::new();
    for _ in 0..count {
        let (first, last) = (revision(from)?, revision(from)?);
        let apart = ranges
            .last()
            .is_none_or(|(_, before)| first.0 > before.0.saturating_add(1));
        if first > last || !apart {
            return Err(damaged("revision ranges are out of order"));
        }
        ranges.push((first, last));
    }
    Ok(ranges)
}

/// Reads the payload of the operation of `tag`.
pub(crate) fn decode(tag: u8, from: &mut Reader<'_>) -> Result<HistoryOp, Error> {
    Ok(match tag {
        17 => {
            let name = name(from)?;
            let length = usize::from(u16::from_le_bytes(from.array()?));
            if length > limits::MAX_SOURCE_BYTES {
                return Err(damaged("a source position passes its limit"));
            }
            let position = from.take(length)?.to_vec();
            HistoryOp::SetSource { name, position }
        }
        18 => grant(from)?,
        19 => {
            let count = from.u32()?;
            let mut entries: Vec<(GrantId, FenceReason)> = Vec::new();
            for _ in 0..count {
                let id = GrantId(from.array()?);
                if entries.last().is_some_and(|(last, _)| *last >= id) {
                    return Err(damaged("fenced grants are out of order"));
                }
                entries.push((id, reason(from)?));
            }
            HistoryOp::FenceGrants(entries)
        }
        20 => HistoryOp::SetRetention {
            revisions: from.u64()?,
            age: from.u64()?,
        },
        21 => HistoryOp::OpenPin {
            pin: PinId(from.array()?),
            revision: revision(from)?,
            expires_at: from.u64()?,
        },
        22 => HistoryOp::ClosePin {
            pin: PinId(from.array()?),
            expired: match from.u8()? {
                1 => false,
                2 => true,
                _ => return Err(damaged("an unknown reason to close a pin")),
            },
        },
        23 => HistoryOp::RetentionPreview {
            preview: PreviewId(from.array()?),
            revision: revision(from)?,
            ranges: ranges(from)?,
        },
        24 => {
            let id: [u8; 16] = from.array()?;
            HistoryOp::Compacted {
                preview: (id != [0; 16]).then_some(PreviewId(id)),
                ranges: ranges(from)?,
            }
        }
        25 => HistoryOp::BackupCompleted {
            revision: revision(from)?,
            digest: from.array()?,
        },
        26 => HistoryOp::CatalogAt {
            revision: revision(from)?,
            change: decode_change(from)?,
        },
        27 => HistoryOp::State(State {
            last_transaction_revision: revision(from)?,
            catalog_base: revision(from)?,
            backup_revision: revision(from)?,
            retention_revisions: from.u64()?,
            retention_age: from.u64()?,
            next_file_id: from.u64()?,
            next_sequence: from.u64()?,
            live_bytes: from.u64()?,
            removed: ranges(from)?,
        }),
        28 => HistoryOp::FileRef(FileRef {
            file_id: from.u64()?,
            kind: u16::from_le_bytes(from.array()?),
            object_id: from.u32()?,
            source_file_id: from.u64()?,
            length: from.u64()?,
            digest: from.array()?,
        }),
        _ => return Err(damaged("an unknown operation")),
    })
}
