#![cfg(feature = "fault-injection")]

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use boundsdb::{
    Comparison, Database, DatabaseId, Error, ErrorCode, HistoryLimits, Outcome, Revision, Session,
    SnapshotKind, StoreLimits, TransactionId, Value,
};
use boundsdb_catalog::{Change, ColumnDef, Index, Key, Table};
use boundsdb_store::sim::{Fault, Loss, Sim};
use boundsdb_store::{Root, Staged, Store, Version, project};
use boundsdb_types::{ConstraintId, DataType, FieldId, Row, RowId, TableId};
use boundsdb_wal::{FrameHeader, Frontier};

const DB: &str = "/db";
const LOG: &str = "log-00000001";
const BOOTS: [&str; 2] = ["boot-0", "boot-1"];
const CANDIDATE: &str = "CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units";
/// What a transfer of one unit from M to H does.
const TRANSFER: [&str; 2] = [
    "UPDATE usage SET units = units - 1 WHERE class = 'M'",
    "UPDATE usage SET units = units + 1 WHERE class = 'H'",
];

type Files = BTreeMap<String, Vec<u8>>;

fn disk() -> Sim {
    let sim = Sim::new();
    sim.add_dir(Path::new(DB));
    sim
}

/// A copy of the golden store that position 1 wrote and did not close.
fn golden() -> (Sim, Files) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/format/v1/replay");
    let files: Files = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            (name, std::fs::read(entry.path()).unwrap())
        })
        .collect();
    let sim = disk();
    for (name, bytes) in &files {
        sim.put(&Path::new(DB).join(name), bytes);
    }
    (sim, files)
}

fn files(sim: &Sim) -> Files {
    sim.files(Path::new(DB))
}

fn init(sim: &Sim, limits: StoreLimits, history: HistoryLimits) -> Database {
    let vfs = Arc::new(sim.clone());
    Database::init_history(Path::new(DB), vfs, limits, history, DatabaseId([1; 16])).unwrap()
}

fn open_with(sim: &Sim, limits: StoreLimits, history: HistoryLimits) -> Database {
    let vfs = Arc::new(sim.clone());
    Database::open_history(Path::new(DB), vfs, limits, history).unwrap()
}

fn open(sim: &Sim) -> Database {
    open_with(sim, StoreLimits::default(), HistoryLimits::default())
}

fn create(sim: &Sim) -> Database {
    init(sim, StoreLimits::default(), HistoryLimits::default())
}

fn run(session: &mut Session<'_>, sql: &str) -> Outcome {
    session
        .execute(sql, &[])
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn exec(database: &Database, sql: &str) {
    run(&mut database.session(), sql);
}

fn refused(session: &mut Session<'_>, sql: &str, code: ErrorCode) -> Error {
    let error = session.execute(sql, &[]).unwrap_err();
    assert_eq!(error.code, code, "{sql}: {error}");
    error
}

fn over(result: Result<Outcome, Error>, limit: &str) -> Error {
    let error = result.unwrap_err();
    assert_eq!(
        (error.code, error.detail("limit")),
        (ErrorCode::LimitExceeded, Some(limit)),
        "{error}"
    );
    error
}

fn rows(session: &mut Session<'_>, sql: &str) -> Vec<Vec<Value>> {
    let Outcome::Rows(rows) = run(session, sql) else {
        panic!("{sql}: not rows");
    };
    rows.rows.iter().map(|row| row.to_vec()).collect()
}

fn units(session: &mut Session<'_>) -> Vec<Vec<Value>> {
    rows(session, "SELECT class, units FROM usage ORDER BY class")
}

fn shop(database: &Database) {
    exec(
        database,
        "CREATE TABLE usage (class TEXT PRIMARY KEY, units BIGINT NOT NULL)",
    );
    exec(
        database,
        "INSERT INTO usage (class, units) VALUES ('L', 220), ('M', 600), ('H', 180)",
    );
}

fn expected(values: [(&str, i64); 3]) -> Vec<Vec<Value>> {
    let row = |(class, units): (&str, i64)| vec![Value::Text(class.into()), Value::BigInt(units)];
    values.into_iter().map(row).collect()
}

const BEFORE: [(&str, i64); 3] = [("H", 180), ("L", 220), ("M", 600)];
const AFTER: [(&str, i64); 3] = [("H", 181), ("L", 220), ("M", 599)];

const REQUEST: Comparison<'static> = Comparison {
    table: "usage",
    baseline: "2 * units",
    candidate: CANDIDATE,
    filter: None,
};

#[test]
fn own_edits_rolled_back_while_reader_is_pinned() {
    let sim = disk();
    let database = create(&sim);
    shop(&database);
    let mut reader = database.session();
    reader.begin(None).unwrap();
    let mut writer = database.session();
    writer.begin(None).unwrap();
    run(
        &mut writer,
        "UPDATE usage SET units = 181 WHERE class = 'H'",
    );
    let own = expected([("H", 181), ("L", 220), ("M", 600)]);
    assert_eq!(units(&mut writer), own);
    assert_eq!(units(&mut reader), expected(BEFORE));
    let mut late = database.session();
    assert_eq!(units(&mut late), expected(BEFORE));
    assert_eq!(writer.rollback().unwrap(), Revision(2));
    assert_eq!(database.revision(), Revision(2));
    for session in [&mut writer, &mut reader, &mut late] {
        assert_eq!(units(session), expected(BEFORE));
    }
}

#[test]
fn transfer_changes_difference_and_old_snapshot_stays() {
    for checkpoint in [false, true] {
        let sim = disk();
        let database = create(&sim);
        shop(&database);
        let mut session = database.session();
        session.begin(None).unwrap();
        for sql in TRANSFER {
            run(&mut session, sql);
        }
        assert_eq!(session.commit().unwrap(), Revision(3));
        if checkpoint {
            database.checkpoint().unwrap();
        }
        let both = |database: &Database| {
            let current = database.compare(&REQUEST).unwrap();
            assert_eq!(current.difference, Value::HugeInt(504));
            let mut old = database.session();
            old.begin_at(Revision(2)).unwrap();
            assert_eq!(units(&mut old), expected(BEFORE));
            let before = old.compare(&REQUEST).unwrap();
            assert_eq!(
                (before.difference, before.revision),
                (Value::HugeInt(500), Revision(2))
            );
            assert_eq!(units(&mut database.session()), expected(AFTER));
        };
        both(&database);
        drop(database);
        both(&open(&sim));
        both(&open(&sim.crash(Some(Loss::TOTAL))));
    }
}

