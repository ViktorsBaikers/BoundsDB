use std::fmt;
use std::str::FromStr;

use crate::{Bound, ConstraintId, Error, ErrorCode, FieldId, Revision, TableId, Value};

/// The opaque identity of a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GrantId(
    /// The 32 bytes, shown as 64 hex digits.
    pub [u8; 32],
);

impl fmt::Display for GrantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl FromStr for GrantId {
    type Err = Error;

    fn from_str(text: &str) -> Result<GrantId, Error> {
        let refused = || {
            Error::new(
                ErrorCode::InvalidArgument,
                "a grant identity is 64 hex digits",
            )
        };
        if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(refused());
        }
        let mut bytes = [0; 32];
        for (at, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[2 * at..2 * at + 2], 16).map_err(|_| refused())?;
        }
        Ok(GrantId(bytes))
    }
}

/// One fact or absence that a grant rests on.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Dependency {
    /// A row with this key exists.
    KeyPresent {
        /// The table of the key.
        table: TableId,
        /// The key.
        constraint: ConstraintId,
        /// The values in key order.
        values: Vec<Value>,
    },
    /// No row has this key.
    KeyAbsent {
        /// The table of the key.
        table: TableId,
        /// The key.
        constraint: ConstraintId,
        /// The values in key order.
        values: Vec<Value>,
    },
    /// The rows whose field is inside the bounds. Field 0 with no bound is the whole table.
    Range {
        /// The table of the field.
        table: TableId,
        /// The column.
        field: FieldId,
        /// The lowest value, if there is one.
        low: Option<Bound>,
        /// The highest value, if there is one.
        high: Option<Bound>,
    },
}

/// What a caller computed, and what it rested on.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Grant {
    /// The identity.
    pub id: GrantId,
    /// The revision that it was computed at.
    pub revision: Revision,
    /// What it rests on, in the order of the caller.
    pub dependencies: Vec<Dependency>,
}

impl Grant {
    /// A grant computed at `revision`.
    pub fn new(id: GrantId, revision: Revision, dependencies: Vec<Dependency>) -> Grant {
        Grant {
            id,
            revision,
            dependencies,
        }
    }
}

/// Why a grant was withdrawn; the lowest matching one is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum FenceReason {
    /// A depended key appeared or changed.
    Key = 1,
    /// A row in a depended range changed.
    Range = 2,
    /// The schema of a depended table changed.
    Schema = 3,
    /// The history to check it against is not retained.
    HistoryNotRetained = 4,
}

impl FenceReason {
    /// The reason of a stored code.
    pub fn from_code(code: u16) -> Option<FenceReason> {
        [
            FenceReason::Key,
            FenceReason::Range,
            FenceReason::Schema,
            FenceReason::HistoryNotRetained,
        ]
        .into_iter()
        .find(|&reason| reason as u16 == code)
    }
}

/// The withdrawal of a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fence {
    /// The revision that stored the fence: the fence generation.
    pub fenced_at: Revision,
    /// The revision whose change matched.
    pub cause: Revision,
    /// Why.
    pub reason: FenceReason,
    /// The place in the outbox.
    pub sequence: u64,
}

/// Whether a grant is current.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrantStatus {
    /// The identity.
    pub id: GrantId,
    /// The revision that it was computed at.
    pub revision: Revision,
    /// `None` while it is current.
    pub fence: Option<Fence>,
}

/// One fence, read in sequence order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutboxEntry {
    /// The grant.
    pub grant: GrantId,
    /// Its fence.
    pub fence: Fence,
}

/// The fences after a sequence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outbox {
    /// The lowest sequence still held, or the next one to be given when none is.
    pub lowest: u64,
    /// In sequence order.
    pub entries: Vec<OutboxEntry>,
}
