//! Seeded tables and queries: a systematic part that pairs every form with
//! every type and NULL placement, the overflow edges, and random queries up to
//! the wanted count.

use crate::bigint::Big;
use crate::eval::{OVERFLOW, Seen, count};
use crate::{DAY, Function, Item, Key, Node, OPS, Op, Order, Query, Table, Type, Val, days, show};

/// The types of the columns `c0` to `c13`.
pub const TYPES: [Type; 14] = [
    Type::Boolean,
    Type::SmallInt,
    Type::Integer,
    Type::BigInt,
    Type::HugeInt,
    Type::Decimal(5, 0),
    Type::Decimal(10, 2),
    Type::Decimal(38, 0),
    Type::Decimal(38, 10),
    Type::Decimal(38, 38),
    Type::Text,
    Type::Bytes,
    Type::Date,
    Type::Timestamp,
];

/// Spellings that are refused; `x` stands for an expression.
pub const FOREIGN: [&str; 10] = [
    "x / 2",
    "x % 2",
    "ROUND(x, 1)",
    "FLOOR(x)",
    "CEIL(x)",
    "ABS(x)",
    "AVG(x)",
    "x || x",
    "+x",
    "x * 1e2",
];

const TEXTS: [&str; 44] = [
    "",
    "a",
    "b",
    "é",
    "x'y",
    "NULL",
    "true",
    "false",
    "0",
    "-12",
    "32768",
    "12.50",
    "1.234",
    " 1",
    "1e3",
    "170141183460469231731687303715884105727",
    "99999999999999999999999999999999999999999",
    "2024-02-29",
    "2023-02-29",
    "0000-01-01",
    "2024-02-29 12:34:56",
    "2024-02-29 12:34:56.5",
    "2024-02-29 12:34:56.1234567",
    "2023-02-29 00:00:00.1234567",
    "2024-02-29 25:00:00.1234567",
    "2024-13-01",
    "1.",
    ".5",
    "-",
    "+1",
    "-0.00",
    "TRUE",
    "2024-2-29",
    "2024-02-29T12:34:56",
    "2024-02-29 12:34:56.",
    "2024-02-29 24:00:00",
    "2024-02-29 00:60:00",
    "2024-02-29 00:00:60",
    "0000-01-01 00:00:00",
    "0000-02-30",
    "0000-01-01 00:00:00.1234567",
    "9999-12-31",
    "-170141183460469231731687303715884105728",
    "-170141183460469231731687303715884105729",
];

/// SplitMix64.
pub struct Random(pub u64);

impl Random {
    pub fn draw(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.draw() % n as u64) as usize
    }

    pub fn percent(&mut self, p: usize) -> bool {
        self.below(100) < p
    }

    fn pick<T: Clone>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())].clone()
    }
}

pub struct Case {
    pub table: usize,
    pub query: Query,
    /// The name of an overflow edge, and whether it must overflow.
    pub edge: Option<(String, bool)>,
}

fn number(text: &str) -> Big {
    Big::parse(text).expect("an integer")
}

fn integer(value: i128) -> Val {
    Val::Num(Big::from_i128(value), 0)
}

fn lit(value: i128) -> Node {
    Node::Literal(integer(value))
}

fn null() -> Node {
    Node::Literal(Val::Null)
}

fn text(value: &str) -> Node {
    Node::Literal(Val::Text(value.into()))
}

fn column(at: usize) -> Node {
    Node::Column(at)
}

fn bin(op: Op, a: Node, b: Node) -> Node {
    Node::Binary(op, Box::new(a), Box::new(b))
}

fn cast(a: Node, to: Type) -> Node {
    Node::Cast(Box::new(a), to)
}

fn aggregate(function: Function, argument: Node) -> Node {
    Node::Aggregate(function, Some(Box::new(argument)))
}

fn rows_counted() -> Node {
    Node::Aggregate(Function::CountRows, None)
}

/// A value of `ty`; `wild` takes the ends of its range more often.
fn value(random: &mut Random, ty: Type, wild: bool) -> Val {
    let edge = random.percent(if wild { 40 } else { 2 });
    let small = random.below(7) as i128 - 3;
    let ends =
        |random: &mut Random, low: i128, high: i128| random.pick(&[low, high, low + 1, high - 1]);
    match ty {
        Type::Boolean => Val::Bool(random.percent(50)),
        Type::SmallInt if edge => integer(ends(random, i16::MIN.into(), i16::MAX.into())),
        Type::Integer if edge => integer(ends(random, i32::MIN.into(), i32::MAX.into())),
        Type::BigInt if edge => integer(ends(random, i64::MIN.into(), i64::MAX.into())),
        Type::HugeInt if edge => integer(ends(random, i128::MIN, i128::MAX)),
        Type::SmallInt | Type::Integer | Type::BigInt | Type::HugeInt => integer(small),
        Type::Decimal(precision, scale) => {
            let top = Big::ten_to(precision).sub(&Big::from_i128(1));
            let unscaled = if edge {
                let near = top.sub(&Big::from_i128(random.below(2) as i128));
                if random.percent(50) {
                    near.negated()
                } else {
                    near
                }
            } else if precision == scale {
                Big::from_i128(small).mul(&Big::ten_to(scale - 1))
            } else {
                Big::from_i128(small * 25).mul(&Big::ten_to(scale.saturating_sub(2)))
            };
            Val::Num(unscaled, scale)
        }
        Type::Text => Val::Text(random.pick(&TEXTS).into()),
        Type::Bytes => {
            Val::Bytes(random.pick(&[Vec::new(), vec![0], vec![0, 255], vec![97], vec![97, 98]]))
        }
        Type::Date => Val::Date(random.pick(&[
            days(1, 1, 1),
            days(9999, 12, 31),
            days(2024, 2, 29),
            days(1970, 1, 1),
            days(1969, 12, 31),
            days(2000, 3, 1),
        ])),
        Type::Timestamp => Val::Time(random.pick(&[
            0,
            days(9999, 12, 31) * DAY + DAY - 1,
            days(1970, 1, 1) * DAY,
            days(1969, 12, 31) * DAY + DAY - 1,
            days(2024, 2, 29) * DAY + 45_296_500_000,
        ])),
    }
}