/// The rows of the spec table that need no fault.
#[test]
fn every_history_state_row() {
    let sim = disk();
    let database = create(&sim);
    shop(&database);
    let tables = |session: &mut Session<'_>| rows(session, "SHOW TABLES").len();

    // open: a change on the pinned parent; only its session reads the draft.
    let mut session = database.session();
    refused(&mut session, "COMMIT", ErrorCode::TxnState);
    refused(&mut session, "ROLLBACK", ErrorCode::TxnState);
    for sql in [
        "UPDATE usage SET units = 0",
        "DROP TABLE usage",
        "CREATE TABLE other (a BIGINT)",
    ] {
        session.begin(None).unwrap();
        run(&mut session, sql);
        assert_eq!(units(&mut database.session()), expected(BEFORE), "{sql}");
        assert_eq!(tables(&mut database.session()), 1, "{sql}");
        let drafted = match &sql[..4] {
            "DROP" => 0,
            "CREA" => 2,
            _ => {
                assert_ne!(units(&mut session), expected(BEFORE), "{sql}");
                1
            }
        };
        assert_eq!(tables(&mut session), drafted, "{sql}");
        refused(&mut session, "BEGIN", ErrorCode::TxnState);
        session.rollback().unwrap();
    }

    // open: COMMIT with the parent unchanged.
    session.begin(None).unwrap();
    run(&mut session, "UPDATE usage SET units = 0 WHERE class = 'L'");
    assert_eq!(session.commit().unwrap(), Revision(3));
    let left = rows(
        &mut database.session(),
        "SELECT class FROM usage WHERE units = 0",
    );
    assert_eq!(left, [[Value::Text("L".into())]]);

    // open: any write inside an AS OF session.
    for sql in [
        "UPDATE usage SET units = 0",
        "DELETE FROM usage",
        "INSERT INTO usage (class, units) VALUES ('X', 1)",
        "CREATE TABLE other (a BIGINT)",
        "DROP TABLE usage",
    ] {
        session.begin_at(Revision(2)).unwrap();
        assert_eq!(units(&mut session), expected(BEFORE), "{sql}");
        let error = refused(&mut session, sql, ErrorCode::HistoricalSession);
        assert!(
            error.message.contains("read-only"),
            "{sql}: {}",
            error.message
        );
        refused(
            &mut session,
            "SELECT class FROM usage",
            ErrorCode::TxnAborted,
        );
        session.rollback().unwrap();
    }
    assert_eq!(database.revision(), Revision(3));

    // Both ends of an AS OF session publish nothing.
    for (begin, end) in [
        ("BEGIN AS OF SNAPSHOT 2", "COMMIT"),
        ("BEGIN TRANSACTION AS OF SNAPSHOT 2", "ROLLBACK"),
    ] {
        run(&mut session, begin);
        assert_eq!(units(&mut session), expected(BEFORE), "{begin}");
        refused(&mut session, "BEGIN", ErrorCode::TxnState);
        assert_eq!(run(&mut session, end), Outcome::RolledBack(Revision(2)));
    }
    refused(
        &mut session,
        "BEGIN AS OF SNAPSHOT 4",
        ErrorCode::UnknownObject,
    );
    assert_eq!(database.revision(), Revision(3));
    let listed: Vec<_> = database
        .snapshots(u64::MAX, 0)
        .unwrap()
        .iter()
        .map(|s| (s.revision.0, s.kind, s.pinned))
        .collect();
    let kept = |revision| (revision, SnapshotKind::Transaction, false);
    assert_eq!(listed, [kept(3), kept(2), kept(1)]);

    let paged = database.snapshots(1, 1).unwrap();
    assert_eq!(paged.iter().map(|s| s.revision.0).collect::<Vec<_>>(), [2]);
    let Outcome::Rows(shown) = run(&mut session, "SHOW SNAPSHOTS") else {
        panic!("not rows");
    };
    let columns: Vec<&str> = shown.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        columns,
        ["revision", "committed_at", "transaction", "kind", "pinned"]
    );
    let newest = database.snapshots(u64::MAX, 0).unwrap();
    for (row, listed) in shown.rows.iter().zip(&newest) {
        assert_eq!(row[0], Value::BigInt(listed.revision.0 as i64));
        assert!(matches!(row[1], Value::Timestamp(_)));
        assert_eq!(row[2], Value::Text(listed.transaction.to_string()));
        assert_eq!(row[3], Value::Text("transaction".into()));
        assert_eq!(row[4], Value::Boolean(false));
    }
    assert_eq!(shown.rows.len(), 3);
    let page = rows(&mut session, "SHOW SNAPSHOTS LIMIT 1 OFFSET 1");
    assert_eq!(page, [shown.rows[1].clone()]);
}

/// The minor version and the required features of both boot slots.
fn versions(files: &Files) -> [[u8; 6]; 2] {
    BOOTS.map(|name| files[name][10..16].try_into().unwrap())
}

/// The version of the slot with the higher generation.
fn newest_slot(files: &Files) -> [u8; 6] {
    let generation = |slot: usize| u64::from(files[BOOTS[slot]][32]);
    versions(files)[usize::from(generation(1) > generation(0))]
}

const OLD: [u8; 6] = [0; 6];
const NEW: [u8; 6] = [1, 0, 1, 0, 0, 0];

fn frames_of_1_1(log: &[u8]) -> usize {
    let (mut at, mut found) = (96, 0);
    while let Some(header) = log.get(at..at + 96).and_then(FrameHeader::decode) {
        found += usize::from(header.stamp.is_some());
        at += header.frame_length() as usize;
    }
    found
}

fn no_1_1_frame_beside_two_1_0_slots(sim: &Sim, case: &str) {
    let files = files(sim);
    if frames_of_1_1(&files[LOG]) > 0 {
        assert_ne!(versions(&files), [OLD, OLD], "{case}");
    }
}

/// Every file but the boot slots and the temporary that replaces them.
fn others(sim: &Sim) -> Files {
    let mut files = files(sim);
    files.retain(|name, _| !BOOTS.contains(&name.as_str()) && name != "tmp-boot");
    files
}

#[test]
fn first_write_activates_format() {
    type Write = fn(&Database) -> Result<(), Error>;
    let commit: Write = |database| {
        database
            .session()
            .execute("CREATE TABLE activated (a BIGINT)", &[])
            .map(drop)
    };
    let checkpoint: Write = |database| database.checkpoint().map(drop);
    for (kind, write) in [("commit", commit), ("checkpoint", checkpoint)] {
        // A refused statement and a rolled back one activate nothing.
        let (sim, _) = golden();
        let database = open(&sim);
        let before = files(&sim);
        assert_eq!(versions(&before), [OLD, OLD]);
        let mut session = database.session();
        refused(
            &mut session,
            "SELECT nope FROM nothing",
            ErrorCode::UnknownTable,
        );
        session.begin(None).unwrap();
        run(&mut session, "CREATE TABLE draft (a BIGINT)");
        session.rollback().unwrap();
        assert!(files(&sim) == before, "{kind}");
        drop(database);
        // Nor does a commit that a limit refuses.
        let store = StoreLimits::default();
        for (limit, limits) in [
            (
                "MAX_COMMITS",
                StoreLimits {
                    max_commits: 1,
                    ..store
                },
            ),
            (
                "MAX_LOG_SINCE_CHECKPOINT",
                StoreLimits {
                    max_log_since_checkpoint: 1,
                    ..store
                },
            ),
        ] {
            let (sim, _) = golden();
            let database = open_with(&sim, limits, HistoryLimits::default());
            let before = files(&sim);
            let sql = "CREATE TABLE activated (a BIGINT)";
            over(database.session().execute(sql, &[]), limit);
            assert!(files(&sim) == before, "{kind}: {limit}");
        }
        let (sim, _) = golden();
        let database = open(&sim);
        let before = files(&sim);

        let start = sim.steps().len();
        write(&database).unwrap();
        let steps = sim.steps().split_off(start);
        let after = files(&sim);
        assert_eq!(versions(&after), [NEW, NEW], "{kind}");
        if kind == "commit" {
            let end = before[LOG].len();
            // Version 2, kind transaction, and a commit time.
            assert_eq!(after[LOG][end + 8..end + 12], [2, 0, 1, 0]);
            assert_ne!(after[LOG][end + 56..end + 64], [0; 8]);
            let newest = |files: &Files| {
                let records = ["frontier-0", "frontier-1"].map(|name| &files[name]);
                let record = records.into_iter().filter_map(|r| Frontier::decode(r));
                record.max_by_key(|record| record.sequence).unwrap()
            };
            assert_eq!(newest(&before).log_segment, 0);
            assert_eq!(newest(&after).log_segment, 1);
            let slot = format!("frontier-{}", newest(&after).sequence % 2);
            assert_eq!(after[&slot][56..64], 1u64.to_le_bytes());
        }
        // Both slot renames, then the sync of PATH, then everything else.
        let renames: Vec<usize> = (0..steps.len())
            .filter(|&at| steps[at].op == "rename" && BOOTS.contains(&steps[at].name.as_str()))
            .take(2)
            .collect();
        let [first, second] = renames[..] else {
            panic!("{kind}: {steps:?}");
        };
        assert_ne!(steps[first].name, steps[second].name);
        let synced = second + 1;
        assert_eq!(
            (steps[synced].op, steps[synced].name.as_str()),
            ("sync_dir", "db")
        );
        drop(database);

        let cases = [
            (first, Fault::Stop),
            (first + 1, Fault::Stop),
            (synced, Fault::Stop),
            (synced, Fault::Fail),
        ];
        for (after, fault) in cases {
            let case = format!("{kind}: {fault:?} after {after} operations");
            let (sim, _) = golden();
            let database = open(&sim);
            let facts = database.revision();
            let unchanged = others(&sim);
            sim.arm(after, fault);
            let error = write(&database).unwrap_err();
            let report = sim.disarm();
            assert!(report.fired, "{case}");
            if fault == Fault::Fail {
                assert_eq!(error.code, ErrorCode::IoError, "{case}: {error}");
                let error = commit(&database).unwrap_err();
                assert_eq!(error.code, ErrorCode::ReadOnly, "{case}: {error}");
            }
            assert!(others(&sim) == unchanged, "{case}: a file changed early");
            drop(database);
            let further = Loss::further(sim.unsynced_entries());
            let losses = Loss::all().chain(further).map(Some);
            for loss in std::iter::once(None).chain(losses) {
                let case = format!("{case}, {loss:?}");
                let next = sim.crash(loss);
                no_1_1_frame_beside_two_1_0_slots(&next, &case);
                let half = versions(&files(&next)).contains(&NEW);
                let database = open(&next);
                assert_eq!(database.revision(), facts, "{case}");
                // An open of a half activated store renews its newest slot.
                if half {
                    assert_eq!(newest_slot(&files(&next)), NEW, "{case}");
                }
                no_1_1_frame_beside_two_1_0_slots(&next, &case);
                commit(&database).unwrap();
                assert_eq!(newest_slot(&files(&next)), NEW, "{case}");
                drop(database);
                let last = next.crash(Some(Loss::TOTAL));
                no_1_1_frame_beside_two_1_0_slots(&last, &case);
                assert_eq!(open(&last).revision().0, facts.0 + 1, "{case}");
            }
        }
    }
}

