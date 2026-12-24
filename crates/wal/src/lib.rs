//! Log header, frame, operation and frontier codecs and tail classification.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod classify;
pub mod frame;
pub mod frontier;
pub mod history_ops;
pub mod ops;

use boundsdb_catalog::Change;
use boundsdb_types::{
    Digest, Error, ErrorCode, Revision, TransactionId, limit_exceeded, limits, sha256,
};
pub use classify::{Tail, classify};
pub use frame::{
    FRAME_HEADER_BYTES, FRAME_MAGIC, FrameHeader, LOG_HEADER_BYTES, LogHeader, MIN_FRAME_BYTES,
    Stamp,
};
pub use frontier::{FRONTIER_BYTES, Frontier};
pub use history_ops::{FileRef, HistoryOp, State};
pub use ops::{MAX_BATCH, Op, RowBlock, Updates};

/// One commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub transaction: TransactionId,
    pub revision: Revision,
    /// The catalog version after the commit.
    pub catalog_version: u64,
    pub ops: Vec<Op>,
    /// `None` for a frame of format 1.0.
    pub stamp: Option<Stamp>,
}

/// The bytes of a frame that follows `previous`, and its digest.
pub fn encode(frame: &Frame, previous: Digest) -> Result<(Vec<u8>, Digest), Error> {
    if frame.ops.len() > limits::MAX_OPS {
        return Err(limit_exceeded("MAX_OPS", limits::MAX_OPS));
    }
    // The fences of a commit come on top of what the caller changes.
    let max = match frame.stamp {
        None => limits::MAX_TRANSACTION_BYTES,
        Some(_) => limits::MAX_FRAME_BYTES,
    };
    let mut body = Vec::new();
    let mut changes = 0;
    for op in &frame.ops {
        // The operation has no place for them: a `ColumnState` carries each.
        if let Op::Change(Change::CreateTable { table, .. }) = op
            && table
                .columns
                .iter()
                .any(|column| column.default.is_some() || column.missing.is_some())
        {
            let message = "a CreateTable of a frame holds no default";
            return Err(Error::new(ErrorCode::InvalidArgument, message));
        }
        let length = ops::encoded_len(op);
        if !matches!(op, Op::History(HistoryOp::FenceGrants(_))) {
            changes += length;
        }
        if changes > limits::MAX_TRANSACTION_BYTES || body.len() + length > max {
            return Err(limit_exceeded(
                "MAX_TRANSACTION_BYTES",
                limits::MAX_TRANSACTION_BYTES,
            ));
        }
        ops::encode_op(op, &mut body);
    }
    let header = FrameHeader {
        op_count: frame.ops.len() as u32,
        transaction: frame.transaction,
        revision: frame.revision,
        body_length: body.len() as u64,
        catalog_version: frame.catalog_version,
        previous_digest: previous,
        stamp: frame.stamp,
    };
    Ok(frame::seal_frame(&header, &body))
}

/// A whole frame that verifies, its header and its digest. Only tests call it.
pub fn decode(bytes: &[u8]) -> Result<(Frame, FrameHeader, Digest), Error> {
    let (header, body, digest) = frame::open_frame(bytes)
        .ok_or_else(|| Error::new(ErrorCode::Corrupt, "a frame does not verify"))?;
    let frame = Frame {
        transaction: header.transaction,
        revision: header.revision,
        catalog_version: header.catalog_version,
        ops: ops::decode_ops(body, header.op_count as usize)?,
        stamp: header.stamp,
    };
    if frame.stamp.is_none() && !frame.ops.iter().all(Op::fits_format_1_0) {
        let message = "a frame of format 1.0 holds a later operation";
        return Err(Error::new(ErrorCode::Corrupt, message));
    }
    Ok((frame, header, digest))
}

/// The fixed-width field at `at`. The caller has checked the record length.
pub fn field<const N: usize>(record: &[u8], at: usize) -> [u8; N] {
    std::array::from_fn(|i| record[at + i])
}

