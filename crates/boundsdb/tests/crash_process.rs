//! Killed processes, real files and real limits. Power loss is simulated.
#![cfg(feature = "fault-injection")]

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use boundsdb::{
    Database, DatabaseId, Error, ErrorCode, Identity, NoticeKind, Outcome, OwnerMode, Revision,
    StoreLimits, TransactionId, Vfs, VfsFile, limits,
};
use boundsdb_catalog::Change;
use boundsdb_store::sim::{Entries, Fault, Kept, Loss, Sim};
use boundsdb_store::{Staged, StdVfs, Store};
use boundsdb_types::{FieldId, TableId, Value};

/// What a child process runs, and on which directory.
const CHILD: &str = "BOUNDSDB_TEST_CHILD";
const DIR: &str = "BOUNDSDB_TEST_DIR";
/// A child that prints this waits to be killed.
const READY: &str = "boundsdb-ready ";

/// One test at a time: between fork and exec, a child holds a copy of each lock
/// that this process has open, so a reopen beside a spawn can find DB_BUSY.
fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Temp {
        let path = std::env::temp_dir().join(format!("boundsdb-c-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Temp(fs::canonicalize(path).unwrap())
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn id(n: u8) -> TransactionId {
    TransactionId([n; 16])
}

fn run(database: &Database, sql: &str) -> Outcome {
    let done = database.session().execute(sql, &[]);
    done.unwrap_or_else(|error| panic!("{sql}: {error}"))
}

/// The rows of a query with their names and types.
fn rows(database: &Database, sql: &str) -> String {
    let Outcome::Rows(rows) = run(database, sql) else {
        panic!("{sql}");
    };
    format!("{} {:?} {:?}", rows.revision, rows.columns, rows.rows)
}

/// Every file of a directory with its content.
fn snapshot(dir: &Path) -> Vec<(OsString, Vec<u8>)> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .map(|entry| (entry.file_name(), fs::read(entry.path()).unwrap()))
        .collect();
    files.sort();
    files
}

fn wait_to_be_killed(said: &str) -> ! {
    println!("{READY}{said}");
    io::stdout().flush().unwrap();
    let _ = io::stdin().read(&mut [0]);
    std::process::abort();
}

/// Runs the case that the environment names; nothing in a plain test run.
#[test]
fn child() {
    let (Ok(case), Some(dir)) = (std::env::var(CHILD), std::env::var_os(DIR)) else {
        return;
    };
    let dir = PathBuf::from(dir);
    match case.as_str() {
        "acknowledged" => load_and_wait(&dir),
        "kill at write" => commit_and_die(&dir, "write"),
        "kill at sync" => commit_and_die(&dir, "sync"),
        #[cfg(unix)]
        "file limit" => commit_until_the_limit(&dir),
        "dot" => init_dot(),
        _ => panic!("no case {case}"),
    }
}

fn child_command(mut command: Command, case: &str, dir: &Path) -> Command {
    command
        .args(["child", "--exact", "--nocapture"])
        .env(CHILD, case)
        .env(DIR, dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    command
}

/// Starts a child and returns what it said once it waits.
fn spawn(case: &str, dir: &Path) -> (Child, String) {
    let command = Command::new(std::env::current_exe().unwrap());
    let mut child = child_command(command, case, dir).spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.as_mut().unwrap()).lines();
    let said = lines.find_map(|line| {
        let line = line.unwrap();
        line.split_once(READY).map(|(_, said)| said.to_owned())
    });
    let said = said.unwrap_or_else(|| panic!("{case}: the child ended"));
    (child, said)
}

fn kill(mut child: Child) {
    child.kill().unwrap();
    child.wait().unwrap();
}

const ORDERED: &str = "SELECT class, units, rate, held FROM usage ORDER BY class";

fn load_and_wait(dir: &Path) {
    let database = Database::init(dir).unwrap();
    run(
        &database,
        "CREATE TABLE usage (class TEXT PRIMARY KEY, units BIGINT NOT NULL, \
         rate DECIMAL(9,2), held BOOLEAN)",
    );
    let mut session = database.session();
    session.begin(Some(id(1))).unwrap();
    let insert = "INSERT INTO usage VALUES ('M', 600, 1.25, TRUE), ('L', 220, NULL, FALSE), \
                  ('H', 180, 0.00, NULL)";
    session.execute(insert, &[]).unwrap();
    assert_eq!(session.commit(), Ok(Revision(2)));
    wait_to_be_killed(&rows(&database, ORDERED));
}

#[test]
fn kill_after_acknowledgement_keeps_load() {
    let _alone = alone();
    let temp = Temp::new("acknowledged");
    let dir = temp.0.join("db");
    let (child, told) = spawn("acknowledged", &dir);
    kill(child);
    let database = Database::open(&dir).unwrap();
    // No checkpoint was written, so this came from the log.
    assert_eq!(database.health().checkpoint_revision, Revision(0));
    assert_eq!(rows(&database, ORDERED), told);
    assert_eq!(database.catalog().tables[0].rows, 3);
    assert_eq!(database.transaction_status(id(1)), Ok(Some(Revision(2))));
    database.close().unwrap();
    // And the same from the checkpoint.
    let database = Database::open(&dir).unwrap();
    assert_eq!(database.health().checkpoint_revision, Revision(2));
    assert_eq!(rows(&database, ORDERED), told);
}

/// `StdVfs` whose log stops the process at one operation: it says so and waits.
struct Stops(&'static str);

struct StopsFile(Box<dyn VfsFile>, &'static str);

impl Vfs for Stops {
    fn now(&self) -> std::time::SystemTime {
        StdVfs.now()
    }
    fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
        StdVfs.resolve(path)
    }
    fn create_dir(&self, path: &Path) -> io::Result<()> {
        StdVfs.create_dir(path)
    }
    fn create(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        StdVfs.create(path)
    }
    fn create_private(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        StdVfs.create_private(path)
    }
    fn open(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        let file = StdVfs.open(path)?;
        let log = path.file_name().is_some_and(|name| name == "log-00000001");
        Ok(match log {
            true => Box::new(StopsFile(file, self.0)),
            false => file,
        })
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        StdVfs.rename(from, to)
    }
    fn remove(&self, path: &Path) -> io::Result<()> {
        StdVfs.remove(path)
    }
    fn list(&self, path: &Path) -> io::Result<Vec<OsString>> {
        StdVfs.list(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        StdVfs.sync_dir(path)
    }
    fn open_dir(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        StdVfs.open_dir(path)
    }
    fn place(&self, dir: &Path) -> io::Result<Identity> {
        StdVfs.place(dir)
    }
    fn tick(&self) {
        StdVfs.tick()
    }
}

/// Set once the open is over, so that only a commit stops.
static ARMED: Mutex<bool> = Mutex::new(false);

impl VfsFile for StopsFile {
    fn try_lock(&self) -> Result<(), TryLockError> {
        self.0.try_lock()
    }
    fn is_at(&self, path: &Path) -> io::Result<bool> {
        self.0.is_at(path)
    }
    fn length(&self) -> io::Result<u64> {
        self.0.length()
    }
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        self.0.read_at(buffer, offset)
    }
    fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()> {
        if self.1 == "write" && *ARMED.lock().unwrap() {
            wait_to_be_killed("before the append");
        }
        self.0.write_at(data, offset)
    }
    fn sync(&self) -> io::Result<()> {
        self.0.sync()?;
        if self.1 == "sync" && *ARMED.lock().unwrap() {
            wait_to_be_killed("after the sync of the log");
        }
        Ok(())
    }
    fn truncate(&self, length: u64) -> io::Result<()> {
        self.0.truncate(length)
    }
    fn owner_and_mode(&self) -> io::Result<OwnerMode> {
        self.0.owner_and_mode()
    }
    fn keep_owner_and_mode(&self, of: OwnerMode) -> io::Result<()> {
        self.0.keep_owner_and_mode(of)
    }
    fn identity(&self) -> io::Result<Identity> {
        self.0.identity()
    }
    fn save_all(&self) -> io::Result<()> {
        self.0.save_all()
    }
}

/// No key, so that a second application would show.
const ADD: &str = "INSERT INTO t VALUES (7), (8)";

fn commit_and_die(dir: &Path, at: &'static str) {
    let database = Database::open_with(dir, Arc::new(Stops(at)), StoreLimits::default()).unwrap();
    let mut session = database.session();
    session.begin(Some(id(9))).unwrap();
    session.execute(ADD, &[]).unwrap();
    *ARMED.lock().unwrap() = true;
    let done = session.commit();
    panic!("the commit ran past its stop: {done:?}");
}

#[test]
fn uncertain_retry_applies_once() {
    let _alone = alone();
    for (case, committed) in [("kill at write", false), ("kill at sync", true)] {
        let temp = Temp::new(if committed { "synced" } else { "unwritten" });
        let dir = temp.0.join("db");
        let database = Database::init(&dir).unwrap();
        run(&database, "CREATE TABLE t (a BIGINT)");
        database.close().unwrap();
        let (child, _) = spawn(case, &dir);
        kill(child);

        // Reopen, close cleanly with a checkpoint, reopen, look up, retry.
        Database::open(&dir).unwrap().close().unwrap();
        let database = Database::open(&dir).unwrap();
        let revision = 1 + u64::from(committed);
        assert_eq!(
            database.health().checkpoint_revision,
            Revision(revision),
            "{case}"
        );
        let found = database.transaction_status(id(9)).unwrap();
        assert_eq!(found, committed.then_some(Revision(2)), "{case}");
        let mut session = database.session();
        match session.begin(Some(id(9))) {
            Ok(_) => {
                session.execute(ADD, &[]).unwrap();
                assert_eq!(session.commit(), Ok(Revision(2)), "{case}");
            }
            Err(error) => {
                assert!(committed, "{case}: {error}");
                assert_eq!(error.code, ErrorCode::DuplicateTransaction, "{case}");
                assert_eq!(error.revision, Some(Revision(2)), "{case}");
            }
        }
        assert_eq!(database.catalog().tables[0].rows, 2, "{case}");
    }
}

#[cfg(unix)]
fn text_row(n: u8) -> String {
    format!(
        "INSERT INTO t VALUES ('{}')",
        "x".repeat(3000 + usize::from(n))
    )
}

#[cfg(unix)]
fn commit_until_the_limit(dir: &Path) {
    let database = Database::open(dir).unwrap();
    let mut acked = database.revision().0;
    for n in 2..=200u8 {
        let mut session = database.session();
        session.begin(Some(id(n))).unwrap();
        session.execute(&text_row(n), &[]).unwrap();
        match session.commit() {
            Ok(revision) => acked = revision.0,
            Err(error) => {
                assert_eq!(error.code, ErrorCode::IoError, "{error}");
                assert!(error.message.contains("retry only what is not committed"));
                let looked = database.transaction_status(id(n)).unwrap_err();
                assert_eq!(looked.code, ErrorCode::CommitUnknown, "{looked}");
                // Writes stopped, so this releases without a checkpoint.
                database.close().unwrap();
                wait_to_be_killed(&acked.to_string());
            }
        }
    }
    panic!("no limit was reached");
}

#[cfg(unix)]
#[test]
fn file_size_limit_returns_error() {
    let _alone = alone();
    let temp = Temp::new("limit");
    let dir = temp.0.join("db");
    let database = Database::init(&dir).unwrap();
    run(&database, "CREATE TABLE t (a TEXT)");
    drop(database);

    // A limit of this process alone: 64 blocks, with its signal ignored as the
    // library asks of a host.
    let mut shell = Command::new("sh");
    shell
        .args(["-c", "trap '' XFSZ; ulimit -f 64; exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap());
    let mut child = child_command(shell, "file limit", &dir).spawn().unwrap();
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut said = None;
    for line in lines {
        if let Some((_, found)) = line.unwrap().split_once(READY) {
            said = Some(found.to_owned());
            break;
        }
    }
    let acked: u64 = said
        .expect("the child met its limit and went on")
        .parse()
        .unwrap();
    kill(child);

    assert!(acked > 2, "{acked}");
    let database = Database::open(&dir).unwrap();
    assert_eq!(database.revision().0, acked);
    assert_eq!(database.catalog().tables[0].rows, acked - 1);
    // Without the limit the next commit goes through.
    run(&database, &text_row(0));
    database.close().unwrap();
}

/// `StdVfs` that notes each directory it syncs.
#[derive(Default)]
struct Records(Mutex<Vec<PathBuf>>);

impl Vfs for Records {
    fn now(&self) -> std::time::SystemTime {
        StdVfs.now()
    }
    fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
        StdVfs.resolve(path)
    }
    fn create_dir(&self, path: &Path) -> io::Result<()> {
        StdVfs.create_dir(path)
    }
    fn create(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        StdVfs.create(path)
    }
    fn create_private(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        StdVfs.create_private(path)
    }
    fn open(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        StdVfs.open(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        StdVfs.rename(from, to)
    }
    fn remove(&self, path: &Path) -> io::Result<()> {
        StdVfs.remove(path)
    }
    fn list(&self, path: &Path) -> io::Result<Vec<OsString>> {
        StdVfs.list(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.0.lock().unwrap().push(path.to_owned());
        StdVfs.sync_dir(path)
    }
    fn open_dir(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        StdVfs.open_dir(path)
    }
    fn place(&self, dir: &Path) -> io::Result<Identity> {
        StdVfs.place(dir)
    }
    fn tick(&self) {
        StdVfs.tick()
    }
}

/// Init of `path` syncs `parent`, the real parent of the directory it fills.
fn syncs(path: &Path, parent: &Path) {
    let records = Arc::new(Records::default());
    let database = Database::init_with(
        path,
        records.clone(),
        StoreLimits::default(),
        DatabaseId([1; 16]),
    );
    database.unwrap();
    let synced = records.0.lock().unwrap();
    assert!(synced.iter().any(|dir| dir == parent), "{synced:?}");
}

/// The working directory is the one to fill.
fn init_dot() {
    let here = fs::canonicalize(".").unwrap();
    syncs(Path::new("."), here.parent().unwrap());
    wait_to_be_killed("synced");
}

const SIM_DB: &str = "/p/db";

fn sim_init(sim: &Sim, path: &str) -> Result<Database, Error> {
    let vfs = Arc::new(sim.clone());
    Database::init_with(
        Path::new(path),
        vfs,
        StoreLimits::default(),
        DatabaseId([1; 16]),
    )
}

fn sim_open(sim: &Sim, path: &str) -> Result<Database, Error> {
    let vfs = Arc::new(sim.clone());
    Database::open_with(Path::new(path), vfs, StoreLimits::default())
}

fn parent() -> Sim {
    let sim = Sim::new();
    sim.add_dir(Path::new("/p"));
    sim
}

/// A load into a store of `path`, then a power loss: all of it is there.
fn keeps_a_load(sim: &Sim, path: &str, database: Database) {
    run(&database, "CREATE TABLE t (a BIGINT)");
    run(&database, ADD);
    drop(database);
    let after = sim.crash(Some(Loss::TOTAL));
    let database = sim_open(&after, path).unwrap_or_else(|e| panic!("after a power loss: {e}"));
    assert_eq!(database.revision(), Revision(2));
    assert_eq!(database.catalog().tables[0].rows, 2);
}

/// A failed save of the place stops the file system of the model until the next
/// mount (ASM-004).
#[test]
fn init_syncs_parent_directory() {
    let _alone = alone();
    let sim = parent();
    let database = sim_init(&sim, SIM_DB).unwrap();
    let steps = sim.steps();
    let at = steps
        .iter()
        .position(|step| step.op == "sync_dir" && step.name == "p")
        .expect("init syncs the parent");
    // Every entry that init had made in PATH by then is saved before it.
    let entered = steps[..at]
        .iter()
        .rposition(|step| matches!(step.op, "create" | "rename"))
        .expect("init writes files");
    let saved = steps[entered..at]
        .iter()
        .any(|step| step.op == "sync_dir" && step.name == "db");
    assert!(saved, "{steps:?}");
    // Before the first boot slot.
    let step = |op: &str, name: &str| {
        let found = steps.iter().position(|s| s.op == op && s.name == name);
        found.unwrap_or_else(|| panic!("no {op} of {name}"))
    };
    assert!(
        step("save_all", "db") < at && at < step("create", "tmp-boot"),
        "{steps:?}"
    );
    keeps_a_load(&sim, SIM_DB, database);

    for fault in [Fault::Stop, Fault::Fail] {
        let sim = parent();
        sim.arm(at, fault);
        let error = sim_init(&sim, SIM_DB).err().expect("the sync fails");
        assert_eq!(error.code, ErrorCode::IoError, "{error}");
        sim.disarm();
        for loss in [None, Some(Loss::TOTAL)] {
            let error = sim_open(&sim.crash(loss), SIM_DB).err().expect("no store");
            assert_eq!(error.code, ErrorCode::NotADatabase, "{fault:?}: {error}");
        }
        if fault == Fault::Stop {
            continue;
        }
        // Until the next mount the file system takes no metadata.
        let error = sim_init(&sim.crash(None), "/p/other")
            .err()
            .expect("stopped");
        assert_eq!(error.code, ErrorCode::IoError, "{error}");
        // A clean one, which writes back all that was not lost.
        let mounted = || {
            sim.crash(Some(Loss {
                writes: Kept::Everything,
                names: Entries::Kept,
            }))
        };
        // PATH removed and made again, or another path in the same parent.
        let again = mounted();
        again.remove_tree(Path::new(SIM_DB));
        let database = sim_init(&again, SIM_DB).unwrap();
        keeps_a_load(&again, SIM_DB, database);
        let other = mounted();
        let database = sim_init(&other, "/p/other").unwrap();
        keeps_a_load(&other, "/p/other", database);
    }

    // PATH as a link and as `.`, on the real file system.
    #[cfg(unix)]
    {
        let temp = Temp::new("parent");
        let real = temp.0.join("real");
        fs::create_dir_all(real.join("linked")).unwrap();
        fs::create_dir(real.join("here")).unwrap();
        let link = temp.0.join("link");
        std::os::unix::fs::symlink(real.join("linked"), &link).unwrap();
        syncs(&link, &real);
        Database::open(&link).unwrap();

        let command = Command::new(std::env::current_exe().unwrap());
        let mut command = child_command(command, "dot", &real);
        let mut child = command.current_dir(real.join("here")).spawn().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let synced = lines.map_while(Result::ok).any(|line| line.contains(READY));
        assert!(synced, "init of `.` did not sync its parent");
        kill(child);
        Database::open(&real.join("here")).unwrap();
    }
}

#[test]
fn three_commits_after_open_then_reopen() {
    let _alone = alone();
    let temp = Temp::new("three");
    let dir = temp.0.join("db");
    let database = Database::init(&dir).unwrap();
    run(&database, "CREATE TABLE t (a BIGINT)");
    drop(database);
    let database = Database::open(&dir).unwrap();
    for _ in 0..3 {
        run(&database, ADD);
    }
    let told = rows(&database, "SELECT a FROM t ORDER BY a");
    drop(database);
    for _ in 0..2 {
        let database = Database::open(&dir).unwrap();
        assert_eq!(database.revision(), Revision(4));
        assert_eq!(rows(&database, "SELECT a FROM t ORDER BY a"), told);
        assert!(database.notices().is_empty());
    }
}

fn lowered(dir: &Path, limits: StoreLimits) -> Database {
    Database::open_with(dir, Arc::new(StdVfs), limits).unwrap()
}

/// The refusal of one more `sql`, which changes no file.
fn over(database: &Database, dir: &Path, sql: &str, limit: &str) -> Error {
    let before = snapshot(dir);
    let error = database.session().execute(sql, &[]).unwrap_err();
    assert_eq!(error.code, ErrorCode::LimitExceeded, "{error}");
    assert_eq!(error.detail("limit"), Some(limit), "{error}");
    assert_eq!(snapshot(dir), before, "{limit}");
    error
}

#[test]
fn store_limits_at_and_past_then_checkpoint_clears_log() {
    let _alone = alone();
    let temp = Temp::new("limits");
    let dir = temp.0.join("db");
    let database = Database::init(&dir).unwrap();
    run(&database, "CREATE TABLE t (a BIGINT)");
    let before = database.health().log_bytes;
    run(&database, ADD);
    let frame = database.health().log_bytes - before;
    database.close().unwrap();

    // Two frames fill the limit to the byte, counted from the checkpoint.
    let log = |max| StoreLimits {
        max_log_since_checkpoint: max,
        ..StoreLimits::default()
    };
    let database = lowered(&dir, log(2 * frame));
    run(&database, ADD);
    run(&database, ADD);
    let error = over(&database, &dir, ADD, "MAX_LOG_SINCE_CHECKPOINT");
    assert!(error.action().contains("Database::checkpoint"));
    assert_eq!(database.checkpoint(), Ok(Revision(4)));
    run(&database, ADD);
    drop(database);
    // The count of a new open starts at the checkpoint, not at the log.
    let database = lowered(&dir, log(2 * frame - 1));
    over(&database, &dir, ADD, "MAX_LOG_SINCE_CHECKPOINT");
    drop(database);
    let database = lowered(&dir, log(2 * frame));
    run(&database, ADD);
    over(&database, &dir, ADD, "MAX_LOG_SINCE_CHECKPOINT");
    drop(database);

    // A store takes `max_commits` commits, and no checkpoint clears that.
    let commits = StoreLimits {
        max_commits: 7,
        ..StoreLimits::default()
    };
    let database = lowered(&dir, commits);
    run(&database, ADD);
    over(&database, &dir, ADD, "MAX_COMMITS");
    assert_eq!(database.checkpoint(), Ok(Revision(7)));
    over(&database, &dir, ADD, "MAX_COMMITS");
    assert_eq!(database.revision(), Revision(7));
    drop(database);

    stored_bytes(&temp.0.join("bytes"));
    assert_eq!(limits::MAX_LOG_SINCE_CHECKPOINT, 268_435_456);
}

/// The charge of A4 at the limit, over the store itself, whose root tells the charge.
fn stored_bytes(dir: &Path) {
    // Table `t` with columns `a` and `b`, one block of two columns and one row.
    let catalog = 256 + 1 + 2 * (256 + 1);
    let row = 32 + (64 + 100);
    let max = catalog + (320 + 2 * 16) + row;
    let limits = StoreLimits {
        max_store_bytes: max,
        ..StoreLimits::default()
    };
    let database = Database::init_with(dir, Arc::new(StdVfs), limits, DatabaseId([1; 16])).unwrap();
    run(&database, "CREATE TABLE t (a BIGINT, b TEXT)");
    let full = format!("INSERT INTO t VALUES (1, '{}')", "x".repeat(100));
    run(&database, &full);
    assert_eq!(database.health().revision, Revision(2));
    over(
        &database,
        dir,
        "INSERT INTO t VALUES (2, NULL)",
        "MAX_HELD_BYTES",
    );
    drop(database);

    let open = || Store::open(Arc::new(StdVfs), dir, limits).unwrap();
    let insert = |store: &Store, n: u8, values: Vec<Value>| {
        let root = store.root();
        let table = root.catalog().tables().next().unwrap().id;
        let mut staged = Staged::new(&root);
        let mut rows = [Ok(values)].into_iter();
        staged.insert(table, &mut rows, &mut |_| Ok(()))?;
        store.commit(id(n), staged)
    };
    let store = open();
    assert_eq!(store.root().bytes(), max);
    let mut staged = Staged::new(&store.root());
    let dropped = Change::DropColumn(TableId(1), FieldId(2));
    staged.change(dropped).unwrap();
    store.commit(id(3), staged).unwrap();
    // The rows keep the values of the column until a checkpoint is loaded.
    let held = max - 257;
    assert_eq!(store.root().bytes(), held);
    let error = insert(&store, 4, vec![Value::BigInt(2)]).unwrap_err();
    assert_eq!(error.detail("limit"), Some("MAX_HELD_BYTES"), "{error}");
    store.checkpoint().unwrap();
    drop(store);
    let store = open();
    assert_eq!(store.root().bytes(), catalog - 257 + (320 + 16) + 32);
    assert_eq!(insert(&store, 4, vec![Value::BigInt(2)]), Ok(Revision(4)));
    // A checkpoint writes full blocks: the two blocks of one row load as one.
    store.checkpoint().unwrap();
    drop(store);
    let store = open();
    assert_eq!(store.root().bytes(), catalog - 257 + (320 + 16) + 2 * 32);
    assert_eq!(store.root().row_count(TableId(1)), 2);
}

fn kinds(notices: &[boundsdb::Notice]) -> Vec<NoticeKind> {
    notices.iter().map(|notice| notice.kind).collect()
}

#[test]
fn damaged_notices_are_replaced_and_reported() {
    let _alone = alone();
    let temp = Temp::new("notices");
    let dir = temp.0.join("db");
    Database::init(&dir).unwrap();
    let notices = dir.join("notices");
    let empty = fs::read(&notices).unwrap();
    let damaged = [NoticeKind::NoticesDamaged];
    let mut told = Vec::new();
    for case in ["changed", "missing", "longer"] {
        match case {
            "changed" => {
                let mut bytes = fs::read(&notices).unwrap();
                bytes[8] ^= 1;
                fs::write(&notices, bytes).unwrap();
            }
            "missing" => fs::remove_file(&notices).unwrap(),
            _ => fs::write(&notices, [&empty[..], b"x"].concat()).unwrap(),
        }
        let database = Database::open(&dir).unwrap();
        assert_eq!(kinds(database.notices()), damaged, "{case}");
        // The history before the damage is lost; this report of it is stored.
        assert_eq!(kinds(&database.health().notices), damaged, "{case}");
        drop(database);
        let database = Database::open(&dir).unwrap();
        assert!(database.notices().is_empty(), "{case}");
        assert_eq!(kinds(&database.health().notices), damaged, "{case}");
        told = database.health().notices;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |name: &str| fs::metadata(dir.join(name)).unwrap().permissions().mode();
            assert_eq!(mode("notices"), mode("log-00000001"), "{case}");
        }
    }

    // A torn tail is added after it, and a second open repeats nothing.
    let log = dir.join("log-00000001");
    let mut bytes = fs::read(&log).unwrap();
    let mut torn = String::new();
    write!(torn, "torn").unwrap();
    bytes.extend_from_slice(torn.as_bytes());
    fs::write(&log, bytes).unwrap();
    let database = Database::open(&dir).unwrap();
    let found = database.notices();
    assert_eq!(kinds(found), [NoticeKind::TailDiscarded]);
    assert_eq!((found[0].offset, found[0].length), (96, 4));
    told.extend_from_slice(found);
    assert_eq!(database.health().notices, told);
    drop(database);
    assert_eq!(Database::open(&dir).unwrap().health().notices, told);
}
