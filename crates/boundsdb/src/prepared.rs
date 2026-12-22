use std::borrow::Cow;

use boundsdb_binder::{Plan, Reference, references};
use boundsdb_catalog::Catalog;
use boundsdb_syntax::Parsed;
use boundsdb_syntax::ast::Statement;
use boundsdb_types::{Error, ErrorCode, Span};

/// What running a statement does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StatementKind {
    /// Returns rows and changes nothing.
    Read,
    /// Changes rows or the catalog.
    Write,
    /// `BEGIN`.
    Begin,
    /// `COMMIT`.
    Commit,
    /// `ROLLBACK`.
    Rollback,
}

impl StatementKind {
    pub(crate) fn of(statement: &Statement) -> StatementKind {
        match statement {
            Statement::Select(_)
            | Statement::Explain(_)
            | Statement::ShowTables
            | Statement::Describe { .. } => StatementKind::Read,
            Statement::CreateTable(_)
            | Statement::DropTable { .. }
            | Statement::RenameTable { .. }
            | Statement::RenameColumn { .. }
            | Statement::DropColumn { .. }
            | Statement::Insert(_) => StatementKind::Write,
            Statement::Begin { .. } => StatementKind::Begin,
            Statement::Commit => StatementKind::Commit,
            Statement::Rollback => StatementKind::Rollback,
        }
    }
}

/// A parsed and bound statement, for the open database that prepared it.
#[derive(Debug, Clone)]
pub struct Prepared {
    /// The open database that prepared it.
    pub(crate) open: u64,
    text: String,
    kind: StatementKind,
    pub(crate) parameters: usize,
    catalog_version: u64,
    /// The transaction whose uncommitted schema the plan depends on.
    scope: Option<u64>,
    plan: Plan,
    /// What the plan resolved, which a rebound plan must resolve again.
    #[allow(dead_code, reason = "rebinding is still refused")]
    references: Vec<Reference>,
}

impl Prepared {
    pub(crate) fn new(
        open: u64,
        text: &str,
        parsed: &Parsed,
        catalog: &Catalog,
        scope: Option<u64>,
        plan: Plan,
    ) -> Prepared {
        Prepared {
            open,
            text: text.to_owned(),
            kind: StatementKind::of(&parsed.statement),
            parameters: parsed.parameters,
            catalog_version: catalog.version(),
            scope,
            references: references(&plan, catalog),
            plan,
        }
    }

    /// What running the statement does.
    pub fn kind(&self) -> StatementKind {
        self.kind
    }

    /// The plan for `catalog`. `scope` names the transaction whose uncommitted
    /// changes the catalog holds.
    pub(crate) fn plan_for(
        &self,
        catalog: &Catalog,
        scope: Option<u64>,
    ) -> Result<Cow<'_, Plan>, Error> {
        let transactional = matches!(
            self.kind,
            StatementKind::Begin | StatementKind::Commit | StatementKind::Rollback
        );
        // Uncommitted schemas reuse the version numbers of committed ones.
        let changed = self.scope != scope || self.catalog_version != catalog.version();
        if !transactional && changed {
            let message = "running a statement after a schema change is not supported yet";
            let mut error = Error::new(ErrorCode::Unsupported, message);
            error.span = Some(Span {
                start: 0,
                end: self.text.len() as u64,
                line: 1,
                column: 1,
            });
            return Err(error);
        }
        Ok(Cow::Borrowed(&self.plan))
    }
}
