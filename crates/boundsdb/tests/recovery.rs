//! Crashes over a simulated disk. What must be there after one is derived from
//! what the process was told, never from what the next open returns.
//!
//! A file system that failed to take metadata is stopped until the next mount.
#![cfg(feature = "fault-injection")]

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::thread;
use std::time::Instant;

use boundsdb::{
    Database, DatabaseId, Error, ErrorCode, NoticeKind, Outcome, Revision, StoreLimits,
    TransactionId, Value,
};
use boundsdb_store::Vfs;
use boundsdb_store::boot::Boot;
use boundsdb_store::sim::{Entries, FAULTS, Fault, Image, Kept, Loss, Sim, Step};
use boundsdb_wal::Frontier;

const DB: &str = "/p/db";
const LOG: &str = "/p/db/log-00000001";

fn disk() -> Sim {
    let sim = Sim::new();
    sim.add_dir(Path::new("/p"));
    sim
}

fn init(sim: &Sim) -> Result<Database, Error> {
    let vfs = Arc::new(sim.clone());
    Database::init_with(
        Path::new(DB),
        vfs,
        StoreLimits::default(),
        DatabaseId([1; 16]),
    )
}

fn open(sim: &Sim) -> Result<Database, Error> {
    let vfs = Arc::new(sim.clone());
    Database::open_with(Path::new(DB), vfs, StoreLimits::default())
}

fn id(n: u8) -> TransactionId {
    TransactionId([n; 16])
}

/// Commit `n`: the first one of a store creates the table, which has no key, and
/// each later one adds two rows that name it.
fn commit(database: &Database, n: u8) -> Result<Revision, Error> {
    let mut session = database.session();
    session.begin(Some(id(n)))?;
    let sql = if database.revision().0 == 0 {
        "CREATE TABLE t (id BIGINT, name TEXT)".to_string()
    } else {
        let first = u32::from(n) * 100;
        format!(
            "INSERT INTO t VALUES ({first}, 'n{n}'), ({}, NULL)",
            first + 1
        )
    };
    session.execute(&sql, &[])?;
    session.commit()
}

fn table(database: &Database) -> Vec<Vec<Value>> {
    let sql = "SELECT id, name FROM t ORDER BY id";
    let Outcome::Rows(rows) = database.session().execute(sql, &[]).unwrap() else {
        panic!("not rows");
    };
    rows.rows.iter().map(|row| row.to_vec()).collect()
}

/// Every identity that a test commits.
const IDS: [u8; 9] = [1, 2, 3, 4, 5, 10, 11, 20, 21];

/// What the processes so far were told.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
struct Model {
    /// `init` returned.
    made: bool,
    /// The acknowledged commits, in the order of their revisions.
    acked: Vec<u8>,
    /// A commit that failed or was stopped: whole or absent.
    doubtful: Option<u8>,
    /// The revision of the newest acknowledged checkpoint.
    checkpoint: u64,
    /// The highest revision that a checkpoint was asked for.
    asked: u64,
}

/// An opened store holds every acknowledged commit once, the doubtful one whole
/// or not at all, and nothing else. What it shows now has been told.
fn check(sim: &Sim, database: &Database, model: &mut Model, case: &str) {
    let revision = database.revision().0;
    if let Some(doubtful) = model.doubtful.take()
        && revision == model.acked.len() as u64 + 1
    {
        model.acked.push(doubtful);
    }
    assert_eq!(revision, model.acked.len() as u64, "{case}: {model:?}");
    for n in IDS {
        let found = database.transaction_status(id(n)).unwrap();
        let at = model.acked.iter().position(|&acked| acked == n);
        let expected = at.map(|at| Revision(at as u64 + 1));
        assert_eq!(found, expected, "{case}: identity {n} of {model:?}");
    }
    if revision > 0 {
        let mut added = model.acked[1..].to_vec();
        added.sort_unstable();
        let rows: Vec<Vec<Value>> = added
            .iter()
            .flat_map(|&n| {
                let first = i64::from(n) * 100;
                let name = Value::Text(format!("n{n}"));
                [
                    vec![Value::BigInt(first), name],
                    vec![Value::BigInt(first + 1), Value::Null],
                ]
            })
            .collect();
        assert_eq!(table(database), rows, "{case}");
    }

    let health = database.health();
    let checkpoint = health.checkpoint_revision.0;
    assert!(
        model.checkpoint <= checkpoint && checkpoint <= model.asked,
        "{case}: checkpoint {checkpoint} of {model:?}"
    );
    model.checkpoint = checkpoint;
    let log = sim.read(Path::new(LOG)).unwrap();
    assert_eq!(log.len() as u64, health.log_bytes, "{case}");
}

/// After an open and before any write: no leftover, and the checkpoint files are
/// the ones that the boot slots name.
fn tidy(sim: &Sim, case: &str) {
    let files = sim.files(Path::new(DB));
    assert!(
        !files.keys().any(|name| name.starts_with("tmp-")),
        "{case}: {:?}",
        files.keys()
    );
    let named: Vec<String> = ["boot-0", "boot-1"]
        .iter()
        .map(|name| Boot::decode(&files[*name]).unwrap())
        .filter(|slot| slot.checkpoint_revision.0 > 0)
        .map(|slot| format!("checkpoint-{:016x}", slot.generation))
        .collect();
    let found: Vec<&String> = files
        .keys()
        .filter(|name| name.starts_with("checkpoint-"))
        .collect();
    assert_eq!(found.len(), named.len(), "{case}: {found:?} {named:?}");
    assert!(named.iter().all(|name| files.contains_key(name)), "{case}");
}

/// One commit of a process that may fail at any operation.
fn try_commit(database: &Database, n: u8, model: &mut Model, case: &str) {
    match commit(database, n) {
        Ok(revision) => {
            assert_eq!(revision.0, model.acked.len() as u64 + 1, "{case}");
            model.acked.push(n);
            // An earlier failure that left the store writable left nothing.
            model.doubtful = None;
        }
        Err(error) => match error.code {
            ErrorCode::ReadOnly => {}
            ErrorCode::IoError | ErrorCode::CommitUnknown => {
                let found = database.transaction_status(id(n));
                match found {
                    // It failed before its write, so it is certainly absent.
                    Ok(found) => assert_eq!(
                        (found, error.code),
                        (None, ErrorCode::IoError),
                        "{case}: {error}"
                    ),
                    Err(e) => {
                        assert_eq!(e.code, ErrorCode::CommitUnknown, "{case}: {e}");
                        model.doubtful = Some(n);
                    }
                }
            }
            _ => panic!("{case}: {error}"),
        },
    }
}

fn try_checkpoint(database: &Database, model: &mut Model, case: &str) {
    model.asked = model.acked.len() as u64;
    match database.checkpoint() {
        Ok(revision) => {
            assert_eq!(revision.0, model.asked, "{case}");
            model.checkpoint = revision.0;
        }
        Err(error) => assert!(
            matches!(error.code, ErrorCode::IoError | ErrorCode::ReadOnly),
            "{case}: {error}"
        ),
    }
}

/// An open of a process under a fault, tried once more when it fails.
fn try_open(sim: &Sim, model: &mut Model, case: &str) -> Option<Database> {
    for _ in 0..2 {
        match open(sim) {
            Ok(database) => {
                check(sim, &database, model, case);
                return Some(database);
            }
            Err(error) => {
                let unfinished = !model.made && error.code == ErrorCode::NotADatabase;
                assert!(
                    unfinished || error.code == ErrorCode::IoError,
                    "{case}: {error}"
                );
                assert_eq!(error.revision, None, "{case}");
                if sim.is_dead() {
                    break;
                }
            }
        }
    }
    None
}

/// The first process: init, commits, checkpoints, one of which removes an older
/// file, and an open in between.
fn history(sim: &Sim, model: &mut Model, case: &str) {
    let Ok(database) = init(sim) else { return };
    model.made = true;
    let mut database = Some(database);
    // 0 is a checkpoint and `None` closes and opens again.
    let steps = [
        Some(1),
        Some(2),
        Some(0),
        Some(3),
        None,
        Some(4),
        Some(0),
        Some(5),
        Some(0),
    ];
    for step in steps {
        if sim.is_dead() {
            return;
        }
        let Some(n) = step else {
            drop(database.take());
            database = try_open(sim, model, case);
            continue;
        };
        let Some(database) = &database else { return };
        match n {
            0 => try_checkpoint(database, model, case),
            n => try_commit(database, n, model, case),
        }
    }
}

/// The second process: open, and then the writes of a user.
fn second(sim: &Sim, model: &mut Model, case: &str) {
    let Some(database) = try_open(sim, model, case) else {
        return;
    };
    for n in [10, 0, 11] {
        if sim.is_dead() {
            return;
        }
        match n {
            0 => try_checkpoint(&database, model, case),
            n => try_commit(&database, n, model, case),
        }
    }
}

