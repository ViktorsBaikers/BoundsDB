//! What a directory is when a file that every store has is missing from it: not
//! a database, what an unfinished init left, or a damaged store.

use std::ffi::OsString;
use std::path::Path;

use boundsdb_types::{DatabaseId, Digest, Error, ErrorCode, Revision};
use boundsdb_wal::{FRONTIER_BYTES, Frontier, LOG_HEADER_BYTES};

use crate::Vfs;
use crate::boot::{BOOT_BYTES, Boot};
use crate::checkpoint::TMP_CHECKPOINT;
use crate::notice::{self, MAX_NOTICES_BYTES};
use crate::open::{
    BOOT, FRONTIER, HEADER_END, LOCK, LOG, NOTICES, REQUIRED, SETTLED_FILES, TMP_BACKUP, TMP_BOOT,
    TMP_DATA, TMP_FRONTIER, TMP_LOG, TMP_NOTICES, boot_slot, corrupt, foreign, frontier_record,
    header_digest, is_checkpoint_name, is_data_name, is_segment_name, names_checkpoint, probe,
};
use crate::settled::SETTLED;

/// Judges a directory in which a required file is missing.
pub(crate) fn judge(
    vfs: &dyn Vfs,
    dir: &Path,
    names: &[OsString],
    lock_length: Option<u64>,
    missing: &str,
) -> Result<Error, Error> {
    let names: Vec<Option<&str>> = names.iter().map(|name| name.to_str()).collect();
    let has = |wanted: &str| names.contains(&Some(wanted));
    let ours = |name: &Option<&str>| name.is_some_and(is_store_name);
    let checkpoints = || {
        let all = names.iter().flatten().copied();
        all.filter(|name| is_checkpoint_name(name))
    };
    let starts = |name: &str, magic: &[u8; 8]| {
        probe(vfs, dir, name, 8).map(|found| found.is_some_and(|(bytes, _)| bytes == magic))
    };

    let other_names = !names.iter().all(ours) || lock_length.is_some_and(|length| length > 0);
    let has_magic = || -> Result<bool, Error> {
        let candidates = BOOT
            .into_iter()
            .map(|name| (name, b"BNDSBOOT"))
            .chain([(LOG, b"BNDSLOGS")])
            .chain(checkpoints().map(|name| (name, b"BNDSCKPT")));
        for (name, magic) in candidates {
            if starts(name, magic)? {
                return Ok(true);
            }
        }
        Ok(false)
    };
    let no_store_file = || !names.iter().any(|name| ours(name) && *name != Some(LOCK));
    if (lock_length.is_none() && no_store_file()) || (other_names && !has_magic()?) {
        return Ok(foreign(dir));
    }

    let unfinished = lock_length == Some(0)
        && BOOT.iter().any(|name| !has(name))
        && init_can_leave(vfs, dir, &names)?;
    if unfinished {
        let message = format!(
            "{}: init did not finish or is still running; run `boundsdb doctor` again when it \
             may be running, otherwise use a path outside this directory that does not exist yet",
            dir.display()
        );
        return Ok(Error::new(ErrorCode::NotADatabase, message));
    }
    Ok(corrupt(missing, "is missing or is not a regular file"))
}

/// Case (b) of the missing-file rule: every file beside the empty `LOCK` is one
/// that init, or an open of what it left, creates, with content that it can have
/// then.
fn init_can_leave(vfs: &dyn Vfs, dir: &Path, names: &[Option<&str>]) -> Result<bool, Error> {
    let has = |wanted: &str| names.contains(&Some(wanted));
    let others = [
        LOG,
        FRONTIER[0],
        FRONTIER[1],
        NOTICES,
        TMP_NOTICES,
        TMP_BOOT,
        TMP_FRONTIER,
        TMP_LOG,
    ];
    let created = |name| name == LOCK || BOOT.contains(&name) || others.contains(&name);
    if !names.iter().all(|name| name.is_some_and(created)) {
        return Ok(false);
    }
    let mut database_id = None;
    if let Some(index) = BOOT.iter().position(|name| has(name)) {
        database_id = written_slot(vfs, dir, index)?;
        if database_id.is_none() {
            return Ok(false);
        }
    }
    for name in others.into_iter().filter(|name| has(name)) {
        // `None` here is a name that is not a regular file.
        let Some((bytes, length)) = probe(vfs, dir, name, MAX_NOTICES_BYTES)? else {
            return Ok(false);
        };
        // Without a boot slot, a notices file is checked against its own ID.
        let notices = || {
            let own = || Some(DatabaseId(bytes.get(16..32)?.try_into().ok()?));
            notice::decode(&bytes, database_id.or_else(own)?)
        };
        let left = match name {
            LOG | TMP_LOG => length <= HEADER_END,
            NOTICES => notices().is_some_and(|records| records.is_empty()),
            TMP_NOTICES => notices().is_none_or(|records| records.is_empty()),
            TMP_BOOT => Boot::decode(&bytes)
                .is_none_or(|slot| slot.generation <= 1 && !names_checkpoint(&slot)),
            _ => bytes
                .get(..FRONTIER_BYTES)
                .and_then(Frontier::decode)
                .is_none_or(|record| record.revision == Revision(0)),
        };
        if !left {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The database ID of the one boot slot left, if it, the log header and both
/// frontier records are what init writes.
fn written_slot(vfs: &dyn Vfs, dir: &Path, index: usize) -> Result<Option<DatabaseId>, Error> {
    let slot = probe(vfs, dir, BOOT[index], BOOT_BYTES)?
        .and_then(|(bytes, length)| boot_slot(&bytes, length, index))
        // `init` writes 1.0.
        .filter(|slot| slot.generation <= 1 && !names_checkpoint(slot) && !slot.history);
    let Some(slot) = slot else {
        return Ok(None);
    };
    let digest = probe(vfs, dir, LOG, LOG_HEADER_BYTES)?
        .and_then(|(bytes, _)| header_digest(&bytes, slot.database_id));
    let Some(digest) = digest else {
        return Ok(None);
    };
    for (index, name) in FRONTIER.into_iter().enumerate() {
        let record = probe(vfs, dir, name, FRONTIER_BYTES)?
            .and_then(|(bytes, length)| frontier_record(&bytes, length, index, slot.database_id));
        if !record.is_some_and(|record| matches_header(&record, digest)) {
            return Ok(None);
        }
    }
    Ok(Some(slot.database_id))
}

fn matches_header(record: &Frontier, digest: Digest) -> bool {
    (record.revision, record.log_end, record.frame_digest) == (Revision(0), HEADER_END, digest)
}

fn is_store_name(name: &str) -> bool {
    REQUIRED.contains(&name)
        || matches!(
            name,
            NOTICES
                | SETTLED
                | SETTLED_FILES
                | TMP_BOOT
                | TMP_NOTICES
                | TMP_CHECKPOINT
                | TMP_FRONTIER
                | TMP_LOG
                | TMP_DATA
                | TMP_BACKUP
        )
        || is_checkpoint_name(name)
        || is_segment_name(name)
        || is_data_name(name)
}
