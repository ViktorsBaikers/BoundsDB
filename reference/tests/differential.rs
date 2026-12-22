use std::fs;
use std::path::PathBuf;

use boundsdb::{Column, Database, Outcome, Rows, Value};
use boundsdb_reference::bigint::Big;
use boundsdb_reference::eval::{Answer, Expected, Seen, answer, count};
use boundsdb_reference::generate::{self, FOREIGN, TYPES};
use boundsdb_reference::{Function, Item, Node, OPS, Op, Query, Table, Type, Val, days};

const SEED: u64 = 0x0004_b0b0_5eed;
const CASES: usize = 20_000;

/// The value that a caller supplies for a parameter.
fn supplied(ty: Type, value: &Val) -> Value {
    let whole = |number: &Big| number.to_string().parse::<i128>().expect("within 128 bits");
    match (ty, value) {
        (_, Val::Null) => Value::Null,
        (_, Val::Bool(flag)) => Value::Boolean(*flag),
        (Type::SmallInt, Val::Num(n, _)) => Value::SmallInt(whole(n) as i16),
        (Type::Integer, Val::Num(n, _)) => Value::Integer(whole(n) as i32),
        (Type::BigInt, Val::Num(n, _)) => Value::BigInt(whole(n) as i64),
        (Type::HugeInt, Val::Num(n, _)) => Value::HugeInt(whole(n)),
        (_, Val::Num(n, scale)) => Value::Decimal {
            unscaled: whole(n),
            scale: *scale,
        },
        (_, Val::Text(text)) => Value::Text(text.clone()),
        (_, Val::Bytes(bytes)) => Value::Bytes(bytes.clone()),
        (_, Val::Date(day)) => Value::Date((day - days(1970, 1, 1)) as i32),
        (_, Val::Time(micros)) => {
            Value::Timestamp(micros - days(1970, 1, 1) * boundsdb_reference::DAY)
        }
    }
}

fn shown(row: &[Value]) -> Vec<String> {
    let values = row.iter().map(|value| match value {
        Value::Null => "\u{0}null".to_string(),
        value => value.to_string(),
    });
    values.collect()
}

/// Why the rows are not an answer of the reference, if they are not.
fn difference(found: &Rows, wanted: &Answer) -> Option<String> {
    let columns: Vec<String> = found
        .columns
        .iter()
        .map(|c| format!("{} {}", c.name, c.data_type))
        .collect();
    if columns != wanted.columns {
        return Some(format!("columns {columns:?}, not {:?}", wanted.columns));
    }
    let after = wanted.rows.len().saturating_sub(wanted.offset);
    let length = wanted.limit.map_or(after, |limit| limit.min(after));
    if found.rows.len() != length {
        return Some(format!("{} rows, not {length}", found.rows.len()));
    }
    let mut used = vec![false; wanted.rows.len()];
    for (at, row) in found.rows.iter().enumerate() {
        let typed = |(value, column): (&Value, &Column)| value.fits(column.data_type);
        if !row.iter().zip(&found.columns).all(typed) {
            return Some(format!("row {at} is {row:?}, not of the column types"));
        }
        let row = shown(row);
        let rank = wanted.rows[wanted.offset + at].0;
        // Rows with equal sort keys may come in any order.
        let same = wanted
            .rows
            .iter()
            .enumerate()
            .find(|(i, (r, v))| *r == rank && !used[*i] && v.as_ref() == Some(&row));
        match same {
            Some((i, _)) => used[i] = true,
            None => return Some(format!("row {at} is {row:?}; wanted {:?}", wanted.rows)),
        }
    }
    None
}