/// What the rows of the newest revision and the catalog cost: the text of P1 A4 and H2,
/// for tables of a BIGINT key, a TEXT and a BIGINT.
#[derive(Default)]
struct Model {
    /// The live rows by row ID, which is also their key: the text.
    rows: BTreeMap<i64, Option<String>>,
    /// The row ID of every committed row, live or not.
    born: BTreeSet<i64>,
    /// Every stored version: its TEXT value.
    stored: Vec<Option<String>>,
    /// Blocks of rows: one per run of inserted rows of a statement, and one per commit
    /// that updated committed rows.
    inserts: u64,
    updates: u64,
    /// Versions that a later commit ended.
    ended: u64,
}

fn text_charge(text: Option<&str>) -> u64 {
    match text {
        Some(text) if !text.is_empty() => 64 + text.len() as u64,
        _ => 32,
    }
}

/// How many runs of consecutive numbers `ids`, ascending, make.
fn runs(ids: impl Iterator<Item = i64>) -> u64 {
    let mut last = None;
    ids.filter(|&id| last.replace(id) != Some(id - 1)).count() as u64
}

impl Model {
    /// `reopened` fills the blocks of inserts and leaves out the dropped TEXT.
    fn charge(&self, reopened: bool, dropped: bool) -> u64 {
        // One table, three columns, one key and one key column.
        let catalog = 6 * 256 + "a".len() + "id".len() + "name".len() + "n".len();
        let inserts = match reopened {
            true => runs(self.born.iter().copied()),
            false => self.inserts,
        };
        let columns = if reopened && dropped { 2 } else { 3 };
        let mut bytes = catalog as u64 + (inserts + self.updates) * (320 + 16 * columns);
        for text in &self.stored {
            bytes += 2 * 32;
            if !(reopened && dropped) {
                bytes += text_charge(text.as_deref());
            }
        }
        if dropped {
            bytes -= 256 + "name".len() as u64;
        }
        bytes + 64 * self.ended + self.rows.len() as u64 * (64 + 32)
    }
}

fn row_of(id: i64, text: &Option<String>) -> Vec<Value> {
    let text = text.clone().map_or(Value::Null, Value::Text);
    vec![Value::BigInt(id), text, Value::BigInt(0)]
}

/// One transaction of several statements, each of one or more rows, staged in
/// `staged` and taken into the model as its commit leaves it.
fn generated(model: &mut Model, staged: &mut Staged, draw: &mut impl FnMut(u64) -> u64) {
    let table = staged.root().catalog().find("a").unwrap().id;
    let text = |choice: u64| match choice {
        0 => None,
        n => Some("x".repeat(n as usize - 1)),
    };
    let mut now = model.rows.clone();
    let mut next = model.born.last().map_or(1, |id| id + 1);
    // The rows of each INSERT, and the committed rows that were updated or removed.
    let mut inserted: Vec<Vec<i64>> = Vec::new();
    let (mut updated, mut removed) = (BTreeSet::new(), BTreeSet::new());
    let mut statements = 1 + draw(4);
    while statements > 0 {
        statements -= 1;
        let live: Vec<i64> = now.keys().copied().collect();
        let mut chosen: BTreeSet<i64> = BTreeSet::new();
        if !live.is_empty() {
            for _ in 0..1 + draw(3) {
                chosen.insert(live[draw(live.len() as u64) as usize]);
            }
        }
        match draw(4) {
            0 | 1 if !chosen.is_empty() => {
                let images: Vec<_> = chosen
                    .iter()
                    .map(|&id| {
                        let text = text(draw(5));
                        now.insert(id, text.clone());
                        if model.born.contains(&id) {
                            updated.insert(id);
                        }
                        (RowId(id as u64), row_of(id, &text))
                    })
                    .collect();
                staged.update(table, images, &mut allow).unwrap();
            }
            2 if !chosen.is_empty() => {
                let ids: Vec<RowId> = chosen.iter().map(|&id| RowId(id as u64)).collect();
                staged.delete(table, &ids).unwrap();
                for id in chosen {
                    now.remove(&id);
                    if model.born.contains(&id) {
                        removed.insert(id);
                    }
                }
            }
            _ => {
                let rows: Vec<(i64, Option<String>)> = (0..1 + draw(4))
                    .map(|_| {
                        next += 1;
                        (next - 1, text(draw(5)))
                    })
                    .collect();
                let values: Vec<Vec<Value>> = rows.iter().map(|(id, t)| row_of(*id, t)).collect();
                add_rows(staged, table, &values).unwrap();
                inserted.push(rows.iter().map(|row| row.0).collect());
                now.extend(rows);
            }
        }
    }
    for ids in inserted {
        let kept: Vec<i64> = ids.into_iter().filter(|id| now.contains_key(id)).collect();
        model.inserts += runs(kept.iter().copied());
        for id in kept {
            model.born.insert(id);
            model.stored.push(now[&id].clone());
        }
    }
    let changed: Vec<i64> = updated.difference(&removed).copied().collect();
    model.updates += u64::from(!changed.is_empty());
    model.ended += (changed.len() + removed.len()) as u64;
    for id in changed {
        model.stored.push(now[&id].clone());
    }
    model.rows = now;
}

#[test]
fn held_charge_matches_the_model() {
    let mut seed = 0x9e37_79b9_u64;
    let mut draw = |bound: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % bound
    };
    for history in 0..12 {
        let sim = disk();
        let database = create(&sim);
        exec(
            &database,
            "CREATE TABLE gone (a BIGINT PRIMARY KEY, b TEXT)",
        );
        exec(
            &database,
            "INSERT INTO gone VALUES (1, 'kept in the log'), (2, NULL)",
        );
        exec(&database, "UPDATE gone SET b = 'again' WHERE a = 1");
        exec(&database, "DROP TABLE gone");
        assert_eq!(database.held_bytes(), 0);
        exec(
            &database,
            "CREATE TABLE a (id BIGINT PRIMARY KEY, name TEXT, n BIGINT)",
        );
        drop(database);
        let mut model = Model::default();
        let live = store(&sim);
        for at in 0..30 {
            commit(&live, |staged| generated(&mut model, staged, &mut draw));
            // Live, each insert has its own block.
            assert_eq!(
                live.root().bytes(),
                model.charge(false, false),
                "{history} {at}"
            );
        }
        drop(live);
        let sim = sim.crash(None);
        let reopened = store(&sim);
        assert_eq!(
            reopened.root().bytes(),
            model.charge(true, false),
            "{history}"
        );
        drop(reopened);
        let database = open(&sim);
        assert_eq!(
            database.held_bytes(),
            model.charge(true, false),
            "{history}"
        );
        exec(&database, "ALTER TABLE a DROP COLUMN name");
        drop(database);
        let database = open(&sim.crash(None));
        assert_eq!(database.held_bytes(), model.charge(true, true), "{history}");
    }

    // The first row above the limit is refused before any write.
    let sim = disk();
    let database = create(&sim);
    exec(&database, "CREATE TABLE a (id BIGINT)");
    exec(&database, "INSERT INTO a VALUES (1)");
    let held = database.held_bytes();
    drop(database);
    // One block and one row of one column fit, and not a second row.
    let limits = StoreLimits {
        max_store_bytes: held + 320 + 16 + 32 + 31,
        ..StoreLimits::default()
    };
    let database = open_with(&sim, limits, HistoryLimits::default());
    let (before, steps) = (files(&sim), sim.steps().len());
    let mut session = database.session();
    let error = over(
        session.execute("INSERT INTO a VALUES (2), (3)", &[]),
        "MAX_HELD_BYTES",
    );
    assert_eq!(error.row, Some(2));
    assert!(files(&sim) == before && sim.steps().len() == steps);
    run(&mut session, "INSERT INTO a VALUES (2)");
}

