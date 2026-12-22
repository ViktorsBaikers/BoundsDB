use std::ffi::OsString;
use std::path::Path;

use boundsdb::{Comparison, Error, ErrorCode};

use crate::json::Json;

fn invalid(message: String) -> Error {
    Error::new(ErrorCode::InvalidArgument, message)
}

pub fn run(path: &Path, options: &[OsString]) -> Result<(), Error> {
    const NAMES: [&str; 4] = ["--table", "--baseline", "--candidate", "--where"];
    let mut found: [Option<&str>; 4] = [None; 4];
    for pair in options.chunks(2) {
        let [name, value] = pair else {
            return Err(invalid("an option lacks its value".into()));
        };
        let at = NAMES.iter().position(|known| name == known);
        let at = at.ok_or_else(|| invalid(format!("unknown option {}", name.display())))?;
        if found[at].replace(crate::text(value)?).is_some() {
            return Err(invalid(format!("{} is given twice", NAMES[at])));
        }
    }
    let [Some(table), Some(baseline), Some(candidate), filter] = found else {
        return Err(invalid(
            "compare needs --table, --baseline and --candidate".into(),
        ));
    };
    let result = crate::open(path)?.compare(&Comparison {
        table,
        baseline,
        candidate,
        filter,
    })?;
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
