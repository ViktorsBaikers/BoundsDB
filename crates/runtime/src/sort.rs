use std::cmp::Ordering;

use boundsdb_binder::SortKey;
use boundsdb_types::Value;

fn by_key(a: &Value, b: &Value, key: &SortKey) -> Ordering {
    let null = |first: bool| match first {
        true => Ordering::Less,
        false => Ordering::Greater,
    };
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => null(key.nulls_first),
        (false, true) => null(!key.nulls_first),
        (false, false) => {
            let order = a.compare(b).unwrap_or(Ordering::Equal);
            match key.descending {
                true => order.reverse(),
                false => order,
            }
        }
    }
}

/// Orders rows that each stand behind their key values.
pub(crate) fn sort(rows: &mut [(Vec<Value>, Vec<Value>)], order: &[SortKey]) {
    if order.is_empty() {
        return;
    }
    rows.sort_by(|(a, _), (b, _)| {
        let mut orders = a
            .iter()
            .zip(b)
            .zip(order)
            .map(|((a, b), k)| by_key(a, b, k));
        orders.find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
    });
}
