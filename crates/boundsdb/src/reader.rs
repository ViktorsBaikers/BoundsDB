//! A result that is read batch by batch.

use std::marker::PhantomData;

use boundsdb_types::{Error, Value};

use crate::dml::unsupported;
use crate::{Rows, Session};

/// The rows of one query, which borrows its session.
#[derive(Debug)]
#[non_exhaustive]
pub struct Reader<'a> {
    session: PhantomData<&'a mut ()>,
}

impl Reader<'_> {
    /// At most `max_rows` further rows, or `None` after the last.
    pub fn next_batch(&mut self, _max_rows: usize) -> Result<Option<Rows>, Error> {
        Err(unsupported("a reader"))
    }
}

/// [`Session::read`].
pub(crate) fn open<'a>(
    _session: &'a mut Session<'_>,
    _sql: &str,
    _params: &[Value],
) -> Result<Reader<'a>, Error> {
    Err(unsupported("a reader"))
}