#[test]
fn dropped_rows_are_read_from_the_log() {
    let sim = disk();
    let mut database = create(&sim);
    let mut answers: Vec<(Revision, &str, Vec<Vec<Value>>)> = Vec::new();
    let values: Vec<String> = (0..200).map(|n| format!("({n}, 'row {n}')")).collect();
    let values = values.join(", ");
    let mut full = 0;
    let mut peaks = Vec::new();
    let mut step = |database: &mut Database, sql: &str, query: Option<&'static str>| {
        exec(database, sql);
        let revision = database.revision();
        if let Some(query) = query {
            answers.push((revision, query, rows(&mut database.session(), query)));
        }
        let held = database.held_bytes();
        // Every state is also loaded from the log, which holds no more.
        *database = open(&sim);
        assert!(database.held_bytes() <= held, "{sql}");
        peaks.push(database.peak_held_bytes());
        (held, database.held_bytes())
    };
    for _ in 0..3 {
        step(
            &mut database,
            "CREATE TABLE t (a BIGINT, b TEXT)",
            Some("SHOW TABLES"),
        );
        let insert = format!("INSERT INTO t VALUES {values}");
        let (held, _) = step(
            &mut database,
            &insert,
            Some("SELECT a, b FROM t ORDER BY a"),
        );
        // What the first load held is the live rows; a later one holds no more.
        if full == 0 {
            full = held;
        }
        assert!(held <= full, "{held} {full}");
        let (held, loaded) = step(&mut database, "DROP TABLE t", Some("SHOW TABLES"));
        assert_eq!((held, loaded), (0, 0));
    }
    step(
        &mut database,
        "CREATE TABLE u (a BIGINT, b TEXT)",
        Some("SHOW TABLES"),
    );
    let insert = format!("INSERT INTO u VALUES {values}");
    let (with, _) = step(
        &mut database,
        &insert,
        Some("SELECT a, b FROM u ORDER BY a"),
    );
    let (_, without) = step(
        &mut database,
        "ALTER TABLE u DROP COLUMN b",
        Some("SELECT * FROM u ORDER BY a"),
    );
    assert!(without + 200 * 64 < with, "{without} {with}");
    let mut session = database.session();
    for (revision, query, answer) in &answers {
        session.begin_at(*revision).unwrap();
        assert_eq!(&rows(&mut session, query), answer, "{revision}");
        session.rollback().unwrap();
    }
    assert_eq!(answers.len(), 12);
    // While the log is applied, too: the live rows and what one frame adds, and the
    // loads that came before take no room.
    let peak = peaks.into_iter().max().unwrap();
    assert!(peak >= full && peak <= full + full / 8, "{peak} {full}");
}

#[test]
fn catalog_changes_are_charged() {
    let sim = disk();
    let history = HistoryLimits {
        max_catalog_bytes: 100_000,
        ..HistoryLimits::default()
    };
    let database = init(&sim, StoreLimits::default(), history);
    exec(&database, "CREATE TABLE a (x BIGINT)");
    let columns: Vec<String> = (0..60).map(|n| format!("c{n} BIGINT")).collect();
    let wide = format!("CREATE TABLE wide ({})", columns.join(", "));
    let changes = [
        "ALTER TABLE a RENAME TO b",
        "ALTER TABLE b RENAME TO a",
        wide.as_str(),
        "DROP TABLE wide",
    ];
    let mut session = database.session();
    let mut made = 0;
    let refusal = loop {
        let before = database.revision();
        match session.execute(changes[made % changes.len()], &[]) {
            Ok(_) => made += 1,
            Err(error) => break (Err(error), before),
        }
        assert!(made < 1000, "no refusal");
    };
    assert_eq!(database.revision(), refusal.1);
    over(refusal.0, "MAX_CATALOG_BYTES");
    // What was dropped stays charged: each wide table costs more than 15,000.
    assert!((4..30).contains(&made), "{made}");
    drop(database);
    let database = open_with(&sim, StoreLimits::default(), history);
    let next = database
        .session()
        .execute(changes[made % changes.len()], &[]);
    over(next, "MAX_CATALOG_BYTES");
    drop(database);

    // Renames alone: each is charged 256 on top of a table of two names.
    let sim = disk();
    let history = HistoryLimits {
        max_catalog_bytes: 20_000,
        ..HistoryLimits::default()
    };
    let database = init(&sim, StoreLimits::default(), history);
    exec(&database, "CREATE TABLE a (x BIGINT)");
    let renames = [
        "ALTER TABLE a RENAME TO b",
        "ALTER TABLE b RENAME COLUMN x TO y",
        "ALTER TABLE b RENAME TO a",
        "ALTER TABLE a RENAME COLUMN y TO x",
    ];
    let mut session = database.session();
    let mut made = 0;
    let refusal = loop {
        match session.execute(renames[made % renames.len()], &[]) {
            Ok(_) => made += 1,
            Err(error) => break Err(error),
        }
        assert!(made < 1000, "no refusal");
    };
    over(refusal, "MAX_CATALOG_BYTES");
    assert_eq!(made, (20_000 - (2 * 256 + 2)) / 256);
}

#[test]
fn open_ignores_limits_on_totals() {
    let store = StoreLimits::default();
    let history = HistoryLimits::default();
    let insert = "INSERT INTO usage (class, units) VALUES ('X', 1)";
    let create = "CREATE TABLE third (a BIGINT)";
    let cases = [
        (
            "MAX_HELD_BYTES",
            insert,
            StoreLimits {
                max_store_bytes: 100,
                ..store
            },
            history,
        ),
        (
            "MAX_COMMITS",
            insert,
            StoreLimits {
                max_commits: 1,
                ..store
            },
            history,
        ),
        (
            "MAX_CATALOG_BYTES",
            create,
            store,
            HistoryLimits {
                max_catalog_bytes: 100,
                ..history
            },
        ),
        (
            "MAX_CATALOG_CHANGES",
            create,
            store,
            HistoryLimits {
                max_catalog_changes: 1,
                ..history
            },
        ),
    ];
    for (limit, next, store, history) in cases {
        // A store of its own, so that each checkpoint has something to write.
        let sim = disk();
        let database = self::create(&sim);
        shop(&database);
        exec(&database, "CREATE TABLE other (a BIGINT)");
        drop(database);
        let database = open_with(&sim, store, history);
        let mut session = database.session();
        assert_eq!(units(&mut session), expected(BEFORE), "{limit}");
        over(session.execute(next, &[]), limit);
        assert_eq!(database.revision(), Revision(3), "{limit}");
        assert_eq!(database.checkpoint().unwrap(), Revision(3), "{limit}");
        assert_eq!(
            database.health().checkpoint_revision,
            Revision(3),
            "{limit}"
        );
    }
}

#[test]
fn read_only_open_of_1_0_store_changes_only_the_frontier_record() {
    let (sim, original) = golden();
    let records =
        ["frontier-0", "frontier-1"].map(|name| Frontier::decode(&original[name]).unwrap());
    let newest = if records[0].sequence > records[1].sequence {
        0
    } else {
        1
    };
    let older = records[1 - newest];
    // The newest record is put one commit behind the other: a record of the frame before.
    let mut at = 96;
    let mut digest = None;
    let log = &original[LOG];
    for _ in 1..older.revision.0 {
        let header = FrameHeader::decode(&log[at..at + 96]).unwrap();
        let end = at + header.frame_length() as usize;
        digest = Some((end, log[end - 40..end - 8].try_into().unwrap()));
        at = end;
    }
    let (end, frame_digest) = digest.unwrap();
    let back = Frontier {
        sequence: older.sequence - 1,
        revision: Revision(older.revision.0 - 1),
        log_end: end as u64,
        frame_digest,
        ..older
    };
    let slot = format!("frontier-{newest}");
    sim.put(&Path::new(DB).join(&slot), &back.encode());
    let before = files(&sim);

    let database = open(&sim);
    assert_eq!(database.revision(), records[newest].revision);
    assert_eq!(database.notices(), []);
    exec(&database, "SHOW TABLES");
    database.close().unwrap();

    let after = files(&sim);
    let changed: BTreeSet<&String> = before
        .keys()
        .chain(after.keys())
        .filter(|name| *name != "settled" && before.get(*name) != after.get(*name))
        .collect();
    assert_eq!(changed, BTreeSet::from([&slot]));
    assert_eq!(after[&slot], original[&slot]);
}

fn line(value: &Value) -> String {
    format!("\"{value}\"")
}