/// Every name that the run must have counted at least once.
fn required() -> Vec<String> {
    let types: Vec<String> = TYPES.iter().map(Type::to_string).collect();
    let mut names = Vec::new();
    for a in &types {
        for b in &types {
            for op in OPS.iter().filter(|op| !matches!(op, Op::And | Op::Or)) {
                names.push(format!("op {} {a} {b}", op.symbol()));
            }
            for form in ["case", "nullif", "in", "between"] {
                names.push(format!("{form} {a} {b}"));
            }
            names.push(format!("cast {a} {b}"));
        }
        for extra in ["DECIMAL(1,0)", "DECIMAL(4,2)", "DECIMAL(38,2)"] {
            names.push(format!("cast {a} {extra}"));
        }
        names.push(format!("negate {a}"));
        for negated in [false, true] {
            names.push(format!("isnull {a} negated={negated}"));
            for nulls in ["None", "Some(true)", "Some(false)"] {
                names.push(format!("order {a} desc={negated} nulls={nulls}"));
            }
        }
        for function in ["Count", "Sum", "Min", "Max"] {
            names.push(format!("aggregate {function} {a}"));
        }
        names.push(format!("group key {a}"));
    }
    for op in ["AND", "OR"] {
        for a in ["BOOLEAN", "other"] {
            for b in ["BOOLEAN", "other"] {
                names.push(format!("op {op} {a} {b}"));
            }
        }
    }
    for op in OPS {
        names.push(format!("null left of {}", op.symbol()));
        names.push(format!("null right of {}", op.symbol()));
    }
    names.extend(FOREIGN.iter().map(|form| format!("refused form {form}")));
    for operand in [false, true] {
        for otherwise in [false, true] {
            names.push(format!("form case operand={operand} else={otherwise}"));
        }
        names.push(format!("form in negated={operand}"));
        names.push(format!("form between negated={operand}"));
        names.push(format!("form star grouped={operand}"));
        names.push(format!("form limit ordered={operand}"));
        names.push(format!("form offset ordered={operand}"));
    }
    let forms = [
        "column",
        "literal",
        "parameter",
        "window parameter",
        "group key",
        "not",
        "coalesce",
        "alias",
        "where",
        "group by",
        "ungrouped aggregate",
        "table alias",
        "qualified column",
        "explain",
    ];
    names.extend(forms.map(|form| format!("form {form}")));
    names.push("aggregate CountRows *".into());
    for form in ["case", "coalesce", "nullif", "cast", "negate"] {
        names.push(format!("parameter in {form}"));
    }
    for how in ["operator", "is null", "cast"] {
        names.push(format!("near miss {how}"));
    }
    for how in ["alias", "column name", "shared alias", "unknown name"] {
        names.push(format!("order by {how}"));
    }
    names.push("overflow edge true".into());
    names.push("overflow edge false".into());
    for outcome in [
        "rows",
        "plan",
        "ARITHMETIC_OVERFLOW",
        "UNSUPPORTED",
        "TYPE_MISMATCH",
        "INVALID_ARGUMENT",
        "UNKNOWN_COLUMN",
    ] {
        names.push(format!("outcome {outcome}"));
    }
    names.push("null in a result".into());
    names.push("null in a row of the table".into());
    names.push("empty table".into());
    names
}

struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn engine_matches_reference() {
    println!("seed {SEED:#x}, {CASES} cases");
    let mut seen = Seen::new();
    let (tables, cases) = generate::generate(SEED, CASES, &mut seen);
    assert_eq!(cases.len(), CASES);
    let temp = Temp(
        PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("differential-{}", std::process::id())),
    );
    let _ = fs::remove_dir_all(&temp.0);
    fs::create_dir(&temp.0).unwrap();
    let database = Database::init(&temp.0.join("db")).unwrap();
    let mut session = database.session();
    for table in &tables {
        for sql in generate::create(table) {
            let done = session.execute(&sql, &[]);
            done.unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
        if table.rows.is_empty() {
            count(&mut seen, "empty table");
        }
        if table.rows.iter().flatten().any(|v| *v == Val::Null) {
            count(&mut seen, "null in a row of the table");
        }
    }
    let mut mismatches = Vec::new();
    let mut edges = 0;
    for (number, case) in cases.iter().enumerate() {
        let table = &tables[case.table];
        let (sql, parameters) = generate::write(&case.query, &table.name);
        let parameters: Vec<Value> = parameters
            .iter()
            .map(|(ty, value)| supplied(*ty, value))
            .collect();
        let mut met = Seen::new();
        let wanted = answer(&case.query, table, &mut met);
        // A form of the language is reached only by a case that is answered.
        let refused = matches!(wanted, Expected::Refused(_));
        for (name, times) in met {
            if !(refused && name.starts_with("form ")) {
                *seen.entry(name).or_insert(0) += times;
            }
        }
        if let Some((name, overflows)) = &case.edge {
            let got = match &wanted {
                Expected::Refused(codes) => codes.iter().copied().next(),
                _ => None,
            };
            assert_eq!(got, generate::edge_code(*overflows), "{name}: {sql}");
            count(&mut seen, format!("overflow edge {overflows}"));
            edges += 1;
        }
        let found = session.execute(&sql, &parameters);
        let wrong = match (&wanted, found) {
            (Expected::Rows(wanted), Ok(Outcome::Rows(found))) => {
                count(&mut seen, "outcome rows");
                if found.rows.iter().flatten().any(Value::is_null) {
                    count(&mut seen, "null in a result");
                }
                difference(&found, wanted)
            }
            (Expected::Plan(steps), Ok(Outcome::Rows(found))) => {
                count(&mut seen, "outcome plan");
                let names: Vec<String> = found.rows.iter().map(|r| r[1].to_string()).collect();
                (names != *steps).then(|| format!("steps {names:?}, not {steps:?}"))
            }
            (Expected::Refused(codes), Err(error)) => {
                let code = error.code.as_str();
                count(&mut seen, format!("outcome {code}"));
                if !codes.contains(code) {
                    Some(format!("{error}, not one of {codes:?}"))
                } else if error.span.is_none() {
                    Some(format!("no span: {error}"))
                } else {
                    None
                }
            }
            (wanted, found) => Some(format!("{found:?}, not {wanted:?}")),
        };
        if let Some(wrong) = wrong {
            let parameters = format!("{parameters:?}");
            mismatches.push(format!(
                "case {number}: {sql}\n  parameters {parameters}\n  rows {:?}\n  {wrong}",
                table.rows.len()
            ));
        }
    }
    for (name, times) in &seen {
        println!("{times:>7}  {name}");
    }
    println!(
        "{} cases, {edges} overflow edges, {} mismatches",
        cases.len(),
        mismatches.len()
    );
    let first: Vec<&String> = mismatches.iter().take(12).collect();
    assert!(
        mismatches.is_empty(),
        "{} mismatches, seed {SEED:#x}:\n{}",
        mismatches.len(),
        first
            .iter()
            .map(|m| m.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
    let missing: Vec<String> = required()
        .into_iter()
        .filter(|name| seen.get(name).copied().unwrap_or(0) == 0)
        .collect();
    assert!(
        missing.is_empty(),
        "{} forms were never reached: {:?}",
        missing.len(),
        &missing[..missing.len().min(30)]
    );
}

#[test]
fn a_sum_of_no_number_allows_only_its_own_code() {
    let table = Table {
        name: "t".into(),
        columns: TYPES.to_vec(),
        rows: Vec::new(),
    };
    let sum = Node::Aggregate(Function::Sum, Some(Box::new(Node::Column(0))));
    let rows = Node::Aggregate(Function::CountRows, None);
    let query = Query {
        items: vec![Item::Expr(sum, None), Item::Expr(rows, None)],
        ..Query::default()
    };
    assert_eq!(TYPES[0], Type::Boolean);
    match answer(&query, &table, &mut Seen::new()) {
        Expected::Refused(codes) => assert_eq!(Vec::from_iter(codes), ["TYPE_MISMATCH"]),
        other => panic!("{other:?}"),
    }
}

#[test]
fn bigint_known_answers() {
    let big = |text: &str| Big::parse(text).unwrap();
    let two_to_127 = "170141183460469231731687303715884105728";
    let mut power = big("1");
    for _ in 0..127 {
        power = power.mul(&big("2"));
    }
    assert_eq!(power.to_string(), two_to_127);
    assert_eq!(power.sub(&big("1")), Big::from_i128(i128::MAX));
    assert_eq!(power.negated(), Big::from_i128(i128::MIN));
    let mut factorial = big("1");
    for n in 1..=30 {
        factorial = factorial.mul(&Big::from_i128(n));
    }
    assert_eq!(factorial.to_string(), "265252859812191058636308480000000");
    // (10^38 - 1)^2 = 10^76 - 2 * 10^38 + 1.
    let top = Big::ten_to(38).sub(&big("1"));
    let square = format!("{}8{}1", "9".repeat(37), "0".repeat(37));
    assert_eq!(top.mul(&top).to_string(), square);
    assert_eq!(top.negated().mul(&top).to_string(), format!("-{square}"));
    assert_eq!(
        big("1000000000000000000").add(&big("-1")).to_string(),
        "999999999999999999"
    );
    assert_eq!(big("-0"), Big::default());
    assert_eq!(big("000000000000000000000007").to_string(), "7");
    assert!(Big::parse("").is_none() && Big::parse("-").is_none() && Big::parse("1.0").is_none());
    assert!(big("-2") < big("-1") && big("-1") < big("0") && big("999999999") < big("1000000000"));
    assert_eq!(big("-5").decimal(2), "-0.05");
    assert_eq!(big("12345").decimal(2), "123.45");
    assert_eq!(big("0").decimal(3), "0.000");
    // Agreement with 128-bit arithmetic where it does not overflow.
    let mut random = generate::Random(SEED);
    for _ in 0..20_000 {
        let shift = random.below(64);
        let a = i128::from(random.draw() as i64) << random.below(63);
        let b = i128::from(random.draw() as i64) >> shift;
        let (x, y) = (Big::from_i128(a), Big::from_i128(b));
        assert_eq!(x.cmp(&y), a.cmp(&b));
        if let Some(sum) = a.checked_add(b) {
            assert_eq!(x.add(&y).to_string(), sum.to_string());
        }
        if let Some(rest) = a.checked_sub(b) {
            assert_eq!(x.sub(&y).to_string(), rest.to_string());
        }
        if let Some(product) = a.checked_mul(b) {
            assert_eq!(x.mul(&y).to_string(), product.to_string());
        }
    }
}
