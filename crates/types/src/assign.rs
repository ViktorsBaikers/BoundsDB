use crate::limits::MAX_VALUE_BYTES;
use crate::value::pow10;
use crate::{DataType, Error, ErrorCode, Value, Wide, limit_exceeded};

/// The value as a column of `target` stores it. `INSERT` and `load` use this.
pub fn assign(value: Value, target: DataType) -> Result<Value, Error> {
    if value.fits(target) {
        let length = match &value {
            Value::Text(text) => text.len(),
            Value::Bytes(bytes) => bytes.len(),
            _ => 0,
        };
        if length > MAX_VALUE_BYTES {
            return Err(limit_exceeded("MAX_VALUE_BYTES", MAX_VALUE_BYTES));
        }
        return Ok(value);
    }
    match value.data_type() {
        Some(source) if source != target && !(source.is_numeric() && target.is_numeric()) => {
            Err(Error::new(
                ErrorCode::TypeMismatch,
                format!("a {source} value cannot be stored as {target}"),
            ))
        }
        // Two decimals of one scale differ only in range: a value has no precision.
        Some(source)
            if source != target
                && (source.is_integer()
                    || target.is_integer()
                    || source.scale() != target.scale()) =>
        {
            convert(value, target)
        }
        _ => Err(Error::new(
            ErrorCode::ArithmeticOverflow,
            format!("the value is outside the range of {target}"),
        )),
    }
}

/// Lossless conversion between numeric types.
fn convert(value: Value, target: DataType) -> Result<Value, Error> {
    let lossy = || {
        let message = format!("a value cannot be stored as {target} without loss");
        Error::new(ErrorCode::TypeMismatch, message)
    };
    let (unscaled, scale) = value.numeric().ok_or_else(lossy)?;
    let wanted = target.scale();
    let number = if scale <= wanted {
        Wide::product(unscaled, pow10(wanted - scale))
    } else {
        // A caller of `load` may give any scale, also one that no power of ten reaches.
        let step = 10i128.checked_pow(u32::from(scale - wanted));
        let exact = match step {
            Some(step) => (unscaled % step == 0).then(|| unscaled / step),
            None => (unscaled == 0).then_some(0),
        };
        Wide::product(exact.ok_or_else(lossy)?, 1)
    };
    Value::from_wide(number, target)
}
