use boundsdb_types::{Error, ErrorCode, Value};

use crate::{Outcome, Session};

pub(crate) fn load(
    _session: &mut Session<'_>,
    _table: &str,
    _columns: &[&str],
    _rows: &mut dyn Iterator<Item = Vec<Value>>,
) -> Result<Outcome, Error> {
    let message = "loading rows is not supported yet";
    Err(Error::new(ErrorCode::Unsupported, message))
}
