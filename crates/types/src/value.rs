use std::cmp::Ordering;
use std::fmt;

use crate::limits::MAX_VALUE_BYTES;
use crate::{Error, ErrorCode, FieldId, Wide};

/// The most digits of a `DECIMAL`.
pub const MAX_DECIMAL_DIGITS: u8 = 38;
/// The least `DATE`, 0001-01-01, in days from 1970-01-01.
pub const MIN_DATE: i32 = -719_162;
/// The greatest `DATE`, 9999-12-31, in days from 1970-01-01.
pub const MAX_DATE: i32 = 2_932_896;
const DAY: i64 = 86_400_000_000;
/// The least `TIMESTAMP`, in microseconds from 1970-01-01.
pub const MIN_TIMESTAMP: i64 = MIN_DATE as i64 * DAY;
/// The greatest `TIMESTAMP`, in microseconds from 1970-01-01.
pub const MAX_TIMESTAMP: i64 = (MAX_DATE as i64 + 1) * DAY - 1;

/// `10^digits` for at most 38 digits.
pub fn pow10(digits: u8) -> i128 {
    10i128.pow(u32::from(digits))
}

/// The type of a column or of a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DataType {
    /// `TRUE` or `FALSE`.
    Boolean,
    /// A 16-bit integer.
    SmallInt,
    /// A 32-bit integer.
    Integer,
    /// A 64-bit integer.
    BigInt,
    /// A 128-bit integer.
    HugeInt,
    /// An exact decimal number.
    Decimal {
        /// Digits in all, at most 38.
        precision: u8,
        /// Digits after the point, at most `precision`.
        scale: u8,
    },
    /// UTF-8 text.
    Text,
    /// Bytes.
    Bytes,
    /// A day of the calendar.
    Date,
    /// A time of day on a date, without a zone, to the microsecond.
    Timestamp,
}

impl DataType {
    /// Whether it is one of the four integer types.
    pub fn is_integer(self) -> bool {
        matches!(
            self,
            DataType::SmallInt | DataType::Integer | DataType::BigInt | DataType::HugeInt
        )
    }

    /// Whether it is an integer type or `DECIMAL`.
    pub fn is_numeric(self) -> bool {
        self.is_integer() || matches!(self, DataType::Decimal { .. })
    }

    /// Digits after the point; zero for every type but `DECIMAL`.
    pub fn scale(self) -> u8 {
        match self {
            DataType::Decimal { scale, .. } => scale,
            _ => 0,
        }
    }

    /// The `code, precision, scale` bytes of a stored type.
    #[doc(hidden)]
    pub fn code(self) -> [u8; 3] {
        match self {
            DataType::Boolean => [1, 0, 0],
            DataType::SmallInt => [2, 0, 0],
            DataType::Integer => [3, 0, 0],
            DataType::BigInt => [4, 0, 0],
            DataType::HugeInt => [5, 0, 0],
            DataType::Decimal { precision, scale } => [6, precision, scale],
            DataType::Text => [7, 0, 0],
            DataType::Bytes => [8, 0, 0],
            DataType::Date => [9, 0, 0],
            DataType::Timestamp => [10, 0, 0],
        }
    }

    #[doc(hidden)]
    pub fn from_code(code: [u8; 3]) -> Option<DataType> {
        Some(match code {
            [1, 0, 0] => DataType::Boolean,
            [2, 0, 0] => DataType::SmallInt,
            [3, 0, 0] => DataType::Integer,
            [4, 0, 0] => DataType::BigInt,
            [5, 0, 0] => DataType::HugeInt,
            [6, precision, scale]
                if (1..=MAX_DECIMAL_DIGITS).contains(&precision) && scale <= precision =>
            {
                DataType::Decimal { precision, scale }
            }
            [7, 0, 0] => DataType::Text,
            [8, 0, 0] => DataType::Bytes,
            [9, 0, 0] => DataType::Date,
            [10, 0, 0] => DataType::Timestamp,
            _ => return None,
        })
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DataType::Boolean => "BOOLEAN",
            DataType::SmallInt => "SMALLINT",
            DataType::Integer => "INTEGER",
            DataType::BigInt => "BIGINT",
            DataType::HugeInt => "HUGEINT",
            DataType::Decimal { precision, scale } => {
                return write!(f, "DECIMAL({precision},{scale})");
            }
            DataType::Text => "TEXT",
            DataType::Bytes => "BYTES",
            DataType::Date => "DATE",
            DataType::Timestamp => "TIMESTAMP",
        })
    }
}

