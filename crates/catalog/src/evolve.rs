//! Added and altered columns.

use boundsdb_types::{DataType, Error, ErrorCode, FieldId, TableId, Value, limit_exceeded, limits};

use crate::change::{invalid, name_fits, refuse};
use crate::{Catalog, ColumnDef};

pub(crate) fn fits(value: Option<&Value>, data_type: DataType) -> Result<(), Error> {
    match value {
        Some(value) if value.is_null() || !value.fits(data_type) => {
            Err(invalid("a default does not fit its column"))
        }
        _ => Ok(()),
    }
}

pub(crate) fn add(catalog: &mut Catalog, id: TableId, column: &ColumnDef) -> Result<(), Error> {
    name_fits(&column.name)?;
    fits(column.default.as_ref(), column.data_type)?;
    fits(column.missing.as_ref(), column.data_type)?;
    let table = catalog.expect(id)?;
    if table.column(&column.name).is_some() {
        let message = format!("a column named {} exists already", column.name);
        return Err(refuse(ErrorCode::DuplicateName, message).with("columns", &column.name));
    }
    if column.id.0 != table.next_field_id || column.id.0 == u32::MAX {
        return Err(invalid("field IDs are out of order"));
    }
    if table.columns.len() >= limits::MAX_COLUMNS {
        return Err(limit_exceeded("MAX_COLUMNS", limits::MAX_COLUMNS));
    }
    table.next_field_id += 1;
    table.columns.push(column.clone());
    Ok(())
}

/// The column to set, once the type may follow its old one: the same, a wider
/// integer, or a decimal with more digits of the same scale.
pub(crate) fn state(
    catalog: &mut Catalog,
    id: TableId,
    field: FieldId,
    data_type: DataType,
) -> Result<&mut ColumnDef, Error> {
    let at = catalog.expect_column(id, field)?;
    let old = catalog.expect(id)?.columns[at].data_type;
    let integers = [
        DataType::SmallInt,
        DataType::Integer,
        DataType::BigInt,
        DataType::HugeInt,
    ];
    let rank = |data_type| integers.iter().position(|&t| t == data_type);
    let wider = match (old, data_type) {
        (
            DataType::Decimal { precision, scale },
            DataType::Decimal {
                precision: more,
                scale: same,
            },
        ) => more >= precision && same == scale,
        _ => old == data_type || rank(old).is_some_and(|from| rank(data_type) > Some(from)),
    };
    if !wider {
        let message = format!("a {old} column cannot become {data_type}");
        return Err(refuse(ErrorCode::Unsupported, message));
    }
    Ok(&mut catalog.expect(id)?.columns[at])
}
