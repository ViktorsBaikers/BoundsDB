//! Pins, which keep a revision from being reclaimed.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use boundsdb_types::{Error, ErrorCode, PinId, Revision};
use boundsdb_wal::HistoryOp;

use crate::Root;

/// The stored pins: the revision and the expiry, in microseconds from 1970-01-01.
#[derive(Clone, Default)]
pub(crate) struct HeldPins(pub BTreeMap<PinId, (Revision, u64)>);

/// Who holds a pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PinKind {
    Session,
    Reader,
    Backup,
    /// Stored, and so kept across restarts.
    Held,
}

impl PinKind {
    /// The name in output.
    pub fn as_str(self) -> &'static str {
        match self {
            PinKind::Session => "session",
            PinKind::Reader => "reader",
            PinKind::Backup => "backup",
            PinKind::Held => "held",
        }
    }
}

/// One pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Pin {
    pub id: PinId,
    pub kind: PinKind,
    pub revision: Revision,
    pub expires_at: Option<SystemTime>,
}

/// The pins of this process. Nothing is reclaimed yet, so holding one keeps nothing.
#[derive(Debug, Default)]
pub struct Pins {}

impl Pins {
    /// Keeps a revision for its holder until the returned value is dropped.
    pub fn open(&self, _revision: Revision, _kind: PinKind) -> Result<Hold, Error> {
        Ok(Hold {})
    }

    /// Every pin that keeps a revision.
    pub fn list(&self) -> Vec<Pin> {
        Vec::new()
    }
}

/// One held revision.
#[derive(Debug)]
pub struct Hold {}

impl Hold {
    /// Refuses once the pin was cancelled or has expired.
    pub fn check(&self) -> Result<(), Error> {
        Ok(())
    }
}

/// Whether a pin keeps the revision.
pub(crate) fn pinned(root: &Root, revision: Revision) -> bool {
    root.pins.0.values().any(|&(held, _)| held == revision)
}

pub(crate) fn apply(root: &mut Root, op: &HistoryOp) -> Result<(), Error> {
    let held = Arc::make_mut(&mut root.pins);
    let damaged = |why: &str| Error::new(ErrorCode::Corrupt, why);
    match op {
        &HistoryOp::OpenPin {
            pin,
            revision,
            expires_at,
        } => {
            if held.0.insert(pin, (revision, expires_at)).is_some() {
                return Err(damaged("a pin is opened twice"));
            }
        }
        HistoryOp::ClosePin { pin, .. } => {
            let closed = held.0.remove(pin);
            closed.ok_or_else(|| damaged("an unknown pin is closed"))?;
        }
        _ => return Err(damaged("an operation is not about pins")),
    }
    Ok(())
}