/// Without faults: the store opens, unless its init was never reported, takes
/// the doubtful commit again under its identity, goes on, and keeps it all
/// through a power loss.
fn goes_on(sim: &Sim, mut model: Model, case: &str) {
    let sim = sim.crash(None).mounted();
    sim.set_free(None);
    let doubtful = model.doubtful;
    let database = match open(&sim) {
        Ok(database) => database,
        Err(error) => {
            assert!(
                !model.made && error.code == ErrorCode::NotADatabase,
                "{case}: {error}"
            );
            return;
        }
    };
    tidy(&sim, case);
    check(&sim, &database, &mut model, case);
    if let Some(n) = doubtful {
        if model.acked.contains(&n) {
            let error = commit(&database, n).unwrap_err();
            assert_eq!(error.code, ErrorCode::DuplicateTransaction, "{case}");
        } else {
            commit(&database, n).unwrap_or_else(|e| panic!("{case}: retry: {e}"));
            model.acked.push(n);
        }
    }
    for n in [20, 21] {
        let revision = commit(&database, n).unwrap_or_else(|e| panic!("{case}: {e}"));
        model.acked.push(n);
        assert_eq!(revision.0, model.acked.len() as u64, "{case}");
        model.asked = revision.0;
        let written = database.checkpoint();
        model.checkpoint = written.unwrap_or_else(|e| panic!("{case}: {e}")).0;
    }
    drop(database);
    let sim = sim.crash(Some(Loss::TOTAL));
    let database = open(&sim).unwrap_or_else(|e| panic!("{case}: after a power loss: {e}"));
    check(&sim, &database, &mut model, case);
}

/// The disk as the next process can find it, without a power loss and with each
/// kind of one.
fn outcomes(sim: &Sim) -> impl Iterator<Item = (Option<Loss>, Sim)> {
    std::iter::once(None)
        .chain(Loss::all().map(Some))
        .map(|loss| (loss, sim.crash(loss)))
}

struct Crash {
    sim: Sim,
    model: Model,
    case: String,
}

/// Runs `run` once for every operation that it makes and every kind of fault,
/// and returns the boundaries tried, with the operation that each one hit, and
/// the distinct states left behind.
fn crashes(
    from: &Sim,
    model: &Model,
    case: &str,
    seen: &mut HashSet<(Image, Model)>,
    run: fn(&Sim, &mut Model, &str),
) -> (Vec<(Fault, &'static str)>, Vec<Crash>) {
    let (mut boundaries, mut found) = (Vec::new(), Vec::new());
    for fault in FAULTS {
        for after in 0.. {
            let sim = from.crash(None);
            sim.arm(after, fault);
            let mut model = model.clone();
            let case = format!("{case}; {fault:?} at {after}");
            run(&sim, &mut model, &case);
            let report = sim.disarm();
            if !report.fired {
                break;
            }
            boundaries.push((fault, report.op));
            keep(outcomes(&sim), &model, &case, seen, &mut found);
        }
    }
    (boundaries, found)
}

/// Takes the states that were not seen before.
fn keep(
    outcomes: impl Iterator<Item = (Option<Loss>, Sim)>,
    model: &Model,
    case: &str,
    seen: &mut HashSet<(Image, Model)>,
    found: &mut Vec<Crash>,
) {
    for (loss, sim) in outcomes {
        if seen.insert((sim.state_key(), model.clone())) {
            let case = format!("{case}, {loss:?}");
            let model = model.clone();
            found.push(Crash { sim, model, case });
        }
    }
}

/// The outcomes of a power loss beyond those of `outcomes`.
fn further(sim: &Sim) -> impl Iterator<Item = (Option<Loss>, Sim)> {
    Loss::further(sim.unsynced_entries()).map(|loss| (Some(loss), sim.crash(Some(loss))))
}

fn first_crashes() -> (Vec<(Fault, &'static str)>, Vec<Crash>) {
    let mut seen = HashSet::new();
    crashes(&disk(), &Model::default(), "first", &mut seen, history)
}

/// Runs `one` over all of `states` on a few threads.
fn each(states: &[Crash], one: impl Fn(&Crash) + Sync) {
    let next = AtomicUsize::new(0);
    let threads = thread::available_parallelism().map_or(1, |n| n.get().min(5));
    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while let Some(state) = states.get(next.fetch_add(1, SeqCst)) {
                    one(state);
                }
            });
        }
    });
}

/// Every kind of operation of the disk but the cut.
const OPERATIONS: [&str; 18] = [
    "resolve",
    "mkdir",
    "create",
    "open",
    "lock",
    "length",
    "read",
    "write",
    "sync",
    "rename",
    "remove",
    "list",
    "sync_dir",
    "keep_mode",
    "open_dir",
    "save_all",
    "identity",
    "place",
];

#[test]
fn every_boundary_opens_a_legal_prefix() {
    let start = Instant::now();
    // Without a fault, so that the history itself is known to run whole.
    let sim = disk();
    let mut model = Model::default();
    history(&sim, &mut model, "no fault");
    assert_eq!(model.acked, [1, 2, 3, 4, 5]);
    assert_eq!(model.checkpoint, 5);
    for (loss, sim) in outcomes(&sim) {
        goes_on(&sim, model.clone(), &format!("no fault, {loss:?}"));
    }
    let (boundaries, states) = first_crashes();
    each(&states, |crash| {
        goes_on(&crash.sim, crash.model.clone(), &crash.case)
    });
    // Every kind of fault hit every kind of operation that the history makes.
    // A log is cut only after an earlier failure: the two-fault runs of
    // `stricter_disk_keeps_a_legal_prefix` stop there.
    let took: HashSet<(Fault, &str)> = boundaries.iter().copied().collect();
    for fault in FAULTS {
        for op in OPERATIONS {
            assert!(took.contains(&(fault, op)), "{fault:?} never hit {op}");
        }
    }
    let boundaries = boundaries.len();
    assert!(boundaries > 100 && states.len() > 100);
    println!(
        "{boundaries} boundaries, {} distinct crash states, {:?}",
        states.len(),
        start.elapsed()
    );
}

#[test]
fn two_crash_sequences_keep_acknowledged_loads() {
    let start = Instant::now();
    let (_, states) = first_crashes();
    let (pairs, after) = (AtomicUsize::new(0), AtomicUsize::new(0));
    each(&states, |crash| {
        let mut seen = HashSet::new();
        let (boundaries, left) = crashes(&crash.sim, &crash.model, &crash.case, &mut seen, second);
        pairs.fetch_add(boundaries.len(), SeqCst);
        after.fetch_add(left.len(), SeqCst);
        for state in left {
            goes_on(&state.sim, state.model, &state.case);
        }
    });
    let (pairs, after) = (pairs.into_inner(), after.into_inner());
    assert!(pairs > 1000 && after > 1000);
    println!(
        "{pairs} two-crash sequences from {} states, {after} states after the second crash, {:?}",
        states.len(),
        start.elapsed()
    );
}

/// The index of the first operation `op` on a name that starts with `name`.
fn step(steps: &[Step], op: &str, name: &str) -> usize {
    let found = steps
        .iter()
        .position(|s| s.op == op && s.name.starts_with(name));
    found.unwrap_or_else(|| panic!("no {op} of {name} in {steps:?}"))
}

/// A closed store after the commits `1..=n`.
fn committed(n: u8) -> Sim {
    let sim = disk();
    let database = init(&sim).unwrap();
    for n in 1..=n {
        commit(&database, n).unwrap();
    }
    drop(database);
    sim.crash(None)
}

fn path(name: &str) -> std::path::PathBuf {
    Path::new(DB).join(name)
}

fn damage(sim: &Sim, name: &str) {
    let mut bytes = sim.read(&path(name)).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    sim.put(&path(name), &bytes);
}

fn log_length(sim: &Sim) -> usize {
    sim.read(Path::new(LOG)).unwrap().len()
}

fn cut_log(sim: &Sim, length: usize) {
    let log = sim.read(Path::new(LOG)).unwrap();
    sim.put(Path::new(LOG), &log[..length]);
}

/// The frontier slot that holds the newest and the older record.
fn slots(sim: &Sim) -> [&'static str; 2] {
    let sequence = |name| {
        let bytes = sim.read(&path(name)).unwrap();
        u64::from_le_bytes(bytes[32..40].try_into().unwrap())
    };
    let mut slots = ["frontier-0", "frontier-1"];
    if sequence(slots[0]) < sequence(slots[1]) {
        slots.reverse();
    }
    slots
}

