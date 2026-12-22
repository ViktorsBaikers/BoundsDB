//! Typing and evaluation.
//!
//! Types. An integer literal is BIGINT, or HUGEINT when larger. A fractional
//! literal is DECIMAL at its written scale with the fewest digits that hold it.
//! Integer `+ - *`, negation and SUM give HUGEINT. Decimal ones give
//! DECIMAL(38,s): sums and differences at the larger scale, products at the
//! summed scale, and a scale above 38 is UNSUPPORTED. Values are compared when
//! their types are equal or both numeric. Unlike integers unify to HUGEINT,
//! unlike numbers to DECIMAL(38, larger scale).
//!
//! Untyped are a bare mark, a bare NULL, and a CASE, COALESCE or NULLIF whose
//! results are all untyped and no mark. The operands of one operation, the
//! results of one CASE, and a simple CASE's operand with its WHEN values are a
//! group: its typed members unify, each mark takes that type with the integers
//! widened to HUGEINT and DECIMAL to 38 digits, and a NULL takes it as it is.
//! A group with a mark and no typed member is UNSUPPORTED. `-` and SUM give
//! HUGEINT to a mark or NULL, CAST its target, a condition BOOLEAN. A NULL that
//! nothing types is TEXT.
//!
//! Each `?` is a parameter of its own, so an expression with one is never
//! written as a grouping key is. Values are checked against their places only
//! when the query is run, so not by EXPLAIN.
//!
//! A sort key that is one unqualified name is the output with that alias,
//! refused when two have it, and otherwise the table column.
//!
//! Values. Every operator computes exactly and is then checked once against its
//! type. CASE, COALESCE, AND and OR evaluate from the left and stop when
//! decided; every other operand is evaluated. Parameters are checked before any
//! row. WHERE, grouping, aggregates and sort keys are evaluated for every row;
//! the select list only for the rows that are returned.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::bigint::Big;
use crate::{
    DAY, Function, Item, Key, Node, Op, Query, Table, Type, Val, days, month_lengths, show,
};

pub const OVERFLOW: &str = "ARITHMETIC_OVERFLOW";
pub const UNSUPPORTED: &str = "UNSUPPORTED";
pub const MISMATCH: &str = "TYPE_MISMATCH";
pub const INVALID: &str = "INVALID_ARGUMENT";
pub const UNKNOWN: &str = "UNKNOWN_COLUMN";

type Checked<T> = Result<T, &'static str>;

/// The forms that the reference met, by name.
pub type Seen = BTreeMap<String, u64>;

pub fn count(seen: &mut Seen, name: impl Into<String>) {
    *seen.entry(name.into()).or_insert(0) += 1;
}

struct Typed {
    ty: Type,
    /// Untyped by A8: it takes its type from where it stands. Until then `ty`
    /// is what it has alone.
    untyped: bool,
    kind: Kind,
}

enum Kind {
    /// A mark without a type, with the type and value supplied for it.
    Mark(Box<(Type, Val)>),
    Column(usize),
    /// The value of a grouping key, or of an aggregate after them.
    Grouped(usize),
    Value(Val),
    Negate(Box<Typed>),
    Not(Box<Typed>),
    Binary(Op, Box<Typed>, Box<Typed>),
    Case {
        operand: Option<Box<Typed>>,
        arms: Vec<(Typed, Typed)>,
        otherwise: Option<Box<Typed>>,
    },
    Cast(Box<Typed>),
    Coalesce(Vec<Typed>),
    NullIf(Box<Typed>, Box<Typed>),
    In(bool, Box<Typed>, Vec<Typed>),
    IsNull(bool, Box<Typed>),
    Between(bool, Box<Typed>, Box<Typed>, Box<Typed>),
}

struct Aggregate {
    function: Function,
    argument: Option<Typed>,
    ty: Type,
}

impl Typed {
    fn of(ty: Type, kind: Kind) -> Typed {
        Typed {
            ty,
            untyped: false,
            kind,
        }
    }

    fn is_mark(&self) -> bool {
        matches!(self.kind, Kind::Mark(_))
    }

    /// Where a node stands with nothing to type it, which a mark cannot.
    fn alone(self) -> Checked<Typed> {
        match self.is_mark() {
            true => Err(UNSUPPORTED),
            false => Ok(self),
        }
    }
}

/// The type a mark takes in a group of type `ty`.
fn widened(ty: Type) -> Type {
    match ty {
        t if t.integer() => Type::HugeInt,
        Type::Decimal(_, scale) => Type::Decimal(38, scale),
        t => t,
    }
}

fn unify(a: Type, b: Type) -> Checked<Type> {
    if a == b {
        Ok(a)
    } else if a.integer() && b.integer() {
        Ok(Type::HugeInt)
    } else if a.numeric() && b.numeric() {
        Ok(Type::Decimal(38, a.scale().max(b.scale())))
    } else {
        Err(MISMATCH)
    }
}

fn number_type(ty: Type) -> Checked<Type> {
    if ty.integer() {
        Ok(Type::HugeInt)
    } else if ty.numeric() {
        Ok(Type::Decimal(38, ty.scale()))
    } else {
        Err(MISMATCH)
    }
}

/// Untyped by its syntax: a bare mark or NULL, or a CASE, COALESCE or NULLIF
/// whose results are all untyped and no mark.
fn untyped(node: &Node) -> bool {
    match node {
        Node::Literal(Val::Null) | Node::Parameter(..) => true,
        Node::Case {
            arms, otherwise, ..
        } => arms
            .iter()
            .map(|arm| &arm.1)
            .chain(otherwise.as_deref())
            .all(blank),
        Node::Coalesce(items) => items.iter().all(blank),
        Node::NullIf(first, _) => blank(first),
        _ => false,
    }
}

/// Untyped and no mark.
fn blank(node: &Node) -> bool {
    !matches!(node, Node::Parameter(..)) && untyped(node)
}

/// Whether a CAST loses nothing by its types alone.
fn castable(from: Type, to: Type) -> Checked<()> {
    let ok = from == to
        || (from.numeric() && to.numeric() && to.scale() >= from.scale())
        || (from == Type::Text && to != Type::Bytes)
        || (to == Type::Text && from != Type::Bytes)
        || (from == Type::Date && to == Type::Timestamp);
    match ok {
        true => Ok(()),
        false => Err(UNSUPPORTED),
    }
}

