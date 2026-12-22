use boundsdb_types::{DatabaseId, Digest};

use crate::{field, seal};

pub const LOG_HEADER_BYTES: usize = 96;
pub const FRAME_MAGIC: [u8; 8] = *b"BNDSFRAM";
/// A frame header of 96 bytes and a trailer of 40, with an empty body.
pub const MIN_FRAME_BYTES: u64 = 136;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogHeader {
    pub database_id: DatabaseId,
}

impl LogHeader {
    pub fn encode(&self) -> [u8; LOG_HEADER_BYTES] {
        let mut out = [0; LOG_HEADER_BYTES];
        out[..8].copy_from_slice(b"BNDSLOGS");
        out[16..32].copy_from_slice(&self.database_id.0);
        out[32..40].copy_from_slice(&1u64.to_le_bytes());
        out[40..48].copy_from_slice(&1u64.to_le_bytes());
        seal(&mut out);
        out
    }

    /// Returns the header and its digest only for the exact canonical bytes.
    pub fn decode(bytes: &[u8]) -> Option<(LogHeader, Digest)> {
        if bytes.len() != LOG_HEADER_BYTES {
            return None;
        }
        let header = LogHeader {
            database_id: DatabaseId(field(bytes, 16)),
        };
        (header.encode() == bytes).then(|| (header, field(bytes, 64)))
    }
}
