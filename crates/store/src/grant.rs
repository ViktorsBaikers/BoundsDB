//! The grants, their fences and the source positions.

use std::collections::BTreeMap;
use std::sync::Arc;

use boundsdb_types::{Error, ErrorCode, Fence, Grant, GrantId, limit_exceeded, limits};
use boundsdb_wal::HistoryOp;

use crate::Root;

#[derive(Clone, Default)]
pub(crate) struct Grants {
    pub grants: BTreeMap<GrantId, Arc<(Grant, Option<Fence>)>>,
    /// The sequence that the newest fence got.
    pub sequence: u64,
    pub sources: BTreeMap<String, Vec<u8>>,
}

fn damaged(why: &str) -> Error {
    Error::new(ErrorCode::Corrupt, why)
}

/// Refuses a source position that no commit may store.
pub(crate) fn check_source(root: &Root, name: &str, position: &[u8]) -> Result<(), Error> {
    if name.is_empty() {
        return Err(Error::new(ErrorCode::InvalidArgument, "a name is empty"));
    }
    for (length, max, limit) in [
        (
            name.len(),
            limits::MAX_IDENTIFIER_BYTES,
            "MAX_IDENTIFIER_BYTES",
        ),
        (position.len(), limits::MAX_SOURCE_BYTES, "MAX_SOURCE_BYTES"),
    ] {
        if length > max {
            return Err(limit_exceeded(limit, max));
        }
    }
    let sources = &root.grants.sources;
    let max = root.limits.max_sources;
    if !sources.contains_key(name) && sources.len() >= max {
        return Err(limit_exceeded("MAX_SOURCES", max));
    }
    Ok(())
}

impl Root {
    /// The position that the newest commit stored for a source.
    pub fn source_position(&self, name: &str) -> Option<&[u8]> {
        self.grants.sources.get(name).map(Vec::as_slice)
    }
}

pub(crate) fn apply(root: &mut Root, op: &HistoryOp) -> Result<(), Error> {
    let revision = root.head();
    let mut fences = 0;
    let held = Arc::make_mut(&mut root.grants);
    match op {
        HistoryOp::SetSource { name, position } => {
            held.sources.insert(name.clone(), position.clone());
        }
        HistoryOp::RegisterGrant { grant, fence } => {
            if held
                .grants
                .get(&grant.id)
                .is_some_and(|old| old.1.is_none())
            {
                return Err(damaged("a current grant is registered again"));
            }
            if let Some(fence) = fence {
                held.sequence = held.sequence.max(fence.sequence);
                fences += 1;
            }
            held.grants
                .insert(grant.id, Arc::new((grant.clone(), *fence)));
        }
        HistoryOp::FenceGrants(entries) => {
            for &(id, reason) in entries {
                let found = held.grants.get_mut(&id);
                let found = found.filter(|found| found.1.is_none());
                let found = found.ok_or_else(|| damaged("a fence names no current grant"))?;
                held.sequence += 1;
                Arc::make_mut(found).1 = Some(Fence {
                    fenced_at: revision,
                    cause: revision,
                    reason,
                    sequence: held.sequence,
                });
                fences += 1;
            }
        }
        _ => return Err(damaged("an operation is not about grants")),
    }
    // Charged, and never refused by the limit.
    root.bytes += 64 * fences;
    Ok(())
}