/// How `node` differs from the grouping key `key` when it is nearly written so.
fn nearly(key: &Node, node: &Node) -> Option<&'static str> {
    match (key, node) {
        (Node::Binary(o, a, b), Node::Binary(p, c, d)) if o != p && a == c && b == d => {
            Some("operator")
        }
        (
            Node::IsNull { negated, operand },
            Node::IsNull {
                negated: n,
                operand: o,
            },
        ) if negated != n && operand == o => Some("is null"),
        (Node::Cast(a, to), Node::Cast(b, other)) if to != other && a == b => Some("cast"),
        _ => None,
    }
}

/// A grouping key: how it is written, its type and whether it is untyped.
type GroupKey = (Node, Type, bool);

struct Typing<'a> {
    table: &'a Table,
    keys: &'a [GroupKey],
    /// Set while the outputs and sort keys of an aggregate query are typed.
    grouped: bool,
    aggregates: Option<Vec<Aggregate>>,
    seen: &'a mut Seen,
    /// The errors of parameter values, which the types do not depend on.
    supplied: &'a mut BTreeSet<&'static str>,
    /// The errors of types. A8 does not fix which of them is reported, so
    /// typing goes on beside one and records them all.
    errors: &'a mut BTreeSet<&'static str>,
}

impl Typing<'_> {
    /// Gives an untyped node the type of its place; a mark takes its value.
    fn fill(&mut self, node: &mut Typed, ty: Type) {
        if !node.untyped {
            return;
        }
        node.ty = ty;
        if let Kind::Mark(supplied) = &node.kind {
            let value = parameter(&supplied.1, supplied.0, ty).unwrap_or_else(|code| {
                self.supplied.insert(code);
                Val::Null
            });
            count(self.seen, "form parameter");
            node.kind = Kind::Value(value);
            node.untyped = false;
        }
    }

    fn record<T>(&mut self, found: Checked<T>) -> Checked<T> {
        if let Err(code) = found {
            self.errors.insert(code);
        }
        found
    }

    /// A place with a type of its own: of `-`, SUM, CAST or a condition.
    fn given(&mut self, node: &Node, ty: Type) -> Checked<Typed> {
        let mut found = self.node(node)?;
        self.fill(&mut found, ty);
        Ok(found)
    }

    /// The members of one group, each typed also after another has failed.
    fn all(&mut self, nodes: &[&Node]) -> Checked<Vec<Typed>> {
        let found: Vec<Checked<Typed>> = nodes.iter().map(|node| self.node(node)).collect();
        let Some(failed) = found
            .iter()
            .find_map(|member| member.as_ref().err().copied())
        else {
            return found.into_iter().collect();
        };
        // The group may be wrong beside the member. That a mark has no type
        // is sure only when every member that failed is untyped.
        let untyped = nodes
            .iter()
            .zip(&found)
            .all(|(node, member)| member.is_ok() || blank(node));
        let mut rest: Vec<Typed> = found.into_iter().filter_map(Result::ok).collect();
        if let Err(code) = self.group(&mut rest)
            && (code == MISMATCH || untyped)
        {
            self.errors.insert(code);
        }
        Err(failed)
    }

    /// One group: the typed members unify, then the untyped take that type.
    /// Nothing when no member is typed.
    fn group(&mut self, members: &mut [Typed]) -> Checked<Option<Type>> {
        let mut common = None;
        for member in members.iter().filter(|m| !m.untyped) {
            common = Some(match common {
                None => member.ty,
                Some(ty) => unify(ty, member.ty)?,
            });
        }
        match common {
            None if members.iter().any(Typed::is_mark) => return Err(UNSUPPORTED),
            None => {}
            Some(ty) => {
                for member in members {
                    let taken = if member.is_mark() { widened(ty) } else { ty };
                    self.fill(member, taken);
                }
            }
        }
        Ok(common)
    }

    /// The type of the results of a CASE or COALESCE, and whether it is untyped.
    fn one_of(&mut self, results: &mut [Typed]) -> Checked<(Type, bool)> {
        if self.group(results)?.is_none() {
            return Ok((Type::Text, true));
        }
        let mut types = results.iter().map(|result| result.ty);
        let first = types.next().ok_or(INVALID)?;
        Ok((types.try_fold(first, unify)?, false))
    }

    /// Counts a form over two typed operands.
    fn paired(&mut self, form: &str, a: &Typed, b: &Typed) {
        if !a.untyped && !b.untyped {
            count(self.seen, format!("{form} {} {}", a.ty, b.ty));
        }
    }

    fn marked<'n>(&mut self, form: &str, operands: impl IntoIterator<Item = &'n Node>) {
        if operands
            .into_iter()
            .any(|n| matches!(n, Node::Parameter(..)))
        {
            count(self.seen, format!("parameter in {form}"));
        }
    }

    fn condition(&mut self, node: &Node) -> Checked<Typed> {
        let found = self.given(node, Type::Boolean)?;
        let found = match found.ty {
            Type::Boolean => Ok(found),
            _ => Err(MISMATCH),
        };
        self.record(found)
    }

    fn node(&mut self, node: &Node) -> Checked<Typed> {
        let found = self.formed(node);
        self.record(found)
    }

    fn formed(&mut self, node: &Node) -> Checked<Typed> {
        if self.grouped && !matches!(node, Node::Literal(_)) && !has_parameter(node) {
            if let Some(at) = self.keys.iter().position(|(key, ..)| key == node) {
                count(self.seen, "form group key");
                let (_, ty, untyped) = self.keys[at];
                let kind = Kind::Grouped(at);
                return Ok(Typed { ty, untyped, kind });
            }
            if let Some(how) = self.keys.iter().find_map(|(key, ..)| nearly(key, node)) {
                count(self.seen, format!("near miss {how}"));
            }
        }
        Ok(match node {
            Node::Column(at) => {
                if self.grouped {
                    return Err(INVALID);
                }
                count(self.seen, "form column");
                Typed::of(self.table.columns[*at], Kind::Column(*at))
            }
            Node::Literal(value) => {
                let ty = match value {
                    Val::Null => Type::Text,
                    Val::Bool(_) => Type::Boolean,
                    Val::Num(number, 0) => match number.to_string().parse::<i64>() {
                        Ok(_) => Type::BigInt,
                        Err(_) => Type::HugeInt,
                    },
                    Val::Num(number, scale) => {
                        let digits = number.magnitude().to_string().len() as u8;
                        Type::Decimal(digits.max(*scale), *scale)
                    }
                    Val::Text(_) => Type::Text,
                    Val::Bytes(_) => Type::Bytes,
                    Val::Date(_) => Type::Date,
                    Val::Time(_) => Type::Timestamp,
                };
                count(self.seen, "form literal");
                let mut found = Typed::of(ty, Kind::Value(value.clone()));
                found.untyped = *value == Val::Null;
                found
            }
            Node::Parameter(_, supplied) => Typed {
                ty: Type::Text,
                untyped: true,
                kind: Kind::Mark(supplied.clone()),
            },
            Node::Negate(operand) => {
                self.marked("negate", [&**operand]);
                let operand = self.given(operand, Type::HugeInt)?;
                count(self.seen, format!("negate {}", operand.ty));
                let ty = number_type(operand.ty)?;
                Typed::of(ty, Kind::Negate(Box::new(operand)))
            }
            Node::Not(operand) => {
                count(self.seen, "form not");
                let operand = self.condition(operand)?;
                Typed::of(Type::Boolean, Kind::Not(Box::new(operand)))
            }
            Node::Binary(op, left, right) => self.binary(*op, left, right)?,
            Node::Case {
                operand,
                arms,
                otherwise,
            } => self.case(operand.as_deref(), arms, otherwise.as_deref())?,
            Node::Cast(operand, to) => {
                self.marked("cast", [&**operand]);
                let operand = self.given(operand, *to)?;
                count(self.seen, format!("cast {} {to}", operand.ty));
                castable(operand.ty, *to)?;
                Typed::of(*to, Kind::Cast(Box::new(operand)))
            }
            Node::Coalesce(items) => {
                count(self.seen, "form coalesce");
                self.marked("coalesce", items);
                let items: Vec<&Node> = items.iter().collect();
                let mut items = self.all(&items)?;
                let (ty, untyped) = self.one_of(&mut items)?;
                let kind = Kind::Coalesce(items);
                Typed { ty, untyped, kind }
            }
            Node::NullIf(a, b) => {
                self.marked("nullif", [&**a, &**b]);
                let mut both = self.all(&[a, b])?;
                self.paired("nullif", &both[0], &both[1]);
                let untyped = both[0].untyped && !both[0].is_mark();
                self.group(&mut both)?;
                let mut both = both.into_iter();
                let (a, b) = (both.next().ok_or(INVALID)?, both.next().ok_or(INVALID)?);
                Typed {
                    ty: a.ty,
                    untyped,
                    kind: Kind::NullIf(Box::new(a), Box::new(b)),
                }
            }
            Node::In {
                negated,
                operand,
                items,
            } => {
                let nodes: Vec<&Node> = std::iter::once(&**operand).chain(items).collect();
                let mut all = self.all(&nodes)?;
                for item in &all[1..] {
                    self.paired("in", &all[0], item);
                }
                self.group(&mut all)?;
                let mut all = all.into_iter();
                let operand = all.next().ok_or(INVALID)?;
                count(self.seen, format!("form in negated={negated}"));
                let kind = Kind::In(*negated, Box::new(operand), all.collect());
                Typed::of(Type::Boolean, kind)
            }
            Node::IsNull { negated, operand } => {
                let operand = self.node(operand)?.alone()?;
                count(
                    self.seen,
                    format!("isnull {} negated={negated}", operand.ty),
                );
                Typed::of(Type::Boolean, Kind::IsNull(*negated, Box::new(operand)))
            }
            Node::Between {
                negated,
                operand,
                low,
                high,
            } => {
                let mut all = self.all(&[operand, low, high])?;
                for bound in &all[1..] {
                    self.paired("between", &all[0], bound);
                }
                self.group(&mut all)?;
                let mut all = all.into_iter().map(Box::new);
                let mut next = || all.next().ok_or(INVALID);
                let (operand, low, high) = (next()?, next()?, next()?);
                count(self.seen, format!("form between negated={negated}"));
                Typed::of(Type::Boolean, Kind::Between(*negated, operand, low, high))
            }
            Node::Aggregate(function, argument) => {
                self.aggregate(*function, argument.as_deref())?
            }
            Node::Foreign(..) => return Err(UNSUPPORTED),
        })
    }

    fn binary(&mut self, op: Op, left: &Node, right: &Node) -> Checked<Typed> {
        if matches!(op, Op::And | Op::Or) {
            let left = self.condition(left);
            let right = self.condition(right);
            let name = |side: &Checked<Typed>| match side {
                Ok(_) => "BOOLEAN".to_string(),
                Err(_) => "other".to_string(),
            };
            count(
                self.seen,
                format!("op {} {} {}", op.symbol(), name(&left), name(&right)),
            );
            let kind = Kind::Binary(op, Box::new(left?), Box::new(right?));
            return Ok(Typed::of(Type::Boolean, kind));
        }
        let arithmetic = matches!(op, Op::Add | Op::Sub | Op::Mul);
        let mut both = self.all(&[left, right])?;
        self.paired(&format!("op {}", op.symbol()), &both[0], &both[1]);
        if self.group(&mut both)?.is_none() && arithmetic {
            for side in &mut both {
                self.fill(side, Type::HugeInt);
            }
        }
        let mut both = both.into_iter();
        let (a, b) = (both.next().ok_or(INVALID)?, both.next().ok_or(INVALID)?);
        let ty = if !arithmetic {
            Type::Boolean
        } else if a.ty.integer() && b.ty.integer() {
            Type::HugeInt
        } else if a.ty.numeric() && b.ty.numeric() {
            let (x, y) = (a.ty.scale(), b.ty.scale());
            let scale = if op == Op::Mul { x + y } else { x.max(y) };
            if scale > 38 {
                return Err(UNSUPPORTED);
            }
            Type::Decimal(38, scale)
        } else {
            return Err(MISMATCH);
        };
        Ok(Typed::of(ty, Kind::Binary(op, Box::new(a), Box::new(b))))
    }

    fn case(
        &mut self,
        operand: Option<&Node>,
        arms: &[(Node, Node)],
        otherwise: Option<&Node>,
    ) -> Checked<Typed> {
        count(
            self.seen,
            format!(
                "form case operand={} else={}",
                operand.is_some(),
                otherwise.is_some()
            ),
        );
        let results: Vec<&Node> = arms.iter().map(|arm| &arm.1).chain(otherwise).collect();
        self.marked("case", results.iter().copied());
        let results = self.all(&results).and_then(|mut results| {
            let typed = self.one_of(&mut results);
            let typed = self.record(typed)?;
            Ok((results, typed))
        });
        let conditions = match operand {
            None => {
                let found: Vec<Checked<Typed>> =
                    arms.iter().map(|arm| self.condition(&arm.0)).collect();
                found
                    .into_iter()
                    .collect::<Checked<Vec<_>>>()
                    .map(|found| (None, found))
            }
            Some(operand) => {
                let nodes: Vec<&Node> = std::iter::once(operand)
                    .chain(arms.iter().map(|arm| &arm.0))
                    .collect();
                self.all(&nodes).and_then(|mut all| {
                    for when in &all[1..] {
                        self.paired("case", &all[0], when);
                    }
                    let group = self.group(&mut all);
                    self.record(group)?;
                    let mut all = all.into_iter();
                    let first = all.next().ok_or(INVALID)?;
                    Ok((Some(Box::new(first)), all.collect()))
                })
            }
        };
        let (mut results, (ty, untyped)) = results?;
        let (operand, conditions): (_, Vec<Typed>) = conditions?;
        let last = otherwise.and_then(|_| results.pop()).map(Box::new);
        let arms = conditions.into_iter().zip(results).collect();
        let kind = Kind::Case {
            operand,
            arms,
            otherwise: last,
        };
        Ok(Typed { ty, untyped, kind })
    }

    fn aggregate(&mut self, function: Function, argument: Option<&Node>) -> Checked<Typed> {
        let Some(mut found) = self.aggregates.take() else {
            return Err(INVALID);
        };
        let grouped = std::mem::replace(&mut self.grouped, false);
        let argument = argument.map(|node| match function {
            Function::Sum => self.given(node, Type::HugeInt),
            _ => self.node(node)?.alone(),
        });
        self.grouped = grouped;
        let argument = match argument.transpose() {
            Ok(argument) => argument,
            Err(code) => {
                self.aggregates = Some(found);
                return Err(code);
            }
        };
        let of = argument.as_ref().map(|a| a.ty);
        let name = of.map_or("*".into(), |ty| ty.to_string());
        count(self.seen, format!("aggregate {function:?} {name}"));
        let ty = match function {
            Function::CountRows | Function::Count => Ok(Type::BigInt),
            Function::Sum => of.ok_or(INVALID).and_then(number_type),
            Function::Min | Function::Max => of.ok_or(INVALID),
        };
        let at = self.keys.len() + found.len();
        if let Ok(ty) = ty {
            found.push(Aggregate {
                function,
                argument,
                ty,
            });
        }
        // Put back also after an error, because typing goes on beside it.
        self.aggregates = Some(found);
        Ok(Typed::of(ty?, Kind::Grouped(at)))
    }
}

