use crate::{DataType, Error, ErrorCode, Value};

/// The value as a column of `target` stores it. `INSERT` and `load` use this.
pub fn assign(value: Value, target: DataType) -> Result<Value, Error> {
    if value.fits(target) {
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
    let source = value.data_type().map(|t| t.to_string()).unwrap_or_default();
    Err(Error::new(
        ErrorCode::Unsupported,
        format!("converting a {source} value to {target} is not supported yet"),
    ))
}
