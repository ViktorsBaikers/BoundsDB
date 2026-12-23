use std::path::Path;

use boundsdb::{Error, TableView};

use crate::json::Json;

fn table(table: &TableView) -> Json {
    let columns = table.columns.iter().map(|column| {
        Json::Object(vec![
            ("id", Json::text(column.id)),
            ("name", Json::text(&column.name)),
            ("type", Json::text(column.data_type)),
            ("nullable", Json::Bool(column.nullable)),
        ])
    });
    let keys = table.keys.iter().map(|key| {
        let columns = key.columns.iter().map(Json::text);
        Json::Object(vec![
            ("id", Json::text(key.id)),
            ("kind", Json::text(key.kind)),
            ("columns", Json::Array(columns.collect())),
        ])
    });
    let checks = table.checks.iter().map(|check| {
        Json::Object(vec![
            ("id", Json::text(check.id)),
            ("sql", Json::text(&check.sql)),
        ])
    });
    Json::Object(vec![
        ("id", Json::text(table.id)),
        ("name", Json::text(&table.name)),
        ("rows", Json::text(table.rows)),
        ("columns", Json::Array(columns.collect())),
        ("keys", Json::Array(keys.collect())),
        ("checks", Json::Array(checks.collect())),
    ])
}

pub fn run(path: &Path) -> Result<(), Error> {
    let catalog = crate::open(path)?.catalog();
    crate::emit(Json::Object(vec![
        ("schema", Json::text("boundsdb.catalog/1")),
        ("revision", Json::text(catalog.revision)),
        ("catalog_version", Json::text(catalog.catalog_version)),
        (
            "tables",
            Json::Array(catalog.tables.iter().map(table).collect()),
        ),
    ]))
}