/// Writes the digest of all preceding bytes into the last 32.
pub fn seal(record: &mut [u8]) {
    let (body, digest) = record.split_at_mut(record.len() - 32);
    digest.copy_from_slice(&sha256(body));
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use boundsdb_catalog::{Change, Check, ColumnDef, Index, Key, Table, View};
    use boundsdb_types::{
        Bound, ConstraintId, DataType, Dependency, Expr, ExprKind, Fence, FenceReason, FieldId,
        Grant, GrantId, PinId, PreviewId, RowId, TableId, Value,
    };

    use super::*;
    use crate::history_ops::{FileRef, HistoryOp, State};
    use crate::ops::{Updates, decode_ops, encode_op, encoded_len};

    fn every_operation() -> Frame {
        let decimal = DataType::Decimal {
            precision: 9,
            scale: 2,
        };
        let check = Expr::new(DataType::Boolean, ExprKind::Literal(Value::Boolean(true)));
        let table = Table {
            id: TableId(1),
            name: "t".into(),
            next_field_id: 3,
            columns: [(1, "a", DataType::Text), (2, "b", decimal)]
                .map(|(id, name, data_type)| ColumnDef {
                    id: FieldId(id),
                    name: name.into(),
                    data_type,
                    nullable: id == 2,
                    default: None,
                    missing: None,
                })
                .into(),
            keys: vec![Key {
                id: ConstraintId(2),
                primary: true,
                fields: vec![FieldId(1)],
            }],
            checks: vec![Check {
                id: ConstraintId(3),
                expr: check,
            }],
        };
        let rows = RowBlock {
            first_row_id: 1,
            fields: vec![FieldId(1), FieldId(2)],
            types: vec![DataType::Text, decimal],
            values: vec![Value::Text("x".into()), Value::Null],
        };
        let mut ops: Vec<Op> = [
            Change::CreateTable {
                table,
                next_row_id: 1,
            },
            Change::DropTable(TableId(1)),
            Change::RenameTable(TableId(1), "u".into()),
            Change::RenameColumn(TableId(1), FieldId(1), "c".into()),
            Change::DropColumn(TableId(1), FieldId(2)),
        ]
        .map(Op::Change)
        .into();
        ops.push(Op::InsertRows {
            table: TableId(1),
            rows: Arc::new(rows),
        });
        ops.push(Op::Identities(vec![(TransactionId([9; 16]), Revision(4))]));
        ops.push(Op::Counters {
            next_object_id: 4,
            catalog_version: 1,
        });
        Frame {
            transaction: TransactionId([7; 16]),
            revision: Revision(1),
            catalog_version: 1,
            stamp: None,
            ops,
        }
    }

    #[test]
    fn a_frame_refuses_a_create_table_with_a_default() {
        let column = |default, missing| ColumnDef {
            id: FieldId(1),
            name: "a".into(),
            data_type: DataType::BigInt,
            nullable: true,
            default,
            missing,
        };
        let one = Some(Value::BigInt(1));
        for (default, missing) in [(one.clone(), None), (None, one)] {
            let table = Table {
                id: TableId(1),
                name: "t".into(),
                next_field_id: 2,
                columns: vec![column(default, missing)],
                keys: Vec::new(),
                checks: Vec::new(),
            };
            let frame = Frame {
                transaction: TransactionId([1; 16]),
                revision: Revision(1),
                catalog_version: 1,
                stamp: None,
                ops: vec![Op::Change(Change::CreateTable {
                    table,
                    next_row_id: 1,
                })],
            };
            let error = encode(&frame, [0; 32]).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidArgument, "{error}");
        }
    }

    #[test]
    fn frames_round_trip_and_hostile_bytes_are_refused() {
        let frame = every_operation();
        let (bytes, digest) = encode(&frame, [5; 32]).unwrap();
        let (read, header, found) = decode(&bytes).unwrap();
        assert_eq!(
            (&read, found, header.previous_digest),
            (&frame, digest, [5; 32])
        );
        assert_eq!(bytes.len() as u64, header.frame_length());
        for op in &frame.ops {
            let mut written = Vec::new();
            ops::encode_op(op, &mut written);
            assert_eq!(ops::encoded_len(op), written.len(), "{op:?}");
        }

        for at in 0..bytes.len() {
            assert!(decode(&bytes[..at]).is_err(), "cut at {at}");
            let mut damaged = bytes.clone();
            damaged[at] ^= 1;
            assert!(decode(&damaged).is_err(), "byte {at}");
        }
        // A body with a valid digest and hostile content is refused, not trusted.
        let body = &bytes[FRAME_HEADER_BYTES..bytes.len() - 40];
        for at in 0..body.len() {
            let mut hostile = body.to_vec();
            hostile[at] = 0xff;
            let _ = ops::decode_ops(&hostile, frame.ops.len());
            assert!(
                ops::decode_ops(&body[..at], frame.ops.len()).is_err(),
                "{at}"
            );
        }

        let second = Frame {
            revision: Revision(2),
            ..frame.clone()
        };
        let (next, _) = encode(&second, digest).unwrap();
        let tail = [&bytes[..], &next, &next[..50]].concat();
        let found = classify(&tail, [5; 32], Revision(1));
        assert_eq!((found.frames, found.length), (2, bytes.len() + next.len()));
        assert_eq!(classify(&tail, [6; 32], Revision(1)), Tail::default());
        assert_eq!(classify(&tail, [5; 32], Revision(2)), Tail::default());
    }

    /// The bytes of one operation as H4 lays them out: `tag, length:4, payload`.
    fn laid_out(tag: u8, payload: &[Vec<u8>]) -> Vec<u8> {
        let payload = payload.concat();
        [
            vec![tag],
            (payload.len() as u32).to_le_bytes().to_vec(),
            payload,
        ]
        .concat()
    }

    #[test]
    fn every_operation_tag_has_literal_bytes() {
        let u2 = |n: u16| n.to_le_bytes().to_vec();
        let u4 = |n: u32| n.to_le_bytes().to_vec();
        let u8_ = |n: u64| n.to_le_bytes().to_vec();
        let b = |bytes: &[u8]| bytes.to_vec();
        let name = |text: &str| [u2(text.len() as u16), b(text.as_bytes())].concat();
        // A BIGINT: its type code, and as a value a presence byte and eight bytes.
        let (bigint, seven) = (b(&[4, 0, 0]), b(&[1, 7, 0, 0, 0, 0, 0, 0, 0]));
        let typed = [bigint.clone(), seven.clone()].concat();
        let (table, field) = (TableId(2), FieldId(3));
        let value = || Some(Value::BigInt(7));
        let change = |change| Op::Change(change);
        let history = Op::History;
        let ranges = || vec![(Revision(1), Revision(2))];
        let range_bytes = || [u4(1), u8_(1), u8_(2)].concat();
        let grant = Grant::new(
            GrantId([9; 32]),
            Revision(5),
            vec![
                Dependency::KeyPresent {
                    table,
                    constraint: ConstraintId(4),
                    values: vec![Value::BigInt(7)],
                },
                Dependency::KeyAbsent {
                    table,
                    constraint: ConstraintId(4),
                    values: vec![Value::Null],
                },
                Dependency::Range {
                    table,
                    field,
                    low: Some(Bound {
                        value: Value::BigInt(7),
                        inclusive: true,
                    }),
                    high: None,
                },
            ],
        );
        let cases = [
            (
                Op::UpdateRows {
                    table,
                    rows: Arc::new(Updates {
                        fields: vec![field],
                        types: vec![DataType::BigInt],
                        ids: vec![RowId(6)],
                        values: vec![Value::BigInt(7)],
                    }),
                },
                laid_out(
                    9,
                    &[
                        u4(2),
                        b(&[0]),
                        u2(1),
                        u4(3),
                        bigint.clone(),
                        u4(1),
                        u8_(6),
                        seven.clone(),
                    ],
                ),
            ),
            (
                Op::DeleteRows {
                    table,
                    ids: [RowId(6), RowId(8)].into(),
                },
                laid_out(10, &[u4(2), u4(2), u8_(6), u8_(8)]),
            ),
            (
                change(Change::AddColumn {
                    table,
                    column: ColumnDef {
                        id: field,
                        name: "c".into(),
                        data_type: DataType::BigInt,
                        nullable: false,
                        default: value(),
                        missing: value(),
                    },
                }),
                laid_out(
                    11,
                    &[
                        u4(2),
                        u4(3),
                        name("c"),
                        bigint.clone(),
                        b(&[0]),
                        seven.clone(),
                    ],
                ),
            ),
            (
                change(Change::ColumnState {
                    table,
                    field,
                    data_type: DataType::BigInt,
                    nullable: true,
                    default: None,
                    missing: value(),
                }),
                laid_out(
                    12,
                    &[u4(2), u4(3), bigint.clone(), b(&[1, 0]), seven.clone()],
                ),
            ),
            (
                change(Change::CreateIndex(Index {
                    id: 4,
                    table,
                    unique: true,
                    name: "i".into(),
                    fields: vec![FieldId(3), FieldId(1)],
                })),
                laid_out(13, &[u4(4), u4(2), b(&[1]), name("i"), u2(2), u4(3), u4(1)]),
            ),
            (change(Change::DropIndex(4)), laid_out(14, &[u4(4)])),
            (
                change(Change::CreateView(View {
                    id: 5,
                    name: "v".into(),
                    table,
                    fields: vec![field],
                    text: "SELECT c FROM t".into(),
                })),
                laid_out(
                    15,
                    &[
                        u4(5),
                        name("v"),
                        u4(2),
                        u2(1),
                        u4(3),
                        u4(15),
                        b(b"SELECT c FROM t"),
                    ],
                ),
            ),
            (change(Change::DropView(5)), laid_out(16, &[u4(5)])),
            (
                history(HistoryOp::SetSource {
                    name: "s".into(),
                    position: vec![1, 2],
                }),
                laid_out(17, &[name("s"), u2(2), b(&[1, 2])]),
            ),
            (
                history(HistoryOp::RegisterGrant {
                    grant,
                    fence: Some(Fence {
                        fenced_at: Revision(8),
                        cause: Revision(7),
                        reason: FenceReason::Schema,
                        sequence: 1,
                    }),
                }),
                laid_out(
                    18,
                    &[
                        b(&[9; 32]),
                        u8_(5),
                        u2(3),
                        b(&[1]),
                        u4(2),
                        u4(4),
                        u2(1),
                        typed.clone(),
                        b(&[2]),
                        u4(2),
                        u4(4),
                        u2(1),
                        b(&[0]),
                        b(&[3]),
                        u4(2),
                        u4(3),
                        b(&[1]),
                        typed.clone(),
                        b(&[0, 0]),
                        u8_(8),
                        u8_(7),
                        u2(3),
                        u8_(1),
                    ],
                ),
            ),
            (
                history(HistoryOp::FenceGrants(vec![(
                    GrantId([9; 32]),
                    FenceReason::Key,
                )])),
                laid_out(19, &[u4(1), b(&[9; 32]), u2(1)]),
            ),
            (
                history(HistoryOp::SetRetention {
                    revisions: 3,
                    age: 4,
                }),
                laid_out(20, &[u8_(3), u8_(4)]),
            ),
            (
                history(HistoryOp::OpenPin {
                    pin: PinId([6; 16]),
                    revision: Revision(3),
                    expires_at: 4,
                }),
                laid_out(21, &[b(&[6; 16]), u8_(3), u8_(4)]),
            ),
            (
                history(HistoryOp::ClosePin {
                    pin: PinId([6; 16]),
                    expired: true,
                }),
                laid_out(22, &[b(&[6; 16]), b(&[2])]),
            ),
            (
                history(HistoryOp::RetentionPreview {
                    preview: PreviewId([5; 16]),
                    revision: Revision(3),
                    ranges: ranges(),
                }),
                laid_out(23, &[b(&[5; 16]), u8_(3), range_bytes()]),
            ),
            (
                history(HistoryOp::Compacted {
                    preview: None,
                    ranges: ranges(),
                }),
                laid_out(24, &[b(&[0; 16]), range_bytes()]),
            ),
            (
                history(HistoryOp::BackupCompleted {
                    revision: Revision(3),
                    digest: [7; 32],
                }),
                laid_out(25, &[u8_(3), b(&[7; 32])]),
            ),
            (
                history(HistoryOp::CatalogAt {
                    revision: Revision(3),
                    change: Change::DropView(5),
                }),
                laid_out(26, &[u8_(3), laid_out(16, &[u4(5)])]),
            ),
            (
                history(HistoryOp::State(State {
                    last_transaction_revision: Revision(1),
                    catalog_base: Revision(2),
                    backup_revision: Revision(3),
                    retention_revisions: 4,
                    retention_age: 5,
                    next_file_id: 6,
                    next_sequence: 7,
                    live_bytes: 8,
                    removed: ranges(),
                })),
                laid_out(
                    27,
                    &[[1, 2, 3, 4, 5, 6, 7, 8].map(u8_).concat(), range_bytes()],
                ),
            ),
            (
                history(HistoryOp::FileRef(FileRef {
                    file_id: 1,
                    kind: 2,
                    object_id: 3,
                    source_file_id: 4,
                    length: 5,
                    digest: [6; 32],
                })),
                laid_out(28, &[u8_(1), u2(2), u4(3), u8_(4), u8_(5), b(&[6; 32])]),
            ),
        ];
        for (tag, (op, expected)) in (9..).zip(cases) {
            let mut bytes = Vec::new();
            encode_op(&op, &mut bytes);
            assert_eq!(bytes, expected, "tag {tag}");
            assert_eq!(encoded_len(&op), bytes.len(), "tag {tag}");
            assert_eq!(
                decode_ops(&bytes, 1).unwrap(),
                std::slice::from_ref(&op),
                "tag {tag}"
            );
            for end in 0..bytes.len() {
                assert!(decode_ops(&bytes[..end], 1).is_err(), "tag {tag} to {end}");
                // Also with a length that agrees, so that the fields are what is short.
                if end >= 5 {
                    let mut short = bytes[..end].to_vec();
                    short[1..5].copy_from_slice(&(end as u32 - 5).to_le_bytes());
                    assert!(decode_ops(&short, 1).is_err(), "tag {tag} at {end}");
                }
            }
            let frame = Frame {
                transaction: TransactionId([1; 16]),
                revision: Revision(1),
                catalog_version: 1,
                stamp: None,
                ops: vec![op],
            };
            let (old, _) = crate::encode(&frame, [5; 32]).unwrap();
            let error = crate::decode(&old).unwrap_err();
            assert_eq!(error.code, ErrorCode::Corrupt, "tag {tag}: {error}");
        }

        // The other form of each optional field.
        let grant = Grant::new(GrantId([9; 32]), Revision(5), Vec::new());
        let others = [
            (
                history(HistoryOp::RegisterGrant { grant, fence: None }),
                laid_out(18, &[b(&[9; 32]), u8_(5), u2(0), b(&[0; 26])]),
            ),
            (
                history(HistoryOp::ClosePin {
                    pin: PinId([6; 16]),
                    expired: false,
                }),
                laid_out(22, &[b(&[6; 16]), b(&[1])]),
            ),
            (
                history(HistoryOp::Compacted {
                    preview: Some(PreviewId([5; 16])),
                    ranges: ranges(),
                }),
                laid_out(24, &[b(&[5; 16]), range_bytes()]),
            ),
        ];
        for (op, expected) in others {
            let mut bytes = Vec::new();
            encode_op(&op, &mut bytes);
            assert_eq!(bytes, expected, "{op:?}");
            assert_eq!(encoded_len(&op), bytes.len(), "{op:?}");
            assert_eq!(decode_ops(&bytes, 1).unwrap(), [op]);
        }
    }
}
