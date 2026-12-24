//! Grants, their outbox and source positions.

use boundsdb_types::{Error, Grant, GrantId, GrantStatus, Outbox};

use crate::dml::unsupported;
use crate::{Database, Session};

impl Database {
    /// Stores a grant. This upgrades a 1.0 store to format 1.1.
    pub fn register_grant(&self, _grant: &Grant) -> Result<GrantStatus, Error> {
        Err(unsupported("a grant"))
    }

    /// Whether a grant is current or fenced.
    pub fn grant_status(&self, _id: GrantId) -> Result<GrantStatus, Error> {
        self.store.require_current()?;
        Err(unsupported("a grant"))
    }

    /// The fences after the sequence `after`, at most `limit` of them.
    pub fn outbox(&self, _after: u64, _limit: usize) -> Result<Outbox, Error> {
        Err(unsupported("the outbox"))
    }

    /// The position that the newest commit stored for a source.
    pub fn source_position(&self, name: &str) -> Option<Vec<u8>> {
        self.store.root().source_position(name).map(<[u8]>::to_vec)
    }
}

/// [`Session::set_source`].
pub(crate) fn set_source(
    _session: &mut Session<'_>,
    _name: &str,
    _position: &[u8],
) -> Result<(), Error> {
    Err(unsupported("a source position"))
}