enum Expect {
    /// Opens at this revision and reports a damaged record.
    Opens(u64),
    /// Refused as CORRUPT, naming this.
    Refused(&'static str),
}

/// The disks of EDGE-115 with what each must do.
fn frontier_cases() -> Vec<(&'static str, Sim, Expect)> {
    use Expect::{Opens, Refused};
    let mut cases = Vec::new();
    let base = || committed(3);
    let end = |n: u8| log_length(&committed(n));
    let [newest, older] = slots(&base());

    // The write of the record of commit 4 is torn: an intact store.
    let count = {
        let sim = base();
        let database = open(&sim).unwrap();
        let before = sim.steps().len();
        commit(&database, 4).unwrap();
        step(&sim.steps()[before..], "write", "frontier")
    };
    let sim = base();
    let database = open(&sim).unwrap();
    sim.arm(count, Fault::Torn);
    commit(&database, 4).unwrap_err();
    sim.disarm();
    cases.push(("interrupted frontier write", sim.crash(None), Opens(4)));

    let sim = base();
    damage(&sim, older);
    cases.push(("older record damaged", sim, Refused("frontier")));

    let sim = base();
    damage(&sim, newest);
    cases.push(("newest record damaged, frame present", sim, Opens(3)));

    let sim = base();
    damage(&sim, newest);
    cut_log(&sim, end(2));
    cases.push(("newest damaged, final frame lost", sim, Refused("frontier")));

    let sim = base();
    damage(&sim, newest);
    cut_log(&sim, end(3) - 7);
    cases.push((
        "newest damaged, final frame partial",
        sim,
        Refused("frontier"),
    ));

    let sim = base();
    damage(&sim, newest);
    damage(&sim, older);
    cases.push(("both records damaged", sim, Refused("frontier")));

    // Sequences 5 and 2, each of them in its own slot and in the log.
    let sim = committed(4);
    let older = committed(1);
    let [newest_of_one, _] = slots(&older);
    let record = older.read(&path(newest_of_one)).unwrap();
    sim.put(&path(newest_of_one), &record);
    cases.push(("records that do not follow", sim, Refused("frontier")));

    let sim = base();
    cut_log(&sim, end(2));
    cases.push(("final frame lost", sim, Refused("log-00000001")));

    let sim = base();
    let after_one = committed(1);
    for name in ["frontier-0", "frontier-1"] {
        sim.put(&path(name), &after_one.read(&path(name)).unwrap());
    }
    cases.push(("two frames beyond", sim, Refused("frontier")));

    // At revision 0 the newest record is `frontier-1`.
    let sim = committed(0);
    damage(&sim, "frontier-1");
    cases.push(("newest damaged at revision 0", sim, Refused("frontier")));

    let sim = committed(0);
    // The log of a store that committed is a 1.1 log, so its boot slots come along.
    let one = committed(1);
    for name in [
        LOG.to_owned(),
        format!("{DB}/boot-0"),
        format!("{DB}/boot-1"),
    ] {
        sim.put(Path::new(&name), &one.read(Path::new(&name)).unwrap());
    }
    damage(&sim, "frontier-1");
    cases.push(("newest damaged at revision 0, one frame", sim, Opens(1)));

    // Commit 3 fails at the sync of the log, so the next open replays it.
    let replayed = |more: &[u8]| {
        let sim = committed(2);
        let count = {
            let probe = committed(2);
            let database = open(&probe).unwrap();
            let before = probe.steps().len();
            commit(&database, 3).unwrap();
            step(&probe.steps()[before..], "sync", "log")
        };
        let database = open(&sim).unwrap();
        sim.arm(count, Fault::Fail);
        let error = commit(&database, 3).unwrap_err();
        assert_eq!(error.code, ErrorCode::CommitUnknown, "{error}");
        sim.disarm();
        drop(database);
        let sim = sim.crash(None);
        let database = open(&sim).unwrap();
        assert_eq!(database.revision().0, 3);
        // Only a lookup and a read may follow the replay.
        let found = database.transaction_status(id(3)).unwrap();
        assert_eq!(found, Some(Revision(3)));
        assert_eq!(table(&database).len(), 4);
        for &n in more {
            commit(&database, n).unwrap();
        }
        drop(database);
        sim.crash(None)
    };
    let cut_last = |sim: &Sim, before: usize| cut_log(sim, before);

    let sim = replayed(&[4, 5]);
    let [newest, _] = slots(&sim);
    damage(&sim, newest);
    cases.push(("replay, commits, newest damaged", sim, Opens(5)));
    let sim = replayed(&[4, 5]);
    let [newest, _] = slots(&sim);
    damage(&sim, newest);
    cut_last(&sim, log_length(&replayed(&[4])));
    cases.push((
        "replay, commits, newest damaged, final frame lost",
        sim,
        Refused("frontier"),
    ));
    let sim = replayed(&[4, 5]);
    cut_last(&sim, log_length(&replayed(&[4])));
    cases.push((
        "replay, commits, final frame lost",
        sim,
        Refused("log-00000001"),
    ));

    for (case, damaged, expect) in [
        ("replay, lookup, final frame lost", None, "log-00000001"),
        (
            "replay, lookup, newest damaged, final frame lost",
            Some(0),
            "frontier",
        ),
        (
            "replay, lookup, older damaged, final frame lost",
            Some(1),
            "log-00000001",
        ),
    ] {
        let sim = replayed(&[]);
        if let Some(at) = damaged {
            damage(&sim, slots(&sim)[at]);
        }
        cut_last(&sim, end(2));
        cases.push((case, sim, Refused(expect)));
    }

    // The checkpoint stands at the frame beyond the readable record.
    let checkpointed = || {
        let sim = committed(3);
        let database = open(&sim).unwrap();
        database.checkpoint().unwrap();
        drop(database);
        sim.crash(None)
    };
    let sim = checkpointed();
    damage(&sim, slots(&sim)[0]);
    cases.push(("checkpoint beyond a damaged record", sim, Opens(3)));
    let sim = checkpointed();
    damage(&sim, slots(&sim)[0]);
    cut_log(&sim, end(2));
    cases.push((
        "checkpoint beyond a damaged record, its frame lost",
        sim,
        Refused("frontier"),
    ));
    cases
}

#[test]
fn damaged_frontier_matrix() {
    for (case, sim, expect) in frontier_cases() {
        // A damaged record is the one whose slot the notice names.
        let damaged = ["frontier-0", "frontier-1"]
            .iter()
            .position(|name| Frontier::decode(&sim.read(&path(name)).unwrap()).is_none());
        let found = open(&sim);
        match (expect, found) {
            (Expect::Opens(revision), Ok(database)) => {
                assert_eq!(database.revision().0, revision, "{case}");
                let kinds: Vec<NoticeKind> = database.notices().iter().map(|n| n.kind).collect();
                assert_eq!(kinds, [NoticeKind::FrontierRecordDamaged], "{case}");
                assert_eq!(database.notices()[0].revision.0, revision, "{case}");
                let slot = damaged.map(|slot| slot as u32);
                assert_eq!(Some(database.notices()[0].slot), slot, "{case}");
                drop(database);
                // Repaired durably: the next open finds nothing, and keeps the record.
                let sim = sim.crash(Some(Loss::TOTAL));
                let database = open(&sim).unwrap_or_else(|e| panic!("{case}: {e}"));
                assert_eq!(database.revision().0, revision, "{case}");
                assert!(database.notices().is_empty(), "{case}");
                assert_eq!(database.health().notices.len(), 1, "{case}");
                println!("{case}: opens at {revision}");
            }
            (Expect::Refused(named), Err(error)) => {
                assert_eq!(error.code, ErrorCode::Corrupt, "{case}: {error}");
                assert!(error.message.contains(named), "{case}: {error}");
                println!("{case}: {error}");
            }
            (_, found) => panic!("{case}: {:?}", found.map(|d| d.revision())),
        }
    }
}

#[test]
fn refusal_changes_no_file() {
    let mut cases: Vec<(&str, Sim, ErrorCode)> = frontier_cases()
        .into_iter()
        .filter(|(.., expect)| matches!(expect, Expect::Refused(_)))
        .map(|(case, sim, _)| (case, sim, ErrorCode::Corrupt))
        .collect();

    // A store with a checkpoint, more log, a torn tail and leftovers, so that an
    // open that went past its refusal would have files to change.
    let messy = || {
        let sim = committed(3);
        let database = open(&sim).unwrap();
        database.checkpoint().unwrap();
        commit(&database, 4).unwrap();
        database.checkpoint().unwrap();
        commit(&database, 5).unwrap();
        drop(database);
        let sim = sim.crash(None);
        let log = sim.read(Path::new(LOG)).unwrap();
        sim.put(Path::new(LOG), &[&log[..], b"torn"].concat());
        sim.put(&path("tmp-checkpoint"), b"left");
        sim.put(&path("checkpoint-0000000000000001"), b"left");
        sim.put(&path("notices"), b"damaged");
        sim
    };
    // What refuses nothing here opens: the cases below differ by one damage.
    assert_eq!(open(&messy()).unwrap().revision().0, 5);
    for name in [
        "boot-0",
        "boot-1",
        "checkpoint-0000000000000002",
        "checkpoint-0000000000000003",
    ] {
        let sim = messy();
        damage(&sim, name);
        cases.push((name, sim, ErrorCode::Corrupt));
    }
    for name in ["checkpoint-0000000000000002", "checkpoint-0000000000000003"] {
        let sim = messy();
        sim.remove_tree(&path(name));
        cases.push(("a checkpoint is missing", sim, ErrorCode::Corrupt));
    }
    // A byte of the first frame, which is before both checkpoints.
    let sim = messy();
    let mut log = sim.read(Path::new(LOG)).unwrap();
    log[200] ^= 1;
    sim.put(Path::new(LOG), &log);
    cases.push(("old history", sim, ErrorCode::Corrupt));
    let sim = messy();
    let mut boot = sim.read(&path("boot-1")).unwrap();
    boot[8] = 2;
    sim.put(&path("boot-1"), &boot);
    cases.push(("newer format", sim, ErrorCode::UnsupportedFormat));

    for (case, sim, code) in cases {
        let before = sim.image();
        let error = open(&sim).err().unwrap_or_else(|| panic!("{case}: opened"));
        assert_eq!(error.code, code, "{case}: {error}");
        assert!(sim.image() == before, "{case}: a file changed");
    }
}

#[test]
fn replayed_frame_is_rewritten_before_sync() {
    let sim = committed(2);
    let offset = log_length(&sim) as u64;
    let database = open(&sim).unwrap();
    let before = sim.steps().len();
    commit(&database, 3).unwrap();
    let count = step(&sim.steps()[before..], "sync", "log");

    let sim = committed(2);
    let database = open(&sim).unwrap();
    sim.arm(count, Fault::Fail);
    let error = commit(&database, 3).unwrap_err();
    assert_eq!(error.code, ErrorCode::CommitUnknown, "{error}");
    sim.disarm();
    drop(database);

    let sim = sim.crash(None);
    let database = open(&sim).unwrap();
    assert_eq!(database.revision().0, 3);
    let steps = sim.steps();
    let rewritten = steps
        .iter()
        .position(|s| s.op == "write" && s.name == "tmp-log" && s.offset == offset)
        .expect("the frame is written into a new file");
    let synced = rewritten + step(&steps[rewritten..], "sync", "tmp-log");
    let renamed = synced + step(&steps[synced..], "rename", "log");
    assert!(renamed < step(&steps, "write", "tmp-frontier"), "{steps:?}");
    drop(database);

    // In place, the sync would have saved nothing of the frame.
    let sim = sim.crash(Some(Loss::TOTAL));
    let database = open(&sim).unwrap();
    assert_eq!(database.revision().0, 3);
    let found = database.transaction_status(id(3)).unwrap();
    assert_eq!(found, Some(Revision(3)));
}

#[test]
fn failed_sync_is_commit_unknown_then_resolved() {
    let steps = {
        let sim = committed(2);
        let database = open(&sim).unwrap();
        let before = sim.steps().len();
        commit(&database, 3).unwrap();
        sim.steps().split_off(before)
    };
    let mut tried = Vec::new();
    for (at, step) in steps.iter().enumerate() {
        if step.op != "write" && step.op != "sync" {
            continue;
        }
        let case = format!("{} {}", step.op, step.name);
        let sim = committed(2);
        let database = open(&sim).unwrap();
        sim.arm(at, Fault::Fail);
        let error = commit(&database, 3).unwrap_err();
        sim.disarm();
        // The first write is the append, which is incomplete.
        if tried.is_empty() {
            assert_eq!(error.code, ErrorCode::IoError, "{case}: {error}");
            let next = "reopen, look up the identity, and retry only what is not committed";
            assert!(error.message.ends_with(next), "{case}: {error}");
        } else {
            assert_eq!(error.code, ErrorCode::CommitUnknown, "{case}: {error}");
        }
        assert_eq!(error.transaction, Some(id(3)), "{case}");
        assert_eq!(database.revision().0, 2, "{case}");

        let looked = database.transaction_status(id(3)).unwrap_err();
        assert_eq!(looked.code, ErrorCode::CommitUnknown, "{case}: {looked}");
        let found = database.transaction_status(id(1)).unwrap();
        assert_eq!(found, Some(Revision(1)), "{case}");
        let next = commit(&database, 4).unwrap_err();
        assert_eq!(next.code, ErrorCode::ReadOnly, "{case}: {next}");
        let stopped = "writes stopped after an earlier failed commit or checkpoint";
        assert_eq!(next.message, stopped, "{case}");
        let refused = database.checkpoint().unwrap_err();
        assert_eq!(refused.code, ErrorCode::ReadOnly, "{case}: {refused}");
        let (image, before) = (sim.image(), sim.steps().len());
        database
            .close()
            .unwrap_or_else(|e| panic!("{case}: close: {e}"));
        if tried.is_empty() {
            // The append was cut off again, so the close may renew the note.
            let writes = ["write", "truncate", "sync", "sync_dir", "rename", "remove"];
            let mut steps = sim.steps().split_off(before);
            let syncs = ["sync", "sync_dir", "save_all"];
            assert!(
                steps.iter().all(|s| !syncs.contains(&s.op)),
                "{case}: {steps:?}"
            );
            steps.retain(|s| writes.contains(&s.op) || s.op == "create");
            assert!(!steps.is_empty(), "{case}: no note");
            assert!(
                steps.iter().all(|s| s.name == "settled"),
                "{case}: {steps:?}"
            );
        } else {
            assert!(sim.image() == image, "{case}: close wrote");
        }

        for loss in [None, Some(Loss::TOTAL)] {
            let sim = sim.crash(loss);
            let database = open(&sim).unwrap_or_else(|e| panic!("{case}: {e}"));
            let found = database.transaction_status(id(3)).unwrap();
            assert_eq!(database.revision().0, 2 + u64::from(found.is_some()));
            match found {
                Some(_) => {
                    let again = commit(&database, 3).unwrap_err();
                    assert_eq!(again.code, ErrorCode::DuplicateTransaction, "{case}");
                }
                None => assert_eq!(commit(&database, 3).unwrap().0, 3, "{case}"),
            }
            assert_eq!(table(&database).len(), 4, "{case}");
            drop(database);
            // The answer stays.
            let database = open(&sim.crash(Some(Loss::TOTAL))).unwrap();
            let found = database.transaction_status(id(3)).unwrap();
            assert_eq!(found, Some(Revision(3)), "{case}, {loss:?}");
            assert_eq!(table(&database)[2][0], Value::BigInt(300), "{case}");
        }
        tried.push(case);
    }
    assert_eq!(tried.len(), 4, "{tried:?}");
}

#[test]
fn failed_sync_that_drops_growth_survives_a_power_loss() {
    let at_sync = {
        let sim = committed(2);
        let database = open(&sim).unwrap();
        let before = sim.steps().len();
        commit(&database, 3).unwrap();
        step(&sim.steps()[before..], "sync", "log")
    };
    // The sync saves the data of the frame and loses the new length of the log.
    let failed = || {
        let sim = committed(2);
        let database = open(&sim).unwrap();
        sim.arm(at_sync, Fault::Partial(Kept::DataOnly));
        let error = commit(&database, 3).unwrap_err();
        assert_eq!(error.code, ErrorCode::CommitUnknown, "{error}");
        sim.disarm();
        drop(database);
        sim.crash(None)
    };
    let holds = |sim: &Sim, case: &str| {
        let database = open(sim).unwrap_or_else(|e| panic!("{case}: {e}"));
        assert_eq!(database.revision().0, 3, "{case}");
        assert_eq!(table(&database).len(), 4, "{case}");
        database
    };
    let sim = failed();
    drop(holds(&sim, "replay"));
    holds(&sim.crash(Some(Loss::TOTAL)), "after a power loss");

    // A crash of the replaying open leaves nothing after the frame: the log is
    // replaced whole, so no byte is ever written behind it.
    for after in 0.. {
        let sim = failed();
        let end = log_length(&sim);
        sim.arm(after, Fault::Stop);
        let _ = open(&sim);
        if !sim.disarm().fired {
            break;
        }
        assert_eq!(log_length(&sim), end, "{after}");
        let sim = sim.crash(None);
        let database = holds(&sim, &format!("stop at {after}"));
        assert_eq!(database.notices(), [], "{after}");
        drop(database);
        holds(
            &sim.crash(Some(Loss::TOTAL)),
            &format!("stop at {after}, power loss"),
        );
    }
}

/// Three opens in a row on the disk as it is, full or not.
fn opens_again(sim: &Sim, revision: u64, case: &str) {
    let sim = &sim.clone().mounted();
    for again in 0..3 {
        let database = open(sim).unwrap_or_else(|e| panic!("{case}: open {again}: {e}"));
        assert_eq!(database.revision().0, revision, "{case}");
    }
}

fn names(sim: &Sim) -> Vec<String> {
    sim.files(Path::new(DB)).into_keys().collect()
}

#[test]
fn only_a_refusal_for_space_says_to_free_it() {
    let advice = "; free space or raise the file-size limit";
    let status = "; the commit may or may not be durable";
    let retry = "reopen, look up the identity, and retry only what is not committed";
    let stop = "; writes stop until the database is reopened; every commit reported so far is \
                saved in /p/db, so do not run it there again";
    // The operation that fails, and what follows the cause and the advice.
    for (checkpoint, op, name, code, tail) in [
        (
            false,
            "open",
            "log",
            ErrorCode::IoError,
            "; this transaction was not committed".into(),
        ),
        (
            false,
            "length",
            "log",
            ErrorCode::IoError,
            "; this transaction was not committed".into(),
        ),
        (
            false,
            "read",
            "log",
            ErrorCode::IoError,
            "; this transaction was not committed".into(),
        ),
        (
            false,
            "write",
            "log",
            ErrorCode::IoError,
            format!(", then {retry}"),
        ),
        (
            false,
            "write",
            "frontier",
            ErrorCode::CommitUnknown,
            status.into(),
        ),
        (
            true,
            "rename",
            "checkpoint-",
            ErrorCode::IoError,
            stop.to_string(),
        ),
        // The removal of the checkpoint that no boot slot names any more.
        (
            true,
            "remove",
            "checkpoint-",
            ErrorCode::IoError,
            stop.to_string(),
        ),
    ] {
        let run = |database: &Database| match checkpoint {
            true => database.checkpoint().map(drop),
            false => commit(database, 3).map(drop),
        };
        let at = {
            let sim = committed(2);
            let database = open(&sim).unwrap();
            let before = sim.steps().len();
            run(&database).unwrap();
            step(&sim.steps()[before..], op, name)
        };
        for fault in [Fault::NoSpace, Fault::Fail] {
            let case = format!("{fault:?} at {op} {name}");
            let sim = committed(2);
            let database = open(&sim).unwrap();
            sim.arm(at, fault);
            let error = run(&database).unwrap_err();
            assert_eq!(error.code, code, "{case}: {error}");
            if fault == Fault::NoSpace {
                let tail = format!("{advice}{tail}");
                assert!(error.message.ends_with(&tail), "{case}: {error}");
            } else {
                let tail = tail.replace(", then ", "; ");
                let tail = format!("injected{tail}");
                assert!(error.message.ends_with(&tail), "{case}: {error}");
                assert!(!error.message.contains("free space"), "{case}: {error}");
            }
        }
    }

    // Init: every step that creates, writes, renames or syncs.
    let steps = {
        let sim = disk();
        init(&sim).unwrap();
        sim.steps()
    };
    let ops = [
        "mkdir", "create", "write", "rename", "sync", "sync_dir", "save_all",
    ];
    // The note comes last, and only it may fail.
    let note = self::step(&steps, "create", "settled");
    let mut refused = HashSet::new();
    for (at, step) in steps.iter().enumerate() {
        if !ops.contains(&step.op) {
            continue;
        }
        for fault in [Fault::NoSpace, Fault::Fail] {
            let case = format!("init, {fault:?} at {} {}", step.op, step.name);
            let sim = disk();
            sim.arm(at, fault);
            // The save of the file system is tried twice.
            if step.op == "save_all" {
                sim.arm(0, fault);
            }
            let Err(error) = init(&sim) else {
                assert!(at >= note, "{case}");
                continue;
            };
            assert_eq!(error.code, ErrorCode::IoError, "{case}: {error}");
            let says = error.message.contains(advice);
            assert_eq!(says, fault == Fault::NoSpace, "{case}: {error}");
            refused.insert(step.op);
        }
    }
    assert_eq!(refused, ops.into_iter().collect());
}

#[test]
fn full_disk_never_blocks_a_later_open() {
    // A checkpoint larger than what the disk has left, and one before it.
    let base = {
        let sim = committed(2);
        let database = open(&sim).unwrap();
        database.checkpoint().unwrap();
        let mut session = database.session();
        let text = "x".repeat(2000);
        let sql = format!("INSERT INTO t VALUES (1, '{text}')");
        session.execute(&sql, &[]).unwrap();
        drop(database);
        sim.crash(None)
    };
    let (length, steps) = {
        let sim = base.crash(None);
        let database = open(&sim).unwrap();
        let before = sim.steps().len();
        database.checkpoint().unwrap();
        let written = sim.read(&path("checkpoint-0000000000000003")).unwrap();
        (written.len() as u64, sim.steps().split_off(before))
    };
    assert!(length > 2000);
    // An open needs one boot slot or frontier record more, 128 bytes.
    let free =
        (128..length + 128)
            .step_by(11)
            .chain([length - 1, length, length + 1, length + 127]);
    let (mut removed, mut renamed) = (0, 0);
    for free in free {
        let case = format!("{free} bytes free");
        let sim = base.crash(None);
        let database = open(&sim).unwrap();
        sim.set_free(Some(free));
        let error = database.checkpoint().expect_err(&case);
        assert_eq!(error.code, ErrorCode::IoError, "{case}: {error}");
        let advice = "; free space or raise the file-size limit; ";
        assert!(error.message.contains(advice), "{case}: {error}");
        if free < length {
            // Removed before the first rename, and the store stays writable.
            assert!(!names(&sim).contains(&"tmp-checkpoint".into()), "{case}");
            let error = database.checkpoint().unwrap_err();
            assert_eq!(error.code, ErrorCode::IoError, "{case}: {error}");
            removed += 1;
        } else {
            let error = database.checkpoint().unwrap_err();
            assert_eq!(error.code, ErrorCode::ReadOnly, "{case}: {error}");
            renamed += 1;
        }
        drop(database);
        opens_again(&sim, 3, &case);
        opens_again(&sim.crash(Some(Loss::TOTAL)), 3, &case);
    }
    assert!(removed > 100 && renamed > 5);

    // A torn tail needs a notice, and only the leftover holds room for it.
    let sim = base.crash(None);
    let log = sim.read(Path::new(LOG)).unwrap();
    sim.put(Path::new(LOG), &[&log[..], b"torn"].concat());
    sim.put(&path("tmp-checkpoint"), &[0; 4096]);
    sim.set_free(Some(0));
    opens_again(&sim, 3, "a torn tail and a leftover on a full disk");

    // The opens that heal a full disk, themselves stopped or failed.
    let remove = {
        let sim = base.crash(None);
        let database = open(&sim).unwrap();
        sim.set_free(Some(length / 2));
        let before = sim.steps().len();
        database.checkpoint().unwrap_err();
        let failing = sim.steps().split_off(before);
        failing.iter().rposition(|s| s.op == "remove").unwrap()
    };
    let leftovers = [
        ("tmp-checkpoint", length / 2, Some(remove)),
        ("checkpoint above both slots", length + 64, None),
    ];
    for (left, free, stop) in leftovers {
        let sim = base.crash(None);
        let database = open(&sim).unwrap();
        sim.set_free(Some(free));
        if let Some(at) = stop {
            sim.arm(at, Fault::Stop);
        }
        database.checkpoint().unwrap_err();
        sim.disarm();
        drop(database);
        let full = sim.crash(None);
        assert!(
            names(&full).iter().any(|n| n.starts_with(&left[..10])),
            "{left}"
        );
        for first in FAULTS {
            for at in 0.. {
                // Alone, and after a failure also with each later stop of the
                // same process.
                let laters = std::iter::once(None).chain((0..).map(Some));
                let mut tried = 0;
                for later in laters {
                    let case = format!("{left}; open {first:?} at {at}, then {later:?}");
                    let sim = full.crash(None);
                    sim.arm(at, first);
                    if let Some(later) = later {
                        sim.arm(later, Fault::Stop);
                    }
                    let _ = open(&sim);
                    let report = sim.disarm();
                    if !report.fired || (later.is_some() && report.pending) {
                        break;
                    }
                    opens_again(&sim, 3, &case);
                    opens_again(&sim.crash(Some(Loss::TOTAL)), 3, &case);
                    tried += 1;
                    if first != Fault::Fail {
                        break;
                    }
                }
                if tried == 0 {
                    break;
                }
            }
        }
    }

    // Killed in the same place, so that nothing removes what was written.
    for free in [200, length / 2, length - 1, length, length + 64] {
        for fault in [Fault::Stop, Fault::Torn] {
            for after in 0..steps.len() {
                let case = format!("{free} bytes free, {fault:?} at {after}");
                let sim = base.crash(None);
                let database = open(&sim).unwrap();
                sim.set_free(Some(free));
                sim.arm(after, fault);
                let _ = database.checkpoint();
                sim.disarm();
                drop(database);
                opens_again(&sim, 3, &case);
                opens_again(&sim.crash(Some(Loss::TOTAL)), 3, &case);
            }
        }
    }

    // A store that was saved here, whose log a full disk has no room to copy.
    let (length, doubtful) = {
        let sim = committed(2);
        let database = open(&sim).unwrap();
        let probe = sim.crash(None);
        let twin = open(&probe).unwrap();
        let before = probe.steps().len();
        commit(&twin, 3).unwrap();
        let at = step(&probe.steps()[before..], "sync", "log-00000001");
        sim.arm(at, Fault::Fail);
        commit(&database, 3).unwrap_err();
        sim.disarm();
        drop(database);
        (log_length(&sim) as u64, sim.crash(None))
    };
    // Every free size that does not hold a copy of the log, with what a
    // stopped open leaves.
    for free in (128..length).step_by(17) {
        for leftover in [false, true] {
            let case = format!("{free} bytes free, leftover {leftover}");
            let sim = doubtful.crash(None);
            if leftover {
                sim.put(&path("tmp-log"), &[0; 4096]);
            }
            sim.set_free(Some(free));
            opens_again(&sim, 3, &case);
            opens_again(&sim.crash(Some(Loss::TOTAL)), 3, &case);
        }
    }
    // An open in place, the store dropped and the space freed: the file that it
    // handled has no line, so the next open saves it again.
    let saved_again = |sim: &Sim, temporary: &str, name: &str| {
        sim.set_free(None);
        let before = sim.steps().len();
        open(sim).unwrap();
        let steps = sim.steps().split_off(before);
        step(&steps, "rename", name);
        step(&steps, "create", temporary);
    };
    for committed_after in [false, true] {
        let sim = doubtful.crash(None);
        sim.set_free(Some(length - 8));
        let database = open(&sim).unwrap();
        if committed_after {
            commit(&database, 4).unwrap();
        }
        drop(database);
        saved_again(&sim, "tmp-log", "log-00000001");
    }
    let sim = committed(2);
    open(&sim).unwrap().checkpoint().unwrap();
    rewritten(&sim, |name| name.starts_with("checkpoint-"));
    sim.set_free(Some(128));
    open(&sim).unwrap();
    saved_again(&sim, "tmp-checkpoint", "checkpoint-");

    // The frame in place: no room at its trial write, at the cut, at the append
    // or at their sync. A refusal names the length of the log with the frame.
    let in_place: Vec<(usize, &str)> = {
        let sim = doubtful.crash(None);
        sim.set_free(Some(128));
        open(&sim).unwrap();
        let steps = sim.steps();
        let changes = |s: &Step| ["write", "truncate", "sync"].contains(&s.op);
        let found = steps.iter().enumerate();
        let found = found.filter(|(_, s)| s.name.starts_with("log") && changes(s));
        found.map(|(at, s)| (at, s.op)).collect()
    };
    let ops: Vec<&str> = in_place.iter().map(|&(_, op)| op).collect();
    assert_eq!(ops, ["write", "truncate", "write", "sync"]);
    // A failed append leaves the log cut: the frame was never acknowledged.
    for (&(at, op), revision) in in_place.iter().zip([3, 3, 2, 3]) {
        let sim = doubtful.crash(None);
        sim.set_free(Some(128));
        sim.arm(at, Fault::NoSpace);
        let log = sim.read(Path::new(LOG));
        let error = open(&sim).err().expect("no room");
        assert!(sim.disarm().fired, "{at} {op}");
        assert_eq!(error.code, ErrorCode::IoError, "{at} {op}: {error}");
        let what = format!("cannot save {LOG} again: ");
        assert!(error.message.starts_with(&what), "{at} {op}: {error}");
        assert!(
            error.message.contains(&bytes_needed(length)),
            "{at} {op}: {error}"
        );
        if revision == 3 && op != "sync" {
            assert_eq!(sim.read(Path::new(LOG)), log, "{at} {op}");
        }
        sim.set_free(None);
        let database = open(&sim).unwrap();
        assert_eq!(database.revision().0, revision, "{at} {op}");
    }

    // After a checkpoint and a failed commit, which leaves no note.
    let sim = committed(2);
    let database = open(&sim).unwrap();
    database.checkpoint().unwrap();
    let probe = sim.crash(None);
    let twin = open(&probe).unwrap();
    let before = probe.steps().len();
    commit(&twin, 3).unwrap();
    let at = step(&probe.steps()[before..], "sync", "log-00000001");
    sim.arm(at, Fault::Fail);
    commit(&database, 3).unwrap_err();
    sim.disarm();
    drop(database);
    // The checkpoint is handled in place, and synced itself.
    sim.set_free(Some(128));
    let before = sim.steps().len();
    opens_again(&sim, 3, "a checkpoint and a failed commit on a full disk");
    let steps = sim.steps().split_off(before);
    step(&steps, "sync", "checkpoint-");

    // Every error that means there is no space.
    for kind in [
        ErrorKind::StorageFull,
        ErrorKind::QuotaExceeded,
        ErrorKind::FileTooLarge,
    ] {
        let sim = doubtful.crash(None);
        sim.set_free(Some(128));
        sim.refuse_with(kind);
        opens_again(&sim, 3, &format!("{kind:?}"));
    }

    // With the line of `LOCK` the small files have no other way, and each
    // refusal names them and the bytes. Another program wrote every other file.
    let touched = committed(2);
    rewritten(&touched, |name| name != "LOCK" && name != "settled");
    let [newest, older] = slots(&touched);
    let notices = touched.read(&path("notices")).unwrap().len();
    let needed = bytes_needed(notices.max(128) as u64);
    for (temporary, nth, name) in [
        ("tmp-notices", 0, "notices"),
        ("tmp-boot", 0, "boot-0"),
        ("tmp-frontier", 0, older),
        ("tmp-frontier", 1, newest),
        ("tmp-boot", 1, "boot-1"),
    ] {
        let sim = touched.crash(None);
        // The operation that creates it, counted over all operations.
        let at = {
            let probe = touched.crash(None);
            open(&probe).unwrap();
            let steps = probe.steps();
            let found = steps.iter().enumerate();
            let mut found = found.filter(|(_, s)| s.op == "create" && s.name == temporary);
            found.nth(nth).unwrap_or_else(|| panic!("{steps:?}")).0
        };
        sim.arm(at, Fault::Full);
        let error = open(&sim).err().expect("no room");
        assert!(sim.disarm().fired, "{name}");
        assert_eq!(error.code, ErrorCode::IoError, "{name}: {error}");
        let what = format!("cannot save {DB}/{name} again: ");
        assert!(error.message.starts_with(&what), "{name}: {error}");
        assert!(error.message.contains(&needed), "{name}: {error}");
        assert_eq!(error.detail("file"), Some(name), "{error}");
    }

    // Where the store was never saved, the open names what it needs.
    let sim = disk();
    sim.create_dir(Path::new(DB)).unwrap();
    for (name, bytes) in doubtful.files(Path::new(DB)) {
        sim.create(&path(&name))
            .unwrap()
            .write_at(&bytes, 0)
            .unwrap();
    }
    sim.set_free(Some(128));
    let error = open(&sim).err().expect("no room for a copy");
    assert_eq!(error.code, ErrorCode::IoError, "{error}");
    assert!(error.message.contains(&bytes_needed(length)), "{error}");

    each_term_of_the_number(length, &doubtful);
}

/// The number of a refusal for want of space.
fn bytes_needed(bytes: u64) -> String {
    format!(
        "until a few blocks more than {bytes} bytes can be written, then open the database again"
    )
}

/// Another program writes the same bytes again into the files that `of` names.
fn rewritten(sim: &Sim, of: impl Fn(&str) -> bool) {
    for (name, bytes) in sim.files(Path::new(DB)) {
        if of(&name) {
            let file = sim.open(&path(&name)).unwrap();
            file.write_at(&bytes, 0).unwrap();
        }
    }
}

/// The refusal of the open that finds no space when it creates `temporary`.
fn refused_at(sim: &Sim, temporary: &str) -> Error {
    let probe = sim.crash(None);
    open(&probe).unwrap();
    sim.arm(step(&probe.steps(), "create", temporary), Fault::Full);
    let error = open(sim).err().expect("no room");
    assert!(sim.disarm().fired);
    error
}

/// Each term of the number alone. `doubtful` holds a log of `length` bytes.
fn each_term_of_the_number(length: u64, doubtful: &Sim) {
    let says = |error: Error, file: &str, bytes: u64| {
        assert_eq!(error.code, ErrorCode::IoError, "{error}");
        assert_eq!(error.detail("file"), Some(file), "{error}");
        assert!(error.message.contains(&bytes_needed(bytes)), "{error}");
    };
    // `notices` longer than a slot, after torn tails of a store that is known.
    let sim = committed(2);
    for n in 3..7 {
        commit(&open(&sim).unwrap(), n).unwrap();
        let log = sim.read(Path::new(LOG)).unwrap();
        sim.put(Path::new(LOG), &[&log[..], b"torn"].concat());
        open(&sim).unwrap();
    }
    rewritten(&sim, |name| name == "notices");
    let notices = sim.read(&path("notices")).unwrap().len() as u64;
    assert!(notices > 128, "{notices}");
    says(refused_at(&sim, "tmp-notices"), "notices", notices);

    // Checkpoints larger than a slot: a store that is known handles them in
    // place, and they are no part of the number; one that is not known needs
    // room for them.
    let sim = committed(2);
    open(&sim).unwrap().checkpoint().unwrap();
    let checkpoint = sim.read(&path("checkpoint-0000000000000002")).unwrap();
    let checkpoint = checkpoint.len() as u64;
    assert!(checkpoint > 128, "{checkpoint}");
    rewritten(&sim, |name| {
        name == "boot-1" || name.starts_with("checkpoint-")
    });
    says(refused_at(&sim.crash(None), "tmp-boot"), "boot-1", 128);
    // As `chown` does: `LOCK` changes.
    let lock = sim.open(&path("LOCK")).unwrap();
    lock.truncate(0).unwrap();
    sim.set_free(Some(128));
    let error = open(&sim).err().expect("no room");
    says(error, "checkpoint-0000000000000002", checkpoint);

    // The log, also when the refusal is of another file: in a store that is not
    // known, and beside a damaged record, where it cannot be handled in place.
    let copy = disk();
    copy.create_dir(Path::new(DB)).unwrap();
    for (name, bytes) in doubtful.files(Path::new(DB)) {
        let file = copy.create(&path(&name)).unwrap();
        file.write_at(&bytes, 0).unwrap();
    }
    says(refused_at(&copy, "tmp-notices"), "notices", length);
    let damaged = doubtful.crash(None);
    damage(&damaged, slots(&damaged)[1]);
    says(refused_at(&damaged, "tmp-notices"), "notices", length);
}

/// What the disk model of `every_boundary_opens_a_legal_prefix` leaves out, over
/// the same first process: data and length apart and some of the directory
/// entries after a power loss, a sync that fails but saves a part, a disk that
/// fills up and stays full, and a failed operation followed by a later stop.
#[test]
fn stricter_disk_keeps_a_legal_prefix() {
    let start = Instant::now();
    let steps = {
        let sim = disk();
        history(&sim, &mut Model::default(), "no fault");
        sim.steps()
    };
    let syncs: Vec<usize> = (0..steps.len())
        .filter(|&at| steps[at].op.starts_with("sync"))
        .collect();
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let mut runs = [0; 4];
    let mut took = HashSet::new();
    // The outcomes of the data alone, the size alone and some of the entries.
    let mut reached = [0; 3];
    // Returns whether every armed fault found its operation.
    let mut run = |arms: &[(usize, Fault)], group: usize| {
        let sim = disk();
        arms.iter()
            .for_each(|&(after, fault)| sim.arm(after, fault));
        let mut model = Model::default();
        let case = format!("first; {arms:?}");
        history(&sim, &mut model, &case);
        let report = sim.disarm();
        if !report.fired || report.pending {
            return false;
        }
        runs[group] += 1;
        took.insert((arms[arms.len() - 1].1, report.op));
        let all: Box<dyn Iterator<Item = (Option<Loss>, Sim)> + '_> = match group {
            0 => Box::new(further(&sim)),
            1 => Box::new(outcomes(&sim).chain(further(&sim))),
            _ => Box::new(outcomes(&sim)),
        };
        let all = all.inspect(|(loss, _)| {
            if let Some(loss) = loss {
                reached[0] += usize::from(loss.writes == Kept::DataOnly);
                reached[1] += usize::from(loss.writes == Kept::SizeOnly);
                reached[2] += usize::from(matches!(loss.names, Entries::Some(_)));
            }
        });
        keep(all, &model, &case, &mut seen, &mut found);
        true
    };
    for fault in FAULTS {
        for after in 0.. {
            if !run(&[(after, fault)], 0) {
                break;
            }
        }
    }
    use Kept::*;
    for &after in &syncs {
        for kept in [Everything, FirstHalves, SecondHalves, DataOnly, SizeOnly] {
            assert!(run(&[(after, Fault::Partial(kept))], 1));
        }
    }
    for after in 0.. {
        if !run(&[(after, Fault::Full)], 2) {
            break;
        }
    }
    for first in 0.. {
        let mut later = 0;
        while run(&[(first, Fault::Fail), (later, Fault::Stop)], 3) {
            later += 1;
        }
        if first >= steps.len() {
            break;
        }
    }
    each(&found, |crash| {
        goes_on(&crash.sim, crash.model.clone(), &crash.case)
    });
    let [losses, partial, full, pairs] = runs;
    // Only an open on a full disk cuts a file; `settled` stops one at that cut.
    for op in OPERATIONS {
        assert!(took.contains(&(Fault::Stop, op)), "no later stop at {op}");
        assert!(took.contains(&(Fault::Full, op)), "full at {op}");
    }
    for kept in [Everything, FirstHalves, SecondHalves, DataOnly, SizeOnly] {
        for op in ["sync", "sync_dir"] {
            assert!(took.contains(&(Fault::Partial(kept), op)), "{kept:?} {op}");
        }
    }
    assert!(partial == 5 * syncs.len() && losses > 100 && full > 100 && pairs > 1000);
    assert!(reached.iter().all(|&kind| kind > 0), "{reached:?}");
    println!(
        "{losses} runs with further losses, {partial} partial syncs, {full} full disks, \
         {pairs} fail-then-stop pairs, {} distinct states, {:?}",
        found.len(),
        start.elapsed()
    );
}

