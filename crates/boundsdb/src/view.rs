//! A query over the rows of a view.

use boundsdb_binder::QueryPlan;
use boundsdb_types::{Error, Value};

use crate::database::View;
use crate::dml::unsupported;

/// The result rows of a query whose source is a view.
pub(crate) fn run(
    _view: &View<'_>,
    _query: &QueryPlan,
    _params: &[Value],
) -> Result<Vec<Vec<Value>>, Error> {
    Err(unsupported("a query over a view"))
}
