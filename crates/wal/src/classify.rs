use boundsdb_types::{Digest, Revision};

use crate::frame::{FRAME_HEADER_BYTES, FrameHeader, open_frame};

/// What lies after the durability frontier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tail {
    /// Complete frames that verify, continue the chain and carry the next revision.
    pub frames: usize,
    /// The bytes those frames cover. Anything after them is a torn tail.
    pub length: usize,
}

/// `previous` is the digest at the frontier and `revision` the one that follows it.
pub fn classify(bytes: &[u8], mut previous: Digest, mut revision: Revision) -> Tail {
    let mut tail = Tail::default();
    loop {
        let rest = &bytes[tail.length..];
        let next = rest
            .get(..FRAME_HEADER_BYTES)
            .and_then(FrameHeader::decode)
            .and_then(|header| rest.get(..header.frame_length() as usize))
            .and_then(open_frame)
            .filter(|(header, ..)| {
                header.previous_digest == previous && header.revision == revision
            });
        let Some((header, _, digest)) = next else {
            return tail;
        };
        tail.frames += 1;
        tail.length += header.frame_length() as usize;
        previous = digest;
        revision.0 += 1;
    }
}
