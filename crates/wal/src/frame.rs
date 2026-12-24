use boundsdb_types::{DatabaseId, Digest, Revision, TransactionId, limits, sha256};

use crate::{field, seal};

pub const LOG_HEADER_BYTES: usize = 96;
pub const FRAME_MAGIC: [u8; 8] = *b"BNDSFRAM";
pub const FRAME_HEADER_BYTES: usize = 96;
pub const FRAME_TRAILER_BYTES: usize = 40;
const END_MARKER: [u8; 8] = *b"BNDSCMIT";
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub op_count: u32,
    pub transaction: TransactionId,
    pub revision: Revision,
    pub body_length: u64,
    /// The catalog version after the commit.
    pub catalog_version: u64,
    pub previous_digest: Digest,
    /// `None` for a frame of format 1.0.
    pub stamp: Option<Stamp>,
}

/// What a frame of format 1.1 adds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    /// Not the COMMIT of a session.
    pub maintenance: bool,
    /// Microseconds from 1970-01-01.
    pub commit_time: u64,
}

impl FrameHeader {
    pub fn encode(&self) -> [u8; FRAME_HEADER_BYTES] {
        let mut out = [0; FRAME_HEADER_BYTES];
        out[..8].copy_from_slice(&FRAME_MAGIC);
        let (version, kind, time) = match self.stamp {
            None => (1u16, 1u16, 0),
            Some(stamp) => (2, 1 + u16::from(stamp.maintenance), stamp.commit_time),
        };
        out[8..10].copy_from_slice(&version.to_le_bytes());
        out[10..12].copy_from_slice(&kind.to_le_bytes());
        out[12..16].copy_from_slice(&self.op_count.to_le_bytes());
        out[16..32].copy_from_slice(&self.transaction.0);
        out[32..40].copy_from_slice(&self.revision.0.to_le_bytes());
        out[40..48].copy_from_slice(&self.body_length.to_le_bytes());
        out[48..56].copy_from_slice(&self.catalog_version.to_le_bytes());
        out[56..64].copy_from_slice(&time.to_le_bytes());
        out[64..96].copy_from_slice(&self.previous_digest);
        out
    }

    /// Returns a header only for exact canonical bytes within the frame limits,
    /// so its length is safe to allocate.
    pub fn decode(bytes: &[u8]) -> Option<FrameHeader> {
        if bytes.len() != FRAME_HEADER_BYTES {
            return None;
        }
        let header = FrameHeader {
            op_count: u32::from_le_bytes(field(bytes, 12)),
            transaction: TransactionId(field(bytes, 16)),
            revision: Revision(u64::from_le_bytes(field(bytes, 32))),
            body_length: u64::from_le_bytes(field(bytes, 40)),
            catalog_version: u64::from_le_bytes(field(bytes, 48)),
            previous_digest: field(bytes, 64),
            // Anything else is not canonical and fails the comparison below.
            stamp: (u16::from_le_bytes(field(bytes, 8)) == 2).then(|| Stamp {
                maintenance: u16::from_le_bytes(field(bytes, 10)) == 2,
                commit_time: u64::from_le_bytes(field(bytes, 56)),
            }),
        };
        let max = match header.stamp {
            None => limits::MAX_TRANSACTION_BYTES,
            Some(_) => limits::MAX_FRAME_BYTES,
        };
        let fits = header.op_count as usize <= limits::MAX_OPS && header.body_length <= max as u64;
        (fits && header.encode() == bytes).then_some(header)
    }

    /// The length of the whole frame.
    pub fn frame_length(&self) -> u64 {
        MIN_FRAME_BYTES + self.body_length
    }
}

/// The frame of `body` and its digest.
pub fn seal_frame(header: &FrameHeader, body: &[u8]) -> (Vec<u8>, Digest) {
    let mut out = Vec::with_capacity(header.frame_length() as usize);
    out.extend_from_slice(&header.encode());
    out.extend_from_slice(body);
    let digest = sha256(&out);
    out.extend_from_slice(&digest);
    out.extend_from_slice(&END_MARKER);
    (out, digest)
}

/// The header, body and digest of one whole frame that verifies.
pub fn open_frame(bytes: &[u8]) -> Option<(FrameHeader, &[u8], Digest)> {
    let header = FrameHeader::decode(bytes.get(..FRAME_HEADER_BYTES)?)?;
    if header.frame_length() != bytes.len() as u64 {
        return None;
    }
    let (sealed, trailer) = bytes.split_at(bytes.len() - FRAME_TRAILER_BYTES);
    let digest = sha256(sealed);
    let whole = trailer[..32] == digest && trailer[32..] == END_MARKER;
    whole.then(|| (header, &sealed[FRAME_HEADER_BYTES..], digest))
}
