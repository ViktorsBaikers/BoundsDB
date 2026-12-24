use std::path::Path;

use boundsdb::{Error, IndexView, TableView, ViewDefinition};

use crate::json::Json;

fn table(table: &TableView) -> Json {
    let columns = table.columns.iter().map(|column| {
        let mut fields = vec![
            ("id", Json::text(column.id)),
            ("name", Json::text(&column.name)),
            ("type", Json::text(column.data_type)),
            ("nullable", Json::Bool(column.nullable)),
        ];
        if let Some(default) = &column.default {
            fields.push(("default", crate::value(default)));
        }
        Json::Object(fields)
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
    let mut fields = vec![
        ("id", Json::text(table.id)),
        ("name", Json::text(&table.name)),
        ("rows", Json::text(table.rows)),
        ("columns", Json::Array(columns.collect())),
        ("keys", Json::Array(keys.collect())),
        ("checks", Json::Array(checks.collect())),
    ];
    if !table.indexes.is_empty() {
        let indexes = table.indexes.iter().map(index);
        fields.push(("indexes", Json::Array(indexes.collect())));
    }
    Json::Object(fields)
}

fn names(names: &[String]) -> Json {
    Json::Array(names.iter().map(Json::text).collect())
}

fn index(index: &IndexView) -> Json {
    Json::Object(vec![
        ("name", Json::text(&index.name)),
        ("unique", Json::Bool(index.unique)),
        ("columns", names(&index.columns)),
    ])
}

fn view(view: &ViewDefinition) -> Json {
    Json::Object(vec![
        ("name", Json::text(&view.name)),
        ("table", Json::text(&view.table)),
        ("columns", names(&view.columns)),
        ("sql", Json::text(&view.sql)),
    ])
}

pub fn run(path: &Path) -> Result<(), Error> {
    let catalog = crate::open(path)?.catalog();
    let mut fields = vec![
        ("schema", Json::text("boundsdb.catalog/1")),
        ("revision", Json::text(catalog.revision)),
        ("catalog_version", Json::text(catalog.catalog_version)),
        (
            "tables",
            Json::Array(catalog.tables.iter().map(table).collect()),
        ),
    ];
    if !catalog.views.is_empty() {
        let views = catalog.views.iter().map(view);
        fields.push(("views", Json::Array(views.collect())));
    }
    crate::emit(Json::Object(fields))
}