#[test]
fn unfinished_init_with_a_left_frontier_is_not_a_database() {
    let steps = {
        let sim = disk();
        init(&sim).unwrap();
        sim.steps()
    };
    // Stopped before the sync that saves the entry of `boot-1`.
    let renamed = step(&steps, "rename", "boot-1");
    let sim = disk();
    sim.arm(
        renamed + step(&steps[renamed..], "sync_dir", "db"),
        Fault::Stop,
    );
    assert!(init(&sim).is_err());
    sim.disarm();
    let first = sim.crash(None);

    // An open of it saves the older boot slot before any frontier record, so a
    // left `tmp-frontier` needs an open before it whose directory sync failed
    // and lost the entry of `boot-1` for good.
    let lost = {
        let probe = first.crash(None);
        open(&probe).unwrap();
        let sim = first.crash(None);
        sim.arm(step(&probe.steps(), "sync_dir", "db"), Fault::Fail);
        assert!(open(&sim).is_err());
        sim.disarm();
        sim.crash(None)
    };
    let (mut frontiers, mut logs) = (0, 0);
    for first in [first, lost] {
        for after in 0.. {
            let sim = first.crash(None);
            sim.arm(after, Fault::Stop);
            let _ = open(&sim);
            if !sim.disarm().fired {
                break;
            }
            for (loss, sim) in outcomes(&sim).chain(further(&sim)) {
                let names = names(&sim);
                match open(&sim) {
                    Ok(_) => assert!(names.contains(&"boot-1".into()), "{after}, {loss:?}"),
                    Err(error) => {
                        assert_eq!(
                            error.code,
                            ErrorCode::NotADatabase,
                            "{after}, {loss:?}: {error}"
                        );
                        frontiers += usize::from(names.contains(&"tmp-frontier".into()));
                        logs += usize::from(names.contains(&"tmp-log".into()));
                    }
                }
            }
        }
    }
    assert!(frontiers > 0 && logs > 0, "{frontiers}, {logs}");
}

