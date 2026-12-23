mod common;

use common::Temp;
use std::collections::BTreeMap;

use boundsdb::limits::{
    MAX_EXPR_DEPTH, MAX_EXPR_NODES, MAX_IDENTIFIER_BYTES, MAX_STATEMENT_BYTES, MAX_TOKENS,
};
use boundsdb::{Comparison, Database, Error, ErrorCode, Value};

const SEED: u64 = 0x5eed_0008;
const INPUTS: [&str; 3] = ["baseline", "candidate", "filter"];

/// xorshift64.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

struct Run<'a> {
    database: &'a Database,
    rng: Rng,
    /// The cases at and past each limit.
    counts: BTreeMap<&'static str, (u32, u32)>,
}

impl Run<'_> {
    fn compare(&self, table: &str, input: &str, text: &str) -> Result<(), Error> {
        // The other sides are the first column of the table.
        let plain = match table {
            "usage" => "units".to_owned(),
            _ => "a".repeat(MAX_IDENTIFIER_BYTES),
        };
        let side = |name| if input == name { text } else { plain.as_str() };
        let result = self.database.compare(&Comparison {
            table,
            baseline: side("baseline"),
            candidate: side("candidate"),
            filter: (input == "filter").then_some(text),
        });
        result.map(drop)
    }

    fn sql(&self, sql: &str) -> Result<(), Error> {
        self.database.session().execute(sql, &[]).map(drop)
    }

    fn at(&mut self, limit: &'static str, result: Result<(), Error>) {
        if let Err(error) = result {
            panic!("at {limit}: {error}");
        }
        self.counts.entry(limit).or_default().0 += 1;
    }

    fn past(&mut self, limit: &'static str, result: Result<(), Error>) -> Error {
        let error = result.expect_err(limit);
        assert_eq!(
            (error.code, error.detail("limit")),
            (ErrorCode::LimitExceeded, Some(limit)),
            "{error}"
        );
        self.counts.entry(limit).or_default().1 += 1;
        error
    }

    fn at_rule(&mut self, limit: &'static str, table: &str, input: &str, text: &str) {
        let result = self.compare(table, input, text);
        self.at(limit, result);
    }

    /// A refused input is named and has a span.
    fn past_rule(&mut self, limit: &'static str, table: &str, input: &str, text: &str) {
        let result = self.compare(table, input, text);
        let error = self.past(limit, result);
        assert_eq!(error.detail("input"), Some(input), "{error}");
        assert!(error.span.is_some(), "{limit}: {error}");
    }

    fn at_sql(&mut self, limit: &'static str, sql: &str) {
        let result = self.sql(sql);
        self.at(limit, result);
    }

    fn past_sql(&mut self, limit: &'static str, sql: &str) {
        let result = self.sql(sql);
        self.past(limit, result);
    }

    /// `head`, then seeded white space up to `length` bytes.
    fn padded(&mut self, head: &str, length: usize) -> String {
        let mut text = head.to_owned();
        while text.len() < length {
            text.push([' ', '\n', '\t', '\r'][self.rng.below(4)]);
        }
        text
    }

    /// A numeric `CASE` of exactly `tokens` tokens, mostly parentheses.
    fn tokens(&mut self, tokens: usize) -> String {
        let wrap = |leaf: &str, n: usize| format!("{}{leaf}{}", "(".repeat(n), ")".repeat(n));
        let mut text = "CASE".to_owned();
        // `CASE` and `END`.
        let mut left = tokens - 2;
        while left > 500 {
            let (a, b) = (60 + self.rng.below(61), 60 + self.rng.below(61));
            text += &format!(" WHEN {} THEN {}", wrap("true", a), wrap("units", b));
            left -= 4 + 2 * (a + b);
        }
        // The last arm takes what is left; an odd rest is one minus sign.
        let (odd, pairs) = (left % 2, (left - 4) / 2);
        let leaf = if odd == 1 { "- units" } else { "units" };
        let (a, b) = (pairs / 2, pairs - pairs / 2);
        text += &format!(" WHEN {} THEN {} END", wrap("true", a), wrap(leaf, b));
        text
    }

    /// `leaf` inside `count` seeded wrappers, each one level of the parser.
    fn nested(&mut self, leaf: &str, other: &str, count: usize, kinds: &[usize]) -> String {
        let (mut open, mut close) = (Vec::new(), Vec::new());
        for _ in 0..count {
            let (before, after) = match kinds[self.rng.below(kinds.len())] {
                0 => ("(", ")".to_owned()),
                1 => ("CASE WHEN true THEN ", format!(" ELSE {other} END")),
                _ => ("- ", String::new()),
            };
            open.push(before);
            close.push(after);
        }
        close.reverse();
        format!("{}{leaf}{}", open.concat(), close.concat())
    }

    /// A searched `CASE` of `arms` arms, so twice that and one or two nodes.
    fn arms(&mut self, leaf: [&str; 2], arms: usize, otherwise: bool) -> String {
        let mut text = "CASE".to_owned();
        for _ in 0..arms {
            text += &format!(" WHEN true THEN {}", leaf[self.rng.below(2)]);
        }
        if otherwise {
            text += &format!(" ELSE {}", leaf[0]);
        }
        text + " END"
    }

    fn statement_bytes(&mut self) {
        const LIMIT: &str = "MAX_STATEMENT_BYTES";
        for input in INPUTS {
            let head = if input == "filter" {
                "units>0"
            } else {
                "units"
            };
            let text = self.padded(head, MAX_STATEMENT_BYTES);
            self.at_rule(LIMIT, "usage", input, &text);
            self.past_rule(LIMIT, "usage", input, &(text + " "));
        }
        let text = self.padded("SELECT units FROM usage", MAX_STATEMENT_BYTES);
        self.at_sql(LIMIT, &text);
        self.past_sql(LIMIT, &(text + " "));

        // The literals of all three inputs count together.
        let side = |n: usize| format!("CASE WHEN class = '{}' THEN 1 END", "y".repeat(n));
        let filter = |n: usize| format!("class <> '{}'", "z".repeat(n));
        let third = MAX_STATEMENT_BYTES / 3;
        let rest = MAX_STATEMENT_BYTES - 2 * third;
        let compare = |run: &Run, last: usize, filtered: bool| {
            let (a, b) = if filtered {
                (third, third)
            } else {
                (MAX_STATEMENT_BYTES / 2, last)
            };
            let text = filter(last);
            run.database
                .compare(&Comparison {
                    table: "usage",
                    baseline: &side(a),
                    candidate: &side(b),
                    filter: filtered.then_some(text.as_str()),
                })
                .map(drop)
        };
        for (last, filtered, input) in [
            (MAX_STATEMENT_BYTES / 2, false, "candidate"),
            (rest, true, "filter"),
        ] {
            let result = compare(self, last, filtered);
            self.at(LIMIT, result);
            let result = compare(self, last + 1, filtered);
            let error = self.past(LIMIT, result);
            assert_eq!(error.detail("input"), Some(input), "{error}");
            assert!(error.span.is_some(), "{error}");
        }
    }

    fn token_count(&mut self) {
        const LIMIT: &str = "MAX_TOKENS";
        for input in INPUTS {
            let (more, tail) = if input == "filter" {
                (2, " > 0")
            } else {
                (0, "")
            };
            let text = self.tokens(MAX_TOKENS - more) + tail;
            self.at_rule(LIMIT, "usage", input, &text);
            let text = self.tokens(MAX_TOKENS - more + 1) + tail;
            self.past_rule(LIMIT, "usage", input, &text);
        }
        // `SELECT`, `FROM` and the table name are three tokens.
        let text = self.tokens(MAX_TOKENS - 3);
        self.at_sql(LIMIT, &format!("SELECT {text} FROM usage"));
        let text = self.tokens(MAX_TOKENS - 2);
        self.past_sql(LIMIT, &format!("SELECT {text} FROM usage"));
    }

    fn depth(&mut self) {
        const LIMIT: &str = "MAX_EXPR_DEPTH";
        // The expression itself is one level.
        let most = MAX_EXPR_DEPTH - 1;
        let numeric: [&[usize]; 6] = [&[0], &[1], &[2], &[0, 1, 2], &[0, 1, 2], &[0, 1, 2]];
        for kinds in numeric {
            for input in ["baseline", "candidate"] {
                let text = self.nested("units", "0", most, kinds);
                self.at_rule(LIMIT, "usage", input, &text);
                self.at_sql(LIMIT, &format!("SELECT {text} FROM usage"));
                let text = self.nested("units", "0", most + 1, kinds);
                self.past_rule(LIMIT, "usage", input, &text);
                self.past_sql(LIMIT, &format!("SELECT {text} FROM usage"));
            }
        }
        for kinds in [&[0][..], &[1], &[0, 1], &[0, 1]] {
            let text = self.nested("true", "false", most, kinds);
            self.at_rule(LIMIT, "usage", "filter", &text);
            let text = self.nested("true", "false", most + 1, kinds);
            self.past_rule(LIMIT, "usage", "filter", &text);
        }
        // A chain is as deep as it is long.
        let mut chain = |terms: usize| {
            (1..terms).fold("units".to_owned(), |text, _| {
                text + [" + units", " - units"][self.rng.below(2)]
            })
        };
        let (long, longer) = (chain(MAX_EXPR_DEPTH), chain(MAX_EXPR_DEPTH + 1));
        let filter = chain(MAX_EXPR_DEPTH - 1) + " > 0";
        // Bound, `CASE operand` is one level deeper than written: the operand is under `=`.
        let mut operand = |terms| format!("CASE {} WHEN 0 THEN 1 END", chain(terms));
        let (deep, deeper) = (operand(MAX_EXPR_DEPTH - 2), operand(MAX_EXPR_DEPTH - 1));
        for input in ["baseline", "candidate"] {
            self.at_rule(LIMIT, "usage", input, &long);
            self.past_rule(LIMIT, "usage", input, &longer);
            self.at_rule(LIMIT, "usage", input, &deep);
            self.past_rule(LIMIT, "usage", input, &deeper);
        }
        self.at_rule(LIMIT, "usage", "filter", &filter);
        self.past_rule(LIMIT, "usage", "filter", &(long + " > 0"));

        // Far past the limit, the stack still holds.
        for text in [
            "(".repeat(200_000),
            "- ".repeat(200_000) + "units",
            "CASE WHEN ".repeat(50_000),
            "CASE WHEN true THEN ".repeat(20_000),
            "units + ".repeat(100_000) + "units",
        ] {
            for input in INPUTS {
                self.past_rule(LIMIT, "usage", input, &text);
            }
        }
    }

    fn nodes(&mut self) {
        const LIMIT: &str = "MAX_EXPR_NODES";
        let arms = MAX_EXPR_NODES / 2;
        for input in INPUTS {
            let leaf = match input {
                "filter" => ["true", "false"],
                _ => ["units", "7"],
            };
            let text = self.arms(leaf, arms - 1, true);
            self.at_rule(LIMIT, "usage", input, &text);
            let text = self.arms(leaf, arms, false);
            self.past_rule(LIMIT, "usage", input, &text);
        }
        // Bound, each arm of `CASE operand` holds a copy of the operand: the 9 nodes,
        // `=`, the value and the result are 12 an arm. With the `CASE` and its `ELSE`,
        // 341 arms make 4,094 nodes; the last result adds two to reach the limit.
        let operand = "units + units + units + units + units";
        let copies = |result: &str| {
            let arms = " WHEN 0 THEN 1".repeat(340);
            format!("CASE {operand}{arms} WHEN 0 THEN {result} ELSE 1 END")
        };
        self.at_rule(LIMIT, "usage", "baseline", &copies("1 + 1"));
        self.past_rule(LIMIT, "usage", "baseline", &copies("- (1 + 1)"));
        let text = self.arms(["units", "7"], arms - 1, true);
        self.at_sql(LIMIT, &format!("SELECT {text} FROM usage"));
        let text = self.arms(["units", "7"], arms, false);
        self.past_sql(LIMIT, &format!("SELECT {text} FROM usage"));
    }

    fn identifiers(&mut self) {
        const LIMIT: &str = "MAX_IDENTIFIER_BYTES";
        let n = MAX_IDENTIFIER_BYTES;
        // Each name as written: plain, two bytes a letter, and a doubled quote.
        let names = [
            "a".repeat(n),
            format!("\"{}\"", "é".repeat(n / 2)),
            format!("\"\"\"{}\"", "q".repeat(n - 1)),
        ];
        let columns = names.join(" BIGINT, ");
        self.sql(&format!("CREATE TABLE wide ({columns} BIGINT)"))
            .unwrap();
        for name in &names {
            let longer = match name.strip_suffix('"') {
                Some(open) => format!("{open}x\""),
                None => format!("{name}x"),
            };
            for input in INPUTS {
                let tail = if input == "filter" { " > 0" } else { "" };
                self.at_rule(LIMIT, "wide", input, &format!("{name}{tail}"));
                self.past_rule(LIMIT, "wide", input, &format!("{longer}{tail}"));
            }
            self.at_sql(LIMIT, &format!("SELECT {name} FROM wide"));
            self.past_sql(LIMIT, &format!("SELECT {longer} FROM wide"));
        }
        let huge = "a".repeat(MAX_STATEMENT_BYTES);
        self.past_rule(LIMIT, "usage", "baseline", &huge);
        let qualified = format!("{}.units", "a".repeat(n + 1));
        self.past_rule(LIMIT, "usage", "candidate", &qualified);
    }
}

