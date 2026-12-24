//! Name and type resolution, the plan and comparison binding.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod access;
mod compare;
mod ddl;
mod evolve;
mod expr;
mod index;
mod insert;
pub mod plan;
mod select;
mod snapshot;
mod update;
mod view;

use boundsdb_catalog::Catalog;
use boundsdb_syntax::Parsed;
use boundsdb_syntax::ast::Statement;
use boundsdb_types::{Error, ErrorCode, Span};
pub use compare::{ComparisonPlan, bind_comparison};
pub use plan::{
    Aggregate, ConflictPlan, EXCLUDED, InsertPlan, Plan, QueryPlan, Reference, SortKey, UpdatePlan,
    explain, references,
};

fn at(code: ErrorCode, message: impl Into<String>, span: Span) -> Error {
    let mut error = Error::new(code, message);
    error.span = Some(span);
    error
}

fn unsupported(what: &str, span: Span) -> Error {
    at(
        ErrorCode::Unsupported,
        format!("{what} is not supported"),
        span,
    )
}

/// Resolves a statement against the catalog that it will run on.
pub fn bind(parsed: &Parsed, catalog: &Catalog) -> Result<Plan, Error> {
    Ok(match &parsed.statement {
        Statement::CreateTable(create) => Plan::Change(ddl::create_table(create, catalog)?),
        Statement::DropTable { table } => Plan::Change(ddl::drop_table(table, catalog)?),
        Statement::RenameTable { table, to } => {
            Plan::Change(ddl::rename_table(table, to, catalog)?)
        }
        Statement::RenameColumn { table, column, to } => {
            Plan::Change(ddl::rename_column(table, column, to, catalog)?)
        }
        Statement::DropColumn { table, column } => {
            Plan::Change(ddl::drop_column(table, column, catalog)?)
        }
        Statement::ShowTables => Plan::ShowTables,
        Statement::Describe { table } => ddl::describe(table, catalog)?,
        Statement::Explain(query) => Plan::Explain(Box::new(select::bind_select(query, catalog)?)),
        Statement::Select(query) => Plan::Query(Box::new(select::bind_select(query, catalog)?)),
        Statement::Insert(statement) => Plan::Insert(insert::bind_insert(statement, catalog)?),
        Statement::Update(statement) => Plan::Update(update::bind_update(statement, catalog)?),
        Statement::Delete(statement) => {
            Plan::Delete(Box::new(update::bind_delete(statement, catalog)?))
        }
        Statement::AddColumn { table, column } => {
            Plan::Change(evolve::add_column(table, column, catalog)?)
        }
        Statement::AlterColumn {
            table,
            column,
            action,
        } => Plan::Change(evolve::alter_column(table, column, action, catalog)?),
        Statement::CreateIndex {
            unique,
            name,
            table,
            columns,
        } => Plan::Change(index::create_index(*unique, name, table, columns, catalog)?),
        Statement::DropIndex { name } => Plan::Change(index::drop_index(name, catalog)?),
        Statement::CreateView { name, query, text } => {
            Plan::Change(view::create_view(name, query, text, catalog)?)
        }
        Statement::DropView { name } => Plan::Change(view::drop_view(name, catalog)?),
        Statement::ShowSnapshots { limit, offset } => {
            snapshot::bind_show(limit.as_ref(), offset.as_ref())?
        }
        Statement::Begin { id } => Plan::Begin(*id),
        Statement::BeginAt { revision } => Plan::BeginAt(*revision),
        Statement::Commit => Plan::Commit,
        Statement::Rollback => Plan::Rollback,
    })
}

#[cfg(test)]
mod tests {
    use boundsdb_catalog::Change;
    use boundsdb_syntax::{ast, parse_statement};
    use boundsdb_types::TableId;
    use boundsdb_types::limits::{MAX_STATEMENT_BYTES, MAX_TABLES};

    use super::*;
    use crate::expr::Binder;

    /// `CASE` with an operand of `length` bytes, which every arm copies.
    fn case(length: usize, arms: usize, then: &str, last: &str) -> String {
        let operand = "x".repeat(length);
        let rest = format!(" WHEN '' THEN {then}").repeat(arms - 1);
        format!("CASE '{operand}'{rest} WHEN '{last}' THEN {then} END")
    }

    fn run(sql: &str, catalog: &Catalog) -> Result<Plan, Error> {
        bind(&parse_statement(sql).unwrap(), catalog)
    }

    fn refused<T: std::fmt::Debug>(result: Result<T, Error>) {
        let error = result.unwrap_err();
        assert_eq!(
            (error.code, error.detail("limit")),
            (ErrorCode::LimitExceeded, Some("MAX_STATEMENT_BYTES")),
            "{error}"
        );
    }