#[test]
fn init_removes_a_boot_slot_that_no_sync_saved() {
    let steps = {
        let sim = disk();
        init(&sim).unwrap();
        sim.steps()
    };
    for slot in ["boot-0", "boot-1"] {
        let renamed = step(&steps, "rename", slot);
        let at = renamed + step(&steps[renamed..], "sync_dir", "db");
        let stopped = disk();
        stopped.arm(at, Fault::Stop);
        assert!(init(&stopped).is_err());
        let failed = disk();
        failed.arm(at, Fault::Fail);
        let error = init(&failed).err().expect("the sync fails");
        assert_eq!(error.code, ErrorCode::IoError, "{slot}: {error}");

        let mut expected = stopped.files(Path::new(DB));
        assert!(expected.remove(slot).is_some(), "{slot}");
        assert_eq!(failed.files(Path::new(DB)), expected, "{slot}");
        let error = open(&failed.crash(None)).err().expect("no store");
        assert_eq!(error.code, ErrorCode::NotADatabase, "{slot}: {error}");
    }
}

#[test]
fn failed_write_of_a_replaying_open_reports_no_revision() {
    // A frame beyond the frontier and a torn tail after it. Of the frame, the
    // failed sync of its commit saved `kept`.
    let replayable_with = |kept| {
        let sim = committed(2);
        let count = {
            let probe = committed(2);
            let database = open(&probe).unwrap();
            let before = probe.steps().len();
            commit(&database, 3).unwrap();
            step(&probe.steps()[before..], "sync", "log")
        };
        let database = open(&sim).unwrap();
        sim.arm(count, Fault::Partial(kept));
        commit(&database, 3).unwrap_err();
        sim.disarm();
        drop(database);
        sim.crash(None)
    };
    let replayable = || {
        let sim = replayable_with(Kept::Nothing);
        let log = sim.read(Path::new(LOG)).unwrap();
        sim.put(Path::new(LOG), &[&log[..], b"torn"].concat());
        sim
    };
    let steps = {
        let sim = replayable();
        open(&sim).unwrap();
        sim.steps()
    };
    let writes = ["write", "truncate", "sync", "sync_dir", "rename"];
    let mut tried = 0;
    for (at, step) in steps.iter().enumerate() {
        // A failure to write the note is ignored.
        if !writes.contains(&step.op) || step.name == "settled" {
            continue;
        }
        let case = format!("{} {} at {at}", step.op, step.name);
        let sim = replayable();
        sim.arm(at, Fault::Fail);
        let error = open(&sim).err().unwrap_or_else(|| panic!("{case}: opened"));
        let found = (error.code, error.revision);
        assert_eq!(found, (ErrorCode::IoError, None), "{case}: {error}");
        sim.disarm();
        let database = open(&sim.crash(None)).unwrap_or_else(|e| panic!("{case}: {e}"));
        assert_eq!(database.revision().0, 3, "{case}");
        tried += 1;
    }
    assert!(tried >= 16, "{tried}");

    // A second failed sync, in the open: what the next one shows stays.
    use Kept::*;
    let kinds = [
        Nothing,
        Everything,
        FirstHalves,
        SecondHalves,
        DataOnly,
        SizeOnly,
    ];
    for of_commit in kinds {
        let steps = {
            let sim = replayable_with(of_commit);
            open(&sim).unwrap();
            sim.steps()
        };
        for of_open in kinds {
            for (at, step) in steps.iter().enumerate() {
                if !step.op.starts_with("sync") || step.name == "settled" {
                    continue;
                }
                let case = format!("{of_commit:?}, then {of_open:?} at {at}");
                let sim = replayable_with(of_commit);
                sim.arm(at, Fault::Partial(of_open));
                assert!(open(&sim).is_err(), "{case}");
                sim.disarm();
                let sim = sim.crash(None).mounted();
                let database = open(&sim).unwrap_or_else(|e| panic!("{case}: {e}"));
                assert_eq!(database.revision().0, 3, "{case}");
                drop(database);
                for (loss, sim) in outcomes(&sim).chain(further(&sim)) {
                    let database = open(&sim).unwrap_or_else(|e| panic!("{case}, {loss:?}: {e}"));
                    assert_eq!(database.revision().0, 3, "{case}, {loss:?}");
                }
            }
        }
    }
}

