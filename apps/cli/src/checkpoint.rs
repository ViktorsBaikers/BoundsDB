use std::ffi::OsString;
use std::path::Path;

use boundsdb::Error;

pub fn run(_path: &Path, _options: &[OsString]) -> Result<(), Error> {
    Err(crate::unsupported("checkpoint"))
}
