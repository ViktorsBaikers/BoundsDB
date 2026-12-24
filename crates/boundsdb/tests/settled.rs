//! A database is saved once where it stands (DEC-020): what its note `settled`
//! vouches for is left alone, and all else is made durable again.
#![cfg(feature = "fault-injection")]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use boundsdb::*;
use boundsdb_store::Vfs;
use boundsdb_store::sim::{FAULTS, Fault, Loss, Sim, Step};
use boundsdb_wal::Frontier;

const DB: &str = "/p/db";

fn path(name: &str) -> PathBuf {
    Path::new(DB).join(name)
}

fn disk() -> Sim {
    let sim = Sim::new();
    sim.add_dir(Path::new("/p"));
    sim
}

fn init(sim: &Sim) -> Result<Database, Error> {
    let vfs = Arc::new(sim.clone());
    let id = DatabaseId([1; 16]);
    Database::init_with(Path::new(DB), vfs, StoreLimits::default(), id)
}

fn open(sim: &Sim) -> Result<Database, Error> {
    Database::open_with(Path::new(DB), Arc::new(sim.clone()), StoreLimits::default())
}

/// Commit `n` makes revision `n` of a store that had `n - 1`.
fn commit(database: &Database, n: u8) -> Result<Revision, Error> {
    let mut session = database.session();
    session.begin(Some(TransactionId([n; 16])))?;
    let sql = match n {
        1 => "CREATE TABLE t (id BIGINT)".to_string(),
        n => format!("INSERT INTO t VALUES ({n})"),
    };
    session.execute(&sql, &[])?;
    session.commit()
}

/// A closed store after the commits `1..=commits`, checkpointed after each when
/// asked, on the mount that made it.
fn made(commits: u8, checkpoints: bool) -> Sim {
    let sim = disk();
    let database = init(&sim).unwrap();
    for n in 1..=commits {
        commit(&database, n).unwrap();
        if checkpoints {
            database.checkpoint().unwrap();
        }
    }
    drop(database);
    sim.crash(None)
}

/// The files of `from` on another disk, as a program that syncs nothing copies
/// them.
fn copied(from: &Sim) -> Sim {
    let sim = disk();
    sim.create_dir(Path::new(DB)).unwrap();
    for (name, bytes) in from.files(Path::new(DB)) {
        let file = sim.create(&path(&name)).unwrap();
        file.write_at(&bytes, 0).unwrap();
    }
    sim
}

/// Every kind of power loss, of the names alone and with the data.
fn losses(sim: &Sim) -> impl Iterator<Item = (Loss, Sim)> {
    let all = Loss::all().chain(Loss::further(sim.unsynced_entries()));
    all.map(|loss| (loss, sim.crash(Some(loss))))
}

fn holds(sim: &Sim, least: u64, case: &str) -> u64 {
    let database = open(sim).unwrap_or_else(|e| panic!("{case}: {e}"));
    let revision = database.revision().0;
    assert!(revision >= least, "{case}: {revision}");
    revision
}

/// The index of the first operation `op` on `name` that `run` makes on a disk in
/// the state of `sim`.
fn at<T>(sim: &Sim, run: impl FnOnce(&Sim) -> T, op: &str, name: &str) -> usize {
    let probe = sim.crash(None);
    run(&probe);
    let steps = probe.steps();
    let found = steps.iter().position(|s| s.op == op && s.name == name);
    found.unwrap_or_else(|| panic!("no {op} of {name} in {steps:?}"))
}

/// Commit `n` of `database`, open on `sim`, whose sync of the log fails.
fn fails_sync(sim: &Sim, database: &Database, n: u8) {
    let probe = sim.crash(None);
    let twin = open(&probe).unwrap();
    let before = probe.steps().len();
    commit(&twin, n).unwrap();
    let steps = probe.steps().split_off(before);
    let sync = |s: &Step| s.op == "sync" && s.name.starts_with("log");
    sim.arm(steps.iter().position(sync).unwrap(), Fault::Fail);
    let error = commit(database, n).unwrap_err();
    assert_eq!(error.code, ErrorCode::CommitUnknown, "{error}");
    sim.disarm();
}

/// Commit `n` of the closed store on `sim`, whose sync of the log fails.
fn doubtful(sim: &Sim, n: u8) {
    fails_sync(sim, &open(sim).unwrap(), n);
}

/// The frontier slot that holds the newest and the older record.
fn slots(sim: &Sim) -> [PathBuf; 2] {
    let sequence = |slot: &PathBuf| Frontier::decode(&sim.read(slot).unwrap()).unwrap().sequence;
    let mut slots = ["frontier-0", "frontier-1"].map(path);
    if sequence(&slots[0]) < sequence(&slots[1]) {
        slots.reverse();
    }
    slots
}

/// Damage of the disk, which leaves the change time as it was.
fn damage(sim: &Sim, file: &Path) {
    let mut bytes = sim.read(file).unwrap();
    bytes[40] ^= 1;
    sim.put(file, &bytes);
}

/// The operations that change anything.
const WRITES: [&str; 8] = [
    "write", "truncate", "sync", "sync_dir", "rename", "save_all", "remove", "create",
];

/// The changes that an open of `sim` makes.
fn open_writes(sim: &Sim, case: &str) -> Vec<Step> {
    let before = sim.steps().len();
    open(sim).unwrap_or_else(|e| panic!("{case}: {e}"));
    let mut steps = sim.steps().split_off(before);
    steps.retain(|step| WRITES.contains(&step.op));
    steps
}

#[test]
fn a_settled_open_writes_nothing() {
    let empty = disk();
    drop(init(&empty).unwrap());
    // Saved by one open, then left alone.
    let copy = copied(&made(3, true));
    assert!(!open_writes(&copy, "the first open of a copy").is_empty());
    let replayed = made(2, false);
    doubtful(&replayed, 3);
    assert!(!open_writes(&replayed, "a doubtful frame").is_empty());
    // Both notes are synced: they outlast a power loss that loses all the rest.
    for (case, sim) in [("after init", &empty), ("after the open of a copy", &copy)] {
        let sim = sim.crash(Some(Loss::TOTAL));
        assert_eq!(open_writes(&sim, case), [], "{case}");
    }
    for (case, sim) in [
        ("after init", empty.crash(None)),
        ("after commits", made(3, false)),
        ("after checkpoints", made(3, true)),
        ("after the open of a copy", copy),
        ("after the open of a doubtful frame", replayed),
    ] {
        for _ in 0..2 {
            assert_eq!(open_writes(&sim, case), [], "{case}");
        }
    }

    // A note that is damaged, missing or no file only means more work, once.
    let sim = made(2, false);
    for case in ["damaged", "too long", "missing", "a directory"] {
        match case {
            "damaged" => sim.put(&path("settled"), b"damaged"),
            // Every line still matches, but no note is that long.
            "too long" => {
                let note = sim.read(&path("settled")).unwrap();
                sim.put(&path("settled"), &[&note[..], &[0]].concat());
            }
            "missing" => sim.remove(&path("settled")).unwrap(),
            _ => {
                sim.remove(&path("settled")).unwrap();
                sim.create_dir(&path("settled")).unwrap();
            }
        }
        assert!(!open_writes(&sim, case).is_empty(), "{case}");
        // A directory there is neither removed nor read, so no open is settled.
        let again = open_writes(&sim, case);
        assert_eq!(again.is_empty(), case != "a directory", "{case}: {again:?}");
    }
}

#[test]
fn a_copy_is_saved_again_from_every_step() {
    // Without and with checkpoints, a frame beyond the frontier, bytes after the
    // last frame, a lost `notices` file.
    let beyond = || {
        let sim = made(2, false);
        sim.put(&slots(&sim)[0], &[0; 128]);
        sim
    };
    let torn = || {
        let sim = made(2, true);
        let log = sim.read(&path("log-00000001")).unwrap();
        sim.put(&path("log-00000001"), &[&log[..], b"torn"].concat());
        sim
    };
    let bare = || {
        let sim = made(2, false);
        sim.remove(&path("notices")).unwrap();
        sim
    };
    for (source, from) in [
        ("commits", made(2, false)),
        ("one checkpoint", made(1, true)),
        ("two checkpoints", made(2, true)),
        ("a frame beyond the frontier", beyond()),
        ("a torn tail", torn()),
        ("no notices", bare()),
    ] {
        let revision = if source == "one checkpoint" { 1 } else { 2 };
        for fault in FAULTS {
            for after in 0.. {
                let case = format!("{source}; {fault:?} at {after}");
                let sim = copied(&from);
                sim.arm(after, fault);
                let reported = open(&sim).is_ok();
                if !sim.disarm().fired {
                    break;
                }
                // A save of the whole copy that fails loses what nothing had
                // synced before, and no open can bring that back.
                let lost = sim.is_stopped();
                let sim = sim.crash(None).mounted();
                let database = match open(&sim) {
                    Ok(database) => database,
                    Err(error) => {
                        let gone = [ErrorCode::Corrupt, ErrorCode::NotADatabase];
                        // Never after an open that returned a database.
                        let allowed = lost && !reported && gone.contains(&error.code);
                        assert!(allowed, "{case}: {error}");
                        continue;
                    }
                };
                assert_eq!(database.revision().0, revision, "{case}");
                let next = revision as u8 + 1;
                commit(&database, next).unwrap_or_else(|e| panic!("{case}: {e}"));
                for (loss, sim) in losses(&sim) {
                    holds(&sim, revision + 1, &format!("{case}, {loss:?}"));
                }
            }
        }
    }
}

