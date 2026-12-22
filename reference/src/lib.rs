//! An independent interpreter of the SELECT forms. It links no crate of the
//! engine: its integers are of any size and it works on its own syntax tree,
//! which `generate` also writes as SQL. The typing of parameters and NULL and
//! the reading of numbers, dates and times from TEXT are derived from
//! `architecture.md` A8 and the type list of the specification: a node is built
//! by itself first and an untyped one is filled from its place afterwards, and
//! TEXT is read field by field.

pub mod bigint;
pub mod eval;
pub mod generate;

use std::fmt;

use bigint::Big;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Type {
    Boolean,
    SmallInt,
    Integer,
    BigInt,
    HugeInt,
    /// Precision and scale.
    Decimal(u8, u8),
    Text,
    Bytes,
    Date,
    Timestamp,
}

impl Type {
    pub fn integer(self) -> bool {
        matches!(
            self,
            Type::SmallInt | Type::Integer | Type::BigInt | Type::HugeInt
        )
    }

    pub fn numeric(self) -> bool {
        self.integer() || matches!(self, Type::Decimal(..))
    }

    pub fn scale(self) -> u8 {
        match self {
            Type::Decimal(_, scale) => scale,
            _ => 0,
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Type::Boolean => "BOOLEAN",
            Type::SmallInt => "SMALLINT",
            Type::Integer => "INTEGER",
            Type::BigInt => "BIGINT",
            Type::HugeInt => "HUGEINT",
            Type::Decimal(precision, scale) => {
                return write!(f, "DECIMAL({precision},{scale})");
            }
            Type::Text => "TEXT",
            Type::Bytes => "BYTES",
            Type::Date => "DATE",
            Type::Timestamp => "TIMESTAMP",
        };
        f.write_str(name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Val {
    Null,
    Bool(bool),
    /// An unscaled number and its scale.
    Num(Big, u8),
    Text(String),
    Bytes(Vec<u8>),
    /// Days from 0001-01-01.
    Date(i64),
    /// Microseconds from 0001-01-01 00:00:00.
    Time(i64),
}

pub const DAY: i64 = 86_400_000_000;

/// The days before the first of January of `year`, counted from year 1.
fn before_year(year: i64) -> i64 {
    let past = year - 1;
    past * 365 + past / 4 - past / 100 + past / 400
}

fn leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn month_lengths(year: i64) -> [i64; 12] {
    let february = if leap(year) { 29 } else { 28 };
    [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
}

/// Days from 0001-01-01 of a date of the years 1 to 9999.
pub fn days(year: i64, month: i64, day: i64) -> i64 {
    let months: i64 = month_lengths(year).iter().take(month as usize - 1).sum();
    before_year(year) + months + day - 1
}

pub fn date_text(mut day: i64) -> String {
    let mut year = day / 366 + 1;
    while before_year(year + 1) <= day {
        year += 1;
    }
    day -= before_year(year);
    let mut month = 1;
    for length in month_lengths(year) {
        if day < length {
            break;
        }
        day -= length;
        month += 1;
    }
    format!("{year:04}-{month:02}-{:02}", day + 1)
}

/// The canonical text of a value; NULL has a mark that no text value has.
pub fn show(value: &Val) -> String {
    match value {
        Val::Null => "\u{0}null".into(),
        Val::Bool(flag) => flag.to_string(),
        Val::Num(number, scale) => number.decimal(*scale),
        Val::Text(text) => text.clone(),
        Val::Bytes(bytes) => bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
        Val::Date(day) => date_text(*day),
        Val::Time(micros) => {
            let of_day = micros % DAY;
            let seconds = of_day / 1_000_000;
            format!(
                "{} {:02}:{:02}:{:02}.{:06}",
                date_text(micros / DAY),
                seconds / 3600,
                seconds / 60 % 60,
                seconds % 60,
                of_day % 1_000_000
            )
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Add,
    Sub,
    Mul,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

pub const OPS: [Op; 11] = [
    Op::Add,
    Op::Sub,
    Op::Mul,
    Op::Eq,
    Op::Ne,
    Op::Lt,
    Op::Le,
    Op::Gt,
    Op::Ge,
    Op::And,
    Op::Or,
];

impl Op {
    pub fn symbol(self) -> &'static str {
        match self {
            Op::Add => "+",
            Op::Sub => "-",
            Op::Mul => "*",
            Op::Eq => "=",
            Op::Ne => "<>",
            Op::Lt => "<",
            Op::Le => "<=",
            Op::Gt => ">",
            Op::Ge => ">=",
            Op::And => "AND",
            Op::Or => "OR",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Function {
    CountRows,
    Count,
    Sum,
    Min,
    Max,
}

/// A syntax tree of the reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Column(usize),
    /// NULL, a boolean, a number, a text or bytes. A number of scale 0 is an
    /// integer literal.
    Literal(Val),
    /// `?`, with a number of its own and the value supplied for it.
    Parameter(u64, Box<(Type, Val)>),
    Negate(Box<Node>),
    Not(Box<Node>),
    Binary(Op, Box<Node>, Box<Node>),
    Case {
        operand: Option<Box<Node>>,
        arms: Vec<(Node, Node)>,
        otherwise: Option<Box<Node>>,
    },
    Cast(Box<Node>, Type),
    Coalesce(Vec<Node>),
    NullIf(Box<Node>, Box<Node>),
    In {
        negated: bool,
        operand: Box<Node>,
        items: Vec<Node>,
    },
    IsNull {
        negated: bool,
        operand: Box<Node>,
    },
    Between {
        negated: bool,
        operand: Box<Node>,
        low: Box<Node>,
        high: Box<Node>,
    },
    Aggregate(Function, Option<Box<Node>>),
    /// A form that would round, or that the dialect does not have; the index
    /// of its spelling.
    Foreign(usize, Box<Node>),
}

#[derive(Clone, Debug)]
pub enum Item {
    Star,
    Expr(Node, Option<String>),
}

#[derive(Clone, Debug)]
pub enum Key {
    /// One unqualified name: an alias, a column or neither.
    Name(String),
    Expr(Node),
}

#[derive(Clone, Debug)]
pub struct Order {
    pub key: Key,
    pub descending: bool,
    /// Whether an ascending key says `ASC`.
    pub asc: bool,
    pub nulls_first: Option<bool>,
}

#[derive(Clone, Debug, Default)]
pub struct Query {
    pub explain: bool,
    pub items: Vec<Item>,
    pub alias: Option<String>,
    /// Columns are written with the name of the table.
    pub qualified: bool,
    /// Every operand is written between parentheses, not only where needed.
    pub parenthesized: bool,
    pub filter: Option<Node>,
    pub group_by: Vec<Node>,
    pub order_by: Vec<Order>,
    pub limit: Option<Node>,
    pub offset: Option<Node>,
}

/// A table named `name`, with columns `c0`, `c1` and on.
#[derive(Clone, Debug)]
pub struct Table {
    pub name: String,
    pub columns: Vec<Type>,
    pub rows: Vec<Vec<Val>>,
}