/// The value of a parameter as its type holds it.
fn parameter(value: &Val, supplied: Type, ty: Type) -> Checked<Val> {
    match value {
        Val::Null => Ok(Val::Null),
        Val::Num(number, scale) if ty.numeric() && *scale <= ty.scale() => {
            let raised = number.mul(&Big::ten_to(ty.scale() - scale));
            fit(raised, ty)
        }
        _ if supplied == ty => Ok(value.clone()),
        _ => Err(MISMATCH),
    }
}

/// A number at the scale of `ty`, within its range.
fn fit(number: Big, ty: Type) -> Checked<Val> {
    let within =
        |low: i128, high: i128| number >= Big::from_i128(low) && number <= Big::from_i128(high);
    let ok = match ty {
        Type::SmallInt => within(i16::MIN.into(), i16::MAX.into()),
        Type::Integer => within(i32::MIN.into(), i32::MAX.into()),
        Type::BigInt => within(i64::MIN.into(), i64::MAX.into()),
        Type::HugeInt => within(i128::MIN, i128::MAX),
        Type::Decimal(precision, _) => number.magnitude() < Big::ten_to(precision),
        _ => return Err(MISMATCH),
    };
    match ok {
        true => Ok(Val::Num(number, ty.scale())),
        false => Err(OVERFLOW),
    }
}