fn table(random: &mut Random, name: usize, rows: usize, wild: bool) -> Table {
    let mut all = Vec::new();
    for at in 0..rows {
        // The second row is all NULL, and any value may be.
        let row = TYPES.iter().map(|&ty| {
            if at == 1 || random.percent(15) {
                Val::Null
            } else {
                value(random, ty, wild)
            }
        });
        all.push(row.collect());
    }
    Table {
        name: format!("t{name}"),
        columns: TYPES.to_vec(),
        rows: all,
    }
}

/// A table whose numeric columns hold exactly these values, and NULL elsewhere.
fn numbers(name: usize, at: usize, values: &[Big]) -> Table {
    let rows = values.iter().map(|value| {
        let mut row = vec![Val::Null; TYPES.len()];
        row[at] = Val::Num(value.clone(), TYPES[at].scale());
        row
    });
    Table {
        name: format!("t{name}"),
        columns: TYPES.to_vec(),
        rows: rows.collect(),
    }
}

fn select(items: Vec<Node>) -> Query {
    Query {
        items: items.into_iter().map(|n| Item::Expr(n, None)).collect(),
        ..Query::default()
    }
}

/// Column `at`, or a NULL for the place after the last one.
fn source(at: usize) -> Node {
    if at == TYPES.len() {
        null()
    } else {
        column(at)
    }
}

fn case(operand: Option<Node>, arms: Vec<(Node, Node)>, otherwise: Option<Node>) -> Node {
    Node::Case {
        operand: operand.map(Box::new),
        arms,
        otherwise: otherwise.map(Box::new),
    }
}

/// A value for a mark that stands beside a column of `ty`, in the wider type
/// that the mark takes there.
fn supply(ty: Type) -> (Type, Val) {
    match ty {
        t if t.integer() => (Type::HugeInt, integer(100_000)),
        Type::Decimal(_, scale) => {
            let half = Big::from_i128(5).mul(&Big::ten_to(scale.saturating_sub(1)));
            (Type::Decimal(38, scale), Val::Num(half, scale))
        }
        Type::Boolean => (ty, Val::Bool(true)),
        Type::Text => (ty, Val::Text("a".into())),
        Type::Bytes => (ty, Val::Bytes(vec![97])),
        Type::Date => (ty, Val::Date(days(2024, 2, 29))),
        _ => (Type::Timestamp, Val::Time(0)),
    }
}

fn marked(number: u64, at: usize) -> Node {
    Node::Parameter(number, Box::new(supply(TYPES[at])))
}

/// Groups of operands with marks and NULLs in them, nested, over pairs of types.
fn groups() -> Vec<Query> {
    let mut out = Vec::new();
    let coalesce = |items: Vec<Node>| Node::Coalesce(items);
    let nullif = |a: Node, b: Node| Node::NullIf(Box::new(a), Box::new(b));
    let negate = |a: Node| Node::Negate(Box::new(a));
    let within = |operand: Node, items: Vec<Node>| Node::In {
        negated: false,
        operand: Box::new(operand),
        items,
    };
    for (a, &ty) in TYPES.iter().enumerate() {
        let (x, m, n) = (column(a), marked(1, a), marked(2, a));
        let unknown = || coalesce(vec![marked(1, a), null()]);
        let mut each = vec![
            bin(Op::Eq, x.clone(), unknown()),
            bin(Op::Eq, unknown(), x.clone()),
            bin(Op::Eq, m.clone(), negate(n.clone())),
            bin(Op::Eq, negate(m.clone()), n.clone()),
            bin(Op::Add, bin(Op::Add, m.clone(), n.clone()), x.clone()),
            bin(Op::Add, bin(Op::Add, x.clone(), m.clone()), n.clone()),
            bin(Op::Eq, x.clone(), negate(null())),
            bin(Op::Add, negate(null()), x.clone()),
            bin(Op::Mul, x.clone(), negate(null())),
            coalesce(vec![x.clone(), nullif(null(), lit(1))]),
            bin(Op::Eq, x.clone(), nullif(null(), text("a"))),
            nullif(null(), x.clone()),
            coalesce(vec![nullif(null(), x.clone()), null()]),
            negate(unknown()),
            cast(unknown(), ty),
            cast(nullif(null(), m.clone()), ty),
            negate(m.clone()),
            aggregate(Function::Sum, m.clone()),
            aggregate(Function::Sum, unknown()),
            coalesce(vec![coalesce(vec![x.clone(), m.clone()]), n.clone()]),
            bin(Op::Eq, coalesce(vec![x.clone(), m.clone()]), n.clone()),
            bin(
                Op::Eq,
                x.clone(),
                case(Some(m.clone()), vec![(null(), null())], None),
            ),
            case(None, vec![(unknown(), x.clone())], None),
            case(None, vec![(column(0), null())], Some(null())),
        ];
        for b in 0..TYPES.len() {
            let y = column(b);
            each.extend([
                within(m.clone(), vec![x.clone(), y.clone()]),
                Node::Between {
                    negated: false,
                    operand: Box::new(m.clone()),
                    low: Box::new(x.clone()),
                    high: Box::new(y.clone()),
                },
                coalesce(vec![x.clone(), y.clone(), m.clone()]),
                nullif(x.clone(), bin(Op::Add, y.clone(), m.clone())),
                case(
                    Some(m.clone()),
                    vec![(x.clone(), lit(1)), (y.clone(), lit(2))],
                    Some(lit(3)),
                ),
                case(
                    Some(null()),
                    vec![(x.clone(), lit(1)), (y.clone(), lit(2))],
                    Some(lit(3)),
                ),
                case(None, vec![(column(0), m.clone())], Some(y.clone())),
                within(
                    coalesce(vec![m.clone(), x.clone()]),
                    vec![y.clone(), coalesce(vec![n.clone(), y])],
                ),
            ]);
        }
        out.extend(each.into_iter().map(|node| select(vec![node])));
    }
    out
}

