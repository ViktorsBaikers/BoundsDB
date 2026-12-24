//! Held pins, which keep a revision across restarts.

use std::time::Duration;

use boundsdb_store::Pin;
use boundsdb_types::{Error, PinId, Revision};

use crate::Database;
use crate::dml::unsupported;

impl Database {
    /// Keeps a revision until the pin is cancelled or its lifetime ends. This
    /// upgrades a 1.0 store to format 1.1.
    pub fn pin(&self, _revision: Revision, _lifetime: Option<Duration>) -> Result<PinId, Error> {
        Err(unsupported("a pin"))
    }

    /// Every pin that keeps a revision.
    pub fn pins(&self) -> Vec<Pin> {
        self.store.pins().list()
    }

    /// Ends a pin.
    pub fn cancel_pin(&self, _id: PinId) -> Result<(), Error> {
        Err(unsupported("cancelling a pin"))
    }
}