#[test]
fn a_doubtful_frame_survives_the_next_commit() {
    // A commit whose log sync failed, after revision 2.
    let failed = || {
        let sim = made(2, false);
        doubtful(&sim, 3);
        sim
    };
    // An acknowledged commit whose record is damaged.
    let newest_damaged = || {
        let sim = made(3, false);
        damage(&sim, &slots(&sim)[0]);
        sim
    };
    let older_damaged = || {
        let sim = failed();
        damage(&sim, &slots(&sim)[1]);
        sim
    };
    for (case, base, free, least) in [
        ("failed sync", failed(), None, 2),
        ("failed sync, full disk", failed(), Some(200), 2),
        ("damaged record", newest_damaged(), None, 3),
        ("damaged record, full disk", newest_damaged(), Some(200), 3),
        ("failed sync, damaged record", older_damaged(), None, 2),
        (
            "failed sync, damaged record, full disk",
            older_damaged(),
            Some(200),
            2,
        ),
    ] {
        let beside_damage = case.starts_with("failed sync, damaged");
        // Beside a damaged record a full disk refuses, and changes neither the
        // log nor the records.
        let refused = free.is_some() && case.contains("damaged record");
        let files = |sim: &Sim| {
            ["log-00000001", "frontier-0", "frontier-1"].map(|name| sim.read(&path(name)))
        };
        let log_bytes = base.read(&path("log-00000001")).map(|log| log.len());
        let needed = format!("more than {} bytes can be written", log_bytes.unwrap());
        // What a power loss finds opens at what was reported, or is CORRUPT
        // where that is allowed.
        let survives = |sim: &Sim, least: u64, corrupt: bool, case: &str| {
            for (loss, sim) in losses(sim) {
                if refused {
                    sim.set_free(None);
                }
                match open(&sim) {
                    Ok(database) => assert!(database.revision().0 >= least, "{case}, {loss:?}"),
                    Err(error) => assert!(
                        corrupt && error.code == ErrorCode::Corrupt,
                        "{case}, {loss:?}: {error}"
                    ),
                }
            }
        };
        let refusal = |sim: &Sim, case: &str| {
            let error = open(sim).err().unwrap_or_else(|| panic!("{case}: opened"));
            assert_eq!(error.code, ErrorCode::IoError, "{case}: {error}");
            assert_eq!(files(sim), files(&base), "{case}");
            error.message
        };
        let mut cut = false;
        for fault in [None].into_iter().chain(FAULTS.map(Some)) {
            for after in 0.. {
                let case = format!("{case}; {fault:?} at {after}");
                let sim = base.crash(None);
                sim.set_free(free);
                if let Some(fault) = fault {
                    sim.arm(after, fault);
                }
                let reported = match refused {
                    true => {
                        let message = refusal(&sim, &case);
                        assert!(
                            fault.is_some() || message.contains(&needed),
                            "{case}: {message}"
                        );
                        None
                    }
                    false => open(&sim).map(|database| database.revision().0).ok(),
                };
                if fault.is_some() {
                    let report = sim.disarm();
                    if !report.fired {
                        break;
                    }
                    cut |= report.op == "truncate";
                }
                // Until an open has reported, a power loss is a third fault beside
                // the failed sync and the damage.
                let corrupt = reported.is_none() && beside_damage;
                let least = reported.map_or(least, |revision| revision.max(least));
                survives(&sim, least, corrupt, &case);
                let sim = sim.crash(None).mounted();
                if refused {
                    refusal(&sim, &case);
                    sim.set_free(None);
                }
                let database = open(&sim).unwrap_or_else(|e| panic!("{case}: {e}"));
                let revision = database.revision().0;
                assert!(revision >= least, "{case}: {revision}");
                sim.set_free(None);
                let next = revision as u8 + 1;
                commit(&database, next).unwrap_or_else(|e| panic!("{case}: {e}"));
                drop(database);
                let case = format!("{case}, after a commit");
                survives(&sim, revision + 1, false, &case);
                if fault.is_none() {
                    break;
                }
            }
        }
        // A full disk handles the log in place, and some fault hits the cut.
        assert_eq!(cut, free.is_some() && !refused, "{case}");
    }
}

#[test]
fn a_lost_page_is_found_before_the_frontier() {
    // Another program cuts the last recorded frame off, saves that, writes the
    // same bytes again and fails to sync them: reads still return the frame.
    let sim = made(2, false);
    let log = path("log-00000001");
    let whole = sim.read(&log).unwrap();
    let older = sim.read(&slots(&sim)[1]).unwrap();
    let start = Frontier::decode(&older).unwrap().log_end;
    let file = sim.open(&log).unwrap();
    file.truncate(start).unwrap();
    file.sync().unwrap();
    file.write_at(&whole[start as usize..], start).unwrap();
    sim.arm(0, Fault::Fail);
    file.sync().unwrap_err();
    sim.disarm();
    // The frame is read by the verification, and lost before it is copied.
    let copy = at(&sim, open, "create", "tmp-log");
    let records = |sim: &Sim| ["frontier-0", "frontier-1"].map(|name| sim.read(&path(name)));
    let before = records(&sim);
    sim.arm(copy, Fault::Evict);
    let error = open(&sim).err().expect("the copy does not match");
    assert!(sim.disarm().fired);
    assert_eq!(error.code, ErrorCode::IoError, "{error}");
    let what = "changed while this open was saving it; open the database again";
    assert_eq!(error.message, format!("{DB}/log-00000001: {what}"));
    assert_eq!(records(&sim), before);
    // The file it was made from stays.
    let left = sim.read(&log).map(|log| log.len());
    assert_eq!(left, Some(whole.len()));
    // The next open judges it.
    match open(&sim) {
        Ok(database) => assert_eq!(database.revision().0, 2),
        Err(error) => assert_eq!(error.code, ErrorCode::Corrupt, "{error}"),
    }
}

#[test]
fn a_wrong_checkpoint_copy_is_no_database() {
    let sim = copied(&made(2, true));
    let checkpoints = |sim: &Sim| {
        let mut files = sim.files(Path::new(DB));
        files.retain(|name, _| name.starts_with("checkpoint-"));
        files
    };
    let before = checkpoints(&sim);
    assert_eq!(before.len(), 2);
    sim.arm(at(&sim, open, "write", "tmp-checkpoint"), Fault::Garble);
    let error = open(&sim).err().expect("the copy does not match");
    assert!(sim.disarm().fired);
    assert_eq!(error.code, ErrorCode::IoError, "{error}");
    let what = ": changed while this open was saving it; open the database again";
    assert!(
        error.message.starts_with(&format!("{DB}/checkpoint-")) && error.message.ends_with(what),
        "{error}"
    );
    assert_eq!(checkpoints(&sim), before);
    holds(&sim, 2, "the next open");
}

#[test]
fn a_failed_save_is_no_database() {
    let mounted_again = "may have to be mounted again before trying again";
    let copy = copied(&made(2, false));
    copy.remove(&path("settled")).unwrap();
    copy.fail_saves();
    let error = open(&copy).err().expect("no database");
    assert_eq!(error.code, ErrorCode::IoError, "{error}");
    assert!(error.message.ends_with(mounted_again), "{error}");
    assert_eq!(copy.read(&path("settled")), None);

    let sim = disk();
    sim.fail_saves();
    let error = init(&sim).err().expect("no database");
    assert_eq!(error.code, ErrorCode::IoError, "{error}");
    let next = "init did not finish; run it again with a path that does not exist yet";
    let said = format!("{mounted_again}; {next}");
    assert!(error.message.ends_with(&said), "{error}");
    assert_eq!(sim.read(&path("settled")), None);
}