fn run() {
    let temp = Temp::new("limits");
    let database = Database::init(&temp.0.join("db")).unwrap();
    let mut session = database.session();
    let create = "CREATE TABLE usage (class TEXT PRIMARY KEY, units BIGINT NOT NULL)";
    session.execute(create, &[]).unwrap();
    session
        .execute("INSERT INTO usage VALUES ('L', 220)", &[])
        .unwrap();
    drop(session);
    let mut run = Run {
        database: &database,
        rng: Rng(SEED),
        counts: BTreeMap::new(),
    };
    run.statement_bytes();
    run.token_count();
    run.depth();
    run.nodes();
    run.identifiers();
    println!("seed {SEED:#x}");
    for (limit, (at, past)) in &run.counts {
        println!("{limit}: {at} at the limit, {past} past it");
        assert!(*at > 0 && *past > 0, "{limit}");
    }
    assert_eq!(run.counts.len(), 5);
}

#[test]
fn generated_text_beyond_limits_returns_limit_exceeded() {
    let thread = std::thread::Builder::new().stack_size(2 * 1024 * 1024);
    thread.spawn(run).unwrap().join().unwrap();
}

#[test]
fn parameters_stop_at_their_limit() {
    let temp = Temp::new("parameters");
    let database = Database::init(&temp.0.join("db")).unwrap();
    let mut session = database.session();
    let create = "CREATE TABLE usage (units BIGINT)";
    session.execute(create, &[]).unwrap();
    // Items of 64 each, so that no expression is near a limit of its own.
    let statement = |parameters: usize| {
        let items: Vec<String> = (0..parameters)
            .step_by(64)
            .map(|at| vec!["?"; 64.min(parameters - at)].join(","))
            .map(|marks| format!("COALESCE({marks}, 1)"))
            .collect();
        format!("SELECT {} FROM usage", items.join(","))
    };
    let max = boundsdb::limits::MAX_PARAMETERS;
    let params = vec![Value::HugeInt(1); max];
    session.execute(&statement(max), &params).unwrap();
    let error = session.execute(&statement(max + 1), &params).unwrap_err();
    assert_eq!(
        (error.code, error.detail("limit")),
        (ErrorCode::LimitExceeded, Some("MAX_PARAMETERS"))
    );
}