#[test]
fn library_matches_history_fixture() {
    let fixture = include_str!("../../../fixtures/cli/history.jsonl");
    let sim = disk();
    let database = create(&sim);
    shop(&database);
    let mut session = database.session();
    session.begin(None).unwrap();
    run(
        &mut session,
        "UPDATE usage SET units = 181 WHERE class = 'H'",
    );
    session.rollback().unwrap();
    session.begin(None).unwrap();
    for sql in TRANSFER {
        run(&mut session, sql);
    }
    session.commit().unwrap();

    let compared = |result: boundsdb::ComparisonResult| {
        format!(
            "{{\"schema\":\"boundsdb.compare/1\",\"table\":\"{}\",\"revision\":\"{}\",\
             \"type\":\"{}\",\"baseline\":{},\"candidate\":{},\"difference\":{}}}",
            result.table,
            result.revision,
            result.data_type,
            line(&result.baseline),
            line(&result.candidate),
            line(&result.difference),
        )
    };
    let mut actual = vec![compared(database.compare(&REQUEST).unwrap())];
    session.begin_at(Revision(2)).unwrap();
    actual.push(compared(session.compare(&REQUEST).unwrap()));
    let old: Vec<String> = units(&mut session)
        .iter()
        .map(|row| format!("[{}]", row.iter().map(line).collect::<Vec<_>>().join(",")))
        .collect();
    actual.push(format!("\"rows\":[{}]", old.join(",")));
    for line in actual {
        assert!(fixture.contains(&line), "{line}");
    }
    let listed = database.snapshots(u64::MAX, 0).unwrap();
    let printed: Vec<&str> = fixture
        .lines()
        .filter(|line| line.contains("boundsdb.snapshots/1"))
        .collect();
    assert_eq!(printed.len(), listed.len());
    for (line, snapshot) in printed.into_iter().zip(listed) {
        assert!(snapshot.committed_at.is_some(), "{line}");
        let revision = format!("\"revision\":\"{}\"", snapshot.revision);
        let rest = format!(
            "\"kind\":\"{}\",\"pinned\":{}}}",
            snapshot.kind.as_str(),
            snapshot.pinned
        );
        assert!(line.contains(&revision) && line.ends_with(&rest), "{line}");
    }
}

fn store(sim: &Sim) -> Store {
    let vfs = Arc::new(sim.clone());
    Store::open(vfs, Path::new(DB), StoreLimits::default()).unwrap()
}

/// Commits what `stage` stages, for the changes that SQL does not make yet.
fn commit(store: &Store, stage: impl FnOnce(&mut Staged)) {
    let mut staged = Staged::new(&store.root());
    stage(&mut staged);
    let id = 1000 + u128::from(store.root().revision().0);
    store
        .commit(TransactionId(id.to_le_bytes()), staged)
        .unwrap();
}

fn allow(_: Row<'_>) -> Result<(), Error> {
    Ok(())
}

fn add_rows(staged: &mut Staged, table: TableId, rows: &[Vec<Value>]) -> Result<u64, Error> {
    staged.insert(table, &mut rows.iter().cloned().map(Ok), &mut allow)
}

fn column(id: u32, name: &str, data_type: DataType) -> ColumnDef {
    ColumnDef {
        id: FieldId(id),
        name: name.into(),
        data_type,
        nullable: true,
        default: None,
        missing: None,
    }
}

fn new_table(id: u32, name: &str, columns: Vec<ColumnDef>, keys: Vec<Key>) -> Change {
    Change::CreateTable {
        table: Table {
            id: TableId(id),
            name: name.into(),
            next_field_id: columns.len() as u32 + 1,
            columns,
            keys,
            checks: Vec::new(),
        },
        next_row_id: 1,
    }
}

fn widen(table: TableId, field: u32, nullable: bool) -> Change {
    Change::ColumnState {
        table,
        field: FieldId(field),
        data_type: DataType::BigInt,
        nullable,
        default: None,
        missing: None,
    }
}

/// The values of one row by field, with exactly the columns of its revision.
type Image = BTreeMap<u32, Value>;
type Cells = BTreeMap<(u32, u64), Image>;
type Found = (u64, u64, Option<Image>, Option<Image>);

/// What each revision holds, and the rows that its commit wrote.
#[derive(Clone)]
struct Facts(Vec<(Cells, BTreeSet<(u32, u64)>)>);

impl Facts {
    /// Adds a revision: the newest rows with `edit` applied.
    fn step(&mut self, edit: impl FnOnce(&mut Cells)) {
        let before = self.0.last().unwrap().0.clone();
        let mut now = before.clone();
        edit(&mut now);
        let keys = before.keys().chain(now.keys()).copied();
        // A row whose values did not change was written only if the edit says so
        // by being an UPDATE; every UPDATE here changes a value.
        let touched = keys
            .filter(|key| match (before.get(key), now.get(key)) {
                (Some(old), Some(new)) => old.iter().any(|(f, v)| {
                    new.get(f)
                        .is_some_and(|w| w != v && w.compare(v) != Some(Ordering::Equal))
                }),
                (old, new) => old.is_some() != new.is_some(),
            })
            .collect();
        self.0.push((now, touched));
    }

    fn head(&self) -> u64 {
        self.0.len() as u64 - 1
    }

    fn rows(&self, revision: u64, table: u32) -> impl Iterator<Item = (u64, &Image)> {
        let cells = self.0[revision as usize]
            .0
            .range((table, 0)..(table + 1, 0));
        cells.map(|(&(_, row), image)| (row, image))
    }
}

/// `version` as the columns of `revision` show it.
fn shaped(root: &Root, table: u32, revision: u64, version: &Version) -> Image {
    let then = root.catalog().at(Revision(revision)).unwrap();
    let found = project(version, then.table(TableId(table)).unwrap());
    let fields = found.fields.iter().map(|field| field.0);
    fields.zip(found.values).collect()
}

/// `changes_between` and `lookup` of `root` against the facts.
fn answers(root: &Root, facts: &Facts, tables: &[u32], case: &str) {
    let head = facts.head();
    for &table in tables {
        for from in 0..=head {
            for to in from..=head {
                let case = format!("{case}: table {table}, {from}..{to}");
                let mut changes =
                    root.changes_between(TableId(table), Revision(from), Revision(to));
                let mut found: Vec<Found> = Vec::new();
                while let Some(change) = changes.next().unwrap_or_else(|e| panic!("{case}: {e}")) {
                    let at = change.revision.0;
                    let before = change.before.map(|v| shaped(root, table, at - 1, &v));
                    let after = change.after.map(|v| shaped(root, table, at, &v));
                    found.push((change.id.0, at, before, after));
                }
                let mut expected: Vec<Found> = Vec::new();
                for at in from + 1..=to {
                    let (now, touched) = &facts.0[at as usize];
                    let before = &facts.0[at as usize - 1].0;
                    for key in touched.iter().filter(|key| key.0 == table) {
                        let images = (before.get(key).cloned(), now.get(key).cloned());
                        expected.push((key.1, at, images.0, images.1));
                    }
                }
                expected.sort_by_key(|change| (change.0, change.1));
                assert_eq!(found, expected, "{case}");
            }
        }
        let mut held: Vec<(u32, Value)> = Vec::new();
        for at in 0..=head {
            for (_, image) in facts.rows(at, table) {
                for (&field, value) in image.iter().filter(|(_, value)| !value.is_null()) {
                    if !held.contains(&(field, value.clone())) {
                        held.push((field, value.clone()));
                    }
                }
            }
        }
        for at in 0..=head {
            // Also a value that no row holds at `at`, of a column and type it has then.
            let then = root.catalog().at(Revision(at)).unwrap();
            let Some(then) = then.table(TableId(table)) else {
                continue;
            };
            for (field, value) in &held {
                let column = then.column_by_id(FieldId(*field));
                if column.is_none_or(|column| !value.fits(column.data_type)) {
                    continue;
                }
                let case = format!("{case}: table {table}, field {field} = {value} at {at}");
                let fields = [FieldId(*field)];
                let values = std::slice::from_ref(value);
                let found = root.lookup(TableId(table), &fields, values, Revision(at));
                let found = found.unwrap_or_else(|e| panic!("{case}: {e}"));
                let found = found.map(|v| (v.id.0, shaped(root, table, at, &v)));
                let mut holders = facts.rows(at, table);
                let first = holders.find(|(_, image)| image.get(field) == Some(value));
                assert_eq!(found, first.map(|(row, i)| (row, i.clone())), "{case}");
            }
        }
    }
}

