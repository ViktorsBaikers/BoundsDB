pub mod frame;
pub mod frontier;

use boundsdb_types::sha256;
pub use frame::{FRAME_MAGIC, LOG_HEADER_BYTES, LogHeader, MIN_FRAME_BYTES};
pub use frontier::{FRONTIER_BYTES, Frontier};

/// The fixed-width field at `at`. The caller has checked the record length.
pub fn field<const N: usize>(record: &[u8], at: usize) -> [u8; N] {
    std::array::from_fn(|i| record[at + i])
}

/// Writes the digest of all preceding bytes into the last 32.
pub fn seal(record: &mut [u8]) {
    let (body, digest) = record.split_at_mut(record.len() - 32);
    digest.copy_from_slice(&sha256(body));
}