/// One stored or computed value. The derived order is meaningful only between
/// values of one column; `compare` orders numbers of different types.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Value {
    /// No value.
    Null,
    /// A `BOOLEAN`.
    Boolean(bool),
    /// A `SMALLINT`.
    SmallInt(i16),
    /// An `INTEGER`.
    Integer(i32),
    /// A `BIGINT`.
    BigInt(i64),
    /// A `HUGEINT`.
    HugeInt(i128),
    /// A `DECIMAL`: `unscaled / 10^scale`.
    Decimal {
        /// The number without its point.
        unscaled: i128,
        /// Digits after the point.
        scale: u8,
    },
    /// A `TEXT`.
    Text(String),
    /// `BYTES`.
    Bytes(Vec<u8>),
    /// Days from 1970-01-01.
    Date(i32),
    /// Microseconds from 1970-01-01, without a zone.
    Timestamp(i64),
}

impl Value {
    /// Whether it is `NULL`.
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// The bytes that the value holds on the heap.
    #[doc(hidden)]
    pub fn heap_bytes(&self) -> usize {
        match self {
            Value::Text(text) => text.len(),
            Value::Bytes(bytes) => bytes.len(),
            _ => 0,
        }
    }

    /// The type of the value; a decimal gets the widest precision.
    pub fn data_type(&self) -> Option<DataType> {
        Some(match *self {
            Value::Null => return None,
            Value::Boolean(_) => DataType::Boolean,
            Value::SmallInt(_) => DataType::SmallInt,
            Value::Integer(_) => DataType::Integer,
            Value::BigInt(_) => DataType::BigInt,
            Value::HugeInt(_) => DataType::HugeInt,
            Value::Decimal { scale, .. } => DataType::Decimal {
                precision: MAX_DECIMAL_DIGITS,
                scale,
            },
            Value::Text(_) => DataType::Text,
            Value::Bytes(_) => DataType::Bytes,
            Value::Date(_) => DataType::Date,
            Value::Timestamp(_) => DataType::Timestamp,
        })
    }

    /// Whether a column of `data_type` can hold the value as it is. The length
    /// of `TEXT` and `BYTES` is checked where rows are stored.
    #[doc(hidden)]
    pub fn fits(&self, data_type: DataType) -> bool {
        match (self, data_type) {
            (Value::Null, _) => true,
            (
                &Value::Decimal { unscaled, scale },
                DataType::Decimal {
                    precision,
                    scale: wanted,
                },
            ) => scale == wanted && unscaled.unsigned_abs() < pow10(precision) as u128,
            (Value::Decimal { .. }, _) => false,
            (&Value::Date(days), DataType::Date) => (MIN_DATE..=MAX_DATE).contains(&days),
            (&Value::Timestamp(micros), DataType::Timestamp) => {
                (MIN_TIMESTAMP..=MAX_TIMESTAMP).contains(&micros)
            }
            _ => self.data_type() == Some(data_type),
        }
    }

    /// The unscaled number and its scale.
    #[doc(hidden)]
    pub fn numeric(&self) -> Option<(i128, u8)> {
        Some(match *self {
            Value::SmallInt(v) => (v.into(), 0),
            Value::Integer(v) => (v.into(), 0),
            Value::BigInt(v) => (v.into(), 0),
            Value::HugeInt(v) => (v, 0),
            Value::Decimal { unscaled, scale } => (unscaled, scale),
            _ => return None,
        })
    }

    /// An exact number at the scale of `data_type`, checked against its range.
    #[doc(hidden)]
    pub fn from_wide(number: Wide, data_type: DataType) -> Result<Value, Error> {
        let overflow = || outside(data_type);
        let number = number.to_i128().ok_or_else(overflow)?;
        Ok(match data_type {
            DataType::SmallInt => Value::SmallInt(number.try_into().map_err(|_| overflow())?),
            DataType::Integer => Value::Integer(number.try_into().map_err(|_| overflow())?),
            DataType::BigInt => Value::BigInt(number.try_into().map_err(|_| overflow())?),
            DataType::HugeInt => Value::HugeInt(number),
            DataType::Decimal { precision, scale }
                if number.unsigned_abs() < pow10(precision) as u128 =>
            {
                Value::Decimal {
                    unscaled: number,
                    scale,
                }
            }
            _ => return Err(overflow()),
        })
    }

