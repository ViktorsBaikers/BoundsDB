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
    let mut order_by = Vec::new();
    if c.eat("order") {
        c.expect("by")?;
        order_by.push(order_item(c)?);
        if c.is(",") {
            more_keys(c, &mut order_by)?;
        }
    }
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

fn more_keys(c: &mut Cursor<'_>, _keys: &mut Vec<OrderItem>) -> Result<(), Error> {
    Err(c.unsupported("ORDER BY with more than one key"))
}

fn nulls(c: &mut Cursor<'_>) -> Result<bool, Error> {
    Err(c.unsupported("NULLS FIRST and NULLS LAST"))
}

fn group_by(c: &mut Cursor<'_>) -> Result<Vec<Expr>, Error> {
    Err(c.unsupported("GROUP BY"))
}

fn limit(c: &mut Cursor<'_>) -> Result<Expr, Error> {
    Err(c.unsupported("LIMIT"))
}

fn offset(c: &mut Cursor<'_>) -> Result<Expr, Error> {
    Err(c.unsupported("OFFSET"))
}

pub(crate) fn explain(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    Err(c.unsupported("EXPLAIN"))
}