#[test]
fn a_commit_that_fills_the_disk_never_blocks_a_later_open() {
    let notes = |steps: &[Step]| {
        let written = |step: &&Step| WRITES.contains(&step.op) && step.name == "settled";
        steps.iter().filter(written).count()
    };
    // Two opens on a disk without a free byte write nothing.
    let settled_on_a_full_disk = |sim: &Sim, revision: u64, case: &str| {
        sim.set_free(Some(0));
        for _ in 0..2 {
            assert_eq!(open_writes(sim, case), [], "{case}");
        }
        assert_eq!(holds(sim, revision, case), revision, "{case}");
    };
    // The next commit does not fit: a part of its frame is appended.
    let cut_off = |sim: &Sim, database: &Database, n: u8| {
        sim.set_free(Some(40));
        let error = commit(database, n).unwrap_err();
        assert_eq!(error.code, ErrorCode::IoError, "{error}");
        let next = "free space or raise the file-size limit, then reopen, look up the identity, \
                    and retry only what is not committed";
        assert!(error.message.ends_with(next), "{error}");
    };

    // A commit, a checkpoint, a commit, then the partial append, in one store.
    let sim = disk();
    let database = init(&sim).unwrap();
    commit(&database, 1).unwrap();
    database.checkpoint().unwrap();
    commit(&database, 2).unwrap();
    cut_off(&sim, &database, 3);
    drop(database);
    settled_on_a_full_disk(&sim, 2, "a partial append");

    // A session that only read, whose closing checkpoint found no space.
    let sim = made(2, false);
    let database = open(&sim).unwrap();
    sim.set_free(Some(0));
    let error = database.close().unwrap_err();
    assert_eq!(error.code, ErrorCode::IoError, "{error}");
    settled_on_a_full_disk(&sim, 2, "a closing checkpoint");

    // An open in place and then a failed append writes no note.
    let sim = made(2, false);
    doubtful(&sim, 3);
    sim.set_free(Some(200));
    let database = open(&sim).unwrap();
    let before = sim.steps().len();
    cut_off(&sim, &database, 4);
    drop(database);
    assert_eq!(notes(&sim.steps().split_off(before)), 0);

    // The cut, or its sync, fails too: no line is written.
    let append = {
        let sim = made(2, false);
        let database = open(&sim).unwrap();
        commit(&database, 3).unwrap();
        let before = sim.steps().len();
        commit(&database, 4).unwrap();
        let steps = sim.steps().split_off(before);
        let write = |s: &Step| s.op == "write" && s.name.starts_with("log");
        steps.iter().position(write).unwrap()
    };
    for (later, failed) in [(0, "truncate"), (1, "sync")] {
        let sim = made(2, false);
        let database = open(&sim).unwrap();
        commit(&database, 3).unwrap();
        sim.arm(append, Fault::Fail);
        sim.arm(later, Fault::Fail);
        let error = commit(&database, 4).unwrap_err();
        assert_eq!(error.code, ErrorCode::IoError, "{failed}: {error}");
        assert_eq!(sim.disarm().op, failed);
        let before = sim.steps().len();
        drop(database);
        assert_eq!(notes(&sim.steps().split_off(before)), 0, "{failed}");

        let files = |sim: &Sim| {
            ["log-00000001", "frontier-0", "frontier-1"].map(|name| sim.read(&path(name)))
        };
        let left = files(&sim);
        sim.set_free(Some(0));
        let error = open(&sim).err().expect("no room");
        assert_eq!(error.code, ErrorCode::IoError, "{failed}: {error}");
        assert_eq!(files(&sim), left, "{failed}");
        sim.set_free(None);
        let database = open(&sim).unwrap();
        assert_eq!(database.revision().0, 3, "{failed}");
        commit(&database, 4).unwrap();
        drop(database);
        for (loss, sim) in losses(&sim) {
            holds(&sim, 4, &format!("{failed}, {loss:?}"));
        }
    }
}

#[test]
fn a_change_in_the_tick_of_the_note_is_seen() {
    let sim = disk();
    sim.coarse();
    let database = init(&sim).unwrap();
    commit(&database, 1).unwrap();
    drop(database);
    // The clock stands still unless the store waits, and it waited long enough.
    assert_eq!(open_writes(&sim, "settled"), []);

    for name in ["log-00000001", "frontier-0", "boot-0", "notices"] {
        let database = open(&sim).unwrap();
        commit(&database, database.revision().0 as u8 + 1).unwrap();
        drop(database);
        // Another program writes the same bytes again in the tick of the note.
        let file = sim.open(&path(name)).unwrap();
        let bytes = sim.read(&path(name)).unwrap();
        file.write_at(&bytes, 0).unwrap();
        assert!(!open_writes(&sim, name).is_empty(), "{name}");
        assert_eq!(open_writes(&sim, name), [], "{name}");
    }
}

#[test]
fn a_stopped_file_system_reports_no_database() {
    // The parent cannot be read, and an entry above the path cannot be written,
    // which `syncfs` does not report.
    let denied = |sim: &Sim| {
        let sim = sim.crash(None);
        sim.deny(Path::new("/p"));
        sim
    };

    let copy = copied(&made(2, false));
    let save = at(&denied(&copy), open, "save_all", "db");
    let sim = denied(&copy);
    sim.arm(save, Fault::Halt);
    let error = open(&sim).err().expect("no database");
    assert_eq!(error.code, ErrorCode::IoError, "{error}");

    let save = at(&denied(&disk()), init, "save_all", "db");
    let sim = denied(&disk());
    sim.arm(save, Fault::Halt);
    let error = init(&sim).err().expect("no database");
    assert_eq!(error.code, ErrorCode::IoError, "{error}");
    let error = open(&sim.mounted()).err().expect("unfinished");
    assert_eq!(error.code, ErrorCode::NotADatabase, "{error}");

    // Without the fault, a parent that cannot be read is accepted.
    open(&denied(&copy)).unwrap();
    init(&denied(&disk())).unwrap();
}

#[test]
fn a_copy_up_makes_the_place_unsettled() {
    // A new container of an image that holds the database.
    let sim = made(2, false);
    sim.overlay();
    let database = open(&sim).unwrap();
    commit(&database, 3).unwrap();
    drop(database);
    for (loss, sim) in losses(&sim) {
        holds(&sim, 3, &format!("{loss:?}"));
    }
    assert_eq!(open_writes(&sim, "settled"), []);
}

#[test]
fn an_old_error_of_another_file_is_no_failure() {
    // `syncfs` reports it once.
    let sim = disk();
    sim.report_old_error();
    drop(init(&sim).unwrap());
    let sim = copied(&made(2, false));
    sim.report_old_error();
    holds(&sim, 2, "an open");
    for (loss, sim) in losses(&sim) {
        holds(&sim, 2, &format!("{loss:?}"));
    }
}

#[test]
fn a_store_vouches_only_for_what_it_may() {
    let notes = |steps: &[Step]| {
        let written = |step: &&Step| WRITES.contains(&step.op) && step.name == "settled";
        steps.iter().filter(written).count()
    };
    // After a commit that failed, the drop writes nothing, also when the store
    // committed before.
    let sim = made(1, false);
    let database = open(&sim).unwrap();
    commit(&database, 2).unwrap();
    fails_sync(&sim, &database, 3);
    let before = sim.steps().len();
    drop(database);
    assert_eq!(notes(&sim.steps().split_off(before)), 0);

    // A store that handled a file in place on a full disk writes none either,
    // so the next open with free space saves the log again.
    let sim = made(2, false);
    doubtful(&sim, 3);
    sim.set_free(Some(200));
    let database = open(&sim).unwrap();
    sim.set_free(None);
    let before = sim.steps().len();
    commit(&database, 4).unwrap();
    drop(database);
    assert_eq!(notes(&sim.steps().split_off(before)), 0);
    let steps = open_writes(&sim, "space freed");
    assert!(steps.iter().any(|s| s.name == "tmp-log"), "{steps:?}");

    // What another program changes while the store is open is not vouched for.
    for name in ["boot-0", "boot-1", "notices"] {
        let sim = made(1, false);
        let database = open(&sim).unwrap();
        commit(&database, 2).unwrap();
        let bytes = sim.read(&path(name)).unwrap();
        sim.open(&path(name)).unwrap().write_at(&bytes, 0).unwrap();
        drop(database);
        assert!(!open_writes(&sim, name).is_empty(), "{name}");
    }
    let sim = made(1, false);
    let database = open(&sim).unwrap();
    commit(&database, 2).unwrap();
    sim.create(&path("foreign")).unwrap();
    drop(database);
    let steps = open_writes(&sim, "a new entry");
    assert!(steps.iter().any(|s| s.op == "save_all"), "{steps:?}");

    // Every other store that committed renews the note, without a sync.
    let sim = made(2, true);
    let database = open(&sim).unwrap();
    commit(&database, 3).unwrap();
    database.checkpoint().unwrap();
    let before = sim.steps().len();
    drop(database);
    let steps = sim.steps().split_off(before);
    assert!(
        notes(&steps) > 0 && steps.iter().all(|s| s.op != "sync"),
        "{steps:?}"
    );
    // It holds no line of the checkpoint that was removed.
    let note = String::from_utf8(sim.read(&path("settled")).unwrap()).unwrap();
    let lines = note.lines().filter_map(|line| line.split_once(' '));
    let named: Vec<&str> = lines
        .map(|(name, _)| name)
        .filter(|name| name.starts_with("checkpoint-"))
        .collect();
    assert_eq!(named.len(), 2, "{note}");
    for name in named {
        assert!(sim.read(&path(name)).is_some(), "{name}: {note}");
    }
    assert_eq!(open_writes(&sim, "after the drop"), []);
}

#[test]
fn a_lock_from_the_future_is_known_again() {
    let ahead = || {
        let sim = made(2, false);
        sim.set_ahead(&path("LOCK"));
        sim
    };
    let sim = ahead();
    assert!(!open_writes(&sim, "ahead").is_empty());
    assert_eq!(open_writes(&sim, "the next open"), []);

    // Nor after a power loss that follows the first open: the cut was synced.
    let sim = ahead();
    open(&sim).unwrap();
    let sim = sim.crash(Some(Loss::TOTAL));
    assert_eq!(open_writes(&sim, "after a power loss"), []);

    // The cut of `LOCK` fails: the note is without its line, and the others count.
    let sim = ahead();
    sim.arm(at(&sim, open, "truncate", "LOCK"), Fault::Fail);
    open(&sim).unwrap();
    assert!(sim.disarm().fired);
    let note = sim.read(&path("settled")).unwrap();
    assert!(note.starts_with(b"LOCK -\n"), "{note:?}");
    let steps = open_writes(&sim, "without its line");
    assert!(steps.iter().all(|s| s.name != "tmp-log"), "{steps:?}");
    assert_eq!(open_writes(&sim, "with its line"), []);
}

