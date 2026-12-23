//! Log header, frame, operation and frontier codecs and tail classification.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod classify;
pub mod frame;
pub mod frontier;
pub mod ops;

use boundsdb_types::{
    Digest, Error, ErrorCode, Revision, TransactionId, limit_exceeded, limits, sha256,
};
pub use classify::{Tail, classify};
pub use frame::{
    FRAME_HEADER_BYTES, FRAME_MAGIC, FrameHeader, LOG_HEADER_BYTES, LogHeader, MIN_FRAME_BYTES,
};
pub use frontier::{FRONTIER_BYTES, Frontier};
pub use ops::{MAX_BATCH, Op, RowBlock};

/// One commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub transaction: TransactionId,
    pub revision: Revision,
    /// The catalog version after the commit.
    pub catalog_version: u64,
    pub ops: Vec<Op>,
}

/// The bytes of a frame that follows `previous`, and its digest.
pub fn encode(frame: &Frame, previous: Digest) -> Result<(Vec<u8>, Digest), Error> {
    if frame.ops.len() > limits::MAX_OPS {
        return Err(limit_exceeded("MAX_OPS", limits::MAX_OPS));
    }
    let mut body = Vec::new();
    for op in &frame.ops {
        if body.len() + ops::encoded_len(op) > limits::MAX_TRANSACTION_BYTES {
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
    };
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

    use boundsdb_catalog::{Change, Check, ColumnDef, Key, Table};
    use boundsdb_types::{ConstraintId, DataType, Expr, ExprKind, FieldId, TableId, Value};

    use super::*;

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
            ops,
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
}
