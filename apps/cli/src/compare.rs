use std::ffi::OsString;
use std::path::Path;

use boundsdb::{Comparison, Error, ErrorCode, Revision};

use crate::json::Json;

fn invalid(message: String) -> Error {
    Error::new(ErrorCode::InvalidArgument, message)
}

/// The options, the required ones first.
pub const NAMES: [&str; 5] = [
    "--table",
    "--baseline",
    "--candidate",
    "--where",
    "--snapshot",
];

pub fn run(path: &Path, options: &[OsString]) -> Result<(), Error> {
    let mut found: [Option<&str>; 5] = [None; 5];
    for pair in options.chunks(2) {
        let name = &pair[0];
        let at = NAMES.iter().position(|known| name == known);
        let at = at.ok_or_else(|| invalid(format!("unknown option `{}`", name.display())))?;
        let Some(value) = pair.get(1) else {
            let message = format!("`{}` lacks its value", name.display());
            return Err(invalid(message));
        };
        if found[at].replace(crate::text(value)?).is_some() {
            return Err(invalid(format!("{} is given twice", NAMES[at])));
        }
    }
    let [
        Some(table),
        Some(baseline),
        Some(candidate),
        filter,
        snapshot,
    ] = found
    else {
        let required = NAMES.iter().zip(found).take(3);
        let missing = required.filter_map(|(name, value)| value.is_none().then_some(*name));
        let missing: Vec<&str> = missing.collect();
        return Err(invalid(format!("compare needs {}", missing.join(", "))));
    };
    let snapshot = snapshot.map(|text| crate::count("--snapshot", text));
    let snapshot = snapshot.transpose()?.map(Revision);
    let request = Comparison {
        table,
        baseline,
        candidate,
        filter,
    };
    let database = crate::open(path)?;
    let result = match snapshot {
        Some(revision) => {
            let mut session = database.session();
            session.begin_at(revision)?;
            session.compare(&request)?
        }
        None => database.compare(&request)?,
    };
    crate::emit(Json::Object(vec![
        ("schema", Json::text("boundsdb.compare/1")),
        ("table", Json::text(&result.table)),
        ("revision", Json::text(result.revision)),
        ("type", Json::text(result.data_type)),
        ("baseline", crate::value(&result.baseline)),
        ("candidate", crate::value(&result.candidate)),
        ("difference", crate::value(&result.difference)),
    ]))
}