/// Updates, moved keys, dropped, added and widened columns and dropped tables, as
/// `changes_between` and `lookup` answer them live, in a draft, after a reopen and
/// after a checkpoint.
#[test]
fn changes_and_lookup_cross_dropped_columns_and_tables() {
    const T: TableId = TableId(1);
    const G: TableId = TableId(3);
    const AGAIN: TableId = TableId(4);
    const TABLES: [u32; 4] = [1, 3, 4, 99];
    let big = Value::BigInt;
    let int = Value::Integer;
    let text = |t: &str| Value::Text(t.into());
    let image = |values: &[(u32, Value)]| -> Image { values.iter().cloned().collect() };
    let sim = disk();
    drop(create(&sim));
    let mut facts = Facts(vec![Default::default()]);
    let store_ = store(&sim);

    let columns = vec![
        column(1, "id", DataType::BigInt),
        column(2, "b", DataType::Text),
        column(3, "c", DataType::Integer),
    ];
    let key = Key {
        id: ConstraintId(2),
        primary: false,
        fields: vec![FieldId(1)],
    };
    commit(&store_, |s| {
        s.change(new_table(1, "t", columns, vec![key])).unwrap();
    });
    facts.step(|_| {});
    let rows = [(1, "one", 10), (2, "two", 20), (3, "three", 30)];
    let row = |(id, b, c): (i64, &str, i32)| vec![big(id), text(b), int(c)];
    commit(&store_, |s| {
        add_rows(s, T, &rows.map(row)).unwrap();
    });
    facts.step(|cells| {
        for (at, (id, b, c)) in (1..).zip(rows) {
            cells.insert((1, at), image(&[(1, big(id)), (2, text(b)), (3, int(c))]));
        }
    });
    commit(&store_, |s| {
        let images = vec![(RowId(1), row((1, "TWO", 10)))];
        s.update(T, images, &mut allow).unwrap();
    });
    facts.step(|cells| drop(cells.get_mut(&(1, 1)).unwrap().insert(2, text("TWO"))));
    commit(&store_, |s| {
        s.change(Change::DropColumn(T, FieldId(2))).unwrap();
    });
    facts.step(|cells| cells.values_mut().for_each(|row| drop(row.remove(&2))));
    commit(&store_, |s| {
        let columns = vec![column(1, "x", DataType::BigInt)];
        s.change(new_table(3, "g", columns, Vec::new())).unwrap();
    });
    facts.step(|_| {});
    commit(&store_, |s| {
        add_rows(s, G, &[vec![big(7)], vec![big(8)]]).unwrap();
    });
    facts.step(|cells| {
        cells.insert((3, 1), image(&[(1, big(7))]));
        cells.insert((3, 2), image(&[(1, big(8))]));
    });
    commit(&store_, |s| {
        s.update(G, vec![(RowId(1), vec![big(9)])], &mut allow)
            .unwrap();
    });
    facts.step(|cells| drop(cells.insert((3, 1), image(&[(1, big(9))]))));
    commit(&store_, |s| {
        s.change(Change::DropTable(G)).unwrap();
    });
    facts.step(|cells| cells.retain(|key, _| key.0 != 3));
    commit(&store_, |s| {
        let column = ColumnDef {
            default: Some(big(7)),
            missing: Some(big(7)),
            ..column(4, "d", DataType::BigInt)
        };
        s.change(Change::AddColumn { table: T, column }).unwrap();
    });
    facts.step(|cells| {
        cells
            .values_mut()
            .for_each(|row| drop(row.insert(4, big(7))))
    });
    commit(&store_, |s| {
        s.change(widen(T, 3, true)).unwrap();
    });
    facts.step(|cells| {
        for row in cells.values_mut() {
            let Value::Integer(c) = row[&3] else {
                panic!("not an INTEGER")
            };
            row.insert(3, big(c.into()));
        }
    });
    commit(&store_, |s| {
        let images = vec![
            (RowId(2), vec![big(4), big(20), big(7)]),
            (RowId(3), vec![big(3), big(31), big(7)]),
        ];
        s.update(T, images, &mut allow).unwrap();
    });
    facts.step(|cells| {
        cells.get_mut(&(1, 2)).unwrap().insert(1, big(4));
        cells.get_mut(&(1, 3)).unwrap().insert(3, big(31));
    });
    commit(&store_, |s| {
        s.delete(T, &[RowId(1)]).unwrap();
    });
    facts.step(|cells| drop(cells.remove(&(1, 1))));
    commit(&store_, |s| {
        let columns = vec![column(1, "x", DataType::BigInt)];
        s.change(new_table(4, "g", columns, Vec::new())).unwrap();
        add_rows(s, AGAIN, &[vec![big(1)]]).unwrap();
    });
    facts.step(|cells| drop(cells.insert((4, 1), image(&[(1, big(1))]))));

    answers(&store_.root(), &facts, &TABLES, "live");

    // A draft holds what the log does not: its own changes at its head.
    for drop_table in [false, true] {
        let mut staged = Staged::new(&store_.root());
        let images = vec![(RowId(2), vec![big(4), big(21), big(7)])];
        staged.update(T, images, &mut allow).unwrap();
        add_rows(&mut staged, T, &[vec![big(5), big(50), big(70)]]).unwrap();
        add_rows(&mut staged, T, &[vec![big(6), big(60), big(70)]]).unwrap();
        let images = vec![(RowId(4), vec![big(5), big(51), big(70)])];
        staged.update(T, images, &mut allow).unwrap();
        staged.delete(T, &[RowId(5)]).unwrap();
        let images = vec![(RowId(3), vec![big(3), big(32), big(7)])];
        staged.update(T, images, &mut allow).unwrap();
        staged.delete(T, &[RowId(3)]).unwrap();
        let mut drafted = facts.clone();
        if drop_table {
            staged.change(Change::DropTable(T)).unwrap();
            drafted.step(|cells| cells.retain(|key, _| key.0 != 1));
        } else {
            staged.change(Change::DropColumn(T, FieldId(4))).unwrap();
            drafted.step(|cells| {
                cells.insert((1, 4), image(&[(1, big(5)), (3, big(51))]));
                cells.get_mut(&(1, 2)).unwrap().insert(3, big(21));
                cells.remove(&(1, 3));
                cells.values_mut().for_each(|row| drop(row.remove(&4)));
            });
        }
        answers(staged.root(), &drafted, &TABLES, "draft");
    }
    drop(store_);

    let sim = sim.crash(None);
    let store_ = store(&sim);
    answers(&store_.root(), &facts, &TABLES, "reopened");
    store_.checkpoint().unwrap();
    drop(store_);
    answers(&store(&sim).root(), &facts, &TABLES, "checkpointed");
}

#[test]
fn a_prepared_query_runs_at_any_snapshot() {
    let sim = disk();
    let database = create(&sim);
    shop(&database);
    exec(&database, "CREATE TABLE other (a BIGINT)");
    let mut session = database.session();
    const QUERY: &str = "SELECT class, units FROM usage ORDER BY class";
    let run_it = |session: &mut Session<'_>, prepared: &boundsdb::Prepared| {
        let Outcome::Rows(rows) = session.execute_prepared(prepared, &[])? else {
            panic!("not rows");
        };
        Ok::<_, Error>(rows.rows.len())
    };
    // Prepared on an old snapshot, run at the head.
    session.begin_at(Revision(2)).unwrap();
    let old = session.prepare(QUERY).unwrap();
    session.rollback().unwrap();
    assert_eq!(run_it(&mut session, &old).unwrap(), 3);
    // Prepared at the head, run on an old snapshot.
    let new = session.prepare(QUERY).unwrap();
    session.begin_at(Revision(2)).unwrap();
    assert_eq!(run_it(&mut session, &new).unwrap(), 3);
    session.rollback().unwrap();
    // Another table under the same name is not the same table, at any snapshot.
    exec(&database, "DROP TABLE usage");
    session.begin_at(Revision(2)).unwrap();
    assert_eq!(run_it(&mut session, &old).unwrap(), 3);
    session.rollback().unwrap();
    shop(&database);
    let error = run_it(&mut session, &old).unwrap_err();
    assert_eq!(error.code, ErrorCode::SchemaChanged, "{error}");
    session.begin_at(Revision(2)).unwrap();
    assert_eq!(run_it(&mut session, &old).unwrap(), 3);
}

#[test]
fn a_widened_key_stays_unique() {
    let sim = disk();
    let database = create(&sim);
    exec(&database, "CREATE TABLE k (a INTEGER PRIMARY KEY)");
    exec(
        &database,
        "CREATE TABLE u (x INTEGER, y BIGINT, UNIQUE (x, y))",
    );
    exec(&database, "INSERT INTO k VALUES (5)");
    exec(&database, "INSERT INTO u VALUES (5, 1)");
    drop(database);
    let live = store(&sim);
    let (k, u) = {
        let root = live.root();
        let id = |name| root.catalog().find(name).unwrap().id;
        (id("k"), id("u"))
    };
    commit(&live, |s| {
        s.change(widen(k, 1, false)).unwrap();
        s.change(widen(u, 1, true)).unwrap();
    });
    let five = Value::BigInt(5);
    for (table, row) in [
        (k, vec![five.clone()]),
        (u, vec![five.clone(), Value::BigInt(1)]),
    ] {
        let mut staged = Staged::new(&live.root());
        let error = add_rows(&mut staged, table, &[row]).unwrap_err();
        assert_eq!(error.code, ErrorCode::ConstraintViolation, "{error}");
    }
    let root = live.root();
    let found = root.lookup(
        k,
        &[FieldId(1)],
        std::slice::from_ref(&five),
        root.revision(),
    );
    assert_eq!(found.unwrap().map(|v| v.id), Some(RowId(1)));
    drop(live);
    let database = open(&sim.crash(None));
    let mut session = database.session();
    for sql in ["INSERT INTO k VALUES (5)", "INSERT INTO u VALUES (5, 1)"] {
        refused(&mut session, sql, ErrorCode::ConstraintViolation);
    }
    run(&mut session, "INSERT INTO k VALUES (6)");
    run(&mut session, "INSERT INTO u VALUES (5, 2)");
}