    /// Converts a number to a numeric type without loss, or keeps a value that
    /// already has the type.
    #[doc(hidden)]
    pub fn widen(self, data_type: DataType) -> Result<Value, Error> {
        if self.fits(data_type) {
            return Ok(self);
        }
        match self.numeric() {
            Some((unscaled, scale)) if data_type.is_numeric() && scale <= data_type.scale() => {
                let raised = Wide::product(unscaled, pow10(data_type.scale() - scale));
                Value::from_wide(raised, data_type)
            }
            _ => Err(Error::new(
                ErrorCode::TypeMismatch,
                format!("a value is not a {data_type}"),
            )),
        }
    }

    /// The value of `CAST(value AS data_type)`, for the pairs of types that
    /// lose nothing. `TEXT` that cannot be read as the type without rounding is
    /// `UNSUPPORTED`, other text `TYPE_MISMATCH`, and a value outside the range
    /// `ARITHMETIC_OVERFLOW`.
    #[doc(hidden)]
    pub fn cast(self, data_type: DataType) -> Result<Value, Error> {
        Ok(match (self, data_type) {
            (Value::Null, _) => Value::Null,
            (Value::Text(text), DataType::Text) => Value::Text(text),
            (value, DataType::Text) => Value::Text(value.to_string()),
            (Value::Text(text), DataType::Boolean) => match text.as_str() {
                "true" => Value::Boolean(true),
                "false" => Value::Boolean(false),
                _ => return Err(unreadable(data_type)),
            },
            (Value::Text(text), DataType::Date) => date_text(&text)?,
            (Value::Text(text), DataType::Timestamp) => timestamp_text(&text)?,
            (Value::Text(text), _) if data_type.is_numeric() => number_text(&text, data_type)?,
            (Value::Date(days), DataType::Timestamp) => Value::Timestamp(i64::from(days) * DAY),
            (value, _) => value.widen(data_type)?,
        })
    }

    /// `None` when either side is null or the two cannot be compared.
    pub fn compare(&self, other: &Value) -> Option<Ordering> {
        if let (Some((a, x)), Some((b, y))) = (self.numeric(), other.numeric()) {
            let scale = x.max(y);
            let at = |number, from| Wide::product(number, pow10(scale - from));
            return Some(at(a, x).cmp(&at(b, y)));
        }
        let comparable = !self.is_null() && self.data_type() == other.data_type();
        comparable.then(|| self.cmp(other))
    }

    /// The stored length: a presence byte and the bytes of the value.
    #[doc(hidden)]
    pub fn encoded_len(&self) -> usize {
        1 + match self {
            Value::Null => 0,
            Value::Boolean(_) => 1,
            Value::SmallInt(_) => 2,
            Value::Integer(_) | Value::Date(_) => 4,
            Value::BigInt(_) | Value::Timestamp(_) => 8,
            Value::HugeInt(_) | Value::Decimal { .. } => 16,
            Value::Text(text) => 4 + text.len(),
            Value::Bytes(bytes) => 4 + bytes.len(),
        }
    }

    #[doc(hidden)]
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(u8::from(!self.is_null()));
        match self {
            Value::Null => {}
            Value::Boolean(v) => out.push(u8::from(*v)),
            Value::SmallInt(v) => out.extend_from_slice(&v.to_le_bytes()),
            Value::Integer(v) | Value::Date(v) => out.extend_from_slice(&v.to_le_bytes()),
            Value::BigInt(v) | Value::Timestamp(v) => out.extend_from_slice(&v.to_le_bytes()),
            Value::HugeInt(v) | Value::Decimal { unscaled: v, .. } => {
                out.extend_from_slice(&v.to_le_bytes());
            }
            Value::Text(text) => put_bytes(out, text.as_bytes()),
            Value::Bytes(bytes) => put_bytes(out, bytes),
        }
    }

    /// Reads a value of `data_type`; anything it cannot hold is `CORRUPT`.
    #[doc(hidden)]
    pub fn decode(from: &mut Reader<'_>, data_type: DataType) -> Result<Value, Error> {
        match from.u8()? {
            0 => return Ok(Value::Null),
            1 => {}
            _ => return Err(damaged("a presence byte is not 0 or 1")),
        }
        let value = match data_type {
            DataType::Boolean => match from.u8()? {
                0 => Value::Boolean(false),
                1 => Value::Boolean(true),
                _ => return Err(damaged("a boolean is not 0 or 1")),
            },
            DataType::SmallInt => Value::SmallInt(i16::from_le_bytes(from.array()?)),
            DataType::Integer => Value::Integer(i32::from_le_bytes(from.array()?)),
            DataType::BigInt => Value::BigInt(i64::from_le_bytes(from.array()?)),
            DataType::HugeInt => Value::HugeInt(i128::from_le_bytes(from.array()?)),
            DataType::Decimal { scale, .. } => Value::Decimal {
                unscaled: i128::from_le_bytes(from.array()?),
                scale,
            },
            DataType::Text => {
                let bytes = from.bytes(MAX_VALUE_BYTES)?.to_vec();
                Value::Text(String::from_utf8(bytes).map_err(|_| damaged("text is not UTF-8"))?)
            }
            DataType::Bytes => Value::Bytes(from.bytes(MAX_VALUE_BYTES)?.to_vec()),
            DataType::Date => Value::Date(i32::from_le_bytes(from.array()?)),
            DataType::Timestamp => Value::Timestamp(i64::from_le_bytes(from.array()?)),
        };
        if !value.fits(data_type) {
            return Err(damaged("a value is outside its type"));
        }
        Ok(value)
    }
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn unreadable(data_type: DataType) -> Error {
    let message = format!("the text is not a {data_type}");
    Error::new(ErrorCode::TypeMismatch, message)
}