/// Every operator and two-sided form over every pair of types, and every CAST.
fn matrix(seen: &mut Seen) -> Vec<Query> {
    let mut out = Vec::new();
    let sources = TYPES.len() + 1;
    for a in 0..sources {
        for b in 0..sources {
            for op in OPS {
                if a == TYPES.len() {
                    count(seen, format!("null left of {}", op.symbol()));
                }
                if b == TYPES.len() {
                    count(seen, format!("null right of {}", op.symbol()));
                }
                out.push(select(vec![bin(op, source(a), source(b))]));
            }
            let (x, y) = (source(a), source(b));
            out.push(select(vec![case(
                None,
                vec![(column(0), x.clone())],
                Some(y.clone()),
            )]));
            out.push(select(vec![case(
                Some(x.clone()),
                vec![(y.clone(), lit(1))],
                None,
            )]));
            out.push(select(vec![Node::Coalesce(vec![x.clone(), y.clone()])]));
            out.push(select(vec![Node::NullIf(
                Box::new(x.clone()),
                Box::new(y.clone()),
            )]));
            let negated = (a + b) % 2 == 0;
            out.push(select(vec![Node::In {
                negated,
                operand: Box::new(x.clone()),
                items: vec![y.clone(), null()],
            }]));
            out.push(select(vec![Node::In {
                negated: !negated,
                operand: Box::new(x.clone()),
                items: vec![y.clone(), x.clone()],
            }]));
            out.push(select(vec![Node::Between {
                negated,
                operand: Box::new(x.clone()),
                low: Box::new(y.clone()),
                high: Box::new(x),
            }]));
            out.push(select(vec![Node::Between {
                negated: !negated,
                operand: Box::new(y.clone()),
                low: Box::new(null()),
                high: Box::new(y),
            }]));
        }
    }
    let targets = TYPES.into_iter().chain([
        Type::Decimal(1, 0),
        Type::Decimal(4, 2),
        Type::Decimal(38, 2),
    ]);
    for to in targets {
        for from in 0..sources {
            out.push(select(vec![cast(source(from), to)]));
        }
        for value in TEXTS {
            out.push(select(vec![cast(text(value), to)]));
        }
    }
    for at in 0..sources {
        out.push(select(vec![Node::Negate(Box::new(source(at)))]));
        for negated in [false, true] {
            out.push(select(vec![Node::IsNull {
                negated,
                operand: Box::new(source(at)),
            }]));
        }
        out.push(select(vec![Node::Not(Box::new(source(at)))]));
    }
    // Every aggregate over every type, over all rows and by group.
    for function in [Function::Count, Function::Sum, Function::Min, Function::Max] {
        for at in 0..sources {
            out.push(select(vec![
                aggregate(function, source(at)),
                rows_counted(),
            ]));
            let mut grouped = select(vec![column(0), aggregate(function, source(at))]);
            grouped.group_by = vec![column(0)];
            out.push(grouped);
        }
    }
    // Typing goes on after the refused SUM of a non-number, and a further
    // aggregate before it is no fault of its own.
    for at in 0..sources {
        let sum = aggregate(Function::Sum, source(at));
        out.push(select(vec![rows_counted(), sum]));
    }
    // A bare integer as a group key beside a type error of the filter.
    let mut placed = select(vec![column(0)]);
    placed.filter = Some(bin(Op::Eq, column(3), text("a")));
    placed.group_by = vec![lit(1)];
    out.push(placed);
    // Every type as a sort key and a grouping key, with every NULL placement.
    for at in 0..TYPES.len() {
        for descending in [false, true] {
            for nulls_first in [None, Some(true), Some(false)] {
                let mut query = select(vec![column(at), column(3)]);
                query.order_by = vec![
                    Order {
                        key: Key::Expr(column(at)),
                        descending,
                        asc: nulls_first.is_none(),
                        nulls_first,
                    },
                    Order {
                        key: Key::Expr(column(3)),
                        descending: !descending,
                        asc: false,
                        nulls_first: None,
                    },
                ];
                out.push(query.clone());
                query.limit = Some(lit(3));
                query.offset = Some(lit(1));
                out.push(query);
                let mut grouped = select(vec![column(at), rows_counted()]);
                grouped.group_by = vec![column(at)];
                grouped.order_by = vec![Order {
                    key: Key::Expr(column(at)),
                    descending,
                    asc: false,
                    nulls_first,
                }];
                out.push(grouped);
            }
        }
    }
    for (spelling, form) in FOREIGN.iter().enumerate() {
        let refused = Node::Foreign(spelling, Box::new(column(6)));
        out.push(select(vec![refused.clone()]));
        let mut filtered = select(vec![column(3)]);
        filtered.filter = Some(bin(Op::Gt, refused, lit(0)));
        out.push(filtered);
        count(seen, format!("refused form {form}"));
    }
    let mut star = Query {
        items: vec![Item::Star],
        ..Query::default()
    };
    out.push(star.clone());
    star.group_by = (0..TYPES.len()).map(column).collect();
    out.push(star);
    out.extend(groups());
    out
}

struct Edges<'a> {
    tables: &'a mut Vec<Table>,
    cases: Vec<Case>,
}

impl Edges<'_> {
    fn add(&mut self, name: &str, table: Option<(usize, Vec<Big>)>, query: Query, overflows: bool) {
        let table = match table {
            Some((at, values)) => {
                self.tables.push(numbers(self.tables.len(), at, &values));
                self.tables.len() - 1
            }
            None => 0,
        };
        self.cases.push(Case {
            table,
            query,
            edge: Some((name.into(), overflows)),
        });
    }
}