#[test]
fn a_default_in_create_table_survives_a_reopen() {
    let sim = disk();
    drop(create(&sim));
    let live = store(&sim);
    let defaulted = ColumnDef {
        nullable: false,
        default: Some(Value::Integer(7)),
        ..column(2, "c", DataType::Integer)
    };
    let columns = vec![column(1, "a", DataType::BigInt), defaulted];
    commit(&live, |s| {
        s.change(new_table(1, "d", columns, Vec::new())).unwrap();
    });
    let default = |root: &Root| {
        let table = root.catalog().find("d").unwrap();
        table.columns[1].default.clone()
    };
    assert_eq!(default(&live.root()), Some(Value::Integer(7)));
    drop(live);
    let sim = sim.crash(None);
    assert_eq!(default(&store(&sim).root()), Some(Value::Integer(7)));
    // An INSERT and a load that leave the column out store it.
    let database = open(&sim);
    let mut session = database.session();
    run(&mut session, "INSERT INTO d (a) VALUES (1)");
    let mut rows = [vec![Value::BigInt(2)]].into_iter();
    session.load("d", &["a"], &mut rows).unwrap();
    let seven = |a| vec![Value::BigInt(a), Value::Integer(7)];
    assert_eq!(
        self::rows(&mut session, "SELECT a, c FROM d ORDER BY a"),
        [seven(1), seven(2)]
    );
}

/// A read converts each row that it gives out once, however many commits changed
/// the rows beside it.
#[test]
fn reads_after_drop_column_stay_linear() {
    const ROWS: u64 = 8_000;
    let sim = disk();
    let database = create(&sim);
    exec(&database, "CREATE TABLE t (p BIGINT, a BIGINT, b BIGINT)");
    let mut session = database.session();
    let mut rows = (0..ROWS).map(|n| {
        let parity = Value::BigInt((n % 2) as i64);
        vec![parity, Value::BigInt(0), Value::BigInt(0)]
    });
    session.load("t", &["p", "a", "b"], &mut rows).unwrap();
    run(&mut session, "UPDATE t SET a = 1");
    run(&mut session, "UPDATE t SET a = 2 WHERE p = 1");
    run(&mut session, "ALTER TABLE t DROP COLUMN b");
    let count =
        |session: &mut Session<'_>| self::rows(session, "SELECT COUNT(*) FROM t WHERE a = 2");
    let half = vec![vec![Value::BigInt(ROWS as i64 / 2)]];
    let check = |database: &Database, at: Option<u64>| {
        let mut session = database.session();
        if let Some(at) = at {
            session.begin_at(Revision(at)).unwrap();
        }
        let before = database.rows_converted();
        assert_eq!(count(&mut session), half, "{at:?}");
        let converted = database.rows_converted() - before;
        assert!(converted <= ROWS, "{at:?}: {converted}");
        converted
    };
    // Live, the rows still hold the dropped column.
    assert_eq!(check(&database, None), ROWS);
    check(&database, Some(4));
    drop(database);
    let database = open(&sim);
    check(&database, None);
    // Loaded without it, an older revision reads it as absent.
    assert_eq!(check(&database, Some(4)), ROWS);
}

/// An image of a draft stays charged while its block is in memory.
#[test]
fn a_draft_of_overlapping_updates_is_refused_at_the_limit() {
    let sim = disk();
    let database = create(&sim);
    exec(&database, "CREATE TABLE t (id BIGINT, a TEXT)");
    let values: Vec<String> = (0..200).map(|n| format!("({n}, '')")).collect();
    exec(
        &database,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    );
    drop(database);
    let limits = StoreLimits {
        max_store_bytes: 10_000_000,
        ..StoreLimits::default()
    };
    let database = open_with(&sim, limits, HistoryLimits::default());
    let text = "x".repeat(10_000);
    let mut session = database.session();
    // Every row again and again: a block that no row uses is freed.
    session.begin(None).unwrap();
    for _ in 0..30 {
        run(&mut session, &format!("UPDATE t SET a = '{text}'"));
    }
    session.commit().unwrap();
    let held = database.held_bytes();
    assert!(held < 10_000_000, "{held}");
    // One row of each block stays in use, and so does its block.
    session.begin(None).unwrap();
    let mut statements = 0;
    let error = loop {
        let sql = format!("UPDATE t SET a = '{text}' WHERE id >= {statements}");
        match session.execute(&sql, &[]) {
            Ok(_) => statements += 1,
            Err(error) => break error,
        }
        assert!(statements < 200, "no refusal");
    };
    over(Err(error), "MAX_HELD_BYTES");
    // The blocks of 200, 199, ... rows of 10,000 bytes: the fifth passes 10 MB.
    assert!(statements < 5, "{statements}");
    session.rollback().unwrap();
    drop(database);

    // A delete gives back what its draft updated: as much as a delete alone holds,
    // also after many rows that are inserted, updated and removed in one transaction.
    let vfs = Arc::new(sim.clone());
    let store_ = Store::open(vfs, Path::new(DB), limits).unwrap();
    let t = store_.root().catalog().find("t").unwrap().id;
    let row = |text: &str| vec![Value::BigInt(0), Value::Text(text.into())];
    let long = "x".repeat(500_000);
    let mut removed = Staged::new(&store_.root());
    removed.delete(t, &[RowId(1)]).unwrap();
    let mut staged = Staged::new(&store_.root());
    staged
        .update(t, vec![(RowId(1), row(&long))], &mut allow)
        .unwrap();
    staged.delete(t, &[RowId(1)]).unwrap();
    assert_eq!(staged.root().bytes(), removed.root().bytes());
    for id in 201..231 {
        add_rows(&mut staged, t, &[row("")]).unwrap();
        staged
            .update(t, vec![(RowId(id), row(&long))], &mut allow)
            .unwrap();
        staged.delete(t, &[RowId(id)]).unwrap();
    }
}

/// Every write of a transaction is in its commit, and a refused one in none.
#[test]
fn a_commit_holds_each_write_and_no_refused_one() {
    let sim = disk();
    let database = create(&sim);
    shop(&database);
    let mut session = database.session();
    session.begin(None).unwrap();
    for sql in [
        "INSERT INTO usage (class, units) VALUES ('X', 1)",
        "UPDATE usage SET units = 2 WHERE class = 'X'",
        "UPDATE usage SET units = 181 WHERE class = 'H'",
        "UPDATE usage SET units = 182 WHERE class = 'H'",
    ] {
        run(&mut session, sql);
    }
    assert_eq!(session.commit().unwrap(), Revision(3));
    let mut now = expected([("H", 182), ("L", 220), ("M", 600)]);
    now.push(vec![Value::Text("X".into()), Value::BigInt(2)]);
    assert_eq!(units(&mut session), now);

    exec(&database, "CREATE TABLE c (n BIGINT CHECK (n >= 0))");
    exec(&database, "INSERT INTO c VALUES (1)");
    for (sql, code) in [
        ("UPDATE c SET n = -1", ErrorCode::ConstraintViolation),
        (
            "UPDATE usage SET class = 'Z' WHERE class = 'H'",
            ErrorCode::Unsupported,
        ),
    ] {
        refused(&mut session, sql, code);
        assert_eq!(database.revision(), Revision(5), "{sql}");
        let one = [vec![Value::BigInt(1)]];
        assert_eq!(rows(&mut session, "SELECT n FROM c"), one, "{sql}");
        assert_eq!(units(&mut session), now, "{sql}");
    }
    drop(database);
    let database = open(&sim.crash(None));
    let mut session = database.session();
    assert_eq!(units(&mut session), now);
    session.begin_at(Revision(2)).unwrap();
    assert_eq!(units(&mut session), expected(BEFORE));
}

/// The rows of `t` as SQL reads them, and how many it counts.
fn everything(database: &Database, at: Option<u64>) -> (Vec<Vec<Value>>, Vec<Vec<Value>>) {
    let mut session = database.session();
    if let Some(at) = at {
        session.begin_at(Revision(at)).unwrap();
    }
    let all = rows(&mut session, "SELECT * FROM t");
    (all, rows(&mut session, "SELECT COUNT(*) FROM t"))
}

