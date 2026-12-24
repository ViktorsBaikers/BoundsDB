use std::borrow::Cow;

use boundsdb_binder::{Plan, Reference, bind, references};
use boundsdb_catalog::{Catalog, Origin};
use boundsdb_syntax::ast::Statement;
use boundsdb_syntax::{Parsed, parse_statement};
use boundsdb_types::{Error, ErrorCode, Revision, Span};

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
            | Statement::Describe { .. }
            | Statement::ShowSnapshots { .. } => StatementKind::Read,
            Statement::CreateTable(_)
            | Statement::DropTable { .. }
            | Statement::RenameTable { .. }
            | Statement::RenameColumn { .. }
            | Statement::DropColumn { .. }
            | Statement::AddColumn { .. }
            | Statement::AlterColumn { .. }
            | Statement::CreateIndex { .. }
            | Statement::DropIndex { .. }
            | Statement::CreateView { .. }
            | Statement::DropView { .. }
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Insert(_) => StatementKind::Write,
            Statement::Begin { .. } | Statement::BeginAt { .. } => StatementKind::Begin,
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
    references: Vec<Reference>,
    /// Which `CREATE TABLE` made the referenced table.
    origin: Option<Origin>,
}

/// The table that all references of one plan belong to.
fn origin(references: &[Reference], catalog: &Catalog) -> Option<Origin> {
    let first = references.first()?;
    catalog.origin(first.table).cloned()
}

fn schema_changed(span: Span, why: &str) -> Error {
    let message = format!("the schema changed since the statement was prepared: {why}");
    let mut error = Error::new(ErrorCode::SchemaChanged, message);
    error.span = Some(span);
    error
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
        let references = references(&plan, catalog);
        Prepared {
            open,
            text: text.to_owned(),
            kind: StatementKind::of(&parsed.statement),
            parameters: parsed.parameters,
            catalog_version: catalog.version(),
            scope,
            origin: origin(&references, catalog),
            references,
            plan,
        }
    }

    /// What running the statement does.
    pub fn kind(&self) -> StatementKind {
        self.kind
    }

    /// The revision that a `BEGIN AS OF SNAPSHOT` reads.
    pub fn snapshot(&self) -> Option<Revision> {
        match self.plan {
            Plan::BeginAt(revision) => Some(revision),
            _ => None,
        }
    }

    /// The plan for `catalog`. `scope` names the transaction whose uncommitted
    /// changes the catalog holds. After a schema change the text is bound again,
    /// and every name must still mean what it meant.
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
        let unchanged = self.scope == scope && self.catalog_version == catalog.version();
        if transactional || unchanged {
            return Ok(Cow::Borrowed(&self.plan));
        }
        let parsed = parse_statement(&self.text)?;
        // IDs that a rolled back transaction staged are issued again.
        if self.scope.is_some() && self.scope != scope {
            let why = "it depends on the uncommitted changes of another transaction";
            return Err(schema_changed(parsed.span, why));
        }
        let plan = bind(&parsed, catalog).map_err(|cause| {
            let mut error = schema_changed(cause.span.unwrap_or(parsed.span), &cause.message);
            error.details = cause.details;
            error
        })?;
        let references = references(&plan, catalog);
        if references != self.references || origin(&references, catalog) != self.origin {
            let why = "a name no longer means the same table or column";
            return Err(schema_changed(parsed.span, why));
        }
        Ok(Cow::Owned(plan))
    }
}