    /// The catalog finds this limit; its refusal is placed at the table name.
    #[test]
    fn a_table_past_the_limit_is_refused_at_its_name() {
        let mut catalog = Catalog::default();
        for number in 0..MAX_TABLES {
            let sql = format!("CREATE TABLE t{number} (a BIGINT)");
            let Plan::Change(create) = run(&sql, &Catalog::default()).unwrap() else {
                panic!("{sql}");
            };
            let Change::CreateTable {
                mut table,
                next_row_id,
            } = create
            else {
                panic!("{sql}");
            };
            table.id = TableId(catalog.next_object_id());
            let create = Change::CreateTable { table, next_row_id };
            catalog.apply(&create).unwrap();
        }
        let error = run("CREATE TABLE u (a BIGINT)", &catalog).unwrap_err();
        let span = error.span.unwrap();
        assert_eq!(
            (error.detail("limit"), span.start, span.end),
            (Some("MAX_TABLES"), 13, 14)
        );
    }

    #[test]
    fn literal_bytes_are_bounded_before_copies() {
        let mut catalog = Catalog::default();
        let create = run("CREATE TABLE t (a BIGINT)", &catalog).unwrap();
        let Plan::Change(create) = create else {
            panic!("{create:?}");
        };
        catalog.apply(&create).unwrap();
        let catalog = &catalog;
        assert_eq!(2048 * 512, MAX_STATEMENT_BYTES);

        let select = |expr: String| run(&format!("SELECT {expr} FROM t"), catalog);
        select(case(2048, 512, "1", "")).unwrap();
        refused(select(case(2048, 512, "1", "y")));

        // Refused at the copy of the second arm, which names the copied operand,
        // before the others are made: the two copies are all that was counted.
        let big = case(1_000_000, 1020, "1", "");
        let sql = format!("SELECT {big} FROM t");
        let span = run(&sql, catalog).unwrap_err().span.unwrap();
        let operand = "SELECT CASE ".len() as u64;
        assert_eq!((span.start, span.end), (operand, operand + 1_000_002));
        let Statement::Select(query) = parse_statement(&sql).unwrap().statement else {
            panic!("a SELECT");
        };
        let ast::SelectItem::Expr { expr: source, .. } = &query.items[0] else {
            panic!("{:?}", query.from);
        };
        let mut literals = 0;
        let mut binder = Binder::new(catalog.find("t").map(|t| &**t), Some("t"), &mut literals);
        refused(binder.expression(source, None));
        assert_eq!(literals, 2_000_000);
        refused(select(big.clone()));
        refused(run(&format!("INSERT INTO t VALUES ({big})"), catalog));
        let check = format!("CREATE TABLE u (a BIGINT CHECK ({big} = 1))");
        refused(run(&check, catalog));

        let half = case(2048, 256, "1", "");
        select(format!("{half}, {half}")).unwrap();
        refused(select(format!("{half}, {}", case(2048, 256, "1", "y"))));
        let filtered = |last| {
            let filter = case(2048, 256, "1", last);
            run(&format!("SELECT {half} FROM t WHERE {filter} = 1"), catalog)
        };
        filtered("").unwrap();
        refused(filtered("y"));

        // A sort key copies the output that it names.
        let ordered = |length| {
            let key = case(length, 512, "1", "");
            run(&format!("SELECT {key} AS k FROM t ORDER BY k"), catalog)
        };
        ordered(1024).unwrap();
        refused(ordered(1025));

        let compare = |filter| bind_comparison(catalog, "t", &half, &half, Some(filter));
        // A filter is applied or refused as such, never dropped.
        match compare("'' = ''") {
            Ok(plan) => assert!(plan.query.filter.is_some()),
            Err(error) => assert_eq!(error.code, ErrorCode::Unsupported, "{error}"),
        }
        refused(compare("'y' = ''"));

        // The total is one for the whole statement: each value or CHECK alone fits.
        let over = case(2048, 256, "1", "y");
        let insert = |values: &str| run(&format!("INSERT INTO t VALUES {values}"), catalog);
        insert(&format!("({over})")).unwrap();
        refused(insert(&format!("({over}), ({over})")));
        let check = format!("CHECK ({over} = 1)");
        let create = |checks: &str| run(&format!("CREATE TABLE u (a BIGINT {checks})"), catalog);
        create(&check).unwrap();
        refused(create(&format!("{check} {check}")));

        // The stored arms have no spare capacity.
        let Ok(Plan::Query(plan)) = select(case(1, 5, "1", "")) else {
            panic!("the CASE binds");
        };
        let boundsdb_types::ExprKind::Case { arms, .. } = &plan.outputs[0].kind else {
            panic!("{:?}", plan.outputs[0]);
        };
        assert_eq!((arms.len(), arms.capacity()), (5, 5));

        // BYTES count as TEXT does.
        let bytes = |last: &str| {
            let operand = "00".repeat(2048);
            let arms = " WHEN X'' THEN 1".repeat(511);
            select(format!("CASE X'{operand}'{arms} WHEN X'{last}' THEN 1 END"))
        };
        bytes("").unwrap();
        refused(bytes("00"));
    }
}
