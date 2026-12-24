//! The catalog of every revision: each change with the revision that made it.

use std::sync::Arc;

use boundsdb_types::{Error, FieldId, Revision, TableId};

use crate::{Catalog, Change, Origin};

/// The changes, newest first; every clone of a catalog shares the older ones.
#[derive(Debug)]
pub(crate) struct Entry {
    revision: Revision,
    change: Change,
    /// Which table a `CREATE TABLE` made, also after it is dropped.
    origin: Option<Origin>,
    previous: Option<Arc<Entry>>,
}

/// Freed one by one: a long history would otherwise recurse past the stack.
impl Drop for Entry {
    fn drop(&mut self) {
        let mut next = self.previous.take();
        while let Some(mut entry) = next.and_then(Arc::into_inner) {
            next = entry.previous.take();
        }
    }
}

impl Catalog {
    /// Keeps an applied change, which `revision` made.
    pub fn record(&mut self, revision: Revision, change: Change) {
        let origin = match &change {
            Change::CreateTable { table, .. } => self.origin(table.id).cloned(),
            _ => None,
        };
        let previous = self.history.take();
        self.history = Some(Arc::new(Entry {
            revision,
            change,
            origin,
            previous,
        }));
    }

    /// The catalog as it was at `revision`.
    pub fn at(&self, revision: Revision) -> Result<Catalog, Error> {
        let mut entry = self.history.as_deref();
        if entry.is_none_or(|newest| newest.revision <= revision) {
            return Ok(self.clone());
        }
        let mut changes = Vec::new();
        while let Some(found) = entry {
            if found.revision <= revision {
                changes.push(found);
            }
            entry = found.previous.as_deref();
        }
        let mut catalog = Catalog::default();
        for found in changes.into_iter().rev() {
            catalog.apply(&found.change)?;
            if let (Change::CreateTable { table, .. }, Some(origin)) =
                (&found.change, &found.origin)
            {
                catalog.origins.insert(table.id, origin.clone());
            }
            catalog.record(found.revision, found.change.clone());
        }
        Ok(catalog)
    }

    fn entries(&self) -> impl Iterator<Item = &Entry> {
        std::iter::successors(self.history.as_deref(), |entry| entry.previous.as_deref())
    }

    /// The revision that created the table and, when it is gone, the one that
    /// dropped it; `None` for an ID that never was a table.
    pub fn lifetime(&self, table: TableId) -> Option<(Revision, Option<Revision>)> {
        let mut dropped = None;
        for entry in self.entries() {
            match &entry.change {
                Change::DropTable(id) if *id == table => dropped = Some(entry.revision),
                Change::CreateTable { table: made, .. } if made.id == table => {
                    return Some((entry.revision, dropped));
                }
                _ => {}
            }
        }
        None
    }

    /// Whether a column that the table had at a revision from `from` to `to` has
    /// been dropped since.
    pub fn dropped_column(&self, table: TableId, from: Revision, to: Revision) -> bool {
        let mut gone: Vec<FieldId> = Vec::new();
        for entry in self.entries().take_while(|entry| entry.revision > from) {
            match &entry.change {
                Change::DropColumn(id, field) if *id == table => gone.push(*field),
                // Added after the range.
                Change::AddColumn { table: id, column } if *id == table && entry.revision > to => {
                    gone.retain(|&field| field != column.id);
                }
                Change::CreateTable { table: made, .. } if made.id == table => {
                    return entry.revision <= to && !gone.is_empty();
                }
                _ => {}
            }
        }
        !gone.is_empty()
    }
}
