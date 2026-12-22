use boundsdb_types::{Error, limits};

use crate::ast::{Expr, Name, OrderItem, Select, SelectItem, Statement};
use crate::cursor::Cursor;
use crate::expr::expression;

fn alias(c: &mut Cursor<'_>) -> Result<Option<Name>, Error> {
    if c.eat("as") || c.at_name() {
        return c.name().map(Some);
    }
    Ok(None)
}

fn items(c: &mut Cursor<'_>) -> Result<Vec<SelectItem>, Error> {
    let mut items = Vec::new();
    loop {
        if items.len() == limits::MAX_SELECT_ITEMS {
            return Err(c.limit("MAX_SELECT_ITEMS", limits::MAX_SELECT_ITEMS));
        }
        let span = c.span();
        items.push(if c.eat("*") {
            SelectItem::Wildcard(span)
        } else {
            let expr = expression(c)?;
            SelectItem::Expr {
                expr,
                alias: alias(c)?,
            }
        });
        if !c.eat(",") {
            return Ok(items);
        }
    }
}

pub(crate) fn select(c: &mut Cursor<'_>) -> Result<Select, Error> {
    c.expect("select")?;
    if c.is("distinct") {
        return Err(c.unsupported("DISTINCT"));
    }
    c.eat("all");
    let items = items(c)?;
    if c.at_end() || c.is(";") {
        return Err(c.unsupported("a SELECT without FROM"));
    }
    c.expect("from")?;
    if c.is("(") {
        return Err(c.unsupported("a derived table"));
    }
    let from = c.name()?;
    if c.is(".") {
        return Err(c.unsupported("a qualified table name"));
    }
    let table_alias = alias(c)?;
    let joins = [
        ",", "join", "inner", "left", "right", "full", "cross", "natural",
    ];
    if joins.iter().any(|word| c.is(word)) {
        return Err(c.unsupported("a join"));
    }
    let filter = match c.eat("where") {
        true => Some(expression(c)?),
        false => None,
    };
    let group_by = match c.is("group") {
        true => group_by(c)?,
        false => Vec::new(),
    };
    if c.is("having") {
        return Err(c.unsupported("HAVING"));
    }
    let order_by = match c.eat("order") {
        true => {
            c.expect("by")?;
            keys(c, order_item)?
        }
        false => Vec::new(),
    };
    let limit = match c.is("limit") {
        true => Some(limit(c)?),
        false => None,
    };
    let offset = match c.is("offset") {
        true => Some(offset(c)?),
        false => None,
    };
    let more = ["union", "intersect", "except", "window", "for", "fetch"];
    if more.iter().any(|word| c.is(word)) {
        return Err(c.unsupported("this clause"));
    }
    Ok(Select {
        items,
        from,
        alias: table_alias,
        filter,
        group_by,
        order_by,
        limit,
        offset,
    })
}

fn order_item(c: &mut Cursor<'_>) -> Result<OrderItem, Error> {
    let expr = expression(c)?;
    let descending = c.eat("desc");
    if !descending {
        c.eat("asc");
    }
    let nulls_first = match c.is("nulls") {
        true => Some(nulls(c)?),
        false => None,
    };
    Ok(OrderItem {
        expr,
        descending,
        nulls_first,
    })
}

/// The keys of `ORDER BY` or `GROUP BY`, at most `MAX_SELECT_ITEMS`.
fn keys<T>(
    c: &mut Cursor<'_>,
    key: fn(&mut Cursor<'_>) -> Result<T, Error>,
) -> Result<Vec<T>, Error> {
    let mut keys = Vec::new();
    loop {
        if keys.len() == limits::MAX_SELECT_ITEMS {
            return Err(c.limit("MAX_SELECT_ITEMS", limits::MAX_SELECT_ITEMS));
        }
        keys.push(key(c)?);
        if !c.eat(",") {
            return Ok(keys);
        }
    }
}

fn nulls(c: &mut Cursor<'_>) -> Result<bool, Error> {
    c.expect("nulls")?;
    if c.eat("first") {
        return Ok(true);
    }
    c.expect("last")?;
    Ok(false)
}

fn group_by(c: &mut Cursor<'_>) -> Result<Vec<Expr>, Error> {
    c.expect("group")?;
    c.expect("by")?;
    keys(c, expression)
}

fn limit(c: &mut Cursor<'_>) -> Result<Expr, Error> {
    c.expect("limit")?;
    expression(c)
}

fn offset(c: &mut Cursor<'_>) -> Result<Expr, Error> {
    c.expect("offset")?;
    expression(c)
}

pub(crate) fn explain(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.expect("explain")?;
    if !c.is("select") {
        return Err(c.unsupported("EXPLAIN of anything but a SELECT"));
    }
    Ok(Statement::Explain(Box::new(select(c)?)))
}
