use std::ffi::OsString;
use std::path::Path;

use boundsdb::{Error, ErrorCode, Outcome, Value};

use crate::json::Json;

/// The options.
pub const NAMES: [&str; 2] = ["--limit", "--offset"];

fn invalid(message: String) -> Error {
    Error::new(ErrorCode::InvalidArgument, message)
}

pub fn run(path: &Path, options: &[OsString]) -> Result<(), Error> {
    // Without a limit every retained revision is listed.
    let mut found = [None; 2];
    for pair in options.chunks(2) {
        let name = &pair[0];
        let at = NAMES.iter().position(|known| name == known);
        let at = at.ok_or_else(|| invalid(format!("unknown option `{}`", name.display())))?;
        let Some(value) = pair.get(1) else {
            return Err(invalid(format!("`{}` lacks its value", name.display())));
        };
        let value = crate::count(NAMES[at], crate::text(value)?)?;
        if found[at].replace(value).is_some() {
            return Err(invalid(format!("{} is given twice", NAMES[at])));
        }
    }
    let database = crate::open(path)?;
    let [limit, offset] = found;
    let bound = |n: u64| Value::HugeInt(n.into());
    let params = [bound(limit.unwrap_or(u64::MAX)), bound(offset.unwrap_or(0))];
    let outcome = database
        .session()
        .execute("SHOW SNAPSHOTS LIMIT ? OFFSET ?", &params)?;
    let Outcome::Rows(rows) = outcome else {
        return Err(invalid("SHOW SNAPSHOTS gave no rows".into()));
    };
    for row in &rows.rows {
        let schema = [("schema", Json::text("boundsdb.snapshots/1"))];
        let names = ["revision", "committed_at", "transaction", "kind", "pinned"];
        let fields = names.into_iter().zip(row.iter().map(crate::value));
        crate::emit(Json::Object(schema.into_iter().chain(fields).collect()))?;
    }
    Ok(())
}