/// The overflow edges, each with what the value rules say by hand.
fn edges(tables: &mut Vec<Table>) -> Vec<Case> {
    let max = Big::from_i128(i128::MAX);
    let min = Big::from_i128(i128::MIN);
    let one = Big::from_i128(1);
    let top = Big::ten_to(38).sub(&one);
    let mut edges = Edges {
        tables,
        cases: Vec::new(),
    };
    let sum = |at| select(vec![aggregate(Function::Sum, column(at))]);
    // A partial sum may leave 128 bits.
    let back = vec![max.clone(), max.clone(), max.negated()];
    edges.add("hugeint sum returns", Some((4, back)), sum(4), false);
    edges.add(
        "hugeint sum at max",
        Some((4, vec![max.sub(&one), one.clone()])),
        sum(4),
        false,
    );
    edges.add(
        "hugeint sum above max",
        Some((4, vec![max.clone(), one.clone()])),
        sum(4),
        true,
    );
    edges.add(
        "hugeint sum at min",
        Some((4, vec![min.add(&one), one.negated()])),
        sum(4),
        false,
    );
    edges.add(
        "hugeint sum below min",
        Some((4, vec![min.clone(), one.negated()])),
        sum(4),
        true,
    );
    let back = vec![top.clone(), top.clone(), top.negated()];
    edges.add("decimal sum returns", Some((7, back)), sum(7), false);
    edges.add(
        "decimal sum above 38 digits",
        Some((7, vec![top.clone(), one.clone()])),
        sum(7),
        true,
    );
    edges.add(
        "decimal sum below 38 digits",
        Some((9, vec![top.negated(), one.negated()])),
        sum(9),
        true,
    );
    let half = Some((4, vec![max.clone()]));
    let negate = select(vec![Node::Negate(Box::new(column(4)))]);
    edges.add("negate hugeint max", half.clone(), negate.clone(), false);
    edges.add(
        "negate hugeint min",
        Some((4, vec![min.clone()])),
        negate,
        true,
    );
    edges.add(
        "hugeint add above max",
        half.clone(),
        select(vec![bin(Op::Add, column(4), lit(1))]),
        true,
    );
    edges.add(
        "hugeint subtract at min",
        half.clone(),
        select(vec![bin(
            Op::Sub,
            Node::Negate(Box::new(column(4))),
            lit(1),
        )]),
        false,
    );
    edges.add(
        "hugeint product past 128 bits",
        half.clone(),
        select(vec![bin(Op::Mul, column(4), column(4))]),
        true,
    );
    // The intermediate product is checked, although the difference is zero.
    let product = bin(Op::Mul, column(4), lit(2));
    edges.add(
        "intermediate product",
        half.clone(),
        select(vec![bin(Op::Sub, product.clone(), product)]),
        true,
    );
    edges.add(
        "bigint product fits hugeint",
        Some((3, vec![Big::from_i128(i64::MIN.into())])),
        select(vec![bin(Op::Mul, column(3), column(3))]),
        false,
    );
    edges.add(
        "decimal add above 38 digits",
        Some((7, vec![top.clone()])),
        select(vec![bin(Op::Add, column(7), lit(1))]),
        true,
    );
    edges.add(
        "case widens hugeint into decimal",
        half.clone(),
        select(vec![case(
            None,
            vec![(bin(Op::Eq, lit(1), lit(1)), column(4))],
            Some(column(6)),
        )]),
        true,
    );
    edges.add(
        "untaken case arm is not widened",
        half.clone(),
        select(vec![case(
            None,
            vec![(bin(Op::Eq, lit(1), lit(0)), column(4))],
            Some(column(6)),
        )]),
        false,
    );
    edges.add(
        "coalesce widens hugeint into decimal",
        half.clone(),
        select(vec![Node::Coalesce(vec![column(4), column(6)])]),
        true,
    );
    let mut skipped = select(vec![bin(Op::Mul, column(4), column(4))]);
    skipped.limit = Some(lit(0));
    edges.add("no returned row, no output", half.clone(), skipped, false);
    let decided = bin(
        Op::And,
        bin(Op::Eq, lit(1), lit(0)),
        bin(Op::Eq, bin(Op::Mul, column(4), column(4)), lit(0)),
    );
    let mut filtered = select(vec![column(4)]);
    filtered.filter = Some(decided);
    edges.add("AND stops at false", half.clone(), filtered.clone(), false);
    filtered.filter = Some(bin(
        Op::Or,
        bin(Op::Eq, lit(1), lit(1)),
        bin(Op::Eq, bin(Op::Mul, column(4), column(4)), lit(0)),
    ));
    edges.add("OR stops at true", half, filtered, false);
    let limits: [(Type, i128, i128); 4] = [
        (Type::SmallInt, i16::MIN.into(), i16::MAX.into()),
        (Type::Integer, i32::MIN.into(), i32::MAX.into()),
        (Type::BigInt, i64::MIN.into(), i64::MAX.into()),
        (Type::Decimal(5, 0), -99_999, 99_999),
    ];
    for (to, low, high) in limits {
        for (value, overflows) in [
            (low, false),
            (high, false),
            (low - 1, true),
            (high + 1, true),
        ] {
            let name = format!("cast {value} to {to}");
            edges.add(&name, None, select(vec![cast(lit(value), to)]), overflows);
            let name = format!("cast text {value} to {to}");
            let query = select(vec![cast(text(&value.to_string()), to)]);
            edges.add(&name, None, query, overflows);
        }
    }
    let over = number("170141183460469231731687303715884105728");
    edges.add(
        "cast text above hugeint",
        None,
        select(vec![cast(text(&over.to_string()), Type::HugeInt)]),
        true,
    );
    edges.add(
        "cast to a wider scale above 38 digits",
        Some((7, vec![top])),
        select(vec![cast(column(7), Type::Decimal(38, 10))]),
        true,
    );
    edges.add(
        "cast text year zero",
        None,
        select(vec![cast(text("0000-01-01"), Type::Date)]),
        true,
    );
    edges.cases
}

