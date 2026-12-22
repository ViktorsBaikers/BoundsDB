use boundsdb_catalog::{Catalog, Change};
use boundsdb_types::{
    AggregateFunction, Column, DataType, Error, ErrorCode, Expr, ExprKind, FieldId, Span, TableId,
    TransactionId, Value,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// `CREATE TABLE`, `ALTER TABLE` and `DROP TABLE`.
    Change(Change),
    ShowTables,
    Describe(TableId),
    Explain(Box<QueryPlan>),
    Query(Box<QueryPlan>),
    Insert(InsertPlan),
    Begin(Option<TransactionId>),
    Commit,
    Rollback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Aggregate {
    pub function: AggregateFunction,
    /// `None` for `COUNT(*)`.
    pub argument: Option<Expr>,
    pub data_type: DataType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortKey {
    pub expr: Expr,
    pub descending: bool,
    pub nulls_first: bool,
}

/// A query over one table. With `aggregates`, the outputs are read from a row
/// whose field `n` is aggregate `n`, counted from one; otherwise from the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryPlan {
    pub table: TableId,
    pub columns: Vec<Column>,
    pub filter: Option<Expr>,
    pub aggregates: Vec<Aggregate>,
    /// One for each column.
    pub outputs: Vec<Expr>,
    pub order: Vec<SortKey>,
}

/// The type of `SUM` over `argument`.
pub(crate) fn sum_type(argument: DataType) -> Option<DataType> {
    if argument.is_integer() {
        return Some(DataType::HugeInt);
    }
    argument.is_numeric().then(|| DataType::Decimal {
        precision: 38,
        scale: argument.scale(),
    })
}

impl QueryPlan {
    /// One row of sums, one for each named numeric term, over the rows that
    /// pass `filter`.
    pub fn totals(
        table: TableId,
        filter: Option<Expr>,
        terms: Vec<(String, Expr)>,
    ) -> Result<QueryPlan, Error> {
        let mut plan = QueryPlan {
            table,
            columns: Vec::new(),
            filter,
            aggregates: Vec::new(),
            outputs: Vec::new(),
            order: Vec::new(),
        };
        for (field, (name, term)) in (1..).zip(terms) {
            let data_type = sum_type(term.data_type).ok_or_else(|| {
                let message = format!("SUM needs a number, not {}", term.data_type);
                Error::new(ErrorCode::TypeMismatch, message)
            })?;
            plan.columns.push(Column { name, data_type });
            plan.outputs
                .push(Expr::new(data_type, ExprKind::Field(FieldId(field))));
            plan.aggregates.push(Aggregate {
                function: AggregateFunction::Sum,
                argument: Some(term),
                data_type,
            });
        }
        Ok(plan)
    }

    /// The expressions that read the table.
    fn inputs(&self) -> Vec<&Expr> {
        let mut inputs: Vec<&Expr> = self.filter.iter().collect();
        if self.aggregates.is_empty() {
            inputs.extend(&self.outputs);
            inputs.extend(self.order.iter().map(|key| &key.expr));
        } else {
            inputs.extend(self.aggregates.iter().filter_map(|a| a.argument.as_ref()));
        }
        inputs
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsertPlan {
    pub table: TableId,
    /// The column that each value of a row goes to.
    pub targets: Vec<FieldId>,
    pub rows: Vec<Vec<Expr>>,
    /// Where each row stands in the statement.
    pub spans: Vec<Span>,
}

/// An object that a plan reads or writes: a table, or one of its columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    pub table: TableId,
    /// The field, its type and whether it is nullable.
    pub field: Option<(FieldId, DataType, bool)>,
}

/// Every table and column the plan resolved, in resolution order.
pub fn references(plan: &Plan, catalog: &Catalog) -> Vec<Reference> {
    let mut fields = Vec::new();
    let table = match plan {
        Plan::Query(query) | Plan::Explain(query) => {
            for input in query.inputs() {
                input.visit(&mut |node| {
                    if let ExprKind::Field(field) = node.kind {
                        fields.push(field);
                    }
                });
            }
            query.table
        }
        Plan::Insert(insert) => {
            fields.clone_from(&insert.targets);
            insert.table
        }
        Plan::Describe(table) => *table,
        Plan::Change(Change::CreateTable { .. })
        | Plan::ShowTables
        | Plan::Begin(_)
        | Plan::Commit
        | Plan::Rollback => return Vec::new(),
        Plan::Change(
            Change::DropTable(table)
            | Change::RenameTable(table, _)
            | Change::RenameColumn(table, ..)
            | Change::DropColumn(table, _),
        ) => *table,
    };
    if let Plan::Change(Change::RenameColumn(_, field, _) | Change::DropColumn(_, field)) = plan {
        fields.push(*field);
    }
    let columns = fields.into_iter().filter_map(|field| {
        let column = catalog.table(table)?.column_by_id(field)?;
        Some(Reference {
            table,
            field: Some((field, column.data_type, column.nullable)),
        })
    });
    std::iter::once(Reference { table, field: None })
        .chain(columns)
        .collect()
}

/// The `step, operator, detail` rows of `EXPLAIN`.
pub fn explain(
    _plan: &QueryPlan,
    _catalog: &Catalog,
) -> Result<(Vec<Column>, Vec<Vec<Value>>), Error> {
    Err(Error::new(
        ErrorCode::Unsupported,
        "EXPLAIN is not supported",
    ))
}