#[test]
fn a_checkpoint_that_leaves_its_file_vouches_for_no_place() {
    // A session that only opened. Its checkpoint fails, and so does the removal
    // of what it wrote.
    let sim = made(2, false);
    let write = {
        let probe = sim.crash(None);
        let twin = open(&probe).unwrap();
        let before = probe.steps().len();
        twin.checkpoint().unwrap();
        let steps = probe.steps().split_off(before);
        let write = |s: &Step| s.op == "write" && s.name == "tmp-checkpoint";
        steps.iter().position(write).unwrap()
    };
    let database = open(&sim).unwrap();
    sim.arm(write, Fault::Fail);
    sim.arm(0, Fault::Fail);
    database.checkpoint().unwrap_err();
    assert_eq!(sim.disarm().op, "remove");
    assert!(sim.read(&path("tmp-checkpoint")).is_some());
    drop(database);
    let steps = open_writes(&sim, "after the drop");
    assert!(steps.iter().any(|s| s.op == "save_all"), "{steps:?}");
}

/// The inode of each file of `dir` but the shared `LOCK`.
fn inodes(sim: &Sim, dir: &str) -> Vec<String> {
    let names = sim.files(Path::new(dir)).into_keys();
    let inode = |name: String| {
        let file = sim.open(&Path::new(dir).join(name)).unwrap();
        file.identity().unwrap().file
    };
    names.filter(|name| name != "LOCK").map(inode).collect()
}

fn open_at(sim: &Sim, dir: &str) -> Result<Database, Error> {
    Database::open_with(
        Path::new(dir),
        Arc::new(sim.clone()),
        StoreLimits::default(),
    )
}

/// A closed store with one long row, and its checkpoint when asked.
fn long_row(checkpoint: bool) -> Sim {
    let sim = disk();
    let database = init(&sim).unwrap();
    commit(&database, 1).unwrap();
    let mut session = database.session();
    session.execute("CREATE TABLE s (a TEXT)", &[]).unwrap();
    let insert = format!("INSERT INTO s VALUES ('{}')", "x".repeat(4000));
    session.execute(&insert, &[]).unwrap();
    if checkpoint {
        database.checkpoint().unwrap();
    }
    drop(session);
    drop(database);
    sim.crash(None)
}

#[test]
fn a_linked_copy_is_never_written_to() {
    const MONDAY: &str = "/p/monday";
    const TUESDAY: &str = "/p/tuesday";
    // Every file but the note is shared, or only the log or the checkpoint is.
    for only in [
        None,
        Some("log-00000001"),
        Some("checkpoint-0000000000000002"),
    ] {
        let case = format!("{only:?}");
        let sim = long_row(only.is_some_and(|name| name.starts_with("checkpoint")));
        for dir in [MONDAY, TUESDAY] {
            sim.add_dir(Path::new(dir));
            for (name, bytes) in sim.files(Path::new(DB)) {
                let to = Path::new(dir).join(&name);
                if only.is_none_or(|only| only == name) {
                    sim.hard_link(&path(&name), &to);
                } else {
                    sim.create(&to).unwrap().write_at(&bytes, 0).unwrap();
                }
            }
        }
        // With a shared `LOCK` the other copy gets less space; else the one that
        // was settled before its file was linked.
        let (first, second) = match only {
            None => (DB, MONDAY),
            Some(_) => (MONDAY, DB),
        };
        drop(open_at(&sim, first).unwrap_or_else(|e| panic!("{case}: {e}")));
        if only.is_none() {
            let own = inodes(&sim, first);
            for other in [MONDAY, TUESDAY] {
                let theirs = inodes(&sim, other);
                assert!(own.iter().all(|file| !theirs.contains(file)), "{case}");
            }
        }

        let kept = sim.files(Path::new(TUESDAY));
        let needed = only.unwrap_or("log-00000001");
        let needed = kept[needed].len();
        sim.set_free(Some(1024));
        let error = open_at(&sim, second).err().expect(&case);
        assert_eq!(error.code, ErrorCode::IoError, "{case}: {error}");
        let said = format!("more than {needed} bytes can be written");
        assert!(error.message.contains(&said), "{case}: {error}");
        assert_eq!(sim.files(Path::new(TUESDAY)), kept, "{case}");

        sim.set_free(None);
        let database = open_at(&sim, second).unwrap_or_else(|e| panic!("{case}: {e}"));
        commit(&database, 2).unwrap();
        database.checkpoint().unwrap();
        drop(database);
        assert_eq!(sim.files(Path::new(TUESDAY)), kept, "{case}");
        drop(open_at(&sim, TUESDAY).unwrap_or_else(|e| panic!("{case}: {e}")));

        let found = [DB, MONDAY, TUESDAY].map(|dir| inodes(&sim, dir));
        let mut all: Vec<&String> = found.iter().flatten().collect();
        let count = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), count, "{case}: {found:?}");
        for dir in [DB, MONDAY, TUESDAY] {
            let before = sim.steps().len();
            drop(open_at(&sim, dir).unwrap_or_else(|e| panic!("{case}: {e}")));
            let steps = sim.steps().split_off(before);
            let writes = steps.iter().filter(|s| WRITES.contains(&s.op));
            assert_eq!(writes.count(), 0, "{case}, {dir}: {steps:?}");
        }
    }

    // Linked while the store is open: neither its drop nor a later open vouches.
    let sim = made(1, false);
    let database = open(&sim).unwrap();
    sim.add_dir(Path::new(MONDAY));
    let other = Path::new(MONDAY).join("log-00000001");
    sim.hard_link(&path("log-00000001"), &other);
    commit(&database, 2).unwrap();
    drop(database);
    let kept = sim.read(&other);
    let before = sim.steps().len();
    let database = open(&sim).unwrap();
    let steps = sim.steps().split_off(before);
    let copied = |s: &Step| s.op == "create" && s.name == "tmp-log";
    assert!(steps.iter().any(copied), "{steps:?}");
    commit(&database, 3).unwrap();
    assert_eq!(sim.read(&other), kept);
}

#[cfg(unix)]
mod moved {
    use std::collections::{BTreeMap, VecDeque};
    use std::ffi::OsString;
    use std::fs::{self, TryLockError};
    use std::io;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

    use boundsdb_store::StdVfs;

    use super::*;
    use crate::common::Temp;

    /// What runs at an armed point, once.
    type Hook = Box<dyn FnOnce() + Send>;