/// A closed store with two checkpoints and a commit after them.
fn checkpointed_twice() -> Sim {
    let sim = committed(2);
    let database = open(&sim).unwrap();
    database.checkpoint().unwrap();
    commit(&database, 3).unwrap();
    database.checkpoint().unwrap();
    commit(&database, 4).unwrap();
    drop(database);
    sim.crash(None)
}

/// The operations of one more checkpoint of that store.
fn checkpoint_steps() -> Vec<Step> {
    let sim = checkpointed_twice();
    let database = open(&sim).unwrap();
    let before = sim.steps().len();
    database.checkpoint().unwrap();
    sim.steps().split_off(before)
}

#[test]
fn failed_checkpoint_after_its_rename_stops_writes() {
    let steps = checkpoint_steps();
    let rename = step(&steps, "rename", "checkpoint-");
    assert!(steps.len() > rename + 8, "{steps:?}");
    for (at, step) in steps.iter().enumerate() {
        let case = format!("{} {} at {at}", step.op, step.name);
        let sim = checkpointed_twice();
        let database = open(&sim).unwrap();
        sim.arm(at, Fault::Fail);
        let error = database.checkpoint().expect_err(&case);
        assert_eq!(error.code, ErrorCode::IoError, "{case}: {error}");
        sim.disarm();
        let revision = if at < rename {
            assert!(!names(&sim).contains(&"tmp-checkpoint".into()), "{case}");
            commit(&database, 5).unwrap_or_else(|e| panic!("{case}: {e}"));
            5
        } else {
            let error = commit(&database, 5).unwrap_err();
            assert_eq!(error.code, ErrorCode::ReadOnly, "{case}: {error}");
            let error = database.checkpoint().unwrap_err();
            assert_eq!(error.code, ErrorCode::ReadOnly, "{case}: {error}");
            4
        };
        drop(database);
        opens_again(&sim, revision, &case);
        opens_again(&sim.crash(Some(Loss::TOTAL)), revision, &case);
    }
}