/// `key` written almost alike.
fn near(key: &Node) -> Node {
    match key {
        Node::Binary(op, a, b) => {
            let other = match op {
                Op::Add => Op::Sub,
                Op::Sub | Op::Mul => Op::Add,
                Op::And => Op::Or,
                Op::Or => Op::And,
                Op::Eq => Op::Ne,
                _ => Op::Eq,
            };
            Node::Binary(other, a.clone(), b.clone())
        }
        Node::IsNull { negated, operand } => Node::IsNull {
            negated: !negated,
            operand: operand.clone(),
        },
        Node::Cast(operand, to) => {
            let other = match to {
                Type::HugeInt => Type::BigInt,
                _ => Type::Text,
            };
            Node::Cast(operand.clone(), other)
        }
        other => other.clone(),
    }
}

struct Draw<'a> {
    random: &'a mut Random,
    parameters: u64,
    wild: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Family {
    Boolean,
    Number,
    Text,
    Bytes,
    Date,
    Time,
}

const FAMILIES: [Family; 6] = [
    Family::Boolean,
    Family::Number,
    Family::Text,
    Family::Bytes,
    Family::Date,
    Family::Time,
];

impl Draw<'_> {
    fn column(&mut self, family: Family) -> usize {
        match family {
            Family::Boolean => 0,
            // The column of scale 38 cannot multiply a scaled number.
            Family::Number if self.random.percent(5) => 9,
            Family::Number => 1 + self.random.below(8),
            Family::Text => 10,
            Family::Bytes => 11,
            Family::Date => 12,
            Family::Time => 13,
        }
    }

    fn leaf(&mut self, family: Family) -> Node {
        if self.random.percent(8) {
            return null();
        }
        if self.random.percent(60) {
            return column(self.column(family));
        }
        let wild = self.wild;
        match family {
            Family::Boolean => Node::Literal(value(self.random, Type::Boolean, false)),
            Family::Number => {
                let ty = self.random.pick(&[
                    Type::BigInt,
                    Type::BigInt,
                    Type::HugeInt,
                    Type::Decimal(10, 2),
                    Type::Decimal(5, 0),
                ]);
                let found = value(self.random, ty, wild);
                match found {
                    Val::Num(number, 0) => Node::Literal(Val::Num(number, 0)),
                    other => Node::Literal(other),
                }
            }
            Family::Text => text(self.random.pick(&TEXTS)),
            Family::Bytes => Node::Literal(value(self.random, Type::Bytes, wild)),
            Family::Date => {
                let day = value(self.random, Type::Date, wild);
                cast(text(&show(&day)), Type::Date)
            }
            Family::Time => {
                let time = value(self.random, Type::Timestamp, wild);
                cast(text(&show(&time)), Type::Timestamp)
            }
        }
    }

    /// A parameter with a value for a place beside `column`.
    fn parameter(&mut self, at: usize) -> Node {
        self.parameters += 1;
        let ty = if self.random.percent(5) {
            self.random.pick(&TYPES)
        } else {
            TYPES[at]
        };
        let (ty, value) = if self.random.percent(10) {
            (ty, Val::Null)
        } else if self.random.percent(25) {
            supply(ty)
        } else {
            (ty, value(self.random, ty, self.wild))
        };
        Node::Parameter(self.parameters, Box::new((ty, value)))
    }

    /// An operand of a group: now and then a mark, or a NULL in another form.
    fn member(&mut self, family: Family, depth: usize) -> Node {
        match self.random.below(100) {
            0..=7 => {
                let at = self.column(family);
                self.parameter(at)
            }
            8 => Node::Negate(Box::new(null())),
            9 => Node::NullIf(Box::new(null()), Box::new(self.leaf(family))),
            10 => Node::Coalesce(vec![null(), null()]),
            _ => self.node(family, depth),
        }
    }

    /// A column beside a parameter or another expression.
    fn pair(&mut self, family: Family, depth: usize) -> (Node, Node) {
        if self.random.percent(12) {
            let at = self.column(family);
            let parameter = self.parameter(at);
            return match self.random.percent(50) {
                true => (column(at), parameter),
                false => (parameter, column(at)),
            };
        }
        (self.node(family, depth), self.node(family, depth))
    }

    fn list(&mut self, family: Family, depth: usize, most: usize) -> Vec<Node> {
        let length = 1 + self.random.below(most);
        (0..length).map(|_| self.member(family, depth)).collect()
    }

    fn predicate(&mut self, depth: usize) -> Node {
        let family = self.random.pick(&[
            Family::Number,
            Family::Number,
            Family::Number,
            Family::Text,
            Family::Date,
            Family::Time,
            Family::Boolean,
            Family::Bytes,
        ]);
        let negated = self.random.percent(40);
        match self.random.below(9) {
            0..=2 => {
                let op = self
                    .random
                    .pick(&[Op::Eq, Op::Ne, Op::Lt, Op::Le, Op::Gt, Op::Ge]);
                let (a, b) = self.pair(family, depth);
                bin(op, a, b)
            }
            3 | 4 => {
                let op = self.random.pick(&[Op::And, Op::Or]);
                let a = self.node(Family::Boolean, depth);
                bin(op, a, self.node(Family::Boolean, depth))
            }
            5 => Node::Not(Box::new(self.node(Family::Boolean, depth))),
            6 => {
                let (operand, low) = self.pair(family, depth);
                Node::Between {
                    negated,
                    operand: Box::new(operand),
                    low: Box::new(low),
                    high: Box::new(self.node(family, depth)),
                }
            }
            7 => {
                let (operand, first) = self.pair(family, depth);
                let mut items = self.list(family, depth, 3);
                items.push(first);
                Node::In {
                    negated,
                    operand: Box::new(operand),
                    items,
                }
            }
            _ => {
                let family = self.random.pick(&FAMILIES);
                Node::IsNull {
                    negated,
                    operand: Box::new(self.node(family, depth)),
                }
            }
        }
    }

    fn node(&mut self, family: Family, depth: usize) -> Node {
        if depth == 0 || self.random.percent(40) {
            return self.leaf(family);
        }
        let depth = depth - 1;
        match self.random.below(10) {
            0 => {
                let arms = 1 + self.random.below(2);
                let operand = self.random.percent(40).then(|| {
                    let of = self.random.pick(&[Family::Number, Family::Text]);
                    (of, self.node(of, depth))
                });
                let of = operand.as_ref().map(|(family, _)| *family);
                let arms = (0..arms)
                    .map(|_| {
                        let when = self.node(of.unwrap_or(Family::Boolean), depth);
                        (when, self.member(family, depth))
                    })
                    .collect();
                let otherwise = self.random.percent(60).then(|| self.member(family, depth));
                case(operand.map(|(_, node)| node), arms, otherwise)
            }
            1 => Node::Coalesce(self.list(family, depth, 3)),
            2 => Node::NullIf(
                Box::new(self.member(family, depth)),
                Box::new(self.member(family, depth)),
            ),
            3 => {
                let (to, from) = match family {
                    Family::Boolean => (Type::Boolean, Family::Text),
                    Family::Number => {
                        let to = self.random.pick(&TYPES[1..9]);
                        let from =
                            self.random
                                .pick(&[Family::Number, Family::Number, Family::Text]);
                        (to, from)
                    }
                    Family::Text => (Type::Text, self.random.pick(&FAMILIES)),
                    Family::Bytes => (Type::Bytes, Family::Bytes),
                    Family::Date => (Type::Date, Family::Text),
                    Family::Time => (
                        Type::Timestamp,
                        self.random.pick(&[Family::Date, Family::Text]),
                    ),
                };
                cast(self.member(from, depth), to)
            }
            _ => match family {
                Family::Boolean => self.predicate(depth),
                Family::Number => {
                    if self.random.percent(12) {
                        return Node::Negate(Box::new(self.member(family, depth)));
                    }
                    let op = self.random.pick(&[Op::Add, Op::Sub, Op::Mul]);
                    let (a, b) = self.pair(family, depth);
                    bin(op, a, b)
                }
                _ => self.leaf(family),
            },
        }
    }

    fn any(&mut self, depth: usize) -> Node {
        let family = self.random.pick(&[
            Family::Boolean,
            Family::Number,
            Family::Number,
            Family::Number,
            Family::Text,
            Family::Bytes,
            Family::Date,
            Family::Time,
        ]);
        self.node(family, depth)
    }

    fn aggregated(&mut self) -> Node {
        match self.random.below(6) {
            0 => rows_counted(),
            1 => aggregate(Function::Count, self.any(2)),
            2 => aggregate(Function::Min, self.any(2)),
            3 => aggregate(Function::Max, self.any(2)),
            _ => aggregate(Function::Sum, self.member(Family::Number, 2)),
        }
    }

    /// A value of one group: an aggregate, a key or something made of them.
    fn of_group(&mut self, keys: &[Node]) -> Node {
        let found = if !keys.is_empty() && self.random.percent(45) {
            let key = self.random.pick(keys);
            match self.random.percent(15) {
                true => near(&key),
                false => key,
            }
        } else {
            self.aggregated()
        };
        match self.random.below(12) {
            0 => Node::IsNull {
                negated: false,
                operand: Box::new(found),
            },
            1 => case(
                None,
                vec![(bin(Op::Gt, rows_counted(), lit(1)), found)],
                None,
            ),
            2 => bin(Op::Add, found, self.aggregated()),
            3 => bin(Op::Eq, found.clone(), found),
            4 => Node::Coalesce(vec![found, self.aggregated()]),
            _ => found,
        }
    }

    /// A grouping key: a column mostly, or an expression that has near misses.
    fn group_key(&mut self) -> Node {
        let number = column(1 + self.random.below(8));
        match self.random.below(20) {
            0..=12 => column(self.random.below(TYPES.len())),
            13 => {
                let op = self.random.pick(&[Op::Add, Op::Sub, Op::Eq, Op::Lt]);
                bin(op, number, lit(1))
            }
            14 => Node::IsNull {
                negated: self.random.percent(50),
                operand: Box::new(number),
            },
            15 => cast(column(1 + self.random.below(3)), Type::HugeInt),
            _ => {
                let family = self.random.pick(&[Family::Number, Family::Boolean]);
                match self.node(family, 1) {
                    // A literal key would be taken for a position.
                    Node::Literal(_) => column(3),
                    other => other,
                }
            }
        }
    }

    fn order(&mut self, key: Key) -> Order {
        let descending = self.random.percent(45);
        Order {
            key,
            descending,
            asc: !descending && self.random.percent(30),
            nulls_first: self.random.pick(&[None, None, Some(true), Some(false)]),
        }
    }

    fn window(&mut self) -> Node {
        if self.random.percent(20) {
            self.parameters += 1;
            let value = match self.random.below(10) {
                0 => Val::Null,
                1 => integer(-1),
                n => integer(n as i128 - 2),
            };
            return Node::Parameter(self.parameters, Box::new((Type::BigInt, value)));
        }
        lit(self.random.below(5) as i128)
    }

    fn query(&mut self) -> Query {
        let mut query = Query {
            explain: self.random.percent(3),
            alias: self.random.percent(10).then(|| "u".to_string()),
            qualified: self.random.percent(10),
            parenthesized: self.random.percent(30),
            ..Query::default()
        };
        let grouped = self.random.percent(35);
        if grouped {
            let keys = self.random.below(3);
            for _ in 0..keys {
                let key = self.group_key();
                query.group_by.push(key);
            }
        }
        let keys = query.group_by.clone();
        let items = 1 + self.random.below(3);
        for at in 0..items {
            let node = if grouped {
                // A query without keys groups by having an aggregate.
                if keys.is_empty() && at == 0 {
                    self.aggregated()
                } else if self.random.percent(3) {
                    column(3)
                } else {
                    self.of_group(&keys)
                }
            } else {
                self.any(3)
            };
            // Aliases that are columns, and one that two outputs may share.
            let alias = self
                .random
                .percent(30)
                .then(|| match self.random.below(10) {
                    0..=4 => format!("a{at}"),
                    5 => "k".to_string(),
                    _ => format!("c{}", self.random.below(6)),
                });
            query.items.push(Item::Expr(node, alias));
        }
        if !grouped && self.random.percent(6) {
            query.items.push(Item::Star);
        }
        if self.random.percent(45) {
            query.filter = Some(self.node(Family::Boolean, 3));
        }
        if self.random.percent(50) {
            for _ in 0..1 + self.random.below(3) {
                let mut named = Vec::new();
                for item in &query.items {
                    match item {
                        Item::Expr(_, Some(alias)) => named.push(alias.clone()),
                        Item::Expr(Node::Column(at), None) => named.push(format!("c{at}")),
                        _ => {}
                    }
                }
                let key = if !named.is_empty() && self.random.percent(40) {
                    Key::Name(self.random.pick(&named))
                } else if self.random.percent(6) {
                    // Names that an unnamed output could be given.
                    let invented = ["column1", "column2", "count", "sum", "min", "max"];
                    Key::Name(self.random.pick(&invented).to_string())
                } else {
                    let node = if grouped {
                        self.of_group(&keys)
                    } else {
                        self.any(2)
                    };
                    match node {
                        Node::Literal(Val::Num(_, 0)) => Key::Expr(column(3)),
                        node => Key::Expr(node),
                    }
                };
                let order = self.order(key);
                query.order_by.push(order);
            }
        }
        if self.random.percent(20) {
            query.limit = Some(self.window());
        }
        if self.random.percent(12) {
            query.offset = Some(self.window());
        }
        query
    }
}