#[test]
fn create_table_takes_64_keys_and_checks_and_1024_columns() {
    let temp = Temp::new("table");
    let database = Database::init(&temp.0.join("db")).unwrap();
    for (number, (column, max, limit)) in [
        ("c# BIGINT UNIQUE", 64, "MAX_KEYS"),
        ("c# BIGINT CHECK (c# > 0)", 64, "MAX_CHECKS"),
        ("c# BIGINT", 1024, "MAX_COLUMNS"),
    ]
    .into_iter()
    .enumerate()
    {
        let create = |columns: usize| {
            let columns: Vec<String> = (0..columns)
                .map(|i| column.replace('#', &i.to_string()))
                .collect();
            let sql = format!("CREATE TABLE t{number} ({})", columns.join(", "));
            (database.session().execute(&sql, &[]), sql.len())
        };
        let (refused, length) = create(max + 1);
        let error = refused.unwrap_err();
        assert_eq!(error.detail("limit"), Some(limit), "{error}");
        // The text is refused where it passes the limit, before the catalog is asked.
        let at = error.span.map(|span| span.start as usize);
        assert!(at.is_some_and(|at| at + 40 > length), "{limit}: {at:?}");
        create(max).0.unwrap();
    }
}

/// Each form that the parser, the binder, the evaluator and the codec walk by
/// recursion: what opens it, the leaf type and what closes it.
const FORMS: [(&str, &str, &str); 17] = [
    ("(", "units", ")"),
    ("- ", "units", ""),
    ("NOT ", "flag", ""),
    ("CAST(", "units", " AS HUGEINT)"),
    ("COALESCE(", "units", ", 1)"),
    ("COALESCE(1, ", "units", ")"),
    ("NULLIF(", "units", ", 1)"),
    ("NULLIF(1, ", "units", ")"),
    ("CASE WHEN ", "flag", " THEN true END"),
    ("CASE WHEN true THEN ", "units", " ELSE 0 END"),
    ("CASE WHEN false THEN 0 ELSE ", "units", " END"),
    ("CASE ", "units", " WHEN 1 THEN 2 END"),
    ("true IN (", "flag", ")"),
    ("(", "flag", ") IN (true)"),
    ("(", "flag", ") IS NULL"),
    ("(", "flag", ") BETWEEN false AND true"),
    ("CASE WHEN 1 BETWEEN 0 AND ", "units", " THEN 1 END"),
];