    /// The call that a hook waits for, any without one, and how many of those
    /// still pass.
    type Armed = (Option<&'static str>, usize, Hook);

    #[derive(Default)]
    struct Watched {
        held: AtomicBool,
        calls: Mutex<Vec<&'static str>>,
        /// The directories synced by path once `LOCK` was held.
        synced: Mutex<Vec<PathBuf>>,
        /// From a hook on, every write and file sync fails.
        fails: AtomicBool,
        /// The hooks, in the order in which they run.
        armed: Mutex<VecDeque<Armed>>,
    }

    /// `StdVfs` on real files. Once `LOCK` is held and confirmed it records each
    /// call by path and each question, and runs the armed hooks right before a
    /// question, opening, listing or directory sync. It saves no file system: the
    /// test opens hundreds of times.
    #[derive(Clone, Default)]
    struct Watch(Arc<Watched>);

    impl Watch {
        fn call(&self, op: &'static str) {
            if !self.0.held.load(SeqCst) {
                return;
            }
            // A write or file sync goes through a handle, so it needs no question.
            let by_handle = matches!(op, "write" | "sync");
            if !matches!(op, "create" | "mkdir" | "rename" | "remove") {
                self.run(op, !by_handle);
            }
            if !by_handle {
                self.0.calls.lock().unwrap().push(op);
            }
        }

        /// A point that is no call by path, for the hooks that wait for it.
        fn hook(&self, op: &'static str) {
            if self.0.held.load(SeqCst) {
                self.run(op, false);
            }
        }

        /// Runs the first armed hook when it waits for `op`; `any` also lets
        /// one without a call pass or run.
        fn run(&self, op: &'static str, any: bool) {
            let mut armed = self.0.armed.lock().unwrap();
            if let Some((wanted, left, _)) = armed.front_mut()
                && wanted.map_or(any, |wanted| wanted == op)
            {
                match left.checked_sub(1) {
                    Some(less) => *left = less,
                    None => (armed.pop_front().unwrap().2)(),
                }
            }
        }

        fn may_write(&self) -> io::Result<()> {
            match self.0.fails.load(SeqCst) {
                true => Err(io::Error::other("injected")),
                false => Ok(()),
            }
        }

        fn file(&self, file: Box<dyn VfsFile>, directory: bool) -> Box<dyn VfsFile> {
            Box::new(Watching(file, self.clone(), directory))
        }
    }

    /// A file of a `Watch`, or a directory when the flag is set.
    struct Watching(Box<dyn VfsFile>, Watch, bool);

    impl VfsFile for Watching {
        fn try_lock(&self) -> Result<(), TryLockError> {
            self.0.try_lock()
        }
        fn is_at(&self, path: &Path) -> io::Result<bool> {
            self.1.call("is_at");
            let there = self.0.is_at(path);
            // `LOCK` is confirmed once the directory was asked for the first time.
            if self.2 {
                self.1.0.held.store(true, SeqCst);
            }
            there
        }
        fn length(&self) -> io::Result<u64> {
            self.0.length()
        }
        fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
            self.0.read_at(buffer, offset)
        }
        fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()> {
            self.1.call("write");
            self.1.may_write()?;
            self.0.write_at(data, offset)
        }
        fn sync(&self) -> io::Result<()> {
            // The sync of the held directory is one of its directory syncs.
            self.1.call(if self.2 { "sync_dir" } else { "sync" });
            self.1.may_write()?;
            self.0.sync()
        }
        fn truncate(&self, length: u64) -> io::Result<()> {
            self.0.truncate(length)
        }
        fn owner_and_mode(&self) -> io::Result<OwnerMode> {
            self.1.hook("owner_and_mode");
            self.0.owner_and_mode()
        }
        fn keep_owner_and_mode(&self, of: OwnerMode) -> io::Result<()> {
            self.1.hook("keep_mode");
            self.0.keep_owner_and_mode(of)
        }
        fn identity(&self) -> io::Result<Identity> {
            self.0.identity()
        }
        fn save_all(&self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Vfs for Watch {
        fn now(&self) -> std::time::SystemTime {
            StdVfs.now()
        }
        fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
            StdVfs.resolve(path)
        }
        fn create_dir(&self, path: &Path) -> io::Result<()> {
            self.call("mkdir");
            StdVfs.create_dir(path)
        }
        fn create(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
            self.call("create");
            Ok(self.file(StdVfs.create(path)?, false))
        }
        fn create_private(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
            self.call("create");
            let file = self.file(StdVfs.create_private(path)?, false);
            self.hook("created");
            Ok(file)
        }
        fn open(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
            self.call("open");
            Ok(self.file(StdVfs.open(path)?, false))
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.call("rename");
            StdVfs.rename(from, to)
        }
        fn remove(&self, path: &Path) -> io::Result<()> {
            self.call("remove");
            StdVfs.remove(path)
        }
        fn list(&self, path: &Path) -> io::Result<Vec<OsString>> {
            self.call("list");
            StdVfs.list(path)
        }
        fn sync_dir(&self, path: &Path) -> io::Result<()> {
            if self.0.held.load(SeqCst) {
                self.0.synced.lock().unwrap().push(path.to_owned());
            }
            self.call("sync_dir");
            StdVfs.sync_dir(path)
        }
        fn open_dir(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
            self.call("open_dir");
            Ok(self.file(StdVfs.open_dir(path)?, true))
        }
        fn place(&self, dir: &Path) -> io::Result<Identity> {
            StdVfs.place(dir)
        }
        fn tick(&self) {
            StdVfs.tick()
        }
    }

    /// Every file of a directory with its content; `None` without the directory.
    fn real_files(dir: &Path) -> Option<BTreeMap<OsString, Vec<u8>>> {
        let entries = fs::read_dir(dir).ok()?;
        let read = |entry: io::Result<fs::DirEntry>| {
            let entry = entry.unwrap();
            (entry.file_name(), fs::read(entry.path()).unwrap())
        };
        Some(entries.map(read).collect())
    }

    fn real_copy(from: &Path, to: &Path) {
        fs::create_dir(to).unwrap();
        for (name, bytes) in real_files(from).unwrap() {
            fs::write(to.join(name), bytes).unwrap();
        }
    }

    /// Puts the `LOCK` of `from` in place of that of `to`, as a hard link.
    fn link_lock(from: &Path, to: &Path) {
        fs::remove_file(to.join("LOCK")).unwrap();
        fs::hard_link(from.join("LOCK"), to.join("LOCK")).unwrap();
    }

    fn real_init(dir: &Path, watch: &Watch, id: u8) -> Result<Database, Error> {
        let vfs = Arc::new(watch.clone());
        Database::init_with(dir, vfs, StoreLimits::default(), DatabaseId([id; 16]))
    }

    fn real_open(dir: &Path, watch: &Watch) -> Result<Database, Error> {
        Database::open_with(dir, Arc::new(watch.clone()), StoreLimits::default())
    }

    /// A closed database with a checkpoint and two commits.
    fn source(dir: &Path, id: u8) {
        let database = real_init(dir, &Watch::default(), id).unwrap();
        commit(&database, 1).unwrap();
        database.checkpoint().unwrap();
        commit(&database, 2).unwrap();
    }

    const CALLS: [&str; 5] = ["init", "open", "commit", "checkpoint", "drop"];

    /// The one next step of a refusal for a moved directory, once init has finished.
    const STEP: &str = "if it is open here, close it or end the session; then open it where it is \
        now, or restore a copy if it was removed; look up there the identity of each commit made \
        since the move or removal began, or, in a restored copy, since that copy was made, and run \
        again what is not committed";

    /// The call under test. `made` runs for an init and an open, and `database`
    /// is the open one that the others work on.
    fn run(
        call: &str,
        made: impl FnOnce() -> Result<Database, Error>,
        database: &mut Option<Database>,
    ) -> Result<(), Error> {
        match call {
            "init" | "open" => made().map(|made| *database = Some(made)),
            "commit" => commit(database.as_ref().unwrap(), 3).map(drop),
            "checkpoint" => database.as_ref().unwrap().checkpoint().map(drop),
            _ => {
                *database = None;
                Ok(())
            }
        }
    }

    /// Makes `db` what `call` starts from, with the open database that it works
    /// on, and returns the revision that was acknowledged.
    fn ready(call: &str, source: &Path, db: &Path, watch: &Watch) -> (Option<Database>, u8) {
        if call == "init" {
            return (None, 0);
        }
        real_copy(source, db);
        // A lost file, so that the open also meets one that is not there.
        if call == "open" {
            fs::remove_file(db.join("notices")).unwrap();
            return (None, 2);
        }
        let database = real_open(db, watch).unwrap();
        if call == "commit" {
            return (Some(database), 2);
        }
        commit(&database, 3).unwrap();
        (Some(database), 3)
    }

    /// The refusal of the guard: that the directory was moved, and the one next
    /// step, which is another one for init.
    fn refused(call: &str, db: &Path, error: &Error, case: &str) {
        assert_eq!(error.code, ErrorCode::IoError, "{case}: {error}");
        let next = match call {
            "init" => "init did not finish; run it again with a path that does not exist yet",
            _ => STEP,
        };
        let said = format!(
            "the directory {}, or a file in it, was moved, replaced or removed while the database \
             was in use; {next}",
            db.display()
        );
        let message = &error.message;
        assert_eq!(message.matches(&said).count(), 1, "{case}: {error}");
        assert!(!message.contains("doctor"), "{case}: {error}");
        if call == "init" {
            assert!(message.ends_with(&said), "{case}: {error}");
        }
        if call == "commit" {
            let end = format!("{said}; this transaction was not committed");
            assert!(message.ends_with(&end), "{case}: {error}");
            assert!(!message.contains("look up the identity"), "{case}: {error}");
        }
    }

    #[test]
    fn a_moved_directory_is_never_written_to() {
        let temp = Temp::new("moved");
        let root = temp.0.canonicalize().unwrap();
        let [db, aside, first, second] =
            ["db", "aside", "first", "second"].map(|name| root.join(name));
        source(&first, 1);
        source(&second, 2);
        moves(&db, &aside, &first);
        exchanges(&db, &aside, &first, &second);
        questions_that_fail();
        gone_before_the_directory_is_held(&db, &aside, &first);
        failures_after_a_move(&db, &aside);
        checkpoints_that_fail_after_a_move(&db, &aside, &first);
        modes_are_not_taken_from_another(&db, &aside, &first, &second);
    }

    /// Two databases change places around each read of owner and mode and back.
    fn modes_are_not_taken_from_another(db: &Path, aside: &Path, first: &Path, second: &Path) {
        use std::os::unix::fs::PermissionsExt;

        let other = db.with_file_name("other");
        let set = |dir: &Path, mode| {
            for name in real_files(dir).unwrap().keys() {
                let mode = fs::Permissions::from_mode(mode);
                fs::set_permissions(dir.join(name), mode).unwrap();
            }
        };
        let modes = |dir: &Path| {
            let names = real_files(dir).unwrap().into_keys();
            let mode = |name| fs::metadata(dir.join(name)).unwrap().permissions().mode() & 0o777;
            names.map(mode).collect::<Vec<u32>>()
        };
        let exchange = |count: &Arc<Mutex<u8>>| -> Hook {
            let (a, b, spare) = (db.to_owned(), other.clone(), aside.to_owned());
            let count = count.clone();
            Box::new(move || {
                fs::rename(&a, &spare).unwrap();
                fs::rename(&b, &a).unwrap();
                fs::rename(&spare, &b).unwrap();
                *count.lock().unwrap() += 1;
            })
        };
        // The reads come between the create of a file and its change.
        for there in ["created", "owner_and_mode"] {
            for call in ["open", "checkpoint", "drop"] {
                for nth in 0.. {
                    let case = format!("{call}, {there} {nth}");
                    for dir in [db, aside, &other] {
                        let _ = fs::remove_dir_all(dir);
                    }
                    real_copy(second, &other);
                    set(&other, 0o604);
                    let watch = Watch::default();
                    let (mut database, _) = ready(call, first, db, &watch);
                    set(db, 0o640);
                    // So that the drop makes the note anew.
                    if call == "drop" {
                        fs::remove_file(db.join("settled")).unwrap();
                    }
                    let exchanged = Arc::new(Mutex::new(0));
                    watch.0.armed.lock().unwrap().extend([
                        (Some(there), nth, exchange(&exchanged)),
                        (Some("keep_mode"), 0, exchange(&exchanged)),
                    ]);
                    let result = run(call, || real_open(db, &watch), &mut database);
                    watch.0.armed.lock().unwrap().clear();
                    let exchanged_times = *exchanged.lock().unwrap();
                    if exchanged_times == 1 {
                        exchange(&exchanged)();
                    }
                    if exchanged_times == 0 {
                        result.unwrap_or_else(|e| panic!("{case}: {e}"));
                        assert!(nth > 0, "{case}: nothing was read");
                        break;
                    }
                    drop(database);
                    assert!(!modes(db).contains(&0o604), "{case}: {:?}", modes(db));
                    let theirs = modes(&other);
                    assert!(!theirs.contains(&0o640), "{case}: {theirs:?}");
                }
            }
        }
    }

    /// The directory goes away between the open of `LOCK` and that of the directory.
    fn gone_before_the_directory_is_held(db: &Path, aside: &Path, source: &Path) {
        for (call, file) in [
            ("init", false),
            ("open", false),
            ("init", true),
            ("open", true),
        ] {
            for dir in [db, aside] {
                let _ = fs::remove_dir_all(dir);
                let _ = fs::remove_file(dir);
            }
            // A file at the path itself opens as a directory does, so the file
            // takes the place of the directory above.
            let above = db;
            fs::create_dir(above).unwrap();
            let db = &above.join("db");
            let watch = Watch::default();
            if call == "open" {
                real_copy(source, db);
            }
            watch.0.held.store(true, SeqCst);
            let (from, to) = (above.to_owned(), aside.to_owned());
            let gone: Hook = Box::new(move || {
                fs::rename(&from, &to).unwrap();
                if file {
                    fs::write(&from, "").unwrap();
                }
            });
            let armed = (Some("open_dir"), 0, gone);
            watch.0.armed.lock().unwrap().push_back(armed);
            let made = match call {
                "init" => real_init(db, &watch, 1),
                _ => real_open(db, &watch),
            };
            let error = made.err().expect(call);
            match call {
                "init" => refused(call, db, &error, call),
                _ => assert_eq!(error.code, ErrorCode::NotADatabase, "{error}"),
            }
            assert!(!db.exists(), "{call}");
        }
        fs::remove_file(db).unwrap();
    }

    /// A write or file sync of init fails after its directory was moved away, or
    /// after a copy that shares `LOCK` took its path.
    fn failures_after_a_move(db: &Path, aside: &Path) {
        for op in ["write", "sync"] {
            for linked in [false, true] {
                for at in 0.. {
                    let case = format!("{op} {at}, linked {linked}");
                    for dir in [db, aside] {
                        let _ = fs::remove_dir_all(dir);
                    }
                    let watch = Watch::default();
                    let (watched, from, to) = (watch.0.clone(), db.to_owned(), aside.to_owned());
                    let moved: Hook = Box::new(move || {
                        fs::rename(&from, &to).unwrap();
                        if linked {
                            real_copy(&to, &from);
                            link_lock(&to, &from);
                        }
                        watched.fails.store(true, SeqCst);
                    });
                    watch
                        .0
                        .armed
                        .lock()
                        .unwrap()
                        .push_back((Some(op), at, moved));
                    let result = real_init(db, &watch, 1);
                    if !watch.0.fails.load(SeqCst) {
                        result.unwrap_or_else(|e| panic!("{case}: {e}"));
                        assert!(at > 0, "{case}");
                        break;
                    }
                    match result {
                        // Only the note was left, and the moved store is whole.
                        Ok(made) => {
                            drop(made);
                            let found = real_open(aside, &Watch::default()).unwrap();
                            assert_eq!(found.revision().0, 0, "{case}");
                        }
                        Err(error) => {
                            let next = "; init did not finish; run it again with a path that does \
                                        not exist yet";
                            assert!(error.message.ends_with(next), "{case}: {error}");
                            assert!(!error.message.contains("doctor"), "{case}: {error}");
                        }
                    }
                }
            }
        }
    }

    /// What a failed checkpoint says of a database that it cannot find whole.
    fn unpromised(db: &Path) -> String {
        format!(
            "; the database in {} is no longer all there, or that cannot be checked; if nothing \
             was moved, replaced or removed, correct the cause, open it again and look up there \
             the identity of each commit before running any of them again; otherwise, {STEP}",
            db.display()
        )
    }

    /// What is done to one file of a database.
    enum Change {
        Nothing,
        Gone,
        Cut,
        Put(Vec<u8>),
    }

    /// Puts another file that holds `bytes` at `path`.
    fn put(path: &Path, bytes: &[u8]) {
        fs::remove_file(path).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// A checkpoint fails for another reason than the move that it then meets.
    fn checkpoints_that_fail_after_a_move(db: &Path, aside: &Path, source: &Path) {
        // Before the first rename and after it.
        for nth in 0..2 {
            for dir in [db, aside] {
                let _ = fs::remove_dir_all(dir);
            }
            let watch = Watch::default();
            let (mut database, _) = ready("checkpoint", source, db, &watch);
            let (watched, from, to) = (watch.0.clone(), db.to_owned(), aside.to_owned());
            let moved: Hook = Box::new(move || {
                fs::rename(&from, &to).unwrap();
                watched.fails.store(true, SeqCst);
            });
            let armed = (Some("sync"), nth, moved);
            watch.0.armed.lock().unwrap().push_back(armed);
            let case = format!("sync {nth}");
            let failed = run("checkpoint", || unreachable!(), &mut database);
            let error = failed.expect_err(&case);
            assert!(error.message.contains(": injected"), "{case}: {error}");
            assert!(error.message.ends_with(&unpromised(db)), "{case}: {error}");
            promises_nothing(&error, &case);
        }
    }

    fn promises_nothing(error: &Error, case: &str) {
        for part in ["is saved in", "do not run"] {
            assert!(!error.message.contains(part), "{case}: {error}");
        }
    }

    /// The directory is moved away at one point, and something else takes its path.
    fn moves(db: &Path, aside: &Path, source: &Path) {
        // Checkpoints that left the store writable.
        let mut writable = 0;
        for call in CALLS {
            for put in ["nothing", "a copy", "a linked copy", "a new database"] {
                for at in 0.. {
                    let case = format!("{call}, {put}, at {at}");
                    for dir in [db, aside] {
                        let _ = fs::remove_dir_all(dir);
                    }
                    let watch = Watch::default();
                    let (mut database, mut revision) = ready(call, source, db, &watch);

                    let left = Arc::new(Mutex::new(None));
                    let (found, from, to) = (left.clone(), db.to_owned(), aside.to_owned());
                    let hook: Hook = Box::new(move || {
                        fs::rename(&from, &to).unwrap();
                        match put {
                            "a copy" => real_copy(&to, &from),
                            // As `cp -al` leaves it after an open of the original.
                            "a linked copy" => {
                                real_copy(&to, &from);
                                link_lock(&to, &from);
                            }
                            "a new database" => {
                                let other = real_init(&from, &Watch::default(), 3).unwrap();
                                commit(&other, 1).unwrap();
                            }
                            _ => {}
                        }
                        *found.lock().unwrap() = Some(real_files(&from));
                    });
                    watch.0.calls.lock().unwrap().clear();
                    watch.0.armed.lock().unwrap().push_back((None, at, hook));
                    let made = || match call {
                        "init" => real_init(db, &watch, 1),
                        _ => real_open(db, &watch),
                    };
                    let result = run(call, made, &mut database);
                    watch.0.armed.lock().unwrap().clear();

                    let calls = watch.0.calls.lock().unwrap().clone();
                    for (index, &op) in calls.iter().enumerate() {
                        let asked = match op {
                            "is_at" => continue,
                            "create" | "mkdir" | "rename" | "remove" => index.checked_sub(1),
                            _ => Some(index + 1),
                        };
                        let asked = asked.and_then(|at| calls.get(at));
                        assert_eq!(asked, Some(&"is_at"), "{case}: {op} in {calls:?}");
                    }
                    let synced = watch.0.synced.lock().unwrap();
                    assert!(!synced.iter().any(|dir| dir == db), "{case}: {synced:?}");
                    drop(synced);
                    let Some(left) = left.lock().unwrap().take() else {
                        // It ran whole, past its last point.
                        result.unwrap_or_else(|e| panic!("{case}: {e}"));
                        let asked = calls.iter().filter(|&&op| op == "is_at").count();
                        assert!(asked > usize::from(call == "commit"), "{case}");
                        assert!(at > 0, "{case}");
                        break;
                    };
                    assert_eq!(real_files(db), left, "{case}");
                    let mut stopped = false;
                    match result {
                        // Only the note was left.
                        Ok(()) => {
                            assert!(["init", "open", "drop"].contains(&call), "{case}");
                            // Nor does the handle write there later.
                            if let Some(database) = &database {
                                let error = commit(database, revision + 1).expect_err(&case);
                                refused("commit", db, &error, &case);
                                assert_eq!(real_files(db), left, "{case}");
                            }
                        }
                        Err(error) => {
                            refused(call, db, &error, &case);
                            // Not in `refused`: databases that changed places and
                            // back are in place again, so theirs is kept.
                            if call == "checkpoint" {
                                promises_nothing(&error, &case);
                            }
                            stopped = error.message.contains("writes stop until");
                        }
                    }

                    if ["commit", "checkpoint"].contains(&call) {
                        assert_eq!(real_files(db), left, "{case}");
                        let _ = fs::remove_dir_all(db);
                        fs::rename(aside, db).unwrap();
                        let handle = database.take().unwrap();
                        match commit(&handle, revision + 1) {
                            Ok(_) => {
                                assert!(!stopped, "{case}");
                                revision += 1;
                                writable += usize::from(call == "checkpoint" && put == "nothing");
                            }
                            Err(error) => {
                                assert!(stopped, "{case}: {error}");
                                assert_eq!(error.code, ErrorCode::ReadOnly, "{case}: {error}");
                            }
                        }
                        drop(handle);
                        let found = real_open(db, &Watch::default()).unwrap();
                        assert_eq!(found.revision().0, u64::from(revision), "{case}");
                        continue;
                    }
                    drop(database);
                    assert_eq!(real_files(db), left, "{case}");
                    match real_open(aside, &Watch::default()) {
                        Ok(found) => {
                            assert_eq!(found.revision().0, u64::from(revision), "{case}")
                        }
                        Err(error) => {
                            let unfinished = call == "init" && !aside.join("boot-1").exists();
                            assert!(unfinished, "{case}: {error}");
                            assert_eq!(error.code, ErrorCode::NotADatabase, "{case}: {error}");
                            let said = ": init did not finish or is still running; ";
                            assert!(error.message.contains(said), "{case}: {error}");
                        }
                    }
                }
            }
        }
        // Refused at a question or an open before the rename: at the open of the
        // log for its digest, the removal of a leftover, the create and the open
        // of the log for its mode.
        assert_eq!(writable, 12);
    }

    /// Two databases change places right before the open of a file, and back
    /// right before one of the questions that follow it.
    fn exchanges(db: &Path, aside: &Path, first: &Path, second: &Path) {
        let other = db.with_file_name("other");
        for call in CALLS {
            for linked in [false, true] {
                for nth in 0.. {
                    let mut ran = false;
                    for back in 0..3 {
                        let case = format!("{call}, linked {linked}, open {nth}, back {back}");
                        for dir in [db, aside, &other] {
                            let _ = fs::remove_dir_all(dir);
                        }
                        real_copy(second, &other);
                        // Every name that the call opens, because an open that fails
                        // has no question for its file.
                        for name in ["tmp-checkpoint", "checkpoint-0000000000000003"] {
                            fs::write(other.join(name), "theirs").unwrap();
                        }
                        let watch = Watch::default();
                        let (mut database, revision) = ready(call, first, db, &watch);

                        let exchanged = Arc::new(Mutex::new(0));
                        let exchange = || {
                            let (a, b, spare) = (db.to_owned(), other.clone(), aside.to_owned());
                            let count = exchanged.clone();
                            move || {
                                fs::rename(&a, &spare).unwrap();
                                fs::rename(&b, &a).unwrap();
                                fs::rename(&spare, &b).unwrap();
                                *count.lock().unwrap() += 1;
                            }
                        };
                        let there = exchange();
                        let (a, b) = (db.to_owned(), other.clone());
                        let there: Hook = Box::new(move || {
                            there();
                            // The second database is now at the path.
                            if linked {
                                link_lock(&b, &a);
                            }
                        });
                        watch.0.armed.lock().unwrap().extend([
                            (Some("open"), nth, there),
                            (Some("is_at"), back, Box::new(exchange()) as Hook),
                        ]);
                        let other_files = real_files(&other);
                        let made = || match call {
                            "init" => real_init(db, &watch, 1),
                            _ => real_open(db, &watch),
                        };
                        let result = run(call, made, &mut database);
                        watch.0.armed.lock().unwrap().clear();
                        let exchanged = *exchanged.lock().unwrap();
                        if exchanged == 1 {
                            exchange()();
                        }
                        if exchanged == 0 {
                            result.unwrap_or_else(|e| panic!("{case}: {e}"));
                            break;
                        }
                        ran = true;
                        match result {
                            // Only the note was fed by what was opened.
                            Ok(()) => {
                                assert!(["init", "open", "drop"].contains(&call), "{case}")
                            }
                            Err(error) => refused(call, db, &error, &case),
                        }
                        drop(database);
                        assert_eq!(real_files(&other), other_files, "{case}");
                        match real_open(db, &Watch::default()) {
                            Ok(found) => {
                                assert_eq!(found.revision().0, u64::from(revision), "{case}")
                            }
                            Err(error) => {
                                let unfinished = call == "init" && !db.join("boot-1").exists();
                                assert!(unfinished, "{case}: {error}");
                            }
                        }
                    }
                    if !ran {
                        assert!(nth > 0, "{call}: no file was opened");
                        break;
                    }
                }
            }
        }
    }

    /// A question that fails refuses its call, and loses nothing.
    fn questions_that_fail() {
        for call in CALLS {
            for after in 0.. {
                let case = format!("{call}, question {after}");
                let (sim, revision) = match call {
                    "init" => (disk(), 0),
                    // A copy, so that the open saves every file.
                    "open" => (copied(&made(2, false)), 2),
                    _ => (made(2, false), 2),
                };
                let mut database = None;
                let mut revision = revision;
                if !["init", "open"].contains(&call) {
                    let opened = open(&sim).unwrap();
                    if call != "commit" {
                        commit(&opened, 3).unwrap();
                        revision = 3;
                    }
                    database = Some(opened);
                }
                sim.fail_question(after);
                let made = || match call {
                    "init" => init(&sim),
                    _ => open(&sim),
                };
                let result = run(call, made, &mut database);
                if !sim.disarm().fired {
                    result.unwrap_or_else(|e| panic!("{case}: {e}"));
                    assert!(after > 0, "{case}");
                    break;
                }
                match result {
                    // Only the note was left.
                    Ok(()) => assert!(["init", "open", "drop"].contains(&call), "{case}"),
                    Err(error) => {
                        assert_eq!(error.code, ErrorCode::IoError, "{case}: {error}");
                        let said = error.message.contains("cannot check /p/db")
                            && error.message.contains(": injected");
                        assert!(said, "{case}: {error}");
                    }
                }
                drop(database);
                match open(&sim) {
                    Ok(found) => assert_eq!(found.revision().0, revision, "{case}"),
                    Err(error) => {
                        assert_eq!(call, "init", "{case}: {error}");
                        assert_eq!(error.code, ErrorCode::NotADatabase, "{case}: {error}");
                    }
                }
            }
        }

        // In a commit: `LOCK`, the directory and then the file, for both files,
        // and nothing is written.
        let sim = made(1, false);
        let database = open(&sim).unwrap();
        let older = slots(&sim)[1].display().to_string();
        let asked = [
            format!("{DB}/LOCK"),
            DB.to_string(),
            format!("{DB}/log-00000001"),
            format!("{DB}/LOCK"),
            DB.to_string(),
            older,
        ];
        for (after, asked) in asked.iter().enumerate() {
            sim.fail_question(after);
            let before = sim.steps().len();
            let error = commit(&database, 2).unwrap_err();
            assert!(sim.disarm().fired, "{after}");
            assert_eq!(error.code, ErrorCode::IoError, "{after}: {error}");
            let said =
                format!("cannot check {asked}: injected; this transaction was not committed");
            assert!(error.message.ends_with(&said), "{after}: {error}");
            let steps = sim.steps().split_off(before);
            assert!(steps.iter().all(|s| !WRITES.contains(&s.op)), "{steps:?}");
        }
        commit(&database, 2).unwrap();

        // A question of the look after a failed checkpoint fails too: the step, no promise.
        let failing = |question: Option<usize>| {
            let sim = made(1, false);
            let database = open(&sim).unwrap();
            commit(&database, 2).unwrap();
            let before = sim.calls().len();
            if let Some(after) = question {
                sim.fail_question(after);
            }
            // Past the check of the log, at the removal of a leftover.
            sim.arm(3, Fault::Fail);
            let error = database.checkpoint().unwrap_err();
            let calls = sim.calls().split_off(before);
            let asked = |calls: &[Step]| calls.iter().filter(|s| s.op == "is_at").count();
            // The failed operation opens no file, so the next open is the look's.
            let failed = calls.iter().position(|s| s.op == "remove").unwrap();
            let look = failed + calls[failed..].iter().position(|s| s.op == "open").unwrap();
            (error, asked(&calls[..look])..asked(&calls))
        };
        let (error, questions) = failing(None);
        let promised = "so do not run it there again";
        assert!(error.message.ends_with(promised), "{error}");
        assert!(questions.len() > 10, "{questions:?}");
        for after in questions {
            let (error, _) = failing(Some(after));
            assert!(error.message.ends_with(STEP), "{after}: {error}");
            promises_nothing(&error, &after.to_string());
        }
    }

    #[test]
    fn a_removed_file_ends_every_promise() {
        let temp = Temp::new("gone");
        let root = temp.0.canonicalize().unwrap();
        let [db, aside, source, other, bare] =
            ["db", "aside", "source", "other", "bare"].map(|name| root.join(name));
        // Checkpoints of the generations 2 and 3 and a commit after them, twice
        // with the same lengths; `older` is what the slots of `source` held before.
        let mut older = BTreeMap::new();
        for (dir, id) in [(&source, 1), (&other, 2)] {
            let database = real_init(dir, &Watch::default(), id).unwrap();
            if id == 1 {
                older = real_files(dir).unwrap();
            }
            for n in 1..=3 {
                commit(&database, n).unwrap();
                if id == 1 && n == 1 {
                    let record = fs::read(dir.join("frontier-0")).unwrap();
                    older.insert("frontier-0".into(), record);
                }
                if n < 3 {
                    database.checkpoint().unwrap();
                }
            }
        }
        drop(real_init(&bare, &Watch::default(), 1).unwrap());
        let older = |name: &str| older[&OsString::from(name)].clone();
        let file_of = |dir: &Path, name: &str| fs::read(dir.join(name)).unwrap();
        let [ours, theirs] = [&source, &other].map(|dir| file_of(dir, "log-00000001"));
        let copy_of = |from: &Path| {
            let _ = fs::remove_dir_all(&db);
            real_copy(from, &db);
            let watch = Watch::default();
            (real_open(&db, &watch).unwrap(), watch)
        };
        let copy = || copy_of(&source);
        let checkpoint = |generation: u8| format!("checkpoint-{generation:016x}");
        let promised = format!(
            "; every commit reported so far is saved in {}, so do not run it there again",
            db.display()
        );

        // The failed sync: of `tmp-checkpoint`, of `tmp-boot`, and of the
        // directory after the rename of that one; then the generations that the
        // boot slots name, the one that no slot names any more, and the boot slot
        // whose older content leaves no neighbouring generations, then the other.
        for (op, nth, named, unnamed, slots) in [
            (
                "sync",
                0,
                [2, 3],
                None,
                [("boot-0", older("boot-0")), ("boot-1", older("boot-1"))],
            ),
            (
                "sync",
                1,
                [2, 3],
                None,
                [("boot-0", older("boot-0")), ("boot-1", older("boot-1"))],
            ),
            (
                "sync_dir",
                1,
                [3, 4],
                Some(2),
                [
                    ("boot-1", older("boot-1")),
                    ("boot-0", file_of(&source, "boot-0")),
                ],
            ),
        ] {
            let needed = [
                "LOCK",
                "boot-0",
                "boot-1",
                "frontier-0",
                "frontier-1",
                "log-00000001",
            ];
            let [stale, neighbour] = slots;
            let removed = needed.map(String::from).into_iter();
            let removed = removed.chain(named.map(checkpoint));
            let put_back =
                |(file, bytes): (&str, Vec<u8>)| (file.into(), Change::Put(bytes), false);
            let cases = removed
                .map(|file| (file, Change::Gone, false))
                .chain(named.map(|generation| (checkpoint(generation), Change::Cut, false)))
                .chain([
                    ("log-00000001".into(), Change::Cut, false),
                    put_back(("log-00000001", theirs.clone())),
                    put_back(("boot-1", file_of(&other, "boot-1"))),
                    put_back(("frontier-0", older("frontier-0"))),
                    put_back(("frontier-1", older("frontier-1"))),
                    put_back(stale),
                    (neighbour.0.into(), Change::Put(neighbour.1), true),
                    (String::new(), Change::Nothing, true),
                ])
                .chain(unnamed.map(|g| (checkpoint(g), Change::Gone, true)));
            for (file, change, whole) in cases {
                let case = format!("{op} {nth}, {file}");
                let (database, watch) = copy();
                let (watched, path) = (watch.0.clone(), db.join(&file));
                let changed: Hook = Box::new(move || {
                    match change {
                        Change::Nothing => {}
                        Change::Gone => fs::remove_file(path).unwrap(),
                        Change::Cut => {
                            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
                            file.set_len(file.metadata().unwrap().len() - 1).unwrap();
                        }
                        Change::Put(bytes) => put(&path, &bytes),
                    }
                    watched.fails.store(true, SeqCst);
                });
                let armed = (Some(op), nth, changed);
                watch.0.armed.lock().unwrap().push_back(armed);
                let error = database.checkpoint().expect_err(&case);
                assert_eq!(error.code, ErrorCode::IoError, "{case}: {error}");
                let message = &error.message;
                if whole {
                    assert!(message.ends_with(&promised), "{case}: {error}");
                    drop(database);
                    let found = real_open(&db, &Watch::default()).expect(&case);
                    assert_eq!(found.revision().0, 3, "{case}");
                } else {
                    // The guard, which gives the step itself, refuses this one.
                    if (op, &*file) != ("sync_dir", "LOCK") {
                        assert!(message.ends_with(&unpromised(&db)), "{case}: {error}");
                    }
                    assert_eq!(message.matches(STEP).count(), 1, "{case}: {error}");
                    promises_nothing(&error, &case);
                }
            }
        }

        // A commit opens the log and the older frontier slot.
        let sequence = |name: &&str| {
            let bytes = fs::read(source.join(name)).unwrap();
            Frontier::decode(&bytes).unwrap().sequence
        };
        let older = ["frontier-0", "frontier-1"].into_iter();
        let older = older.min_by_key(sequence).unwrap();
        for file in ["log-00000001", older] {
            for there in ["nothing", "a link", "a directory"] {
                let case = format!("{file}, {there}");
                let (database, _) = copy();
                let path = db.join(file);
                let before = real_files(&db);
                fs::rename(&path, &aside).unwrap();
                match there {
                    "a link" => std::os::unix::fs::symlink(&aside, &path).unwrap(),
                    "a directory" => fs::create_dir(&path).unwrap(),
                    _ => {}
                }
                let error = commit(&database, 4).expect_err(&case);
                assert_eq!(error.code, ErrorCode::IoError, "{case}: {error}");
                let said = format!(
                    "the directory {}, or a file in it, was moved, replaced or removed while the \
                     database was in use; {STEP}; this transaction was not committed",
                    db.display()
                );
                assert!(error.message.ends_with(&said), "{case}: {error}");
                match there {
                    "a link" => fs::remove_file(&path).unwrap(),
                    "a directory" => fs::remove_dir(&path).unwrap(),
                    _ => {}
                }
                fs::rename(&aside, &path).unwrap();
                assert_eq!(real_files(&db), before, "{case}");
                commit(&database, 4).unwrap_or_else(|e| panic!("{case}: {e}"));
            }
        }

        // Another file at the path of the log, in a store with frames and in one
        // that holds only the header: only an equal one passes.
        let replaced = "the log was cut short, damaged or replaced while the database was in use";
        let longer = [&theirs[..], &[7; 9]].concat();
        let cases = [
            (&source, theirs.clone(), false),
            (&source, longer, false),
            (&source, ours.clone(), true),
            (&bare, theirs[..96].to_vec(), false),
            (&bare, theirs.clone(), false),
            (&bare, ours[..96].to_vec(), true),
        ];
        for (at, (from, log, equal)) in cases.into_iter().enumerate() {
            let case = format!("replaced log {at}");
            let (database, _) = copy_of(from);
            let next = database.revision().0 as u8 + 1;
            put(&db.join("log-00000001"), &log);
            let before = real_files(&db);
            let result = commit(&database, next);
            if equal {
                result.unwrap_or_else(|e| panic!("{case}: {e}"));
                continue;
            }
            let error = result.expect_err(&case);
            let found = (error.code, error.detail("file"));
            assert_eq!(found, (ErrorCode::Corrupt, Some("log-00000001")), "{case}");
            let said = format!("{replaced}; this transaction was not committed");
            assert_eq!(error.message, said, "{case}");
            assert_eq!(real_files(&db), before, "{case}");
            let next = commit(&database, next).expect_err(&case);
            assert_eq!(next.code, ErrorCode::ReadOnly, "{case}: {next}");
        }

        // A checkpoint would report nothing beside another log, so it starts by
        // asking: it changes nothing and leaves the store writable.
        let (database, _) = copy();
        let log = db.join("log-00000001");
        put(&log, &theirs);
        fs::write(db.join("tmp-checkpoint"), "left").unwrap();
        let before = real_files(&db);
        let error = database.checkpoint().expect_err("a replaced log");
        assert_eq!(error.code, ErrorCode::IoError, "{error}");
        let said = format!("cannot write the checkpoint: {replaced}{}", unpromised(&db));
        assert_eq!(error.message, said);
        assert_eq!(real_files(&db), before);
        put(&log, &ours);
        database.checkpoint().unwrap();
    }
}