fn rounding(data_type: DataType, digits: usize) -> Error {
    // TIMESTAMP has one scale, and no DECIMAL takes more than 38 digits.
    let help = match data_type {
        DataType::Timestamp => "",
        _ if digits > usize::from(MAX_DECIMAL_DIGITS) => "",
        _ => "; a DECIMAL with a larger scale holds them",
    };
    let message = format!(
        "the text has more fraction digits than {data_type} holds, and no value is rounded{help}"
    );
    Error::new(ErrorCode::Unsupported, message)
}

fn outside(data_type: DataType) -> Error {
    let message = format!("the value does not fit {data_type}");
    Error::new(ErrorCode::ArithmeticOverflow, message)
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// The whole and the fraction of `text`, where a point needs digits after it.
fn split_fraction(text: &str) -> Option<(&str, &str)> {
    match text.split_once('.') {
        Some((whole, fraction)) => digits(fraction).then_some((whole, fraction)),
        None => Some((text, "")),
    }
}

/// `-?digits[.digits]`.
fn number_text(text: &str, data_type: DataType) -> Result<Value, Error> {
    let (negative, unsigned) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (whole, fraction) = split_fraction(unsigned)
        .filter(|&(whole, _)| digits(whole))
        .ok_or_else(|| unreadable(data_type))?;
    let scale = usize::from(data_type.scale());
    if fraction.len() > scale {
        let digits = whole.trim_start_matches('0').len() + fraction.len();
        return Err(rounding(data_type, digits));
    }
    let mut number: i128 = 0;
    let padding = std::iter::repeat_n(b'0', scale - fraction.len());
    for digit in whole.bytes().chain(fraction.bytes()).chain(padding) {
        let digit = i128::from(digit - b'0');
        // Below zero, so that the lowest number can be read.
        let next = number.checked_mul(10).and_then(|n| n.checked_sub(digit));
        number = next.ok_or_else(|| outside(data_type))?;
    }
    if !negative {
        number = number.checked_neg().ok_or_else(|| outside(data_type))?;
    }
    Value::from_wide(Wide::from_i128(number), data_type)
}

/// Whether `text` has the form of `pattern`, where `9` stands for a digit.
fn shaped(text: &str, pattern: &str) -> bool {
    text.len() == pattern.len()
        && text.bytes().zip(pattern.bytes()).all(|(b, p)| match p {
            b'9' => b.is_ascii_digit(),
            p => b == p,
        })
}

/// The digits of `text` between two byte offsets that `shaped` checked.
fn part(text: &str, from: usize, to: usize) -> i64 {
    let digits = text.bytes().take(to).skip(from);
    digits.fold(0, |n, digit| n * 10 + i64::from(digit - b'0'))
}

/// The days from 1970-01-01 of a text that starts with `9999-99-99`.
fn calendar(text: &str, data_type: DataType) -> Result<(i64, i64), Error> {
    let (year, month, day) = (part(text, 0, 4), part(text, 5, 7), part(text, 8, 10));
    // Years that start in March, so that the leap day is their last.
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let of_era = shifted.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;
    // A day that the month does not have reads back as another one.
    if civil(days) != (year, month, day) {
        return Err(unreadable(data_type));
    }
    Ok((year, days))
}

/// `YYYY-MM-DD`.
fn date_text(text: &str) -> Result<Value, Error> {
    if !shaped(text, "9999-99-99") {
        return Err(unreadable(DataType::Date));
    }
    match calendar(text, DataType::Date)? {
        (0, _) => Err(outside(DataType::Date)),
        (_, days) => Ok(Value::Date(days as i32)),
    }
}

/// `YYYY-MM-DD HH:MM:SS` with up to six fraction digits.
fn timestamp_text(text: &str) -> Result<Value, Error> {
    let data_type = DataType::Timestamp;
    let (head, fraction) = split_fraction(text).ok_or_else(|| unreadable(data_type))?;
    if !shaped(head, "9999-99-99 99:99:99") {
        return Err(unreadable(data_type));
    }
    let (year, days) = calendar(head, data_type)?;
    let (hour, minute, second) = (part(head, 11, 13), part(head, 14, 16), part(head, 17, 19));
    if hour > 23 || minute > 59 || second > 59 {
        return Err(unreadable(data_type));
    }
    if fraction.len() > 6 {
        return Err(rounding(data_type, fraction.len()));
    }
    if year == 0 {
        return Err(outside(data_type));
    }
    let micros = part(fraction, 0, fraction.len()) * 10i64.pow(6 - fraction.len() as u32);
    let seconds = (hour * 60 + minute) * 60 + second;
    Ok(Value::Timestamp(days * DAY + seconds * 1_000_000 + micros))
}

/// The year, month and day of a count of days from 1970-01-01.
fn civil(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let of_era = shifted.rem_euclid(146_097);
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    (year + era * 400 + i64::from(month <= 2), month, day)
}

fn date(f: &mut fmt::Formatter<'_>, days: i64) -> fmt::Result {
    let (year, month, day) = civil(days);
    write!(f, "{year:04}-{month:02}-{day:02}")
}

/// The canonical text of a value.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("NULL"),
            Value::Boolean(v) => v.fmt(f),
            Value::SmallInt(v) => v.fmt(f),
            Value::Integer(v) => v.fmt(f),
            Value::BigInt(v) => v.fmt(f),
            Value::HugeInt(v) => v.fmt(f),
            &Value::Decimal { unscaled, scale } => {
                let width = usize::from(scale) + 1;
                let mut digits = format!("{:0width$}", unscaled.unsigned_abs());
                if scale > 0 {
                    digits.insert(digits.len() - usize::from(scale), '.');
                }
                let sign = if unscaled < 0 { "-" } else { "" };
                write!(f, "{sign}{digits}")
            }
            Value::Text(text) => f.write_str(text),
            Value::Bytes(bytes) => bytes.iter().try_for_each(|b| write!(f, "{b:02x}")),
            &Value::Date(days) => date(f, days.into()),
            &Value::Timestamp(micros) => {
                date(f, micros.div_euclid(DAY))?;
                let of_day = micros.rem_euclid(DAY);
                let seconds = of_day / 1_000_000;
                write!(
                    f,
                    " {:02}:{:02}:{:02}.{:06}",
                    seconds / 3600,
                    seconds / 60 % 60,
                    seconds % 60,
                    of_day % 1_000_000
                )
            }
        }
    }
}