/// The value as one of the type `ty` that a CASE or COALESCE gives.
fn widen(value: Val, ty: Type) -> Checked<Val> {
    match value {
        Val::Num(number, scale) => fit(number.mul(&Big::ten_to(ty.scale() - scale)), ty),
        other => Ok(other),
    }
}

/// TEXT as a number, `-?digits[.digits]`, read one character at a time.
fn number_of_text(text: &str, ty: Type) -> Checked<Val> {
    let unsigned = text.strip_prefix('-');
    let mut number = Big::default();
    let (mut whole, mut places, mut point) = (0, 0, false);
    for c in unsigned.unwrap_or(text).chars() {
        match c.to_digit(10) {
            Some(digit) => {
                let digit = Big::from_i128(digit.into());
                number = number.mul(&Big::from_i128(10)).add(&digit);
                *(if point { &mut places } else { &mut whole }) += 1;
            }
            None if c == '.' && !point => point = true,
            None => return Err(MISMATCH),
        }
    }
    if whole == 0 || (point && places == 0) {
        return Err(MISMATCH);
    }
    let missing = usize::from(ty.scale()).checked_sub(places);
    let number = number.mul(&Big::ten_to(missing.ok_or(UNSUPPORTED)? as u8));
    match unsigned {
        Some(_) => fit(number.negated(), ty),
        None => fit(number, ty),
    }
}

