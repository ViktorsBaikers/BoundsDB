use boundsdb_types::{DatabaseId, Digest, Revision};

use crate::{field, seal};

pub const FRONTIER_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frontier {
    pub database_id: DatabaseId,
    pub sequence: u64,
    pub revision: Revision,
    pub log_end: u64,
    /// The log segment of the frame; 0 in a record of format 1.0, which means segment 1.
    pub log_segment: u64,
    pub frame_digest: Digest,
}

impl Frontier {
    pub fn encode(&self) -> [u8; FRONTIER_BYTES] {
        let mut out = [0; FRONTIER_BYTES];
        out[..8].copy_from_slice(b"BNDSFRNT");
        out[16..32].copy_from_slice(&self.database_id.0);
        out[32..40].copy_from_slice(&self.sequence.to_le_bytes());
        out[40..48].copy_from_slice(&self.revision.0.to_le_bytes());
        out[48..56].copy_from_slice(&self.log_end.to_le_bytes());
        out[56..64].copy_from_slice(&self.log_segment.to_le_bytes());
        out[64..96].copy_from_slice(&self.frame_digest);
        seal(&mut out);
        out
    }

    /// Returns a record only for its exact canonical bytes. The caller checks
    /// the database ID and the slot parity of the sequence.
    pub fn decode(bytes: &[u8]) -> Option<Frontier> {
        if bytes.len() != FRONTIER_BYTES {
            return None;
        }
        let record = Frontier {
            database_id: DatabaseId(field(bytes, 16)),
            sequence: u64::from_le_bytes(field(bytes, 32)),
            revision: Revision(u64::from_le_bytes(field(bytes, 40))),
            log_end: u64::from_le_bytes(field(bytes, 48)),
            log_segment: u64::from_le_bytes(field(bytes, 56)),
            frame_digest: field(bytes, 64),
        };
        (record.encode() == bytes).then_some(record)
    }
}
