//! Retention limits and compaction.

use boundsdb_store::{Compaction, Preview};
use boundsdb_types::{Error, PreviewId, Retention, Revision};

use crate::Database;
use crate::dml::unsupported;

impl Database {
    /// States which revisions are kept. This upgrades a 1.0 store to format 1.1.
    pub fn set_retention(&self, _limit: Retention) -> Result<Revision, Error> {
        Err(unsupported("a retention limit"))
    }

    /// What a compaction would remove. This upgrades a 1.0 store to format 1.1.
    pub fn retention_preview(&self) -> Result<Preview, Error> {
        Err(unsupported("a retention preview"))
    }

    /// Reclaims the revisions that a preview listed. This upgrades a 1.0 store to
    /// format 1.1.
    pub fn compact(&self, _preview: Option<PreviewId>) -> Result<Compaction, Error> {
        Err(unsupported("compaction"))
    }
}
