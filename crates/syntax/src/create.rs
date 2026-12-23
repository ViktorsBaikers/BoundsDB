use boundsdb_types::value::MAX_DECIMAL_DIGITS;
use boundsdb_types::{DataType, Error, limits};

use crate::alter::name;
use crate::ast::{ColumnDef, CreateTable, KeyDef, Name};
use crate::cursor::Cursor;
use crate::expr::expression;
use crate::lexer::TokenKind;

fn digits(c: &mut Cursor<'_>) -> Result<u8, Error> {
    if *c.kind() != TokenKind::Integer {
        return Err(c.syntax("expected a number"));
    }
    let value = c.raw().parse().ok().filter(|&n| n <= MAX_DECIMAL_DIGITS);
    let value = value.ok_or_else(|| c.unsupported("more than 38 digits"))?;
    c.advance();
    Ok(value)
}

pub(crate) fn data_type(c: &mut Cursor<'_>) -> Result<DataType, Error> {
    if *c.kind() != TokenKind::Word {
        return Err(c.syntax("expected a type"));
    }
    let plain = [
        DataType::Boolean,
        DataType::SmallInt,
        DataType::Integer,
        DataType::BigInt,
        DataType::HugeInt,
        DataType::Text,
        DataType::Bytes,
        DataType::Date,
        DataType::Timestamp,
    ];
    if let Some(found) = plain.into_iter().find(|t| c.is(&t.to_string())) {
        c.advance();
        if c.is("with") || c.is("without") {
            return Err(c.unsupported("a time zone clause"));
        }
        if found == DataType::Timestamp && c.is("(") {
            return Err(c.unsupported("a TIMESTAMP precision"));
        }
        return Ok(found);
    }
    // Text that gives a column no type goes on with one of these.
    let clauses = [
        "null",
        "unique",
        "check",
        "default",
        "references",
        "constraint",
        "collate",
    ];
    let clause = clauses.iter().any(|word| c.is(word))
        || c.is("not") && c.next_is("null")
        || c.is("primary") && c.next_is("key")
        || c.is("as") && c.next_is("(");
    if c.at_reserved() && !clause {
        return Err(c.syntax("expected a type"));
    }
    if !c.is("decimal") {
        return Err(c.unsupported("this type"));
    }
    c.advance();
    if !c.eat("(") {
        return Err(c.unsupported("DECIMAL without a precision"));
    }
    let span = c.span();
    let precision = digits(c)?;
    let scale = match c.eat(",") {
        true => digits(c)?,
        false => 0,
    };
    c.expect(")")?;
    if precision == 0 || scale > precision {
        let mut error = c.unsupported("this precision and scale");
        error.span = Some(span);
        return Err(error);
    }
    Ok(DataType::Decimal { precision, scale })
}

fn key_columns(c: &mut Cursor<'_>) -> Result<Vec<Name>, Error> {
    c.expect("(")?;
    let mut columns = Vec::new();
    loop {
        if columns.len() == limits::MAX_KEY_COLUMNS {
            return Err(c.limit("MAX_KEY_COLUMNS", limits::MAX_KEY_COLUMNS));
        }
        columns.push(name(c)?);
        if !c.eat(",") {
            c.expect(")")?;
            return Ok(columns);
        }
    }
}

fn add_key(
    c: &Cursor<'_>,
    table: &mut CreateTable,
    primary: bool,
    columns: Vec<Name>,
) -> Result<(), Error> {
    if table.keys.len() == limits::MAX_KEYS {
        return Err(c.limit("MAX_KEYS", limits::MAX_KEYS));
    }
    table.keys.push(KeyDef { primary, columns });
    Ok(())
}

fn add_check(c: &mut Cursor<'_>, table: &mut CreateTable) -> Result<(), Error> {
    if table.checks.len() == limits::MAX_CHECKS {
        return Err(c.limit("MAX_CHECKS", limits::MAX_CHECKS));
    }
    c.expect("check")?;
    c.expect("(")?;
    table.checks.push(expression(c)?);
    c.expect(")")
}

