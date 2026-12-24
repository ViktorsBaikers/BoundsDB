use boundsdb_types::{DatabaseId, Digest, Error, ErrorCode, Revision};
use boundsdb_wal::{field, seal};

pub const BOOT_BYTES: usize = 128;
const MAGIC: &[u8; 8] = b"BNDSBOOT";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Boot {
    pub database_id: DatabaseId,
    pub generation: u64,
    pub checkpoint_revision: Revision,
    pub checkpoint_length: u64,
    pub checkpoint_digest: Digest,
    /// Whether the slot is of format 1.1, which position 1 builds refuse.
    pub history: bool,
}

impl Boot {
    pub fn encode(&self) -> [u8; BOOT_BYTES] {
        let mut out = [0; BOOT_BYTES];
        out[..8].copy_from_slice(MAGIC);
        out[8..10].copy_from_slice(&1u16.to_le_bytes());
        // Minor 1 and required feature 1 occur only together.
        out[10..12].copy_from_slice(&u16::from(self.history).to_le_bytes());
        out[12..16].copy_from_slice(&u32::from(self.history).to_le_bytes());
        out[16..32].copy_from_slice(&self.database_id.0);
        out[32..40].copy_from_slice(&self.generation.to_le_bytes());
        out[40..48].copy_from_slice(&self.checkpoint_revision.0.to_le_bytes());
        out[48..56].copy_from_slice(&self.checkpoint_length.to_le_bytes());
        out[64..96].copy_from_slice(&self.checkpoint_digest);
        seal(&mut out);
        out
    }

    /// Returns a slot only for its exact canonical bytes.
    pub fn decode(bytes: &[u8]) -> Option<Boot> {
        if bytes.len() != BOOT_BYTES {
            return None;
        }
        let slot = Boot {
            database_id: DatabaseId(field(bytes, 16)),
            generation: u64::from_le_bytes(field(bytes, 32)),
            checkpoint_revision: Revision(u64::from_le_bytes(field(bytes, 40))),
            checkpoint_length: u64::from_le_bytes(field(bytes, 48)),
            checkpoint_digest: field(bytes, 64),
            history: u16::from_le_bytes(field(bytes, 10)) == 1,
        };
        (slot.encode() == bytes).then_some(slot)
    }
}

/// Refuses a newer format or an unknown required feature. Decided from the
/// first 16 bytes, before length or digest, which a newer format may change.
pub fn check_format(bytes: &[u8], name: &str) -> Result<(), Error> {
    if bytes.len() < 16 || !bytes.starts_with(MAGIC) {
        return Ok(());
    }
    let major = u16::from_le_bytes(field(bytes, 8));
    let minor = u16::from_le_bytes(field(bytes, 10));
    let features = u32::from_le_bytes(field(bytes, 12));
    if (major, minor) <= (1, 1) && features <= 1 {
        return Ok(());
    }
    let mut found = format!("{major}.{minor}");
    if features != 0 {
        found += &format!(" with required features {features:#010x}");
    }
    let message = format!(
        "{name} has format {found}; this build supports 1.1 with required feature 0x00000001"
    );
    Err(Error::new(ErrorCode::UnsupportedFormat, message)
        .with("file", name)
        .with("found", found)
        .with("supported", "1.1"))
}