/// A column of a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    /// The name or alias.
    pub name: String,
    /// The type of every value in the column.
    pub data_type: DataType,
}

/// One row: its values beside their field IDs, in ascending field ID.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct Row<'a> {
    pub fields: &'a [FieldId],
    pub values: &'a [Value],
}

impl<'a> Row<'a> {
    pub fn get(&self, field: FieldId) -> Option<&'a Value> {
        let at = self.fields.binary_search(&field).ok()?;
        self.values.get(at)
    }
}

fn damaged(why: &str) -> Error {
    Error::new(ErrorCode::Corrupt, why)
}

/// A bounded reader of stored bytes. Running short is `CORRUPT`.
#[doc(hidden)]
pub struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Reader<'a> {
        Reader { rest: bytes }
    }

    pub fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    pub fn take(&mut self, length: usize) -> Result<&'a [u8], Error> {
        let (taken, rest) = self
            .rest
            .split_at_checked(length)
            .ok_or_else(|| damaged("a structure ends early"))?;
        self.rest = rest;
        Ok(taken)
    }

    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let taken = self.take(N)?;
        Ok(std::array::from_fn(|i| taken[i]))
    }

    pub fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.array::<1>()?[0])
    }

    pub fn u16(&mut self) -> Result<u16, Error> {
        self.array().map(u16::from_le_bytes)
    }

    pub fn u32(&mut self) -> Result<u32, Error> {
        self.array().map(u32::from_le_bytes)
    }

    pub fn u64(&mut self) -> Result<u64, Error> {
        self.array().map(u64::from_le_bytes)
    }

    /// A `u16` count of at most `max`.
    pub fn count(&mut self, max: usize) -> Result<usize, Error> {
        let count = usize::from(self.u16()?);
        if count > max {
            return Err(damaged("a count passes its limit"));
        }
        Ok(count)
    }

    /// A `u32` length of at most `max` and that many bytes.
    pub fn bytes(&mut self, max: usize) -> Result<&'a [u8], Error> {
        let length = self.u32()? as usize;
        if length > max {
            return Err(damaged("a length passes its limit"));
        }
        self.take(length)
    }

    pub fn data_type(&mut self) -> Result<DataType, Error> {
        DataType::from_code(self.array()?).ok_or_else(|| damaged("an unknown type"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rounding_refusal_advises_only_what_can_help() {
        let decimal = DataType::Decimal {
            precision: 38,
            scale: 0,
        };
        let larger = "; a DECIMAL with a larger scale holds them";
        for (text, data_type, help) in [
            ("1.5".to_owned(), decimal, larger),
            (format!("0.{}", "1".repeat(38)), decimal, larger),
            (format!("1.{}", "1".repeat(38)), decimal, ""),
            (format!("0.{}", "1".repeat(39)), decimal, ""),
            (
                "2024-01-01 00:00:00.1234567".to_owned(),
                DataType::Timestamp,
                "",
            ),
        ] {
            let error = Value::Text(text).cast(data_type).unwrap_err();
            let message = format!(
                "the text has more fraction digits than {data_type} holds, and no value is rounded{help}"
            );
            assert_eq!(error.message, message);
        }
    }

    #[test]
    fn canonical_text_and_stored_round_trip() {
        let decimal = DataType::Decimal {
            precision: 5,
            scale: 2,
        };
        let cases = [
            (Value::Null, DataType::Text, "NULL"),
            (Value::Boolean(true), DataType::Boolean, "true"),
            (Value::SmallInt(-3), DataType::SmallInt, "-3"),
            (
                Value::HugeInt(i128::MIN),
                DataType::HugeInt,
                "-170141183460469231731687303715884105728",
            ),
            (
                Value::Decimal {
                    unscaled: -5,
                    scale: 2,
                },
                decimal,
                "-0.05",
            ),
            (
                Value::Decimal {
                    unscaled: 12345,
                    scale: 2,
                },
                decimal,
                "123.45",
            ),
            (Value::Text("é".into()), DataType::Text, "é"),
            (Value::Bytes(vec![0, 255]), DataType::Bytes, "00ff"),
            (Value::Date(MIN_DATE), DataType::Date, "0001-01-01"),
            (Value::Date(19_782), DataType::Date, "2024-02-29"),
            (
                Value::Timestamp(MAX_TIMESTAMP),
                DataType::Timestamp,
                "9999-12-31 23:59:59.999999",
            ),
            (
                Value::Timestamp(-1),
                DataType::Timestamp,
                "1969-12-31 23:59:59.999999",
            ),
        ];
        for (value, data_type, text) in cases {
            assert_eq!(value.to_string(), text);
            let mut bytes = Vec::new();
            value.encode(&mut bytes);
            assert_eq!(bytes.len(), value.encoded_len());
            assert_eq!(
                Value::decode(&mut Reader::new(&bytes), data_type).unwrap(),
                value
            );
            for length in 0..bytes.len() {
                assert!(Value::decode(&mut Reader::new(&bytes[..length]), data_type).is_err());
            }
        }
        let mut outside = Vec::new();
        Value::Date(MAX_DATE + 1).encode(&mut outside);
        assert!(Value::decode(&mut Reader::new(&outside), DataType::Date).is_err());
        // Every day of the range reads back from its own text.
        for days in MIN_DATE..=MAX_DATE {
            let text = Value::Date(days).to_string();
            let read = Value::Text(text).cast(DataType::Date).unwrap();
            assert_eq!(read, Value::Date(days));
        }
        assert!(
            !Value::Decimal {
                unscaled: 100_000,
                scale: 2
            }
            .fits(decimal)
        );
    }
}
