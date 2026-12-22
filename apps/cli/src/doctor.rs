use std::path::Path;

use boundsdb::{Database, Error, Notice, TransactionId};

use crate::json::Json;

/// The health of a database and, with `id`, whether it holds that identity.
pub fn run(path: &Path, id: Option<&str>) -> Result<(), Error> {
    let id = id.map(str::parse::<TransactionId>).transpose()?;
    let database = Database::open(path)?;
    let found = id
        .map(|id| Ok::<_, Error>((id, database.transaction_status(id)?)))
        .transpose()?;
    let health = database.health();
    let notice = |notice: &Notice| {
        Json::Object(vec![
            ("kind", Json::text(notice.kind.as_str())),
            ("slot", Json::text(notice.slot)),
            ("revision", Json::text(notice.revision)),
            ("offset", Json::text(notice.offset)),
            ("length", Json::text(notice.length)),
        ])
    };
    let mut fields = vec![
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
    ];
    if let Some((id, revision)) = found {
        let mut transaction = vec![("id", Json::text(id))];
        match revision {
            Some(revision) => {
                transaction.push(("status", Json::text("committed")));
                transaction.push(("revision", Json::text(revision)));
            }
            None => transaction.push(("status", Json::text("not_committed"))),
        }
        fields.push(("transaction", Json::Object(transaction)));
    }
    crate::emit(Json::Object(fields))
}
