use std::path::Path;

use boundsdb::{Error, ErrorCode};

pub fn run(path: &Path) -> Result<(), Error> {
    crate::open(path)?;
    let message = "the catalog command is not supported yet";
    Err(Error::new(ErrorCode::Unsupported, message))
}
