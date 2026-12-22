use boundsdb_catalog::{Catalog, Change};
use boundsdb_types::{
    AggregateFunction, Column, DataType, Error, ErrorCode, Expr, ExprKind, FieldId, Span, TableId,
    TransactionId, Value, limit_exceeded, limits,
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

/// A query over one table. With `group_by` or `aggregates`, the outputs and
/// sort keys are read from a row of one group: field `n`, counted from one, is
/// the grouping key `n`, and the aggregates follow the keys. Otherwise they are
/// read from the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryPlan {
    pub table: TableId,
    pub columns: Vec<Column>,
    pub filter: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub aggregates: Vec<Aggregate>,
    /// One for each column.
    pub outputs: Vec<Expr>,
    pub order: Vec<SortKey>,
    /// A count or a parameter, as `offset` is.
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
    pub spans: Spans,
}

/// Where each expression of the statement stands, for the errors of a run. A
/// comparison has no statement, so all are absent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Spans {
    pub filter: Option<Span>,
    pub group_by: Vec<Span>,
    pub aggregates: Vec<Span>,
    pub outputs: Vec<Span>,
    pub order: Vec<Span>,
    pub limit: Option<Span>,
    pub offset: Option<Span>,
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
    /// A plan that selects nothing from `table`.
    pub(crate) fn new(table: TableId) -> QueryPlan {
        QueryPlan {
            table,
            columns: Vec::new(),
            filter: None,
            group_by: Vec::new(),
            aggregates: Vec::new(),
            outputs: Vec::new(),
            order: Vec::new(),
            limit: None,
            offset: None,
            spans: Spans::default(),
        }
    }

    /// Whether rows are gathered into groups before the outputs are read.
    pub fn grouped(&self) -> bool {
        !self.group_by.is_empty() || !self.aggregates.is_empty()
    }

    /// One row of sums, one for each named numeric term, over the rows that
    /// pass `filter`.
    pub fn totals(
        table: TableId,
        filter: Option<Expr>,
        terms: Vec<(String, Expr)>,
    ) -> Result<QueryPlan, Error> {
        let mut plan = QueryPlan {
            filter,
            ..QueryPlan::new(table)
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
        if self.grouped() {
            inputs.extend(&self.group_by);
            inputs.extend(self.aggregates.iter().filter_map(|a| a.argument.as_ref()));
        } else {
            inputs.extend(&self.outputs);
            inputs.extend(self.order.iter().map(|key| &key.expr));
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

/// The `step, operator, detail` rows of `EXPLAIN`, in the order of the run. A
/// grouping key or aggregate is named `#n` in the steps after its own.
pub fn explain(
    plan: &QueryPlan,
    catalog: &Catalog,
) -> Result<(Vec<Column>, Vec<Vec<Value>>), Error> {
    let table = catalog.table(plan.table);
    let table = table.ok_or_else(|| Error::new(ErrorCode::UnknownTable, "the table is gone"))?;
    let stored = |field| match table.column_by_id(field) {
        Some(column) => column.name.clone(),
        None => format!("field {field}"),
    };
    let grouped = |field: FieldId| format!("#{}", field.0);
    let read: &dyn Fn(FieldId) -> String = if plan.grouped() { &grouped } else { &stored };
    let mut steps = Steps::default();
    steps.add("scan", table.name.clone())?;
    if let Some(filter) = &plan.filter {
        let mut detail = String::new();
        filter.render(&mut detail, &stored);
        steps.add("filter", detail)?;
    }
    if plan.grouped() {
        let mut detail = String::new();
        let mut number = 0..;
        for (key, n) in plan.group_by.iter().zip(number.by_ref().skip(1)) {
            detail.push_str(if n == 1 { "GROUP BY " } else { ", " });
            detail.push_str(&format!("#{n} = "));
            key.render(&mut detail, &stored);
            steps.bounded(&detail)?;
        }
        for (at, aggregate) in plan.aggregates.iter().enumerate() {
            let n = plan.group_by.len() + at + 1;
            detail.push_str(if detail.is_empty() { "" } else { "; " });
            let function = match aggregate.function {
                AggregateFunction::Count => "COUNT",
                AggregateFunction::Sum => "SUM",
                AggregateFunction::Min => "MIN",
                AggregateFunction::Max => "MAX",
            };
            detail.push_str(&format!("#{n} = {function}("));
            match &aggregate.argument {
                Some(argument) => argument.render(&mut detail, &stored),
                None => detail.push('*'),
            }
            detail.push(')');
            steps.bounded(&detail)?;
        }
        steps.add("aggregate", detail)?;
    }
    if !plan.order.is_empty() {
        let mut detail = String::new();
        for key in &plan.order {
            detail.push_str(if detail.is_empty() { "" } else { ", " });
            key.expr.render(&mut detail, read);
            detail.push_str(if key.descending { " DESC" } else { " ASC" });
            detail.push_str(if key.nulls_first {
                " NULLS FIRST"
            } else {
                " NULLS LAST"
            });
            steps.bounded(&detail)?;
        }
        steps.add("sort", detail)?;
    }
    let mut window = Vec::new();
    for (word, bound) in [("LIMIT", &plan.limit), ("OFFSET", &plan.offset)] {
        if let Some(bound) = bound {
            let mut detail = format!("{word} ");
            bound.render(&mut detail, read);
            window.push(detail);
        }
    }
    if !window.is_empty() {
        steps.add("limit", window.join(" "))?;
    }
    let mut detail = String::new();
    for (output, column) in plan.outputs.iter().zip(&plan.columns) {
        detail.push_str(if detail.is_empty() { "" } else { ", " });
        output.render(&mut detail, read);
        detail.push_str(" AS ");
        detail.push_str(&column.name);
        steps.bounded(&detail)?;
    }
    steps.add("project", detail)?;
    let column = |name: &str, data_type| Column {
        name: name.into(),
        data_type,
    };
    let columns = vec![
        column("step", DataType::BigInt),
        column("operator", DataType::Text),
        column("detail", DataType::Text),
    ];
    Ok((columns, steps.rows))
}

/// The rows of `EXPLAIN`, within the limit of a result.
#[derive(Default)]
struct Steps {
    rows: Vec<Vec<Value>>,
    bytes: usize,
}

impl Steps {
    /// Refuses a detail that is being written once it passes the limit.
    fn bounded(&self, detail: &str) -> Result<(), Error> {
        if self.bytes + detail.len() > limits::MAX_RESULT_BYTES {
            return Err(limit_exceeded("MAX_RESULT_BYTES", limits::MAX_RESULT_BYTES));
        }
        Ok(())
    }

    fn add(&mut self, operator: &str, detail: String) -> Result<(), Error> {
        self.bounded(&detail)?;
        self.bytes += detail.len();
        self.rows.push(vec![
            Value::BigInt(self.rows.len() as i64 + 1),
            Value::Text(operator.into()),
            Value::Text(detail),
        ]);
        Ok(())
    }
}