fn every_form() {
    let temp = Temp::new("forms");
    let path = temp.0.join("db");
    let database = Database::init(&path).unwrap();
    let run = |sql: &str| database.session().execute(sql, &[]).map(drop);
    run("CREATE TABLE usage (units BIGINT, flag BOOLEAN)").unwrap();
    run("INSERT INTO usage VALUES (1, true)").unwrap();
    let past = |error: Error| {
        assert_eq!(error.code, ErrorCode::LimitExceeded, "{error}");
    };
    for (number, (open, leaf, close)) in FORMS.into_iter().enumerate() {
        // The deepest nesting that is accepted, and one past it.
        let nest = |n: usize| format!("{}{leaf}{}", open.repeat(n), close.repeat(n));
        let mut deepest = 0;
        for n in 1..=MAX_EXPR_DEPTH {
            match run(&format!("SELECT {} FROM usage", nest(n))) {
                Ok(()) => deepest = n,
                Err(error) => {
                    past(error);
                    break;
                }
            }
        }
        assert!(deepest >= 40, "{open}: {deepest}");
        let text = nest(deepest);
        run(&format!("EXPLAIN SELECT {text} FROM usage")).unwrap();
        // The aggregate around it is one level more.
        let less = nest(deepest - 1);
        run(&format!("SELECT COUNT({less}) FROM usage GROUP BY {less}")).unwrap();
        // Stored, rendered, decoded again and evaluated. Some levels less leave
        // room for what stands around it.
        let rule = format!("({}) IS NOT NULL OR true", nest(deepest - 4));
        run(&format!(
            "CREATE TABLE c{number} (units BIGINT, flag BOOLEAN, CHECK ({rule}))"
        ))
        .unwrap();
        run(&format!("INSERT INTO c{number} VALUES (1, true)")).unwrap();
        for n in [deepest + 1, 20_000] {
            past(run(&format!("SELECT {} FROM usage", nest(n))).unwrap_err());
        }
    }
    assert_eq!(database.catalog().tables.len(), 1 + FORMS.len());
    database.close().unwrap();
    let database = Database::open(&path).unwrap();
    assert_eq!(database.catalog().tables.len(), 1 + FORMS.len());
}

#[test]
fn every_recursive_form_fits_a_two_mebibyte_stack() {
    let thread = std::thread::Builder::new().stack_size(2 * 1024 * 1024);
    thread.spawn(every_form).unwrap().join().unwrap();
}
