use boundsdb_types::{Error, limits};

use crate::ast::{Expr, Name, OrderItem, Select, SelectItem, Statement};
use crate::cursor::Cursor;
use crate::expr::expression;
use crate::lexer::TokenKind;

/// Whether a join of a later position stands here whose first word could be an
/// alias.
fn at_named_join(c: &Cursor<'_>) -> bool {
    (c.is("semi") || c.is("anti")) && c.next_is("join") || c.follows(&["many", "to", "one", "join"])
}

/// Whether a form of a later position stands where an alias could: the words
/// are an alias only when what follows does not make them that form.
fn at_later_form(c: &Cursor<'_>) -> bool {
    c.follows(&["as", "of", "snapshot"])
        || at_named_join(c)
        || match c.is("window") || c.is("fetch") {
            true => {
                c.is("window") && c.name_at(1) && c.ahead_is(2, "as")
                    || c.is("fetch") && (c.next_is("first") || c.next_is("next"))
            }
            // No alias has a value after it: `i COLLATE "C"`.
            false => c.at_later_word() && c.value_at(1),
        }
}

/// Whether the parentheses that open here close and no operator follows them,
/// so that they can be arguments or column aliases of the table before.
fn group_ends_a_table(c: &Cursor<'_>) -> bool {
    let mut open = 0_usize;
    for ahead in 0.. {
        if matches!(c.kind_at(ahead), TokenKind::End) {
            break;
        }
        if c.ahead_is(ahead, "(") {
            open += 1;
        } else if c.ahead_is(ahead, ")") {
            open -= 1;
            if open == 0 {
                let after = ahead + 1;
                return !c.ahead_is(after, "and") && !c.ahead_is(after, "or");
            }
        }
    }
    false
}

fn alias(c: &mut Cursor<'_>) -> Result<Option<Name>, Error> {
    if !at_later_form(c) && (c.eat("as") || c.at_name()) {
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
    if c.is("into") && c.value_at(1) {
        return Err(c.unsupported("SELECT INTO"));
    }
    // What may follow a select list that has no `FROM`.
    let clauses = [
        "where",
        "group",
        "having",
        "window",
        "order",
        "limit",
        "offset",
        "fetch",
        "for",
        "union",
        "intersect",
        "except",
    ];
    if c.at_end()
        || c.is(";")
        || c.follows(&["as", "of", "snapshot"])
        || clauses.iter().any(|word| c.is(word))
    {
        return Err(c.unsupported("a SELECT without FROM"));
    }
    c.expect("from")?;
    if c.is("(") || c.follows(&["lateral", "("]) {
        return Err(c.unsupported("a derived table"));
    }
    // PostgreSQL reads `ONLY name` as the table `name`, not as `only` under an alias.
    if c.is("only") && c.name_at(1) {
        return Err(c.unsupported("FROM ONLY"));
    }
    let from = c.name()?;
    if c.is(".") {
        return Err(c.unsupported("a qualified table name"));
    }
    let table_alias = alias(c)?;
    if c.is("(") && group_ends_a_table(c) {
        return Err(c.unsupported("a table function or a list of column aliases"));
    }
    let joins = [
        ",", "join", "inner", "left", "right", "full", "cross", "natural",
    ];
    if joins.iter().any(|word| c.is(word)) || at_named_join(c) {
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
    if limit.is_none() && c.is("limit") {
        // PostgreSQL takes it after `OFFSET`; it is read, then refused.
        let refusal = c.unsupported("LIMIT after OFFSET");
        self::limit(c)?;
        return Err(refusal);
    }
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
    if c.is("all") || c.is("distinct") || c.follows(&["(", ")"]) {
        return Err(c.unsupported("this GROUP BY form"));
    }
    keys(c, expression)
}

fn limit(c: &mut Cursor<'_>) -> Result<Expr, Error> {
    c.expect("limit")?;
    if c.is("all") {
        return Err(c.unsupported("LIMIT ALL"));
    }
    expression(c)
}

fn offset(c: &mut Cursor<'_>) -> Result<Expr, Error> {
    c.expect("offset")?;
    expression(c)
}

pub(crate) fn explain(c: &mut Cursor<'_>) -> Result<Statement, Error> {
    c.expect("explain")?;
    if c.doubled() {
        return Err(c.syntax("expected SELECT"));
    }
    if !c.is("select") {
        return Err(c.unsupported("EXPLAIN of anything but a SELECT"));
    }
    Ok(Statement::Explain(Box::new(select(c)?)))
}