/// The three fields of `text`, each of exactly its width in digits.
fn fields(text: &str, separator: char, widths: [usize; 3]) -> Checked<[i64; 3]> {
    let mut parts = text.split(separator);
    let mut found = [0; 3];
    for (field, width) in found.iter_mut().zip(widths) {
        let part = parts.next().ok_or(MISMATCH)?;
        if part.len() != width || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(MISMATCH);
        }
        *field = part.parse().map_err(|_| MISMATCH)?;
    }
    match parts.next() {
        Some(_) => Err(MISMATCH),
        None => Ok(found),
    }
}

/// `YYYY-MM-DD` as year, month and day, when the calendar has that day.
fn calendar(text: &str) -> Checked<[i64; 3]> {
    let [year, month, day] = fields(text, '-', [4, 2, 2])?;
    let lengths = month_lengths(year);
    let length = usize::try_from(month - 1)
        .ok()
        .and_then(|at| lengths.get(at));
    match length.is_some_and(|&length| (1..=length).contains(&day)) {
        true => Ok([year, month, day]),
        false => Err(MISMATCH),
    }
}

/// The years are 1 to 9999; year 0 is written like one and is outside.
fn date_of_text(text: &str) -> Checked<Val> {
    match calendar(text)? {
        [0, ..] => Err(OVERFLOW),
        [year, month, day] => Ok(Val::Date(days(year, month, day))),
    }
}

/// `YYYY-MM-DD HH:MM:SS[.f]`. Of two faults in one text A8 puts the malformed
/// one first, then too many digits, then the range.
fn time_of_text(text: &str) -> Checked<Val> {
    let (date, clock) = text.split_once(' ').ok_or(MISMATCH)?;
    let (clock, fraction) = match clock.split_once('.') {
        Some((_, "")) => return Err(MISMATCH),
        Some(parts) => parts,
        None => (clock, ""),
    };
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(MISMATCH);
    }
    let [year, month, day] = calendar(date)?;
    let [hour, minute, second] = fields(clock, ':', [2, 2, 2])?;
    if hour >= 24 || minute >= 60 || second >= 60 {
        return Err(MISMATCH);
    }
    if fraction.len() > 6 {
        return Err(UNSUPPORTED);
    }
    if year == 0 {
        return Err(OVERFLOW);
    }
    let micros = fraction.bytes().chain(std::iter::repeat(b'0')).take(6);
    let micros = micros.fold(0, |n, b| n * 10 + i64::from(b - b'0'));
    let seconds = (hour * 60 + minute) * 60 + second;
    Ok(Val::Time(
        days(year, month, day) * DAY + seconds * 1_000_000 + micros,
    ))
}

fn cast(value: Val, to: Type) -> Checked<Val> {
    Ok(match (value, to) {
        (Val::Null, _) => Val::Null,
        (Val::Text(text), Type::Text) => Val::Text(text),
        (value, Type::Text) => Val::Text(show(&value)),
        (Val::Num(number, scale), to) => {
            return fit(number.mul(&Big::ten_to(to.scale() - scale)), to);
        }
        (Val::Text(text), Type::Boolean) => match text.as_str() {
            "true" => Val::Bool(true),
            "false" => Val::Bool(false),
            _ => return Err(MISMATCH),
        },
        (Val::Text(text), Type::Date) => return date_of_text(&text),
        (Val::Text(text), Type::Timestamp) => return time_of_text(&text),
        (Val::Text(text), to) => return number_of_text(&text, to),
        (Val::Date(day), Type::Timestamp) => Val::Time(day * DAY),
        (value, _) => value,
    })
}

fn order(a: &Val, b: &Val) -> Option<Ordering> {
    Some(match (a, b) {
        (Val::Num(a, x), Val::Num(b, y)) => {
            let scale = *x.max(y);
            a.mul(&Big::ten_to(scale - x))
                .cmp(&b.mul(&Big::ten_to(scale - y)))
        }
        (Val::Bool(a), Val::Bool(b)) => a.cmp(b),
        (Val::Text(a), Val::Text(b)) => a.as_bytes().cmp(b.as_bytes()),
        (Val::Bytes(a), Val::Bytes(b)) => a.cmp(b),
        (Val::Date(a), Val::Date(b)) | (Val::Time(a), Val::Time(b)) => a.cmp(b),
        _ => return None,
    })
}

fn truth(value: &Val) -> Option<bool> {
    match value {
        Val::Bool(flag) => Some(*flag),
        _ => None,
    }
}

fn logic(value: Option<bool>) -> Val {
    value.map_or(Val::Null, Val::Bool)
}

fn and(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

/// The values of one row of the table, or of one group.
struct Row<'a> {
    columns: &'a [Val],
    grouped: &'a [Val],
}