#[test]
fn wrong_bytes_in_a_checkpoint_are_found_when_it_is_read_back() {
    let mut tried = 0;
    for (at, step) in checkpoint_steps().iter().enumerate() {
        if step.op != "write" || step.name != "tmp-checkpoint" {
            continue;
        }
        let case = format!("write at {at}");
        let sim = checkpointed_twice();
        let database = open(&sim).unwrap();
        sim.arm(at, Fault::Garble);
        let error = database.checkpoint().expect_err(&case);
        assert_eq!(error.code, ErrorCode::IoError, "{case}: {error}");
        assert!(sim.disarm().fired);
        drop(database);
        opens_again(&sim.crash(Some(Loss::TOTAL)), 4, &case);
        tried += 1;
    }
    assert!(tried > 3, "{tried}");
}

/// Every repair that can be seen afterwards has its notice stored, once.
#[test]
fn repair_is_never_visible_without_its_notice() {
    let tear = |sim: &Sim, tail: &[u8]| {
        let log = sim.read(Path::new(LOG)).unwrap();
        sim.put(Path::new(LOG), &[&log[..], tail].concat());
    };
    let torn = |sim: Sim| {
        tear(&sim, b"torn");
        sim
    };
    let damaged = || {
        let sim = committed(3);
        damage(&sim, slots(&sim)[0]);
        sim
    };
    let cases = [
        ("torn tail", torn(committed(3))),
        ("damaged record", damaged()),
        ("both", torn(damaged())),
        ("three notices", {
            let sim = torn(damaged());
            sim.put(&path("notices"), b"damaged");
            sim
        }),
    ];
    use Kept::*;
    let partial = [Everything, FirstHalves, SecondHalves, DataOnly, SizeOnly].map(Fault::Partial);
    for (case, base) in cases {
        let (expected, steps) = {
            let sim = base.crash(None);
            let database = open(&sim).unwrap();
            (database.notices().to_vec(), sim.steps())
        };
        assert!(!expected.is_empty(), "{case}");
        if case == "three notices" {
            let kinds: Vec<NoticeKind> = expected.iter().map(|notice| notice.kind).collect();
            let all = [
                NoticeKind::NoticesDamaged,
                NoticeKind::FrontierRecordDamaged,
                NoticeKind::TailDiscarded,
            ];
            assert_eq!(kinds, all);
        }
        for fault in FAULTS.into_iter().chain(partial) {
            for (at, step) in steps.iter().enumerate() {
                if matches!(fault, Fault::Partial(_)) && !step.op.starts_with("sync") {
                    continue;
                }
                let sim = base.crash(None);
                sim.arm(at, fault);
                let _ = open(&sim);
                assert!(sim.disarm().fired);
                for (loss, sim) in outcomes(&sim).chain(further(&sim)) {
                    let case = format!("{case}; {fault:?} at {at}, {loss:?}");
                    let database = open(&sim).unwrap_or_else(|e| panic!("{case}: {e}"));
                    let stored = database.health().notices;
                    for notice in &expected {
                        let times = stored.iter().filter(|&found| found == notice).count();
                        assert_eq!(times, 1, "{case}: {notice:?} in {stored:?}");
                    }
                }
            }
        }
    }

    // One open finds at most three notices, so one equal to an older one than
    // the newest three is another event, and one equal to the third newest is not.
    let sim = committed(3);
    let tails: [&[u8]; 6] = [b"torn", b"torn5", b"torn-6", b"torn--7", b"torn", b"torn-6"];
    for tail in tails {
        tear(&sim, tail);
        open(&sim).unwrap();
    }
    let stored = open(&sim).unwrap().health().notices;
    let lengths: Vec<u64> = stored.iter().map(|notice| notice.length).collect();
    assert_eq!(lengths, [4, 5, 6, 7, 4]);
}