/// `UNIQUE NULLS [NOT] DISTINCT` of PostgreSQL.
fn refuse_nulls(c: &Cursor<'_>) -> Result<(), Error> {
    if c.is("nulls") && (c.next_is("not") || c.next_is("distinct")) {
        return Err(c.unsupported("a NULLS clause"));
    }
    Ok(())
}

/// `NOT DEFERRABLE`, `NOT ENFORCED` and `NOT VALID` after a constraint.
fn refuse_mode(c: &mut Cursor<'_>) -> Result<(), Error> {
    let modes = ["deferrable", "enforced", "valid"];
    if c.is("not") && modes.iter().any(|word| c.next_is(word)) {
        c.advance();
        return Err(c.unsupported("this constraint mode"));
    }
    Ok(())
}

fn element(c: &mut Cursor<'_>, table: &mut CreateTable) -> Result<(), Error> {
    if c.is("like") && c.name_at(1) {
        return Err(c.unsupported("LIKE"));
    }
    if c.is("constraint") {
        return Err(c.unsupported("a constraint name"));
    }
    if c.is("foreign") {
        return Err(c.unsupported("a foreign key"));
    }
    if c.is("check") {
        return add_check(c, table);
    }
    // A column of these names has a type after it, never a list.
    if (c.is("index") || c.is("key")) && c.next_is("(") {
        return Err(c.unsupported("a secondary index"));
    }
    if c.is("unique") || (c.is("primary") && c.next_is("key")) {
        let primary = c.eat("primary");
        c.advance();
        refuse_nulls(c)?;
        let columns = key_columns(c)?;
        return add_key(c, table, primary, columns);
    }
    if table.columns.len() == limits::MAX_COLUMNS {
        return Err(c.limit("MAX_COLUMNS", limits::MAX_COLUMNS));
    }
    let column = name(c)?;
    let data_type = data_type(c)?;
    let mut nullability = None;
    loop {
        refuse_mode(c)?;
        if c.is("not") || c.is("null") {
            if nullability.is_some() {
                return Err(c.syntax("nullability is stated twice"));
            }
            let not_null = c.eat("not");
            c.expect("null")?;
            nullability = Some(not_null);
        } else if c.eat("primary") {
            c.expect("key")?;
            add_key(c, table, true, vec![column.clone()])?;
        } else if c.eat("unique") {
            refuse_nulls(c)?;
            add_key(c, table, false, vec![column.clone()])?;
        } else if c.is("check") {
            add_check(c, table)?;
        } else if [
            "default",
            "references",
            "constraint",
            "collate",
            "generated",
        ]
        .iter()
        .any(|word| c.is(word))
        {
            return Err(c.unsupported("this column clause"));
        } else {
            break;
        }
    }
    table.columns.push(ColumnDef {
        name: column,
        data_type,
        not_null: nullability == Some(true),
    });
    Ok(())
}

pub(crate) fn create_table(c: &mut Cursor<'_>) -> Result<CreateTable, Error> {
    c.expect("create")?;
    if !c.eat("table") {
        if c.doubled() {
            return Err(c.syntax("expected TABLE"));
        }
        return Err(c.unsupported("this CREATE form"));
    }
    if c.is("if") && c.next_is("not") {
        return Err(c.unsupported("IF NOT EXISTS"));
    }
    let mut table = CreateTable {
        name: name(c)?,
        columns: Vec::new(),
        keys: Vec::new(),
        checks: Vec::new(),
    };
    let queries = ["select", "values", "with", "table", "("];
    if c.is("as") && queries.iter().any(|word| c.next_is(word)) {
        return Err(c.unsupported("CREATE TABLE AS"));
    }
    c.expect("(")?;
    loop {
        element(c, &mut table)?;
        refuse_mode(c)?;
        if !c.eat(",") {
            c.expect(")")?;
            return Ok(table);
        }
    }
}