fn eval(typed: &Typed, row: &Row<'_>) -> Checked<Val> {
    let value = |typed: &Typed| eval(typed, row);
    Ok(match &typed.kind {
        Kind::Mark(_) => return Err(UNSUPPORTED),
        Kind::Column(at) => row.columns[*at].clone(),
        Kind::Grouped(at) => row.grouped[*at].clone(),
        Kind::Value(value) => value.clone(),
        Kind::Negate(operand) => match value(operand)? {
            Val::Num(number, _) => return fit(number.negated(), typed.ty),
            _ => Val::Null,
        },
        Kind::Not(operand) => logic(truth(&value(operand)?).map(|flag| !flag)),
        Kind::Binary(op @ (Op::And | Op::Or), left, right) => {
            let decides = *op == Op::Or;
            let left = truth(&value(left)?);
            if left == Some(decides) {
                return Ok(Val::Bool(decides));
            }
            let right = truth(&value(right)?);
            if right == Some(decides) {
                Val::Bool(decides)
            } else {
                logic(left.and(right).map(|_| !decides))
            }
        }
        Kind::Binary(op, left, right) => {
            let (left, right) = (value(left)?, value(right)?);
            if left == Val::Null || right == Val::Null {
                return Ok(Val::Null);
            }
            if matches!(op, Op::Add | Op::Sub | Op::Mul) {
                let (Val::Num(a, x), Val::Num(b, y)) = (left, right) else {
                    return Err(MISMATCH);
                };
                let scale = typed.ty.scale();
                let number = if *op == Op::Mul {
                    a.mul(&b)
                } else {
                    let a = a.mul(&Big::ten_to(scale - x));
                    let b = b.mul(&Big::ten_to(scale - y));
                    if *op == Op::Add { a.add(&b) } else { a.sub(&b) }
                };
                return fit(number, typed.ty);
            }
            let found = order(&left, &right).ok_or(MISMATCH)?;
            Val::Bool(match op {
                Op::Eq => found.is_eq(),
                Op::Ne => found.is_ne(),
                Op::Lt => found.is_lt(),
                Op::Le => found.is_le(),
                Op::Gt => found.is_gt(),
                _ => found.is_ge(),
            })
        }
        Kind::Case {
            operand,
            arms,
            otherwise,
        } => {
            let operand = operand.as_deref().map(value).transpose()?;
            for (when, then) in arms {
                let when = value(when)?;
                let taken = match &operand {
                    None => when == Val::Bool(true),
                    Some(operand) => order(operand, &when) == Some(Ordering::Equal),
                };
                if taken {
                    return widen(value(then)?, typed.ty);
                }
            }
            match otherwise {
                Some(otherwise) => return widen(value(otherwise)?, typed.ty),
                None => Val::Null,
            }
        }
        Kind::Cast(operand) => return cast(value(operand)?, typed.ty),
        Kind::Coalesce(items) => {
            for item in items {
                let found = value(item)?;
                if found != Val::Null {
                    return widen(found, typed.ty);
                }
            }
            Val::Null
        }
        Kind::NullIf(a, b) => {
            let (a, b) = (value(a)?, value(b)?);
            match order(&a, &b) {
                Some(Ordering::Equal) => Val::Null,
                _ => a,
            }
        }
        Kind::In(negated, operand, items) => {
            let operand = value(operand)?;
            let mut found = Some(false);
            for item in items {
                let equal = order(&operand, &value(item)?).map(Ordering::is_eq);
                found = match (found, equal) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                };
            }
            logic(found.map(|flag| flag != *negated))
        }
        Kind::IsNull(negated, operand) => Val::Bool((value(operand)? == Val::Null) != *negated),
        Kind::Between(negated, operand, low, high) => {
            let (operand, low, high) = (value(operand)?, value(low)?, value(high)?);
            let above = order(&operand, &low).map(Ordering::is_ge);
            let below = order(&operand, &high).map(Ordering::is_le);
            logic(and(above, below).map(|flag| flag != *negated))
        }
    })
}

enum State {
    Count(u64),
    Sum(Option<Big>),
    Extreme(Option<Val>),
}

/// What a query answers.
#[derive(Debug)]
pub struct Answer {
    /// Each column as `name TYPE`.
    pub columns: Vec<String>,
    /// Every row of the whole result in order, with the rank of its sort keys
    /// and, when it can be built, its values. Rows of one rank may come in any
    /// order.
    pub rows: Vec<(usize, Option<Vec<String>>)>,
    pub offset: usize,
    pub limit: Option<usize>,
}