/// The tables and `total` cases of `seed`.
pub fn generate(seed: u64, total: usize, seen: &mut Seen) -> (Vec<Table>, Vec<Case>) {
    let mut random = Random(seed);
    let mut tables = Vec::new();
    for at in 0..8 {
        let rows = 5 + random.below(5);
        tables.push(table(&mut random, at, rows, at % 4 == 3));
    }
    for at in 8..72 {
        let rows = match at % 8 {
            0 => 0,
            1 => 24,
            _ => random.below(8),
        };
        tables.push(table(&mut random, at, rows, at % 3 == 0));
    }
    let mut cases = edges(&mut tables);
    for (at, query) in matrix(seen).into_iter().enumerate() {
        cases.push(Case {
            table: at % 8,
            query,
            edge: None,
        });
    }
    while cases.len() < total {
        let at = random.below(72);
        let mut draw = Draw {
            random: &mut random,
            parameters: 0,
            wild: at.is_multiple_of(3),
        };
        let query = draw.query();
        cases.push(Case {
            table: at,
            query,
            edge: None,
        });
    }
    (tables, cases)
}

/// The outcome that an edge must have.
pub fn edge_code(overflows: bool) -> Option<&'static str> {
    overflows.then_some(OVERFLOW)
}

const PRIMARY: u8 = 8;

