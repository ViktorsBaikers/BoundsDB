//! Ending the delivery of rows to a session.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use boundsdb_types::{Error, ErrorCode};

/// Withdraws a session, also from another thread. Clones share it.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Access {
    withdrawn: Arc<AtomicBool>,
}

impl Access {
    /// Refuses every later call of the session, except dropping it.
    pub fn withdraw(&self) {
        self.withdrawn.store(true, Ordering::SeqCst);
    }

    pub(crate) fn check(&self) -> Result<(), Error> {
        if self.withdrawn.load(Ordering::SeqCst) {
            let message = "the access of this session was withdrawn";
            return Err(Error::new(ErrorCode::AccessWithdrawn, message));
        }
        Ok(())
    }
}
