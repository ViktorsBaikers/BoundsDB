use std::path::Path;

use boundsdb::{Database, Error, doctor_step};

use crate::json::Json;

pub fn run(path: &Path) -> Result<(), Error> {
    let health = Database::init(path)?.health();
    crate::emit(Json::Object(vec![
        ("schema", Json::text("boundsdb.init/1")),
        ("database", Json::text(health.database)),
        ("format", Json::text(health.format)),
        ("revision", Json::text(health.revision)),
    ]))
    .map_err(|mut error| {
        let step = doctor_step(path);
        error.message += &format!("; the database was created, {step} to see it");
        error
    })
}