#[derive(Debug)]
pub enum Expected {
    Rows(Answer),
    /// The operators of EXPLAIN, in order.
    Plan(Vec<&'static str>),
    /// The codes of every error that evaluating the query can meet.
    Refused(BTreeSet<&'static str>),
}

struct Typedquery {
    columns: Vec<String>,
    outputs: Vec<Typed>,
    keys: Vec<Typed>,
    aggregates: Vec<Aggregate>,
    order: Vec<(Typed, bool, bool)>,
    filter: Option<Typed>,
    grouped: bool,
    offset: usize,
    limit: Option<usize>,
}

fn parts(node: &Node) -> Vec<&Node> {
    match node {
        Node::Column(_) | Node::Literal(_) | Node::Parameter(..) => Vec::new(),
        Node::Negate(a) | Node::Not(a) | Node::Cast(a, _) | Node::Foreign(_, a) => vec![a],
        Node::IsNull { operand, .. } => vec![operand],
        Node::Binary(_, a, b) | Node::NullIf(a, b) => vec![a, b],
        Node::Coalesce(items) => items.iter().collect(),
        Node::In { operand, items, .. } => std::iter::once(&**operand).chain(items).collect(),
        Node::Between {
            operand, low, high, ..
        } => vec![operand, low, high],
        Node::Aggregate(_, argument) => argument.as_deref().into_iter().collect(),
        Node::Case {
            operand,
            arms,
            otherwise,
        } => {
            let arms = arms.iter().flat_map(|(a, b)| [a, b]);
            let operand = operand.as_deref().into_iter();
            operand.chain(arms).chain(otherwise.as_deref()).collect()
        }
    }
}

fn has_aggregate(node: &Node) -> bool {
    matches!(node, Node::Aggregate(..)) || parts(node).into_iter().any(has_aggregate)
}

fn has_parameter(node: &Node) -> bool {
    matches!(node, Node::Parameter(..)) || parts(node).into_iter().any(has_parameter)
}

/// LIMIT or OFFSET: a count or a parameter that supplies one.
fn window(
    node: &Node,
    seen: &mut Seen,
    supplied_errors: &mut BTreeSet<&'static str>,
) -> Checked<usize> {
    let number = match node {
        Node::Literal(Val::Num(number, 0)) => number.clone(),
        Node::Parameter(_, supplied) => {
            count(seen, "form window parameter");
            match parameter(&supplied.1, supplied.0, Type::HugeInt) {
                Ok(Val::Num(number, _)) if !number.is_negative() => number,
                found => {
                    supplied_errors.insert(found.err().unwrap_or(INVALID));
                    Big::default()
                }
            }
        }
        _ => return Err(UNSUPPORTED),
    };
    if number.is_negative() {
        return Err(INVALID);
    }
    Ok(number.to_string().parse().unwrap_or(usize::MAX))
}

fn output_name(node: &Node, position: usize) -> String {
    match node {
        Node::Column(at) => format!("c{at}"),
        Node::Aggregate(function, _) => match function {
            Function::CountRows | Function::Count => "count".into(),
            Function::Sum => "sum".into(),
            Function::Min => "min".into(),
            Function::Max => "max".into(),
        },
        _ => format!("column{position}"),
    }
}

fn typed_query(
    query: &Query,
    table: &Table,
    seen: &mut Seen,
    supplied: &mut BTreeSet<&'static str>,
    errors: &mut BTreeSet<&'static str>,
) -> Checked<Typedquery> {
    let mut keys = Vec::new();
    let mut group_keys = Vec::new();
    for node in &query.group_by {
        let mut typing = Typing {
            table,
            keys: &[],
            grouped: false,
            aggregates: None,
            seen: &mut *seen,
            supplied: &mut *supplied,
            errors: &mut *errors,
        };
        let typed = match node {
            Node::Literal(Val::Num(_, 0)) => Err(UNSUPPORTED),
            node => typing.node(node).and_then(Typed::alone),
        };
        let Ok(typed) = typing.record(typed) else {
            continue;
        };
        count(seen, format!("group key {}", typed.ty));
        group_keys.push((node.clone(), typed.ty, typed.untyped));
        keys.push(typed);
    }
    // Outputs and sort keys are read from the keys, so they mean nothing
    // without one of them; the filter and the window do not depend on it.
    let keyed = keys.len() == query.group_by.len();
    let in_items = query.items.iter().any(|item| match item {
        Item::Expr(node, _) => has_aggregate(node),
        Item::Star => false,
    });
    let in_order = query.order_by.iter().any(|order| match &order.key {
        Key::Expr(node) => has_aggregate(node),
        Key::Name(_) => false,
    });
    let grouped = !query.group_by.is_empty() || in_items || in_order;
    let mut typing = Typing {
        table,
        keys: &group_keys,
        grouped,
        aggregates: grouped.then(Vec::new),
        seen: &mut *seen,
        supplied: &mut *supplied,
        errors: &mut *errors,
    };
    let mut columns = Vec::new();
    let mut outputs: Vec<Typed> = Vec::new();
    // Each alias and what its output was typed from, for a sort key.
    let mut aliases: Vec<(&str, &Node)> = Vec::new();
    for item in query.items.iter().filter(|_| keyed) {
        match item {
            Item::Star => {
                count(typing.seen, format!("form star grouped={grouped}"));
                for at in 0..table.columns.len() {
                    let Ok(typed) = typing.node(&Node::Column(at)) else {
                        continue;
                    };
                    columns.push(format!("c{at} {}", typed.ty));
                    outputs.push(typed);
                }
            }
            Item::Expr(node, alias) => {
                // A sort key may name the alias of an output that failed.
                if let Some(alias) = alias {
                    count(typing.seen, "form alias");
                    aliases.push((alias, node));
                }
                let typed = typing.node(node).and_then(Typed::alone);
                let Ok(typed) = typing.record(typed) else {
                    continue;
                };
                let name = match alias {
                    Some(alias) => alias.clone(),
                    None => output_name(node, columns.len() + 1),
                };
                columns.push(format!("{name} {}", typed.ty));
                outputs.push(typed);
            }
        }
    }
    let mut order = Vec::new();
    for item in query.order_by.iter().filter(|_| keyed) {
        let name = match &item.key {
            Key::Name(name) => Some(name.clone()),
            Key::Expr(Node::Column(at)) if !query.qualified => Some(format!("c{at}")),
            Key::Expr(_) => None,
        };
        let named: Vec<&Node> = aliases
            .iter()
            .filter(|(alias, _)| name.as_deref() == Some(*alias))
            .map(|(_, node)| *node)
            .collect();
        let typed = match (&item.key, named[..].first()) {
            _ if named.len() > 1 => {
                count(typing.seen, "order by shared alias");
                Err(INVALID)
            }
            (_, Some(node)) => {
                count(typing.seen, "order by alias");
                typing.node(node)
            }
            (Key::Expr(Node::Literal(Val::Num(_, 0))), None) => Err(UNSUPPORTED),
            (Key::Expr(node), None) => typing.node(node).and_then(Typed::alone),
            (Key::Name(name), None) => {
                let column = (0..table.columns.len()).find(|at| format!("c{at}") == *name);
                match column {
                    Some(at) => {
                        count(typing.seen, "order by column name");
                        typing.node(&Node::Column(at))
                    }
                    None => {
                        count(typing.seen, "order by unknown name");
                        Err(UNKNOWN)
                    }
                }
            }
        };
        let Ok(typed) = typing.record(typed) else {
            continue;
        };
        let nulls_first = item.nulls_first.unwrap_or(false);
        let placement = format!(
            "order {} desc={} nulls={:?}",
            typed.ty, item.descending, item.nulls_first
        );
        count(typing.seen, placement);
        order.push((typed, item.descending, nulls_first));
    }
    let aggregates = typing.aggregates.take().unwrap_or_default();
    typing.grouped = false;
    let filter = match &query.filter {
        Some(node) => {
            count(typing.seen, "form where");
            typing.condition(node).ok()
        }
        None => None,
    };
    if !query.group_by.is_empty() {
        count(seen, "form group by");
    } else if grouped {
        count(seen, "form ungrouped aggregate");
    }
    if query.alias.is_some() {
        count(seen, "form table alias");
    }
    if query.qualified {
        count(seen, "form qualified column");
    }
    let limit = query.limit.as_ref();
    let limit = limit.map(|node| window(node, seen, supplied));
    let offset = query.offset.as_ref();
    let offset = offset.map(|node| window(node, seen, supplied));
    errors.extend(
        [limit, offset]
            .into_iter()
            .flatten()
            .filter_map(Result::err),
    );
    if let Some(&code) = errors.first() {
        return Err(code);
    }
    let (limit, offset) = (limit.transpose()?, offset.transpose()?);
    if limit.is_some() {
        count(seen, format!("form limit ordered={}", !order.is_empty()));
    }
    if offset.is_some() {
        count(seen, format!("form offset ordered={}", !order.is_empty()));
    }
    Ok(Typedquery {
        columns,
        outputs,
        keys,
        aggregates,
        order,
        filter,
        grouped,
        offset: offset.unwrap_or(0),
        limit,
    })
}

/// The sort keys and the values that the select list is read from.
struct Candidate<'a> {
    keys: Vec<Val>,
    columns: &'a [Val],
    grouped: Vec<Val>,
}

fn compare_keys(a: &[Val], b: &[Val], order_by: &[(Typed, bool, bool)]) -> Ordering {
    for ((a, b), (_, descending, nulls_first)) in a.iter().zip(b).zip(order_by) {
        let found = match (a == &Val::Null, b == &Val::Null) {
            (true, true) => Ordering::Equal,
            (true, false) if *nulls_first => Ordering::Less,
            (true, false) => Ordering::Greater,
            (false, true) if *nulls_first => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                let found = order(a, b).unwrap_or(Ordering::Equal);
                if *descending { found.reverse() } else { found }
            }
        };
        if found.is_ne() {
            return found;
        }
    }
    Ordering::Equal
}

