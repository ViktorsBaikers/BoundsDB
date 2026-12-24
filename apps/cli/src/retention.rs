use std::ffi::OsString;

use boundsdb::Error;

/// `retention set|clear|preview PATH ...`.
pub fn run(_arguments: &[OsString]) -> Result<(), Error> {
    Err(crate::unsupported("retention"))
}