struct Writer<'a> {
    query: &'a Query,
    table: &'a str,
    parameters: Vec<(Type, Val)>,
}

fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn literal(value: &Val) -> String {
    match value {
        Val::Null => "NULL".into(),
        Val::Bool(flag) => flag.to_string().to_uppercase(),
        Val::Num(number, scale) => number.decimal(*scale),
        Val::Text(value) => quoted(value),
        Val::Bytes(_) => format!("X'{}'", show(value)),
        Val::Date(_) => format!("CAST({} AS DATE)", quoted(&show(value))),
        Val::Time(_) => format!("CAST({} AS TIMESTAMP)", quoted(&show(value))),
    }
}

impl Writer<'_> {
    fn name(&self, at: usize) -> String {
        if !self.query.qualified {
            return format!("c{at}");
        }
        let table = self.query.alias.as_deref().unwrap_or(self.table);
        format!("{table}.c{at}")
    }

    fn list(&mut self, nodes: &[Node]) -> String {
        let written: Vec<String> = nodes.iter().map(|node| self.node(node, 0)).collect();
        written.join(", ")
    }

    /// `node` for a place that takes expressions of `needed` binding or tighter.
    fn node(&mut self, node: &Node, needed: u8) -> String {
        let (text, level) = match node {
            Node::Column(at) => (self.name(*at), PRIMARY),
            Node::Literal(value) => {
                let signed = matches!(value, Val::Num(n, _) if n.is_negative());
                (literal(value), if signed { 7 } else { PRIMARY })
            }
            Node::Parameter(_, supplied) => {
                self.parameters.push((**supplied).clone());
                ("?".into(), PRIMARY)
            }
            Node::Negate(operand) => {
                // A sign on a number would become part of the number.
                let needed = match **operand {
                    Node::Literal(Val::Num(..)) => PRIMARY + 1,
                    _ => 7,
                };
                (format!("- {}", self.node(operand, needed)), 7)
            }
            Node::Not(operand) => (format!("NOT {}", self.node(operand, 3)), 3),
            Node::Binary(op, a, b) => {
                let (left, right, level) = match op {
                    Op::Or => (1, 2, 1),
                    Op::And => (2, 3, 2),
                    Op::Add | Op::Sub => (5, 6, 5),
                    Op::Mul => (6, 7, 6),
                    _ => (5, 5, 4),
                };
                let a = self.node(a, left);
                let b = self.node(b, right);
                (format!("{a} {} {b}", op.symbol()), level)
            }
            Node::Case {
                operand,
                arms,
                otherwise,
            } => {
                let mut text = "CASE".to_string();
                if let Some(operand) = operand {
                    text += &format!(" {}", self.node(operand, 0));
                }
                for (when, then) in arms {
                    let when = self.node(when, 0);
                    text += &format!(" WHEN {when} THEN {}", self.node(then, 0));
                }
                if let Some(otherwise) = otherwise {
                    text += &format!(" ELSE {}", self.node(otherwise, 0));
                }
                (text + " END", PRIMARY)
            }
            Node::Cast(operand, to) => {
                (format!("CAST({} AS {to})", self.node(operand, 0)), PRIMARY)
            }
            Node::Coalesce(items) => (format!("COALESCE({})", self.list(items)), PRIMARY),
            Node::NullIf(a, b) => {
                let a = self.node(a, 0);
                (format!("NULLIF({a}, {})", self.node(b, 0)), PRIMARY)
            }
            Node::In {
                negated,
                operand,
                items,
            } => {
                let operand = self.node(operand, 5);
                let not = if *negated { "NOT " } else { "" };
                (format!("{operand} {not}IN ({})", self.list(items)), 4)
            }
            Node::IsNull { negated, operand } => {
                let not = if *negated { "NOT " } else { "" };
                (format!("{} IS {not}NULL", self.node(operand, 5)), 4)
            }
            Node::Between {
                negated,
                operand,
                low,
                high,
            } => {
                let operand = self.node(operand, 5);
                let not = if *negated { "NOT " } else { "" };
                let low = self.node(low, 5);
                let high = self.node(high, 5);
                (format!("{operand} {not}BETWEEN {low} AND {high}"), 4)
            }
            Node::Aggregate(function, argument) => {
                let name = match function {
                    Function::CountRows | Function::Count => "COUNT",
                    Function::Sum => "SUM",
                    Function::Min => "MIN",
                    Function::Max => "MAX",
                };
                let argument = match argument {
                    Some(argument) => self.node(argument, 0),
                    None => "*".into(),
                };
                (format!("{name}({argument})"), PRIMARY)
            }
            Node::Foreign(spelling, operand) => {
                let operand = self.node(operand, PRIMARY);
                (FOREIGN[*spelling].replace('x', &operand), 5)
            }
        };
        let needed = if self.query.parenthesized && needed > 0 {
            needed.max(PRIMARY)
        } else {
            needed
        };
        match level < needed {
            true => format!("({text})"),
            false => text,
        }
    }

    fn query(&mut self) -> String {
        let query = self.query;
        let mut items = Vec::new();
        for item in &query.items {
            items.push(match item {
                Item::Star => "*".into(),
                Item::Expr(node, alias) => {
                    let mut text = self.node(node, 0);
                    if let Some(alias) = alias {
                        text += &format!(" AS {alias}");
                    }
                    text
                }
            });
        }
        let explain = if query.explain { "EXPLAIN " } else { "" };
        let mut sql = format!("{explain}SELECT {} FROM {}", items.join(", "), self.table);
        if let Some(alias) = &query.alias {
            sql += &format!(" AS {alias}");
        }
        if let Some(filter) = &query.filter {
            sql += &format!(" WHERE {}", self.node(filter, 0));
        }
        if !query.group_by.is_empty() {
            sql += &format!(" GROUP BY {}", self.list(&query.group_by));
        }
        let mut keys = Vec::new();
        for order in &query.order_by {
            let mut key = match &order.key {
                Key::Expr(node) => self.node(node, 0),
                Key::Name(name) => name.clone(),
            };
            if order.descending {
                key += " DESC";
            } else if order.asc {
                key += " ASC";
            }
            if let Some(first) = order.nulls_first {
                key += if first { " NULLS FIRST" } else { " NULLS LAST" };
            }
            keys.push(key);
        }
        if !keys.is_empty() {
            sql += &format!(" ORDER BY {}", keys.join(", "));
        }
        if let Some(limit) = &query.limit {
            sql += &format!(" LIMIT {}", self.node(limit, 0));
        }
        if let Some(offset) = &query.offset {
            sql += &format!(" OFFSET {}", self.node(offset, 0));
        }
        sql
    }
}