#[test]
fn rows_outlive_every_column_they_were_stored_with() {
    const T: TableId = TableId(1);
    let big = Value::BigInt;
    let seven = |n: usize| {
        let count = vec![vec![big(n as i64)]];
        (vec![vec![big(7)]; n], count)
    };
    for (updated, checkpoint) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("updated {updated}, checkpoint {checkpoint}");
        let sim = disk();
        drop(create(&sim));
        let store_ = store(&sim);
        commit(&store_, |s| {
            let columns = vec![column(1, "a", DataType::BigInt)];
            s.change(new_table(1, "t", columns, Vec::new())).unwrap();
            add_rows(s, T, &[vec![big(1)], vec![big(2)], vec![big(3)]]).unwrap();
        });
        // An image from before the added column stores nothing after the drop.
        if updated {
            commit(&store_, |s| {
                s.update(T, vec![(RowId(2), vec![big(20)])], &mut allow)
                    .unwrap();
            });
        }
        commit(&store_, |s| {
            let column = ColumnDef {
                default: Some(big(7)),
                missing: Some(big(7)),
                ..column(2, "b", DataType::BigInt)
            };
            s.change(Change::AddColumn { table: T, column }).unwrap();
        });
        commit(&store_, |s| {
            s.change(Change::DropColumn(T, FieldId(1))).unwrap();
        });
        let before = store_.root().revision().0 - 2;
        if checkpoint {
            store_.checkpoint().unwrap();
        }
        drop(store_);

        let database = open(&sim);
        assert_eq!(everything(&database, None), seven(3), "{case}");
        let old = [1, if updated { 20 } else { 2 }, 3].map(|a| vec![big(a)]);
        let count = vec![vec![big(3)]];
        assert_eq!(
            everything(&database, Some(before)),
            (old.to_vec(), count),
            "{case}"
        );
        drop(database);

        // The rows still take writes, in a draft and once more after a reopen.
        let store_ = store(&sim);
        let root = store_.root();
        let mut changes = root.changes_between(T, Revision(0), root.revision());
        let mut found = 0;
        while changes.next().unwrap().is_some() {
            found += 1;
        }
        assert_eq!(found, 3 + u64::from(updated), "{case}");
        let mut chosen = root.rows(T, &[RowId(2)]);
        assert_eq!(chosen.next().unwrap().unwrap().id, RowId(2), "{case}");
        let found = root.lookup(T, &[FieldId(2)], &[big(7)], root.revision());
        assert_eq!(found.unwrap().unwrap().id, RowId(1), "{case}");
        commit(&store_, |s| {
            s.update(T, vec![(RowId(1), vec![big(8)])], &mut allow)
                .unwrap();
            s.delete(T, &[RowId(2)]).unwrap();
            add_rows(s, T, &[vec![big(9)]]).unwrap();
        });
        drop(store_);
        let now = vec![vec![big(8)], vec![big(7)], vec![big(9)]];
        assert_eq!(
            everything(&open(&sim), None),
            (now, vec![vec![big(3)]]),
            "{case}"
        );
    }
}

/// A store whose table `t` has a TEXT column `a`, an INTEGER column `b` and a unique
/// index 2 on `on`, and one row of 'a' and `b`.
fn indexed(on: &[u32], b: Value) -> (Sim, Store) {
    let sim = disk();
    drop(create(&sim));
    let store_ = store(&sim);
    commit(&store_, |s| {
        let columns = vec![
            column(1, "a", DataType::Text),
            column(2, "b", DataType::Integer),
        ];
        s.change(new_table(1, "t", columns, Vec::new())).unwrap();
        s.change(unique_index(2, on)).unwrap();
        add_rows(s, TableId(1), &[vec![Value::Text("a".into()), b]]).unwrap();
    });
    (sim, store_)
}

fn unique_index(id: u32, on: &[u32]) -> Change {
    Change::CreateIndex(Index {
        id,
        table: TableId(1),
        unique: true,
        name: "i".into(),
        fields: on.iter().map(|&field| FieldId(field)).collect(),
    })
}

#[test]
fn a_dropped_unique_index_binds_no_later_row_of_its_transaction() {
    const T: TableId = TableId(1);
    let row = || vec![Value::Text("a".into()), Value::Null];
    let (sim, store_) = indexed(&[1], Value::Null);
    let indexed_bytes = store_.root().bytes();
    // Created, dropped and created again, the index is charged once and still binds.
    commit(&store_, |s| {
        for id in [3, 4] {
            s.change(Change::DropIndex(id - 1)).unwrap();
            s.change(unique_index(id, &[1])).unwrap();
        }
        let error = add_rows(s, T, &[row()]).unwrap_err();
        assert_eq!(error.code, ErrorCode::ConstraintViolation, "{error}");
        assert_eq!(s.root().bytes(), indexed_bytes);
    });
    assert_eq!(store_.root().bytes(), indexed_bytes);
    commit(&store_, |s| {
        s.change(Change::DropIndex(4)).unwrap();
        add_rows(s, T, &[row()]).unwrap();
        s.update(T, vec![(RowId(1), row())], &mut allow).unwrap();
    });
    drop(store_);
    assert_eq!(store(&sim).root().row_count(T), 2);
}

#[test]
fn dropping_an_index_and_its_column_keeps_the_charge() {
    const T: TableId = TableId(1);
    for b in [Value::Null, Value::Integer(5)] {
        let charge = |together: bool| {
            let (_, store_) = indexed(&[1, 2], b.clone());
            if together {
                let mut staged = Staged::new(&store_.root());
                staged.change(Change::DropIndex(2)).unwrap();
                staged.change(Change::DropColumn(T, FieldId(2))).unwrap();
                let drafted = staged.root().bytes();
                store_.commit(TransactionId([9; 16]), staged).unwrap();
                assert_eq!(store_.root().bytes(), drafted, "{b:?}");
            } else {
                commit(&store_, |s| s.change(Change::DropIndex(2)).unwrap());
                commit(&store_, |s| {
                    s.change(Change::DropColumn(T, FieldId(2))).unwrap();
                });
            }
            store_.root().bytes()
        };
        assert_eq!(charge(true), charge(false), "{b:?}");
    }
}

/// What old rows read as is part of their keys, so a changed missing value moves them.
#[test]
fn a_changed_missing_value_moves_the_keys_of_the_rows_that_lack_the_column() {
    const T: TableId = TableId(1);
    let missing = |value: Option<&str>| Change::ColumnState {
        table: T,
        field: FieldId(2),
        data_type: DataType::Text,
        nullable: true,
        default: None,
        missing: value.map(|text| Value::Text(text.into())),
    };
    let row = |a: i64, b: Value| vec![Value::BigInt(a), b];
    let text = |b: &str| Value::Text(b.into());
    let sim = disk();
    drop(create(&sim));
    let store_ = store(&sim);
    commit(&store_, |s| {
        let columns = vec![column(1, "a", DataType::BigInt)];
        s.change(new_table(1, "t", columns, Vec::new())).unwrap();
        add_rows(s, T, &[vec![Value::BigInt(1)]]).unwrap();
    });
    // Row 1 is from before the column, row 2 holds a NULL of its own.
    commit(&store_, |s| {
        let column = column(2, "b", DataType::Text);
        s.change(Change::AddColumn { table: T, column }).unwrap();
        s.change(unique_index(2, &[2])).unwrap();
        add_rows(s, T, &[row(2, Value::Null)]).unwrap();
    });
    let without = store_.root().bytes();
    let long = "k".repeat(1000);
    commit(&store_, |s| s.change(missing(Some(&long))).unwrap());
    // The missing value in the catalog, and the entry that row 1 now has.
    let root = store_.root();
    assert_eq!(root.bytes(), without + 1000 + (64 + 64 + 1000));
    let found = root.lookup(T, &[FieldId(2)], &[text(&long)], root.revision());
    assert_eq!(found.unwrap().unwrap().id, RowId(1));
    let mut staged = Staged::new(&root);
    let error = add_rows(&mut staged, T, &[row(9, text(&long))]).unwrap_err();
    assert_eq!(error.code, ErrorCode::ConstraintViolation, "{error}");
    // No more is given back than was taken, also beside a replaced image.
    let image = vec![(RowId(2), row(2, text(&"q".repeat(900))))];
    staged.update(T, image, &mut allow).unwrap();
    staged.delete(T, &[RowId(1)]).unwrap();
    let image = vec![(RowId(2), row(2, Value::Null))];
    staged.update(T, image, &mut allow).unwrap();
    let mut plain = Staged::new(&root);
    plain.delete(T, &[RowId(1)]).unwrap();
    let image = vec![(RowId(2), row(2, Value::Null))];
    plain.update(T, image, &mut allow).unwrap();
    assert_eq!(staged.root().bytes(), plain.root().bytes());
    commit(&store_, |s| s.change(missing(None)).unwrap());
    assert_eq!(store_.root().bytes(), without);
    commit(&store_, |s| {
        add_rows(s, T, &[row(3, text("x"))]).unwrap();
    });
    // Row 1 would read what row 3 holds.
    let refused = Staged::new(&store_.root()).change(missing(Some("x")));
    assert_eq!(refused.unwrap_err().code, ErrorCode::ConstraintViolation);
}
