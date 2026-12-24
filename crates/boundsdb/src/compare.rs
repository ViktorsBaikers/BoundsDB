use boundsdb_runtime::{Clause, run_by_clause};
use boundsdb_types::{DataType, Error, ErrorCode, Revision, Value, Wide};

use crate::Database;
use crate::database::{View, rows};
use crate::session::named;

/// Two expressions to total over the same rows of one table.
#[derive(Debug, Clone, Copy)]
pub struct Comparison<'a> {
    /// The stored name of the table, exact in case, as `boundsdb catalog` prints it.
    /// A name that was written without quotes is stored in lower case.
    pub table: &'a str,
    /// The first expression.
    pub baseline: &'a str,
    /// The second expression.
    pub candidate: &'a str,
    /// The rows both sides read.
    pub filter: Option<&'a str>,
}

/// Both totals and their difference, from one revision.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ComparisonResult {
    /// The table that was read.
    pub table: String,
    /// The revision that was read.
    pub revision: Revision,
    /// The type of the three values.
    pub data_type: DataType,
    /// The sum of the baseline expression.
    pub baseline: Value,
    /// The sum of the candidate expression.
    pub candidate: Value,
    /// Candidate less baseline.
    pub difference: Value,
}

fn subtract(candidate: &Value, baseline: &Value, data_type: DataType) -> Result<Value, Error> {
    let (Some((c, _)), Some((b, _))) = (candidate.numeric(), baseline.numeric()) else {
        return Ok(Value::Null);
    };
    let overflow = || {
        let message = format!("the difference does not fit {data_type}");
        Error::new(ErrorCode::ArithmeticOverflow, message)
    };
    let difference = Wide::product(c, 1).checked_sub(Wide::product(b, 1));
    Value::from_wide(difference.ok_or_else(overflow)?, data_type).map_err(|_| overflow())
}

impl Database {
    /// Compares two expressions over the newest revision.
    pub fn compare(&self, request: &Comparison<'_>) -> Result<ComparisonResult, Error> {
        compare(&View::current(&self.store.root()), request)
    }
}

pub(crate) fn compare(
    view: &View<'_>,
    request: &Comparison<'_>,
) -> Result<ComparisonResult, Error> {
    let plan = boundsdb_binder::bind_comparison(
        view.catalog,
        request.table,
        request.baseline,
        request.candidate,
        request.filter,
    )?;
    let groups = view.groups(&plan.query, &plan.query.fields(), &[])?;
    let totals = run_by_clause(&plan.query, rows(&groups), &[]).map_err(|failure| {
        let table = view.catalog.table(plan.query.table);
        let error = named(table.map(|t| &**t), failure.error);
        let input = match failure.clause {
            Some(Clause::Filter) => Some("filter"),
            // The columns of the plan carry the names of the inputs.
            Some(Clause::Aggregate(at)) => plan.query.columns.get(at).map(|c| c.name.as_str()),
            None => None,
        };
        match input {
            Some(input) => error.with("input", input),
            None => error,
        }
    })?;
    let data_type = plan.data_type;
    let mut totals = totals.into_iter().flatten();
    let mut total = |input| {
        let missing = || Error::new(ErrorCode::Corrupt, "a total is missing");
        let value = totals.next().ok_or_else(missing)?;
        value
            .widen(data_type)
            .map_err(|error| error.with("input", input))
    };
    let baseline = total("baseline")?;
    let candidate = total("candidate")?;
    let difference = subtract(&candidate, &baseline, data_type)?;
    Ok(ComparisonResult {
        table: request.table.to_owned(),
        revision: view.revision,
        data_type,
        baseline,
        candidate,
        difference,
    })
}
