//! Every form that rule text allows, alone and nested up to its limit.

use std::fs;
use std::path::PathBuf;

use boundsdb::{Comparison, Database, Error, ErrorCode};

/// Forms of a number around `{}`.
const NUMBERS: [&str; 13] = [
    "({})",
    "- {}",
    "{} + 1",
    "1 - {}",
    "{} * 1",
    "CASE WHEN true THEN {} END",
    "CASE WHEN false THEN 1 ELSE {} END",
    "CASE {} WHEN 1 THEN 2 ELSE 3 END",
    "CASE units WHEN {} THEN 1 END",
    "CAST({} AS BIGINT)",
    "COALESCE({}, 1)",
    "COALESCE(NULL, {})",
    "NULLIF({}, 0)",
];

/// Forms of a condition around `{}`.
const CONDITIONS: [&str; 19] = [
    "({})",
    "NOT {}",
    "{} AND true",
    "false OR {}",
    "({}) = true",
    "({}) <> false",
    "({}) != false",
    "({}) < true",
    "({}) <= true",
    "({}) > false",
    "({}) >= false",
    "({}) IS NULL",
    "({}) IS NOT NULL",
    "({}) BETWEEN false AND true",
    "({}) NOT BETWEEN false AND false",
    "({}) IN (true, false)",
    "({}) NOT IN (false)",
    "CASE WHEN {} THEN true END",
    "CAST({} AS BOOLEAN)",
];

struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs `text` as the input of this name, beside sound ones.
fn compare(database: &Database, input: &str, text: &str) -> Result<(), Error> {
    let side = |name| if input == name { text } else { "units" };
    let result = database.compare(&Comparison {
        table: "usage",
        baseline: side("baseline"),
        candidate: side("candidate"),
        filter: (input == "filter").then_some(text),
    });
    result.map(|_| ())
}

fn limit(database: &Database, input: &str, text: &str, name: &str) {
    let error = compare(database, input, text).expect_err(name);
    assert_eq!(
        (error.code, error.detail("limit"), error.detail("input")),
        (ErrorCode::LimitExceeded, Some(name), Some(input)),
        "{error}"
    );
}

#[test]
fn every_rule_form_is_accepted_and_limited() {
    let path = std::env::temp_dir().join(format!("boundsdb-rule-forms-{}", std::process::id()));
    fs::create_dir(&path).unwrap();
    let temp = Temp(path);
    let database = Database::init(&temp.0).unwrap();
    let mut session = database.session();
    for sql in [
        "CREATE TABLE usage (class TEXT PRIMARY KEY, units BIGINT NOT NULL)",
        "INSERT INTO usage VALUES ('L', 220), ('M', 600)",
    ] {
        session.execute(sql, &[]).unwrap();
    }

    for leaf in [
        "units",
        "UNITS",
        "\"units\"",
        "1",
        "-9223372036854775808",
        "170141183460469231731687303715884105727 * 0",
        "1.5",
        "NULL",
    ] {
        for input in ["baseline", "candidate"] {
            compare(&database, input, leaf).unwrap_or_else(|error| panic!("{leaf}: {error}"));
        }
    }
    for leaf in ["true", "FALSE", "NULL", "class = 'L; DROP TABLE usage'"] {
        compare(&database, "filter", leaf).unwrap_or_else(|error| panic!("{leaf}: {error}"));
    }

    for (forms, leaf, input) in [
        (&NUMBERS[..], "units", "baseline"),
        (&NUMBERS[..], "units", "candidate"),
        (&CONDITIONS[..], "units > 0", "filter"),
    ] {
        for form in forms {
            let mut text = leaf.to_owned();
            let mut accepted = 0;
            let error = loop {
                text = form.replace("{}", &text);
                match compare(&database, input, &text) {
                    Ok(()) => accepted += 1,
                    Err(error) => break error,
                }
            };
            assert!(accepted >= 40, "{form}: {accepted} then {error}");
            assert_eq!(
                (error.code, error.detail("limit")),
                (ErrorCode::LimitExceeded, Some("MAX_EXPR_DEPTH")),
                "{form}: {error}"
            );
            // Far past the limit nothing overflows its stack.
            let (before, after) = form.split_once("{}").unwrap();
            let far = [&before.repeat(20_000), leaf, &after.repeat(20_000)].concat();
            limit(&database, input, &far, "MAX_EXPR_DEPTH");
        }
    }

    let list = |items| format!("units IN ({}1)", "1,".repeat(items));
    limit(&database, "filter", &list(5_000), "MAX_EXPR_NODES");
    limit(&database, "filter", &list(200_000), "MAX_TOKENS");
    let long = format!("class = '{}'", "x".repeat(1 << 20));
    limit(&database, "filter", &long, "MAX_STATEMENT_BYTES");
    // Literals of all three inputs share one allowance.
    let half = format!("CASE WHEN '{}' = '' THEN 1 END", "x".repeat(600_000));
    let error = database
        .compare(&Comparison {
            table: "usage",
            baseline: &half,
            candidate: &half,
            filter: None,
        })
        .unwrap_err();
    assert_eq!(
        error.detail("limit"),
        Some("MAX_STATEMENT_BYTES"),
        "{error}"
    );
}