/// The SQL text of `query` over `table`, and the values of its parameters in
/// the order of their marks.
pub fn write(query: &Query, table: &str) -> (String, Vec<(Type, Val)>) {
    let mut writer = Writer {
        query,
        table,
        parameters: Vec::new(),
    };
    let sql = writer.query();
    (sql, writer.parameters)
}

/// The statements that make `table` and fill it.
pub fn create(table: &Table) -> Vec<String> {
    let columns: Vec<String> = table
        .columns
        .iter()
        .enumerate()
        .map(|(at, ty)| format!("c{at} {ty}"))
        .collect();
    let mut out = vec![format!(
        "CREATE TABLE {} ({})",
        table.name,
        columns.join(", ")
    )];
    let rows: Vec<String> = table
        .rows
        .iter()
        .map(|row| {
            let values = row
                .iter()
                .zip(&table.columns)
                .map(|(value, ty)| match value {
                    Val::Null => "NULL".into(),
                    value => format!("CAST({} AS {ty})", literal(value)),
                });
            format!("({})", values.collect::<Vec<_>>().join(", "))
        })
        .collect();
    if !rows.is_empty() {
        out.push(format!(
            "INSERT INTO {} VALUES {}",
            table.name,
            rows.join(", ")
        ));
    }
    out
}
