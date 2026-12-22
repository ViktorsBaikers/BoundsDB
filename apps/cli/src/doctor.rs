use std::path::Path;

use boundsdb::{Database, Error, Notice};

use crate::json::Json;

pub fn run(path: &Path) -> Result<(), Error> {
    let health = Database::open(path)?.health();
    let notice = |notice: &Notice| {
        Json::Object(vec![
            ("kind", Json::text(notice.kind.as_str())),
            ("slot", Json::text(notice.slot)),
            ("revision", Json::text(notice.revision)),
            ("offset", Json::text(notice.offset)),
            ("length", Json::text(notice.length)),
        ])
    };
    crate::emit(Json::Object(vec![
        ("schema", Json::text("boundsdb.doctor/1")),
        ("status", Json::text("ok")),
        ("database", Json::text(health.database)),
        ("format", Json::text(health.format)),
        ("revision", Json::text(health.revision)),
        (
            "checkpoint_revision",
            Json::text(health.checkpoint_revision),
        ),
        ("log_bytes", Json::text(health.log_bytes)),
        ("tables", Json::text(health.tables)),
        (
            "notices",
            Json::Array(health.notices.iter().map(notice).collect()),
        ),
    ]))
}
