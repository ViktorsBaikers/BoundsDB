use std::cmp::Ordering;

use boundsdb_binder::SortKey;
use boundsdb_types::{Row, Value};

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

/// A row behind its key values, ordered as the result is. Rows with equal keys
/// keep the order in which they were read.
pub(crate) struct Sorted<'p, 'r> {
    pub keys: Vec<Value>,
    pub order: &'p [SortKey],
    pub at: usize,
    /// The memory that the keys hold.
    pub bytes: usize,
    pub row: Row<'r>,
}

impl Ord for Sorted<'_, '_> {
    fn cmp(&self, other: &Self) -> Ordering {
        let mut orders = self
            .keys
            .iter()
            .zip(&other.keys)
            .zip(self.order)
            .map(|((a, b), key)| by_key(a, b, key));
        let found = orders.find(|o| o.is_ne()).unwrap_or(Ordering::Equal);
        found.then_with(|| self.at.cmp(&other.at))
    }
}

impl PartialOrd for Sorted<'_, '_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Sorted<'_, '_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Sorted<'_, '_> {}
