use boundsdb_types::{DataType, Error, ErrorCode, Revision, Span, Value, Wide};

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
        let root = self.store.root();
        let mut plan = boundsdb_binder::bind_comparison(
            root.catalog(),
            request.table,
            request.baseline,
            request.candidate,
            request.filter,
        )?;
        // Each input is its own text, so two of their spans can be equal. The
        // run gets the number of the input in place of each span, on line zero,
        // which no text has.
        let spans = std::mem::take(&mut plan.query.spans);
        let mark = |input| Span {
            start: input,
            end: input,
            line: 0,
            column: 0,
        };
        plan.query.spans.aggregates = vec![mark(0), mark(1)];
        plan.query.spans.filter = Some(mark(2));
        let rows = root.rows(plan.query.table);
        let totals = boundsdb_runtime::run(&plan.query, rows, &[]).map_err(|mut error| {
            let Some(found) = error.span.filter(|span| span.line == 0) else {
                return error;
            };
            let input = found.start as usize;
            error.span = spans.aggregates.get(input).copied().or(spans.filter);
            error.with("input", ["baseline", "candidate", "filter"][input])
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
            revision: root.revision(),
            data_type,
            baseline,
            candidate,
            difference,
        })
    }
}
