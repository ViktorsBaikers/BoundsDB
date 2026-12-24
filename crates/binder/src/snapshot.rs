//! `SHOW SNAPSHOTS`.

use boundsdb_syntax::ast::Expr as Ast;
use boundsdb_types::Error;

use crate::expr::Binder;
use crate::plan::Plan;
use crate::select::window;

pub(crate) fn bind_show(limit: Option<&Ast>, offset: Option<&Ast>) -> Result<Plan, Error> {
    let mut literals = 0;
    let mut binder = Binder::new(None, None, &mut literals);
    binder.parameters = true;
    let limit = limit.map(|source| window(source, &mut binder));
    let limit = limit.transpose()?.map(|(bound, _)| bound);
    let offset = offset.map(|source| window(source, &mut binder));
    let offset = offset.transpose()?.map(|(bound, _)| bound);
    Ok(Plan::ShowSnapshots { limit, offset })
}
