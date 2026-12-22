use boundsdb_types::{DataType, Error, ErrorCode, Revision, Value, Wide};

use crate::Database;

/// Two expressions to total over the same rows of one table.
#[derive(Debug, Clone, Copy)]
pub struct Comparison<'a> {
    /// The table to read.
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
    let difference = Wide::product(c, 1).checked_sub(Wide::product(b, 1));
    let overflow = || Error::new(ErrorCode::ArithmeticOverflow, "a difference does not fit");
    Value::from_wide(difference.ok_or_else(overflow)?, data_type)
}

impl Database {
    /// Compares two expressions over the newest revision.
    pub fn compare(&self, request: &Comparison<'_>) -> Result<ComparisonResult, Error> {
        let root = self.store.root();
        let plan = boundsdb_binder::bind_comparison(
            root.catalog(),
            request.table,
            request.baseline,
            request.candidate,
            request.filter,
        )?;
        let rows = root.rows(plan.query.table);
        let totals = boundsdb_runtime::run(&plan.query, rows, &[])?;
        let data_type = plan.data_type;
        let mut totals = totals.into_iter().flatten();
        let mut total = || {
            let missing = || Error::new(ErrorCode::Corrupt, "a total is missing");
            totals.next().ok_or_else(missing)?.widen(data_type)
        };
        let baseline = total()?;
        let candidate = total()?;
        let difference = subtract(&candidate, &baseline, data_type)?;
        Ok(ComparisonResult {
            table: request.table.to_owned(),
            revision: root.revision(),
            data_type,
            baseline,
            candidate,
            difference,
        })
    }
}