/// The answer of `query` over `table`.
pub fn answer(query: &Query, table: &Table, seen: &mut Seen) -> Expected {
    let mut supplied = BTreeSet::new();
    let mut errors = BTreeSet::new();
    let Ok(typed) = typed_query(query, table, seen, &mut supplied, &mut errors) else {
        return Expected::Refused(errors);
    };
    if query.explain {
        count(seen, "form explain");
        let mut steps = vec!["scan"];
        steps.extend(typed.filter.is_some().then_some("filter"));
        steps.extend(typed.grouped.then_some("aggregate"));
        steps.extend((!typed.order.is_empty()).then_some("sort"));
        let windowed = query.limit.is_some() || query.offset.is_some();
        steps.extend(windowed.then_some("limit"));
        steps.push("project");
        return Expected::Plan(steps);
    }
    if !supplied.is_empty() {
        return Expected::Refused(supplied);
    }
    let mut candidates = Vec::new();
    // Each group with its keys and the states of its aggregates.
    let mut groups: Vec<(Vec<Val>, Vec<State>)> = Vec::new();
    let states = || {
        let aggregates = typed.aggregates.iter();
        aggregates
            .map(|a| match a.function {
                Function::CountRows | Function::Count => State::Count(0),
                Function::Sum => State::Sum(None),
                Function::Min | Function::Max => State::Extreme(None),
            })
            .collect::<Vec<_>>()
    };
    if typed.grouped && typed.keys.is_empty() {
        groups.push((Vec::new(), states()));
    }
    'rows: for columns in &table.rows {
        let row = Row {
            columns,
            grouped: &[],
        };
        let mut read = |typed: &Typed| eval(typed, &row).map_err(|code| errors.insert(code));
        if let Some(filter) = &typed.filter {
            match read(filter) {
                Ok(Val::Bool(true)) => {}
                _ => continue,
            }
        }
        if !typed.grouped {
            let mut keys = Vec::new();
            for (key, ..) in &typed.order {
                match read(key) {
                    Ok(value) => keys.push(value),
                    Err(_) => continue 'rows,
                }
            }
            candidates.push(Candidate {
                keys,
                columns,
                grouped: Vec::new(),
            });
            continue;
        }
        let mut keys = Vec::new();
        for key in &typed.keys {
            match read(key) {
                Ok(value) => keys.push(value),
                Err(_) => continue 'rows,
            }
        }
        let at = match groups.iter().position(|(found, _)| *found == keys) {
            Some(at) => at,
            None => {
                groups.push((keys, states()));
                groups.len() - 1
            }
        };
        for (aggregate, state) in typed.aggregates.iter().zip(&mut groups[at].1) {
            let value = match &aggregate.argument {
                Some(argument) => match read(argument) {
                    Ok(value) => value,
                    Err(_) => continue,
                },
                None => Val::Bool(true),
            };
            if value == Val::Null {
                continue;
            }
            match state {
                State::Count(n) => *n += 1,
                State::Sum(total) => {
                    if let Val::Num(number, scale) = value {
                        let number = number.mul(&Big::ten_to(aggregate.ty.scale() - scale));
                        *total = Some(total.take().map_or(number.clone(), |t| t.add(&number)));
                    }
                }
                State::Extreme(found) => {
                    let wanted = match aggregate.function {
                        Function::Min => Ordering::Less,
                        _ => Ordering::Greater,
                    };
                    if found
                        .as_ref()
                        .is_none_or(|old| order(&value, old) == Some(wanted))
                    {
                        *found = Some(value);
                    }
                }
            }
        }
    }
    for (keys, states) in groups {
        let mut values = keys;
        for (aggregate, state) in typed.aggregates.iter().zip(states) {
            let value = match state {
                State::Count(n) => Ok(Val::Num(Big::from_i128(n.into()), 0)),
                State::Sum(None) => Ok(Val::Null),
                State::Sum(Some(total)) => fit(total, aggregate.ty),
                State::Extreme(found) => Ok(found.unwrap_or(Val::Null)),
            };
            values.push(value.unwrap_or_else(|code| {
                errors.insert(code);
                Val::Null
            }));
        }
        let row = Row {
            columns: &[],
            grouped: &values,
        };
        let mut sort = Vec::new();
        for (key, ..) in &typed.order {
            match eval(key, &row) {
                Ok(value) => sort.push(value),
                Err(code) => {
                    errors.insert(code);
                    sort.push(Val::Null);
                }
            }
        }
        candidates.push(Candidate {
            keys: sort,
            columns: &[],
            grouped: values,
        });
    }
    candidates.sort_by(|a, b| compare_keys(&a.keys, &b.keys, &typed.order));
    let end = typed
        .limit
        .map_or(usize::MAX, |limit| typed.offset.saturating_add(limit));
    let mut rows = Vec::new();
    let mut rank = 0;
    for (at, candidate) in candidates.iter().enumerate() {
        if at > 0 && compare_keys(&candidates[at - 1].keys, &candidate.keys, &typed.order).is_ne() {
            rank += 1;
        }
        let row = Row {
            columns: candidate.columns,
            grouped: &candidate.grouped,
        };
        let built: Checked<Vec<String>> = typed
            .outputs
            .iter()
            .map(|output| eval(output, &row).map(|value| show(&value)))
            .collect();
        if let Err(code) = built
            && (typed.offset..end).contains(&at)
        {
            errors.insert(code);
        }
        rows.push((rank, built.ok()));
    }
    if !errors.is_empty() {
        return Expected::Refused(errors);
    }
    Expected::Rows(Answer {
        columns: typed.columns,
        rows,
        offset: typed.offset,
        limit: typed.limit,
    })
}
