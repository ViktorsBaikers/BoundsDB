//! The golden stores of format 1.0 under `fixtures/format/v1`: `closed` ends
//! with a checkpoint, and `replay` holds its whole state in the log. Their
//! bytes are fixed for good once a release has written the format.
#![cfg(feature = "fault-injection")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use boundsdb::{
    Database, DatabaseId, Error, ErrorCode, NoticeKind, Outcome, Revision, StoreLimits,
    TransactionId, Value,
};
use boundsdb_catalog::Change;
use boundsdb_store::StdVfs;
use boundsdb_store::sim::Sim;
use boundsdb_types::{BinaryOp, Expr, ExprKind, UnaryOp, sha256};
use boundsdb_wal::Op;

type Files = BTreeMap<String, Vec<u8>>;

/// The name of a golden store, the byte that fills its database ID, and whether
/// it was closed.
const STORES: [(&str, u8, bool); 2] = [("closed", 0xc1, true), ("replay", 0x4e, false)];

const LOG: &str = "log-00000001";
const CHECKPOINT: &str = "checkpoint-0000000000000002";

/// Transaction `n`, counted from one, has the identity `n`. Both stores hold
/// every type with a NULL, a composite and a UNIQUE key, every node and
/// operator of a CHECK, a renamed table and column, a dropped column with rows
/// from before and after, and a dropped table.
const SCRIPT: [&[&str]; 8] = [
    &[
        "CREATE TABLE gone (x BIGINT PRIMARY KEY)",
        "INSERT INTO gone VALUES (7)",
        "CREATE TABLE every (b BOOLEAN, s SMALLINT, i INTEGER, n BIGINT, h HUGEINT, \
         d DECIMAL(9,2), t TEXT, y BYTES, day DATE, at TIMESTAMP)",
        "INSERT INTO every VALUES (true, 32767, 2147483647, 9223372036854775807, \
         170141183460469231731687303715884105727, 9999999.99, 'six', X'07ff', \
         CAST('2024-02-29' AS DATE), CAST('2024-02-29 12:34:56.000007' AS TIMESTAMP)), \
         (NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL), \
         (false, -32768, -2147483648, -9223372036854775808, \
         -170141183460469231731687303715884105728, -9999999.99, '', X'', \
         CAST('0001-01-01' AS DATE), CAST('1969-12-31 23:59:59.999999' AS TIMESTAMP))",
    ],
    &[
        "CREATE TABLE items (shop INTEGER, code TEXT, old TEXT, note TEXT UNIQUE, \
         qty BIGINT NOT NULL CHECK (qty >= 0), price DECIMAL(9,2), PRIMARY KEY (code, shop), \
         CHECK (- qty <= 0 AND NOT qty < 0), \
         CHECK (qty + 2 - 1 * 1 <> 0 OR qty > 1000), \
         CHECK (CASE WHEN qty = 0 THEN false ELSE true END OR qty = 0), \
         CHECK (CASE code WHEN 'no' THEN false END IS NULL), \
         CHECK (COALESCE(NULLIF(note, ''), 'x') IN ('a', 'b', 'x')), \
         CHECK (note NOT IN ('zz')), \
         CHECK (CAST(qty AS DECIMAL(20,1)) BETWEEN -0.5 AND 1000000.0), \
         CHECK (qty NOT BETWEEN -2 AND -1 AND price IS NOT NULL OR price IS NULL))",
        "INSERT INTO items VALUES (1, 'ab', 'first', 'a', 5, 1.50), \
         (1, 'cd', NULL, NULL, 0, NULL)",
    ],
    &["ALTER TABLE items RENAME COLUMN qty TO amount"],
    &["ALTER TABLE items DROP COLUMN old"],
    &["INSERT INTO items VALUES (2, 'ab', 'b', 9, 2.25)"],
    &["DROP TABLE gone"],
    &["ALTER TABLE items RENAME TO goods"],
    // A commit without a change.
    &[],
];

fn identity(n: u8) -> TransactionId {
    let mut bytes = [0; 16];
    bytes[15] = n;
    TransactionId(bytes)
}

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Temp {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("format-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        Temp(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn golden(store: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/format/v1")
        .join(store)
}

/// Every file of the format. The note `settled` is local to where a store
/// stands and no part of it.
fn files(dir: &Path) -> Files {
    fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            (name, fs::read(entry.path()).unwrap())
        })
        .filter(|(name, _)| name != "settled")
        .collect()
}

fn write_files(dir: &Path, files: &Files) {
    fs::create_dir_all(dir).unwrap();
    for (name, bytes) in files {
        fs::write(dir.join(name), bytes).unwrap();
    }
}

fn open_in(sim: &Sim) -> Result<Database, Error> {
    let vfs = Arc::new(sim.clone());
    Database::open_with(Path::new("/db"), vfs, StoreLimits::default())
}

/// A disk in memory that holds exactly these files.
fn disk(files: &Files) -> Sim {
    let sim = Sim::new();
    sim.add_dir(Path::new("/db"));
    for (name, bytes) in files {
        sim.put(&Path::new("/db").join(name), bytes);
    }
    sim
}

/// A refused open has to leave every byte as it was.
fn open_files(files: &Files) -> Result<Database, Error> {
    let sim = disk(files);
    let opened = open_in(&sim);
    if opened.is_err() {
        assert!(
            sim.files(Path::new("/db")) == *files,
            "a refused open wrote"
        );
    }
    opened
}

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn list(items: impl IntoIterator<Item = String>) -> String {
    format!("[{}]", items.into_iter().collect::<Vec<_>>().join(","))
}

fn health(database: &Database, store: &str) -> String {
    let health = database.health();
    let notices = health.notices.iter().map(|n| {
        let fields = format!("{} {} {} {}", n.slot, n.revision, n.offset, n.length);
        quoted(&format!("{} {fields}", n.kind.as_str()))
    });
    format!(
        "{{\"store\":\"{store}\",\"database\":\"{}\",\"format\":\"{}\",\"revision\":\"{}\",\
         \"checkpoint_revision\":\"{}\",\"tables\":{},\"notices\":{}}}",
        health.database,
        health.format,
        health.revision,
        health.checkpoint_revision,
        health.tables,
        list(notices),
    )
}

/// The committed facts, which both stores share.
fn facts(database: &Database) -> Vec<String> {
    let catalog = database.catalog();
    let mut lines = vec![format!(
        "{{\"revision\":\"{}\",\"catalog_version\":\"{}\"}}",
        catalog.revision, catalog.catalog_version
    )];
    let mut session = database.session();
    for table in &catalog.tables {
        let columns = table.columns.iter().map(|c| {
            let null = if c.nullable { "null" } else { "not null" };
            quoted(&format!("{} {} {} {null}", c.id, c.name, c.data_type))
        });
        let keys = table.keys.iter();
        let keys = keys.map(|k| quoted(&format!("{} {}", k.kind, k.columns.join(","))));
        lines.push(format!(
            "{{\"table\":\"{}\",\"name\":{},\"rows\":\"{}\",\"columns\":{},\"keys\":{},\"checks\":{}}}",
            table.id,
            quoted(&table.name),
            table.rows,
            list(columns),
            list(keys),
            list(table.checks.iter().map(|check| quoted(&check.sql))),
        ));
        let sql = format!("SELECT * FROM {}", table.name);
        let Ok(Outcome::Rows(rows)) = session.execute(&sql, &[]) else {
            panic!("{sql}");
        };
        let value = |value: &Value| match value {
            Value::Null => "null".to_owned(),
            other => quoted(&other.to_string()),
        };
        for row in &rows.rows {
            let row = list(row.iter().map(value));
            lines.push(format!("{{\"in\":{},\"row\":{row}}}", quoted(&table.name)));
        }
    }
    for n in 1..=SCRIPT.len() as u8 {
        let revision = database.transaction_status(identity(n)).unwrap().unwrap();
        lines.push(format!(
            "{{\"transaction\":\"{}\",\"revision\":\"{revision}\"}}",
            identity(n)
        ));
    }
    lines
}

fn expected() -> Vec<&'static str> {
    include_str!("../../../fixtures/format/v1/expected.jsonl")
        .lines()
        .collect()
}

#[test]
fn init_still_writes_1_0_bytes() {
    let temp = Temp::new("init");
    for (store, fill, closed) in STORES {
        let path = temp.0.join(store);
        let (vfs, limits) = (Arc::new(StdVfs), StoreLimits::default());
        drop(Database::init_with(&path, vfs, limits, DatabaseId([fill; 16])).unwrap());
        let (written, golden) = (files(&path), files(&golden(store)));
        // What no later commit changes: the slots of a store that was not closed,
        // the header of the log and a record of notices that holds none.
        let same: &[&str] = if closed {
            &["notices"]
        } else {
            &["boot-0", "boot-1"]
        };
        for &name in same {
            assert_eq!(written[name], golden[name], "{store}/{name}");
        }
        // `init` writes every file but a checkpoint.
        let expected = golden.keys().filter(|&name| name != CHECKPOINT);
        assert!(written.keys().eq(expected), "{store}: {:?}", written.keys());
        assert_eq!(written[LOG], golden[LOG][..96], "{store}");
        for name in ["frontier-0", "frontier-1"] {
            assert_eq!(written[name].len(), golden[name].len(), "{store}/{name}");
            assert_eq!(written[name][..16], golden[name][..16], "{store}/{name}");
        }
    }
}

#[test]
fn golden_stores_return_expected_facts() {
    let temp = Temp::new("facts");
    let expected = expected();
    for (at, (store, ..)) in STORES.into_iter().enumerate() {
        // Opening may write, so a copy is opened.
        let original = files(&golden(store));
        let path = temp.0.join(store);
        write_files(&path, &original);
        for _ in 0..2 {
            let database = Database::open(&path).unwrap();
            assert_eq!(database.notices(), [], "{store}");
            assert_eq!(health(&database, store), expected[at], "{store}");
            assert_eq!(facts(&database), expected[2..], "{store}");
        }
        assert!(files(&path) == original, "{store}: an open changed a byte");
    }
}

/// A 1.0 store that was closed answers from its log, not from its checkpoint.
#[test]
fn a_golden_1_0_store_answers_an_early_revision() {
    let database = open_files(&files(&golden("closed"))).unwrap();
    let mut session = database.session();
    session.begin_at(Revision(2)).unwrap();
    let mut rows = |sql: &str| {
        let Ok(Outcome::Rows(rows)) = session.execute(sql, &[]) else {
            panic!("{sql}");
        };
        rows.rows
    };
    let text = |text: &str| Value::Text(text.into());
    assert_eq!(rows("SELECT x FROM gone"), [[Value::BigInt(7)]]);
    let items = rows("SELECT code, old, qty FROM items ORDER BY code");
    let expected = [
        [text("ab"), text("first"), Value::BigInt(5)],
        [text("cd"), Value::Null, Value::BigInt(0)],
    ];
    assert_eq!(items, expected);
}

#[test]
fn every_byte_mutation_is_refused_or_reported() {
    for (store, ..) in STORES {
        let original = files(&golden(store));
        let expected = facts(&open_files(&original).unwrap());
        for (name, bytes) in &original {
            // Refused, opened with a notice, opened with the same facts.
            let outcome = |changed: Vec<u8>, counts: &mut [usize; 3], what: &str| {
                let mut files = original.clone();
                files.insert(name.clone(), changed);
                match open_files(&files) {
                    Err(error) => {
                        let known = [ErrorCode::Corrupt, ErrorCode::UnsupportedFormat];
                        assert!(
                            known.contains(&error.code),
                            "{store}/{name} {what}: {error}"
                        );
                        counts[0] += 1;
                    }
                    Ok(database) => {
                        assert_eq!(facts(&database), expected, "{store}/{name} {what}");
                        counts[1 + usize::from(database.notices().is_empty())] += 1;
                    }
                }
            };
            let (mut flipped, mut resized) = ([0; 3], [0; 3]);
            for at in 0..bytes.len() {
                let mut changed = bytes.clone();
                changed[at] ^= 1;
                outcome(changed, &mut flipped, &format!("byte {at}"));
            }
            outcome([&bytes[..], &[0]].concat(), &mut resized, "with one more");
            if let Some((_, short)) = bytes.split_last() {
                outcome(short.to_vec(), &mut resized, "with one less");
            }
            println!(
                "{store}/{name}: {} bytes; refused {}, notice {}, same facts without one {}; \
                 length changes: refused {}, notice {}, same {}",
                bytes.len(),
                flipped[0],
                flipped[1],
                flipped[2],
                resized[0],
                resized[1],
                resized[2],
            );
            assert_eq!((flipped[2], resized[2]), (0, 0), "{store}/{name}");
        }
    }
}

fn number(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn set(bytes: &mut [u8], at: usize, value: &[u8]) {
    bytes[at..at + value.len()].copy_from_slice(value);
}

fn seal(bytes: &mut [u8]) {
    let end = bytes.len() - 32;
    let digest = sha256(&bytes[..end]);
    set(bytes, end, &digest);
}

/// Computes every digest of a store again after an edit, so that only the
/// content is wrong.
fn reseal(files: &mut Files) {
    let log = files.get_mut(LOG).unwrap();
    let mut previous = sha256(&log[..64]);
    set(log, 64, &previous);
    // Where each frame ends, and its digest.
    let mut ends = BTreeMap::new();
    let mut at = 96;
    while at + 136 <= log.len() {
        let body = number(log, at + 40);
        let Some(end) = usize::try_from(body)
            .ok()
            .and_then(|body| body.checked_add(at + 136))
            .filter(|&end| end <= log.len())
        else {
            break;
        };
        set(log, at + 64, &previous);
        previous = sha256(&log[at..end - 40]);
        set(log, end - 40, &previous);
        ends.insert(end as u64, previous);
        at = end;
    }
    let link = |record: &mut Vec<u8>| {
        if let Some(digest) = ends.get(&number(record, 48)) {
            set(record, 64, digest);
        }
    };
    for name in ["frontier-0", "frontier-1"] {
        let record = files.get_mut(name).unwrap();
        link(record);
        seal(record);
    }
    seal(files.get_mut("notices").unwrap());
    let checkpoint = files.get_mut(CHECKPOINT).map(|file| {
        link(file);
        seal(file);
        (file.len() as u64, file[file.len() - 32..].to_vec())
    });
    for name in ["boot-0", "boot-1"] {
        let slot = files.get_mut(name).unwrap();
        if let Some((length, digest)) = &checkpoint
            && number(slot, 48) != 0
        {
            set(slot, 48, &length.to_le_bytes());
            set(slot, 64, digest);
        }
        seal(slot);
    }
}

/// `tag, length, payload`.
fn op(tag: u8, payload: &[u8]) -> Vec<u8> {
    let length = (payload.len() as u32).to_le_bytes();
    [&[tag][..], &length, payload].concat()
}

fn name(text: &str) -> Vec<u8> {
    [&(text.len() as u16).to_le_bytes()[..], text.as_bytes()].concat()
}

/// A presence byte and the little-endian bytes of a present value.
fn present(bytes: &[u8]) -> Vec<u8> {
    [&[1][..], bytes].concat()
}

/// A `u32` length and the bytes, after the presence byte.
fn string(bytes: &[u8]) -> Vec<u8> {
    present(&[&(bytes.len() as u32).to_le_bytes()[..], bytes].concat())
}

/// A store as `init` leaves it, with one frame of `ops` after it.
fn one_frame(count: u32, body: &[u8]) -> Files {
    let sim = Sim::new();
    let path = Path::new("/db");
    let vfs = Arc::new(sim.clone());
    drop(Database::init_with(path, vfs, StoreLimits::default(), DatabaseId([1; 16])).unwrap());
    let mut files = sim.files(path);
    let log = files.get_mut(LOG).unwrap();
    let mut frame = [
        &b"BNDSFRAM"[..],
        &[1, 0, 1, 0],
        &count.to_le_bytes(),
        &[7; 16],
        &1u64.to_le_bytes(),
        &(body.len() as u64).to_le_bytes(),
        &1u64.to_le_bytes(),
        &[0; 8],
        &log[64..96],
        body,
    ]
    .concat();
    let digest = sha256(&frame);
    frame.extend_from_slice(&digest);
    frame.extend_from_slice(b"BNDSCMIT");
    log.extend_from_slice(&frame);
    files
}

/// A `CreateTable` of one column `a BOOLEAN` with one `CHECK` of these bytes.
fn checked_table(check: &[u8]) -> Vec<u8> {
    let payload = [
        &1u32.to_le_bytes()[..],
        &name("t"),
        &2u32.to_le_bytes(),
        &1u64.to_le_bytes(),
        &[1, 0],
        &1u32.to_le_bytes(),
        &name("a"),
        &[1, 0, 0, 1],
        &[0, 0],
        &[1, 0],
        &2u32.to_le_bytes(),
        &(check.len() as u32).to_le_bytes(),
        check,
    ];
    op(1, &payload.concat())
}

/// `InsertRows` of `rows` rows of `fields` BOOLEAN columns.
fn rows(fields: u32, rows: u32, values: &[u8]) -> Vec<u8> {
    let mut payload = [
        &1u32.to_le_bytes()[..],
        &[0],
        &1u64.to_le_bytes(),
        &(fields as u16).to_le_bytes(),
    ]
    .concat();
    for field in 1..=fields {
        payload.extend_from_slice(&field.to_le_bytes());
        payload.extend_from_slice(&[1, 0, 0]);
    }
    payload.extend_from_slice(&rows.to_le_bytes());
    payload.extend_from_slice(values);
    op(6, &payload)
}

#[test]
fn valid_digest_with_hostile_content_is_corrupt() {
    let refused = |files: &Files, why: &str| {
        let error = open_files(files).err().unwrap_or_else(|| panic!("{why}"));
        assert_eq!(error.code, ErrorCode::Corrupt, "{why}: {error}");
        assert!(error.message.contains(why), "{why}: {error}");
    };
    // The frame that the helper builds is accepted when its content is sound.
    let sound = [1, 1, 0, 0, 1, 0, 0, 1, 1];
    let table = checked_table(&sound[..5]);
    refused(&one_frame(1, &table), "ends early");
    let table = checked_table(&[1, 1, 0, 0, 1, 1]);
    let body = [table.clone(), rows(1, 1, &[1, 1])].concat();
    assert_eq!(open_files(&one_frame(2, &body)).unwrap().revision().0, 1);
    refused(&one_frame(1, &body), "bytes follow the last operation");

    // NULLs of one byte each that would be held as 32 bytes each.
    let many = vec![0; 513 * 65_536];
    let body = [table.clone(), rows(513, 65_536, &many)].concat();
    refused(&one_frame(2, &body), "more values than a store can hold");

    refused_content();

    let with_table = |op: Vec<u8>| one_frame(2, &[table.clone(), op].concat());
    let text_rows = |values: &[u8]| {
        let mut op = rows(1, 1, values);
        // The type of the one field becomes TEXT.
        op[24] = 7;
        op
    };
    for (op, why) in [
        (rows(1, 0, &[]), "out of range"),
        (rows(1, 65_537, &[]), "out of range"),
        (rows(1, u32::MAX, &[]), "out of range"),
        (rows(0, 1, &[]), "out of range"),
        (rows(u32::from(u16::MAX), 1, &[]), "passes its limit"),
        (rows(1, 2, &[1, 1]), "ends early"),
        (rows(1, 1, &[2, 1]), "presence byte"),
        (rows(1, 1, &[1, 2]), "boolean"),
        (text_rows(&[1, 255, 255, 255, 255]), "passes its limit"),
        (text_rows(&[1, 1, 0, 0, 0, 0xff]), "not UTF-8"),
        (rows(1, 1, &[1, 1, 0]), "longer than its fields"),
        (vec![99, 0, 0, 0, 0], "unknown operation"),
        (vec![2, 255, 255, 255, 255], "passes its limit"),
        (vec![2, 4, 0, 0, 0], "ends early"),
        (op(3, &[1, 0, 0, 0, 0, 0]), "a name is empty"),
        (op(3, &[1, 0, 0, 0, 255, 255]), "passes its limit"),
        (op(3, &[1, 0, 0, 0, 1, 0, 0xff]), "not UTF-8"),
        (op(7, &u32::MAX.to_le_bytes()), "passes its limit"),
        (op(7, &0u32.to_le_bytes()), "checkpoint operation"),
        (op(8, &[0; 12]), "checkpoint operation"),
    ] {
        refused(&with_table(op), why);
    }
    for (check, why) in [
        (vec![0, 1, 0, 0], "unknown expression node"),
        (vec![3, 1, 0, 0, 0, 0], "unknown expression node"),
        (vec![1, 99, 0, 0], "unknown type"),
        (vec![4, 1, 0, 0, 3], "unknown unary operator"),
        (vec![5, 1, 0, 0, 12], "unknown binary operator"),
        (vec![11, 1, 0, 0, 2], "a flag"),
        (vec![8, 1, 0, 0, 0, 0], "an empty list"),
        (vec![6, 1, 0, 0, 255, 255], "passes its limit"),
        ([4, 1, 0, 0, 2].repeat(100_000), "passes its limit"),
        (vec![1, 1, 0, 0, 1, 1, 0], "follow an expression"),
        (vec![2, 1, 0, 0, 9, 0, 0, 0], "does not have"),
    ] {
        refused(&one_frame(1, &checked_table(&check)), why);
    }
    // A header that claims too many operations is no frame, so it is a tail.
    let database = open_files(&one_frame(u32::MAX, &table)).unwrap();
    assert_eq!(database.revision().0, 0);
    assert_eq!(database.notices()[0].kind, NoticeKind::TailDiscarded);

    // Numbers that a later step would add to.
    let huge = (u64::MAX / 2 + 2).to_le_bytes();
    for (store, file, at, value, why) in [
        ("closed", "boot-0", 32, huge, "generation"),
        ("closed", "frontier-1", 32, huge, "sequence"),
        ("closed", CHECKPOINT, 40, huge, "header"),
        ("closed", CHECKPOINT, 56, huge, "cut short"),
        // The counters are the first operation of a checkpoint.
        ("closed", CHECKPOINT, 105, huge, "catalog version"),
        // The next object ID, and the low half of the catalog version.
        (
            "closed",
            CHECKPOINT,
            101,
            [1, 0, 0, 0, 7, 0, 0, 0],
            "object counter",
        ),
        ("replay", LOG, 96 + 40, huge, "cut short"),
    ] {
        let mut files = files(&golden(store));
        // Both generations keep their slots and stay neighbours.
        if why == "generation" {
            set(
                files.get_mut("boot-1").unwrap(),
                32,
                &(u64::MAX / 2 + 3).to_le_bytes(),
            );
        }
        set(files.get_mut(file).unwrap(), at, &value);
        reseal(&mut files);
        let error = open_files(&files).err().unwrap_or_else(|| panic!("{why}"));
        assert_eq!(error.code, ErrorCode::Corrupt, "{why}: {error}");
    }

    // Every byte of every file, sealed again: whatever opens or not, nothing panics.
    for (store, ..) in STORES {
        let original = files(&golden(store));
        for (name, bytes) in &original {
            let (mut refused, mut opened) = (0, 0);
            for at in 0..bytes.len() {
                for flip in [1, 0x80] {
                    let mut files = original.clone();
                    files.get_mut(name).unwrap()[at] ^= flip;
                    reseal(&mut files);
                    // Minor 1 and feature bit 1 occur only together.
                    let half = name.starts_with("boot-") && [10, 12].contains(&at) && flip == 1;
                    match open_files(&files) {
                        Err(error) => {
                            let known = [ErrorCode::Corrupt, ErrorCode::UnsupportedFormat];
                            assert!(known.contains(&error.code), "{name} byte {at}: {error}");
                            if half {
                                assert_eq!(error.code, ErrorCode::Corrupt, "{name} {at}: {error}");
                            }
                            refused += 1;
                        }
                        Ok(database) => {
                            assert!(!half, "{name} byte {at}: a half activated slot opened");
                            use_every_table(&database);
                            opened += 1;
                        }
                    }
                }
            }
            println!("{store}/{name}: sealed again, refused {refused}, opened {opened}");
        }
    }
}

/// Where each frame of a log starts.
fn frames(log: &[u8]) -> Vec<usize> {
    let mut at = 96;
    let mut found = Vec::new();
    while at < log.len() {
        found.push(at);
        at += 136 + number(log, at + 40) as usize;
    }
    found
}

/// Reserved fields and the content rules of A3 and A6, each sealed again.
fn refused_content() {
    let edited = |store: &str, name: &str, at: usize, value: &[u8]| {
        let mut files = files(&golden(store));
        set(files.get_mut(name).unwrap(), at, value);
        reseal(&mut files);
        files
    };
    let frame = |at: usize| frames(&files(&golden("replay"))[LOG])[at - 1];
    for (store, name, at, value, why) in [
        (
            "closed",
            "boot-0",
            56,
            &[1u8][..],
            "a reserved byte of a boot slot",
        ),
        (
            "closed",
            "frontier-0",
            8,
            &[1],
            "a reserved byte of a frontier record",
        ),
        ("closed", "frontier-0", 56, &[1], "another one"),
        ("closed", LOG, 8, &[1], "a reserved byte of the log header"),
        ("closed", LOG, 48, &[1], "another one"),
        ("closed", LOG, 32, &[2], "the segment"),
        ("closed", LOG, 40, &[2], "the first revision"),
        (
            "closed",
            CHECKPOINT,
            8,
            &[1],
            "a reserved byte of a checkpoint",
        ),
        (
            "replay",
            LOG,
            frame(1) + 56,
            &[1],
            "a reserved byte of a frame",
        ),
        ("replay", LOG, frame(1) + 8, &[2], "the frame version"),
        ("replay", LOG, frame(1) + 10, &[2], "the frame type"),
        (
            "replay",
            LOG,
            frame(2) + 16,
            &identity(1).0,
            "an identity in two frames",
        ),
        ("replay", LOG, frame(7) + 48, &[9], "the catalog version"),
    ] {
        let error = open_files(&edited(store, name, at, value)).err();
        let error = error.unwrap_or_else(|| panic!("{why}"));
        assert_eq!(error.code, ErrorCode::Corrupt, "{why}: {error}");
    }
    let database = open_files(&edited("closed", "notices", 12, &[1])).unwrap();
    assert_eq!(database.notices()[0].kind, NoticeKind::NoticesDamaged);

    // One frame with a table of a key, with or without rows. `kind`,
    // `nullable`, `next_row_id`, `codec` and `first_row_id` are 2, 0, 1, 0 and 1
    // in a sound one.
    let content = |kind: u8, nullable: u8, next_row_id: u64, codec: u8, first_row_id: u8| {
        let table = create(Table {
            id: 1,
            name: "t",
            next_field_id: 2,
            next_row_id,
            columns: vec![column(1, "a", BOOLEAN, nullable)],
            keys: vec![(2, kind, &[1])],
            checks: Vec::new(),
        });
        let mut inserted = rows(1, 1, &[1, 1]);
        inserted[9] = codec;
        inserted[10] = first_row_id;
        one_frame(2, &[table, inserted].concat())
    };
    assert_eq!(open_files(&content(2, 0, 1, 0, 1)).unwrap().revision().0, 1);
    for (files, why) in [
        (content(3, 0, 1, 0, 1), "an unknown key kind"),
        (content(2, 2, 1, 0, 1), "a flag is not 0 or 1"),
        (content(2, 0, 5, 0, 5), "a new table starts at row 1"),
        (content(2, 0, 1, 1, 1), "codec"),
        (content(2, 0, 1, 0, 5), "row"),
    ] {
        let error = open_files(&files).err().unwrap_or_else(|| panic!("{why}"));
        assert_eq!(error.code, ErrorCode::Corrupt, "{why}: {error}");
    }
}

/// The columns of the table that holds a `CHECK` under test.
const TWO: &str = "CREATE TABLE t (a BOOLEAN, b TEXT, CHECK (a))";

fn two_columns(check: &[u8]) -> Vec<u8> {
    create(Table {
        id: 1,
        name: "t",
        next_field_id: 3,
        next_row_id: 1,
        columns: vec![column(1, "a", BOOLEAN, 1), column(2, "b", TEXT, 1)],
        keys: Vec::new(),
        checks: vec![(2, check.to_vec())],
    })
}

/// A store whose checkpoint holds `check`, in the place of the `CHECK (a)` that
/// was stored.
fn checkpointed(check: &[u8]) -> Files {
    let sim = Sim::new();
    let vfs = Arc::new(sim.clone());
    let path = Path::new("/db");
    let database =
        Database::init_with(path, vfs, StoreLimits::default(), DatabaseId([1; 16])).unwrap();
    database.session().execute(TWO, &[]).unwrap();
    database.close().unwrap();
    let mut files = sim.files(path);
    let checkpoint = files.get_mut(CHECKPOINT).unwrap();
    let stored = two_columns(&field(1, BOOLEAN));
    let at = checkpoint
        .windows(stored.len())
        .position(|bytes| bytes == stored)
        .expect("the table is in the checkpoint");
    checkpoint.splice(at..at + stored.len(), two_columns(check));
    reseal(&mut files);
    files
}

/// A store whose log and checkpoint both hold `check`: a checkpoint is compared
/// with the log at open.
fn checkpoint_of(check: &[u8]) -> Files {
    let sim = disk(&one_frame(1, &two_columns(check)));
    let database = open_in(&sim).unwrap();
    database.checkpoint().unwrap();
    drop(database);
    sim.files(Path::new("/db"))
}

#[test]
fn ill_typed_check_is_corrupt() {
    let of = |code: u8| [code, 0, 0];
    let (smallint, date, bytes, timestamp) = (of(2), of(9), of(8), of(10));
    let decimal = |precision: u8, scale: u8| [6, precision, scale];
    let number = |precision: u8, scale: u8, unscaled: i128| {
        literal(decimal(precision, scale), &present(&unscaled.to_le_bytes()))
    };
    let null = |of: [u8; 3]| literal(of, &[0]);
    let yes = || literal(BOOLEAN, &present(&[1]));
    let int = |value: i32| literal(INTEGER, &present(&value.to_le_bytes()));
    let day = || literal(date, &present(&1i32.to_le_bytes()));
    let a = || field(1, BOOLEAN);
    let b = || field(2, TEXT);
    let one = || bigint(1);
    let x = || word("x");
    let cast = |to: [u8; 3], operand| node(7, to, &[], &[operand]);
    let list = |count: u16| count.to_le_bytes();
    let coalesce = |of, items: &[Vec<u8>]| node(8, of, &list(items.len() as u16), items);
    let nullif = |of, first, second| node(9, of, &[], &[first, second]);
    let within = |of, operand, items: &[Vec<u8>]| {
        let operands = [&[operand][..], items].concat();
        node(10, of, &list(items.len() as u16), &operands)
    };
    let between = |of, operand, low, high| node(12, of, &[0], &[operand, low, high]);
    let arms = |of, arms: &[[Vec<u8>; 2]], other: Option<Vec<u8>>| {
        let mut operands = arms.concat();
        operands.extend(other.clone());
        let payload = [arms.len() as u8, 0, u8::from(other.is_some())];
        node(6, of, &payload, &operands)
    };
    let case = |of, when, then, other| arms(of, &[[when, then]], other);
    let binary = |of, operator: u8, left, right| node(5, of, &[operator], &[left, right]);
    let (add, multiply, equal, less, and, or) = (1, 3, 4, 6, 10, 11);

    // Sound ones, so that what follows is refused for its types alone.
    for sound in [
        a(),
        is_null(0, b()),
        binary(BOOLEAN, equal, null(TEXT), null(bytes)),
        is_null(0, coalesce(INTEGER, &[null(bytes), null(TEXT)])),
        is_null(0, nullif(date, null(TEXT), b())),
        is_null(0, binary(HUGEINT, add, null(BIGINT), one())),
        binary(
            BOOLEAN,
            equal,
            arms(TEXT, &[[a(), null(TEXT)], [a(), null(TEXT)]], None),
            null(BIGINT),
        ),
    ] {
        for files in [one_frame(1, &two_columns(&sound)), checkpoint_of(&sound)] {
            open_files(&files).unwrap_or_else(|error| panic!("{sound:?}: {error}"));
        }
    }

    // Each is wrong in one node alone. `IS NULL` above it takes any type.
    let wrapped = |wrong| is_null(0, wrong);
    let ill = [
        ("a literal of another precision", wrapped(number(2, 1, 5))),
        ("NOT of a number", unary(2, BOOLEAN, bigint(5))),
        ("NOT that is no BOOLEAN", wrapped(unary(2, TEXT, a()))),
        ("minus of a BOOLEAN", wrapped(unary(1, HUGEINT, yes()))),
        ("minus of another type", wrapped(unary(1, BIGINT, one()))),
        (
            "minus of a TEXT NULL",
            wrapped(unary(1, HUGEINT, null(TEXT))),
        ),
        (
            "a BOOLEAN plus one",
            wrapped(binary(HUGEINT, add, a(), one())),
        ),
        (
            "a sum of another type",
            wrapped(binary(BIGINT, add, one(), one())),
        ),
        (
            "a TEXT NULL plus one",
            wrapped(binary(HUGEINT, add, null(TEXT), one())),
        ),
        (
            "a product of another scale",
            wrapped(binary(
                decimal(38, 1),
                multiply,
                number(1, 1, 5),
                number(1, 1, 5),
            )),
        ),
        ("a number against TEXT", binary(BOOLEAN, equal, one(), x())),
        ("two columns that differ", binary(BOOLEAN, equal, a(), b())),
        (
            "a comparison that is no BOOLEAN",
            wrapped(binary(BIGINT, less, one(), one())),
        ),
        ("1 AND 2", binary(BOOLEAN, and, int(1), int(2))),
        ("OR that is no BOOLEAN", wrapped(binary(TEXT, or, a(), a()))),
        ("CASE WHEN 1", case(BOOLEAN, int(1), yes(), None)),
        (
            "CASE of BOOLEAN and TEXT",
            case(BOOLEAN, a(), yes(), Some(x())),
        ),
        (
            "CASE of another type",
            wrapped(case(INTEGER, a(), one(), None)),
        ),
        ("CAST of TEXT to BYTES", wrapped(cast(bytes, b()))),
        ("CAST of DATE to INTEGER", wrapped(cast(INTEGER, day()))),
        (
            "CAST that drops a digit",
            wrapped(cast(decimal(2, 0), number(1, 1, 5))),
        ),
        (
            "CAST of a number to TIMESTAMP",
            wrapped(cast(timestamp, null(smallint))),
        ),
        (
            "COALESCE of a number and TEXT",
            wrapped(coalesce(BIGINT, &[one(), x()])),
        ),
        (
            "COALESCE of another type",
            wrapped(coalesce(BIGINT, &[int(1), one()])),
        ),
        (
            "NULLIF of a number and TEXT",
            wrapped(nullif(BIGINT, one(), x())),
        ),
        (
            "NULLIF of another type",
            wrapped(nullif(INTEGER, one(), one())),
        ),
        ("1 IN ('x')", within(BOOLEAN, int(1), &[x()])),
        (
            "NULL IN (1, 'x')",
            within(BOOLEAN, null(BIGINT), &[one(), x()]),
        ),
        (
            "IN that is no BOOLEAN",
            wrapped(within(BIGINT, one(), &[one()])),
        ),
        (
            "IS NULL that is no BOOLEAN",
            wrapped(node(11, TEXT, &[0], &[a()])),
        ),
        (
            "a BETWEEN 'x' AND 'y'",
            between(BOOLEAN, a(), x(), word("y")),
        ),
        (
            "NULL BETWEEN 1 AND 'x'",
            between(BOOLEAN, null(BIGINT), one(), x()),
        ),
        (
            "BETWEEN that is no BOOLEAN",
            wrapped(between(TEXT, one(), one(), one())),
        ),
        // A `NULL` beside typed operands excuses nothing.
        (
            "CASE with one NULL result of another type",
            wrapped(case(TEXT, a(), null(BIGINT), Some(one()))),
        ),
        (
            "CASE with a NULL that its other result does not unify with",
            wrapped(case(BIGINT, a(), null(TEXT), Some(one()))),
        ),
        (
            "COALESCE with one NULL operand of another type",
            wrapped(coalesce(TEXT, &[null(BIGINT), one()])),
        ),
        (
            "COALESCE with a NULL that does not unify",
            wrapped(coalesce(BIGINT, &[null(TEXT), one()])),
        ),
        (
            "NULLIF of a number and a NULL, of another type",
            wrapped(nullif(TEXT, one(), null(BIGINT))),
        ),
        (
            "NULLIF of a number and a TEXT NULL",
            wrapped(nullif(BIGINT, one(), null(TEXT))),
        ),
        ("NOT of a TEXT NULL", wrapped(unary(2, BOOLEAN, null(TEXT)))),
        ("a TEXT NULL AND a", binary(BOOLEAN, and, null(TEXT), a())),
        (
            "CASE WHEN a BIGINT NULL",
            case(BOOLEAN, null(BIGINT), yes(), None),
        ),
        // Past the first arm and the first operands.
        (
            "a second WHEN 1",
            arms(BOOLEAN, &[[a(), yes()], [int(1), yes()]], None),
        ),
        (
            "a second THEN 'x'",
            arms(BOOLEAN, &[[a(), yes()], [a(), x()]], None),
        ),
        (
            "THEN NULL, THEN 1 of another type",
            wrapped(arms(TEXT, &[[a(), null(BIGINT)], [a(), one()]], None)),
        ),
        (
            "a third operand of COALESCE",
            wrapped(coalesce(BIGINT, &[one(), one(), x()])),
        ),
        (
            "two NULL operands of COALESCE, then a number",
            wrapped(coalesce(TEXT, &[null(BIGINT), null(BIGINT), one()])),
        ),
        (
            "two NULLs and a number under IN",
            within(BOOLEAN, null(TEXT), &[null(TEXT), one()]),
        ),
        (
            "a third item of IN",
            within(BOOLEAN, one(), &[one(), one(), x()]),
        ),
    ];
    let refused = |files: &Files, file: &str, why: &str, says: &str| {
        let error = open_files(files).err().unwrap_or_else(|| panic!("{why}"));
        assert_eq!(error.code, ErrorCode::Corrupt, "{why}: {error}");
        assert_eq!(error.detail("file"), Some(file), "{why}: {error}");
        // Damage in a checkpoint is named by its file alone.
        assert_eq!(
            error.detail("offset").is_some(),
            file == LOG,
            "{why}: {error}"
        );
        assert!(error.message.contains(says), "{why}: {error}");
    };
    // The column itself has another type: the catalog says so.
    let other_column = wrapped(field(1, TEXT));
    for (why, check, says) in ill
        .into_iter()
        .map(|(why, check)| (why, check, "an expression is ill-typed"))
        .chain([("a column of another type", other_column, "does not have")])
    {
        refused(&one_frame(1, &two_columns(&check)), LOG, why, says);
        refused(&checkpointed(&check), CHECKPOINT, why, says);
    }

    // `amount >= 0` of the golden stores as `amount + 0` of type BOOLEAN.
    for (store, file, at) in [("closed", CHECKPOINT, 668), ("replay", LOG, 988)] {
        let mut files = files(&golden(store));
        let bytes = files.get_mut(file).unwrap();
        assert_eq!(bytes[at], 9, "{store}: the operator");
        bytes[at] = 1;
        reseal(&mut files);
        refused(&files, file, store, "an expression is ill-typed");
    }
}

/// One column of each type.
const EVERY_TYPE: &str = "b BOOLEAN, s SMALLINT, i INTEGER, n BIGINT, h HUGEINT, \
     d DECIMAL(9,2), e DECIMAL(20,4), t TEXT, y BYTES, day DATE, at TIMESTAMP";

/// What a generated expression is meant to be.
#[derive(Debug, Clone, Copy)]
enum Kind {
    Boolean,
    Number,
    Text,
    Bytes,
    Date,
    Timestamp,
}

// Numbers twice more often: their types differ most.
const KINDS: [Kind; 8] = [
    Kind::Boolean,
    Kind::Number,
    Kind::Number,
    Kind::Number,
    Kind::Text,
    Kind::Bytes,
    Kind::Date,
    Kind::Timestamp,
];

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }

    fn kind(&mut self) -> Kind {
        self.pick(&KINDS)
    }

    /// SQL of the kind, or else SQL that is `NULL` in every row.
    fn result(&mut self, of: Option<Kind>, depth: usize) -> String {
        match of {
            Some(kind) => self.sql(kind, depth),
            None => self.blank(depth),
        }
    }

    /// One to three arms, with or without `ELSE`, searched or over an operand.
    fn case(&mut self, of: Option<Kind>, depth: usize) -> String {
        let mut out = String::from("CASE");
        let operand = (self.below(2) == 0).then(|| self.kind());
        if let Some(kind) = operand {
            out += &format!(" {}", self.sql(kind, depth));
        }
        for _ in 0..1 + self.below(3) {
            let when = self.sql(operand.unwrap_or(Kind::Boolean), depth);
            let then = self.result(of, depth);
            out += &format!(" WHEN {when} THEN {then}");
        }
        if self.below(2) == 0 {
            out += &format!(" ELSE {}", self.result(of, depth));
        }
        out + " END"
    }

    fn coalesce(&mut self, of: Option<Kind>, depth: usize) -> String {
        let items: Vec<String> = (0..2 + self.below(3))
            .map(|_| self.result(of, depth))
            .collect();
        format!("COALESCE({})", items.join(", "))
    }

    /// SQL that is `NULL` in every row, with operands of any types inside.
    fn blank(&mut self, depth: usize) -> String {
        if depth == 0 {
            return "NULL".into();
        }
        let d = depth - 1;
        match self.below(6) {
            0 => "NULL".into(),
            1 => {
                let other = self.kind();
                format!("NULLIF(NULL, {})", self.sql(other, d))
            }
            2 => self.coalesce(None, d),
            3 => {
                let other = self.kind();
                format!("NULLIF({}, {})", self.blank(d), self.sql(other, d))
            }
            _ => self.case(None, d),
        }
    }

    fn leaf(&mut self, kind: Kind) -> String {
        let from: &[&str] = match kind {
            Kind::Boolean => &["b", "TRUE", "FALSE"],
            Kind::Number => &[
                "s",
                "i",
                "n",
                "h",
                "d",
                "e",
                "0",
                "7",
                "-3",
                "100000000000000000000",
                "0.05",
                "0.00",
                "1.50",
                "-12.5",
            ],
            Kind::Text => &["t", "'a'", "''"],
            Kind::Bytes => &["y", "X'07ff'", "X''"],
            Kind::Date => &["day", "CAST('2024-02-29' AS DATE)"],
            Kind::Timestamp => &["at", "CAST('2024-02-29 12:00:00' AS TIMESTAMP)"],
        };
        self.pick(from).into()
    }

    /// SQL of this kind, which the binder may still refuse.
    fn sql(&mut self, kind: Kind, depth: usize) -> String {
        if self.below(9) == 0 {
            return self.blank(depth);
        }
        if depth == 0 || self.below(4) == 0 {
            return self.leaf(kind);
        }
        let d = depth - 1;
        match self.below(9) {
            0 | 1 => self.case(Some(kind), d),
            2 => self.coalesce(Some(kind), d),
            3 => format!("NULLIF({}, {})", self.sql(kind, d), self.sql(kind, d)),
            _ => self.own(kind, d),
        }
    }

    /// The forms that only one kind of result has.
    fn own(&mut self, kind: Kind, d: usize) -> String {
        match kind {
            Kind::Boolean => {
                let of = self.kind();
                let [a, b, c] = [self.sql(of, d), self.sql(of, d), self.sql(of, d)];
                match self.below(8) {
                    0 => {
                        let op = self.pick(&["=", "<>", "<", "<=", ">", ">="]);
                        format!("({a}) {op} ({b})")
                    }
                    1 => {
                        let op = self.pick(&["AND", "OR"]);
                        let right = self.sql(Kind::Boolean, d);
                        format!("({}) {op} ({right})", self.sql(Kind::Boolean, d))
                    }
                    2 => format!("NOT ({})", self.sql(Kind::Boolean, d)),
                    3 => {
                        let not = self.pick(&["", "NOT "]);
                        let mut items = vec![b, c];
                        items.truncate(1 + self.below(2));
                        for _ in 0..self.below(3) {
                            items.push(self.sql(of, d));
                        }
                        format!("({a}) {not}IN ({})", items.join(", "))
                    }
                    4 => format!("({a}) {}BETWEEN ({b}) AND ({c})", self.pick(&["", "NOT "])),
                    5 => format!("({a}) IS {}NULL", self.pick(&["", "NOT "])),
                    6 => format!("CAST({} AS BOOLEAN)", self.sql(Kind::Text, d)),
                    _ => format!("({a}) = ({b})"),
                }
            }
            Kind::Number => match self.below(4) {
                0 => {
                    let op = self.pick(&["+", "-", "*"]);
                    let right = self.sql(kind, d);
                    format!("({}) {op} ({right})", self.sql(kind, d))
                }
                1 => format!("- ({})", self.sql(kind, d)),
                2 => {
                    let to = self.pick(&[
                        "SMALLINT",
                        "INTEGER",
                        "BIGINT",
                        "HUGEINT",
                        "DECIMAL(38,6)",
                        "DECIMAL(9,2)",
                    ]);
                    format!("CAST({} AS {to})", self.sql(kind, d))
                }
                _ => format!("CAST({} AS DECIMAL(20,4))", self.sql(Kind::Text, d)),
            },
            Kind::Text => {
                let of = self.kind();
                format!("CAST({} AS TEXT)", self.sql(of, d))
            }
            Kind::Bytes => self.leaf(kind),
            Kind::Date => format!("CAST({} AS DATE)", self.sql(Kind::Text, d)),
            Kind::Timestamp => {
                let of = self.pick(&[Kind::Date, Kind::Text]);
                format!("CAST({} AS TIMESTAMP)", self.sql(of, d))
            }
        }
    }
}

/// Which node of A3 this is.
fn node_name(expr: &Expr) -> &'static str {
    match &expr.kind {
        ExprKind::Literal(_) => "literal",
        ExprKind::Field(_) => "field",
        ExprKind::Parameter(_) => "parameter",
        ExprKind::Unary(UnaryOp::Negate, _) => "negate",
        ExprKind::Unary(UnaryOp::Not, _) => "not",
        ExprKind::Binary(op, ..) if op.is_arithmetic() => "arithmetic",
        ExprKind::Binary(BinaryOp::And | BinaryOp::Or, ..) => "logic",
        ExprKind::Binary(..) => "comparison",
        ExprKind::Case { .. } => "case",
        ExprKind::Cast(_) => "cast",
        ExprKind::Coalesce(_) => "coalesce",
        ExprKind::NullIf(..) => "nullif",
        ExprKind::In(..) => "in",
        ExprKind::IsNull { .. } => "is null",
        ExprKind::Between { .. } => "between",
    }
}

/// What the `CHECK`s of a log hold.
#[derive(Debug, Default)]
struct Counted {
    checks: usize,
    /// Nodes by name.
    nodes: BTreeMap<&'static str, usize>,
    /// Arms, `ELSE` results, operands and items by their number.
    shapes: BTreeMap<(&'static str, usize), usize>,
    /// Groups of types that differ, which only operands that are all `NULL` may.
    mixed: usize,
}

fn counted(log: &[u8]) -> Counted {
    let mut found = Counted::default();
    for at in frames(log) {
        let end = at + 136 + number(log, at + 40) as usize;
        let (frame, ..) = boundsdb_wal::decode(&log[at..end]).unwrap();
        for op in &frame.ops {
            let Op::Change(Change::CreateTable { table, .. }) = op else {
                continue;
            };
            for check in &table.checks {
                found.checks += 1;
                check.expr.visit(&mut |node| {
                    *found.nodes.entry(node_name(node)).or_default() += 1;
                    let shapes = match &node.kind {
                        ExprKind::Case { arms, otherwise } => vec![
                            ("arms", arms.len()),
                            ("else", usize::from(otherwise.is_some())),
                        ],
                        ExprKind::Coalesce(items) => vec![("coalesce", items.len())],
                        ExprKind::In(_, items) => vec![("in", items.len())],
                        _ => Vec::new(),
                    };
                    for shape in shapes {
                        *found.shapes.entry(shape).or_default() += 1;
                    }
                    let group =
                        matches!(node_name(node), "comparison" | "in" | "between" | "nullif");
                    // Stored type codes: 2 to 6 are the numbers.
                    let codes: Vec<u8> = node
                        .children()
                        .into_iter()
                        .map(|child| child.data_type.code()[0])
                        .collect();
                    if group
                        && codes.iter().any(|&code| code != codes[0])
                        && codes.iter().any(|code| !(2..=6).contains(code))
                    {
                        found.mixed += 1;
                    }
                });
            }
        }
    }
    found
}

#[test]
fn every_accepted_check_opens_again() {
    const GENERATED: usize = 20_000;
    // Forms that a rule stricter than the binder would refuse.
    let mut accepted: Vec<String> = [
        "s + i * n = h",
        "d + e > 0.05 * d",
        "d + NULL > 0",
        "NULL + d > 0",
        "d - NULL > 0",
        "NULL - d > 0",
        "d * NULL > 0",
        "NULL * d > 0",
        "d > 0.05",
        "NULLIF(NULL, y) > NULL",
        "COALESCE(NULLIF(NULL, y), NULL) IS NULL",
        "NULLIF(NULL, 1.50) = n",
        "- NULLIF(NULL, y) < 1",
        "NULL IN (NULL, NULLIF(NULL, t))",
        "CASE NULLIF(NULL, y) WHEN NULL THEN TRUE END",
        "COALESCE(NULL, NULL)",
        "CASE WHEN b THEN NULL END BETWEEN NULLIF(NULL, day) AND NULL",
        "CASE WHEN b THEN NULLIF(NULL, t) WHEN b THEN NULL END = NULLIF(NULL, y)",
    ]
    .map(String::from)
    .into();
    let named = accepted.len();
    let sim = Sim::new();
    let vfs = Arc::new(sim.clone());
    let database = Database::init_with(
        Path::new("/db"),
        vfs,
        StoreLimits::default(),
        DatabaseId([1; 16]),
    )
    .unwrap();
    let mut session = database.session();

    // The binder judges each in a transaction that is then dropped.
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut tried = 0;
    while accepted.len() < named + GENERATED {
        let sql = random.sql(Kind::Boolean, 3);
        tried += 1;
        assert!(tried < 10 * GENERATED, "{} accepted", accepted.len());
        session.begin(None).unwrap();
        let table = format!("CREATE TABLE c ({EVERY_TYPE}, CHECK ({sql}))");
        match session.execute(&table, &[]) {
            Ok(_) => accepted.push(sql),
            // The catalog's own type test must not count as the binder's refusal.
            Err(error) => assert_ne!(error.message, "a CHECK is ill-typed", "{sql}"),
        }
        session.rollback().unwrap();
    }
    for (number, checks) in accepted.chunks(64).enumerate() {
        let checks: String = checks.iter().map(|c| format!(", CHECK ({c})")).collect();
        let table = format!("CREATE TABLE t{number} ({EVERY_TYPE}{checks})");
        let run = session.execute(&table, &[]);
        run.unwrap_or_else(|error| panic!("{table}: {error}"));
    }
    drop(session);
    let stored = database.catalog();
    drop(database);

    let found = counted(&sim.files(Path::new("/db"))[LOG]);
    println!("{tried} tried: {found:?}");
    assert_eq!(found.checks, accepted.len());
    assert_eq!(found.nodes.len(), 14, "a node kind was not reached");
    for (shape, numbers) in [
        ("arms", 1..=3),
        ("else", 0..=1),
        ("coalesce", 2..=4),
        ("in", 2..=4),
    ] {
        for number in numbers {
            let key = (shape, number);
            assert!(found.shapes.contains_key(&key), "{key:?}");
        }
    }
    assert!(found.mixed > 0);

    // From the log, then from a checkpoint.
    for from in ["the log", "a checkpoint"] {
        let database = open_in(&sim).unwrap_or_else(|error| panic!("from {from}: {error}"));
        assert_eq!(database.catalog(), stored, "from {from}");
        database.close().unwrap();
    }
}

#[test]
fn largest_plain_batch_opens() {
    const ROWS: usize = 65_536;
    let sim = Sim::new();
    let vfs = Arc::new(sim.clone());
    let database = Database::init_with(
        Path::new("/db"),
        vfs,
        StoreLimits::default(),
        DatabaseId([1; 16]),
    )
    .unwrap();
    let names: Vec<String> = (1..=33).map(|n| format!("c{n}")).collect();
    let columns: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut session = database.session();
    let table = format!("CREATE TABLE t ({} BOOLEAN)", columns.join(" BOOLEAN, "));
    session.execute(&table, &[]).unwrap();
    let mut rows = std::iter::repeat_n(vec![Value::Null; columns.len()], ROWS);
    session.load("t", &columns, &mut rows).unwrap();
    drop(session);
    drop(database);
    // From the log, then from a checkpoint.
    for _ in 0..2 {
        let database = open_in(&sim).unwrap();
        assert_eq!(database.catalog().tables[0].rows, ROWS as u64);
        database.close().unwrap();
    }
}

/// Reads each table and offers it its own first row again, which evaluates its
/// checks and keys. Refusals are fine.
fn use_every_table(database: &Database) {
    let mut session = database.session();
    for table in database.catalog().tables {
        let sql = format!("SELECT * FROM \"{}\"", table.name.replace('"', "\"\""));
        let Ok(Outcome::Rows(found)) = session.execute(&sql, &[]) else {
            continue;
        };
        let columns: Vec<&str> = table.columns.iter().map(|c| c.name.as_str()).collect();
        if let Some(row) = found.rows.into_iter().next() {
            let _ = session.load(&table.name, &columns, &mut std::iter::once(row));
        }
    }
}

#[test]
fn checkpoint_keeps_schema_history() {
    let temp = Temp::new("history");
    let path = temp.0.join("db");
    write_files(&path, &files(&golden("closed")));
    let database = Database::open(&path).unwrap();
    let before = database.catalog();
    let mut s = database.session();
    for (sql, code, constraint) in [
        (
            "INSERT INTO goods VALUES (1, 'ab', 'x', 1, NULL)",
            ErrorCode::ConstraintViolation,
            Some("6"),
        ),
        (
            "INSERT INTO goods VALUES (3, 'ab', 'a', 1, NULL)",
            ErrorCode::ConstraintViolation,
            Some("5"),
        ),
        (
            "INSERT INTO goods VALUES (3, 'ab', 'x', -1, NULL)",
            ErrorCode::ConstraintViolation,
            Some("7"),
        ),
        ("SELECT old FROM goods", ErrorCode::UnknownColumn, None),
        ("SELECT qty FROM goods", ErrorCode::UnknownColumn, None),
        ("SELECT x FROM gone", ErrorCode::UnknownTable, None),
    ] {
        let error = s.execute(sql, &[]).unwrap_err();
        assert_eq!(
            (error.code, error.detail("constraint")),
            (code, constraint),
            "{sql}: {error}"
        );
    }
    let error = s.begin(Some(identity(1))).unwrap_err();
    assert_eq!(error.code, ErrorCode::DuplicateTransaction, "{error}");

    // Another column takes the dropped name, and a new table the dropped one.
    for sql in [
        "ALTER TABLE goods RENAME COLUMN note TO old",
        "CREATE TABLE gone (x BIGINT PRIMARY KEY)",
        "INSERT INTO goods VALUES (3, 'ab', 'x', 1, NULL)",
    ] {
        s.execute(sql, &[]).unwrap();
    }
    drop(s);
    database.close().unwrap();
    let database = Database::open(&path).unwrap();
    let after = database.catalog();
    let [every, goods, gone] = &after.tables[..] else {
        panic!("{after:?}");
    };
    assert_eq!(*every, before.tables[0]);
    // IDs 1 and 2 went with the dropped table, and 3 to 15 are in use.
    assert_eq!((gone.id.0, gone.rows), (16, 0));
    let fields: Vec<_> = goods.columns.iter().map(|c| c.id.0).collect();
    assert_eq!(fields, [1, 2, 4, 5, 6]);
    assert_eq!(
        goods.checks,
        before.tables[1]
            .checks
            .iter()
            .map(|check| {
                let mut check = check.clone();
                check.sql = check.sql.replace("\"note\"", "\"old\"");
                check
            })
            .collect::<Vec<_>>()
    );
    let mut s = database.session();
    let Ok(Outcome::Rows(rows)) = s.execute("SELECT old FROM goods", &[]) else {
        panic!("no rows");
    };
    let text = |value: &str| Value::Text(value.into());
    let kept = [[text("a")], [Value::Null], [text("b")], [text("x")]];
    assert_eq!(rows.rows, kept);
}

/// The bytes that A3 gives a `CHECK` node: its code, type and payload, then its
/// operands.
fn node(code: u8, of: [u8; 3], payload: &[u8], operands: &[Vec<u8>]) -> Vec<u8> {
    [&[code][..], &of, payload, &operands.concat()].concat()
}

const BOOLEAN: [u8; 3] = [1, 0, 0];
const INTEGER: [u8; 3] = [3, 0, 0];
const BIGINT: [u8; 3] = [4, 0, 0];
const HUGEINT: [u8; 3] = [5, 0, 0];
const TEXT: [u8; 3] = [7, 0, 0];

fn field(id: u32, of: [u8; 3]) -> Vec<u8> {
    node(2, of, &id.to_le_bytes(), &[])
}

fn literal(of: [u8; 3], value: &[u8]) -> Vec<u8> {
    node(1, of, value, &[])
}

fn bigint(value: i64) -> Vec<u8> {
    literal(BIGINT, &present(&value.to_le_bytes()))
}

fn word(value: &str) -> Vec<u8> {
    literal(TEXT, &string(value.as_bytes()))
}

fn binary(operator: u8, left: Vec<u8>, right: Vec<u8>) -> Vec<u8> {
    let of = match operator {
        1..=3 => HUGEINT,
        _ => BOOLEAN,
    };
    node(5, of, &[operator], &[left, right])
}

fn unary(operator: u8, of: [u8; 3], operand: Vec<u8>) -> Vec<u8> {
    node(4, of, &[operator], &[operand])
}

fn is_null(negated: u8, operand: Vec<u8>) -> Vec<u8> {
    node(11, BOOLEAN, &[negated], &[operand])
}

/// The nine checks of `items`, over code 2, note 4, qty 5 and price 6.
fn checks() -> [Vec<u8>; 9] {
    let (add, subtract, multiply, equal, unequal, less) = (1, 2, 3, 4, 5, 6);
    let (at_most, greater, at_least, and, or) = (7, 8, 9, 10, 11);
    let (code, note) = (field(2, TEXT), field(4, TEXT));
    let qty = || field(5, BIGINT);
    let price = || field(6, [6, 9, 2]);
    let no = || literal(BOOLEAN, &present(&[0]));
    let yes = literal(BOOLEAN, &present(&[1]));
    let zero = || binary(equal, qty(), bigint(0));
    let decimal = |precision: u8, unscaled: i128| {
        literal([6, precision, 1], &present(&unscaled.to_le_bytes()))
    };
    let list = |count: u16| count.to_le_bytes();
    let nullif = node(9, TEXT, &[], &[note.clone(), word("")]);
    let coalesce = node(8, TEXT, &list(2), &[nullif, word("x")]);
    let within =
        |negated: u8, operand, low, high| node(12, BOOLEAN, &[negated], &[operand, low, high]);
    [
        binary(at_least, qty(), bigint(0)),
        binary(
            and,
            binary(at_most, unary(1, HUGEINT, qty()), bigint(0)),
            unary(2, BOOLEAN, binary(less, qty(), bigint(0))),
        ),
        binary(
            or,
            binary(
                unequal,
                binary(
                    subtract,
                    binary(add, qty(), bigint(2)),
                    binary(multiply, bigint(1), bigint(1)),
                ),
                bigint(0),
            ),
            binary(greater, qty(), bigint(1000)),
        ),
        // Two bytes of arms and one that tells whether ELSE follows.
        binary(
            or,
            node(6, BOOLEAN, &[1, 0, 1], &[zero(), no(), yes]),
            zero(),
        ),
        is_null(
            0,
            node(
                6,
                BOOLEAN,
                &[1, 0, 0],
                &[binary(equal, code, word("no")), no()],
            ),
        ),
        node(
            10,
            BOOLEAN,
            &list(3),
            &[coalesce, word("a"), word("b"), word("x")],
        ),
        unary(2, BOOLEAN, node(10, BOOLEAN, &list(1), &[note, word("zz")])),
        within(
            0,
            node(7, [6, 20, 1], &[], &[qty()]),
            decimal(1, -5),
            decimal(8, 10_000_000),
        ),
        binary(
            or,
            binary(
                and,
                within(1, qty(), bigint(-2), bigint(-1)),
                is_null(1, price()),
            ),
            is_null(0, price()),
        ),
    ]
}

/// A column of a `CreateTable`.
fn column(id: u32, text: &str, of: [u8; 3], nullable: u8) -> Vec<u8> {
    [&id.to_le_bytes()[..], &name(text), &of, &[nullable]].concat()
}

fn id_list(ids: &[u32]) -> Vec<u8> {
    let ids: Vec<u8> = ids.iter().flat_map(|id| id.to_le_bytes()).collect();
    [&((ids.len() / 4) as u16).to_le_bytes()[..], &ids].concat()
}

struct Table<'a> {
    id: u32,
    name: &'a str,
    next_field_id: u32,
    next_row_id: u64,
    columns: Vec<Vec<u8>>,
    /// Constraint ID, kind and field IDs.
    keys: Vec<(u32, u8, &'a [u32])>,
    checks: Vec<(u32, Vec<u8>)>,
}

fn create(table: Table<'_>) -> Vec<u8> {
    let count = |count: usize| (count as u16).to_le_bytes();
    let mut out = [
        &table.id.to_le_bytes()[..],
        &name(table.name),
        &table.next_field_id.to_le_bytes(),
        &table.next_row_id.to_le_bytes(),
        &count(table.columns.len()),
        &table.columns.concat(),
        &count(table.keys.len()),
    ]
    .concat();
    for (id, kind, fields) in table.keys {
        out.extend_from_slice(&id.to_le_bytes());
        out.push(kind);
        out.extend(id_list(fields));
    }
    out.extend_from_slice(&count(table.checks.len()));
    for (id, check) in table.checks {
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&(check.len() as u32).to_le_bytes());
        out.extend(check);
    }
    op(1, &out)
}

fn insert(table: u32, first_row_id: u64, fields: &[(u32, [u8; 3])], values: &[Vec<u8>]) -> Vec<u8> {
    let mut out = [
        &table.to_le_bytes()[..],
        &[0],
        &first_row_id.to_le_bytes(),
        &(fields.len() as u16).to_le_bytes(),
    ]
    .concat();
    for (id, of) in fields {
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(of);
    }
    out.extend_from_slice(&((values.len() / fields.len()) as u32).to_le_bytes());
    out.extend(values.concat());
    op(6, &out)
}

const PRICE: [u8; 3] = [6, 9, 2];
const EVERY: [[u8; 3]; 10] = [
    BOOLEAN,
    [2, 0, 0],
    INTEGER,
    BIGINT,
    HUGEINT,
    [6, 9, 2],
    TEXT,
    [8, 0, 0],
    [9, 0, 0],
    [10, 0, 0],
];

fn every_table(next_row_id: u64) -> Vec<u8> {
    let names = ["b", "s", "i", "n", "h", "d", "t", "y", "day", "at"];
    let columns = (1..).zip(names.into_iter().zip(EVERY));
    let columns = columns.map(|(id, (text, of))| column(id, text, of, 1));
    create(Table {
        id: 3,
        name: "every",
        next_field_id: 11,
        next_row_id,
        columns: columns.collect(),
        keys: Vec::new(),
        checks: Vec::new(),
    })
}

fn every_rows() -> Vec<u8> {
    let decimal = |unscaled: i128| present(&unscaled.to_le_bytes());
    let largest = [
        present(&[1]),
        present(&32_767i16.to_le_bytes()),
        present(&i32::MAX.to_le_bytes()),
        present(&i64::MAX.to_le_bytes()),
        present(&i128::MAX.to_le_bytes()),
        decimal(999_999_999),
        string(b"six"),
        string(&[0x07, 0xff]),
        // Days and microseconds from 1970-01-01.
        present(&19_782i32.to_le_bytes()),
        present(&1_709_210_096_000_007i64.to_le_bytes()),
    ];
    let smallest = [
        present(&[0]),
        present(&i16::MIN.to_le_bytes()),
        present(&i32::MIN.to_le_bytes()),
        present(&i64::MIN.to_le_bytes()),
        present(&i128::MIN.to_le_bytes()),
        decimal(-999_999_999),
        string(b""),
        string(b""),
        present(&(-719_162i32).to_le_bytes()),
        present(&(-1i64).to_le_bytes()),
    ];
    let nulls = vec![vec![0]; 10];
    let fields: Vec<_> = (1..).zip(EVERY).collect();
    insert(3, 1, &fields, &[&largest[..], &nulls, &smallest].concat())
}

/// A row of `items` as `shop, code, note, qty, price`, with `old` when it was
/// written before the column was dropped.
fn item(
    shop: i32,
    code: &str,
    old: Option<Option<&str>>,
    rest: (Option<&str>, i64, Option<i128>),
) -> Vec<Vec<u8>> {
    let null = || vec![0];
    let text = |value: Option<&str>| value.map_or_else(null, |v| string(v.as_bytes()));
    let (note, qty, price) = rest;
    let mut row = vec![present(&shop.to_le_bytes()), string(code.as_bytes())];
    row.extend(old.map(text));
    row.push(text(note));
    row.push(present(&qty.to_le_bytes()));
    row.push(price.map_or_else(null, |p| present(&p.to_le_bytes())));
    row
}

/// `items` with the columns and the name it has at that point.
fn items_table(table: &str, qty: &str, old: bool, next_row_id: u64) -> Vec<u8> {
    let mut columns = vec![
        column(1, "shop", INTEGER, 0),
        column(2, "code", TEXT, 0),
        column(4, "note", TEXT, 1),
        column(5, qty, BIGINT, 0),
        column(6, "price", PRICE, 1),
    ];
    if old {
        columns.insert(2, column(3, "old", TEXT, 1));
    }
    create(Table {
        id: 4,
        name: table,
        next_field_id: 7,
        next_row_id,
        columns,
        // UNIQUE (note), then PRIMARY KEY (code, shop) in that order.
        keys: vec![(5, 2, &[4]), (6, 1, &[2, 1])],
        checks: (7..).zip(checks()).collect(),
    })
}

fn earlier_items() -> Vec<u8> {
    let fields = [
        (1, INTEGER),
        (2, TEXT),
        (3, TEXT),
        (4, TEXT),
        (5, BIGINT),
        (6, PRICE),
    ];
    let rows = [
        item(1, "ab", Some(Some("first")), (Some("a"), 5, Some(150))),
        item(1, "cd", Some(None), (None, 0, None)),
    ];
    insert(4, 1, &fields, &rows.concat())
}

const LIVE: [(u32, [u8; 3]); 5] = [(1, INTEGER), (2, TEXT), (4, TEXT), (5, BIGINT), (6, PRICE)];

/// The operations of each commit and the catalog version after it.
fn commits() -> [(Vec<Vec<u8>>, u64); 8] {
    let gone = create(Table {
        id: 1,
        name: "gone",
        next_field_id: 2,
        next_row_id: 1,
        columns: vec![column(1, "x", BIGINT, 0)],
        keys: vec![(2, 1, &[1])],
        checks: Vec::new(),
    });
    let seven = insert(1, 1, &[(1, BIGINT)], &[present(&7i64.to_le_bytes())]);
    let id = |table: u32| table.to_le_bytes().to_vec();
    let renamed = [id(4), 5u32.to_le_bytes().to_vec(), name("amount")].concat();
    let dropped = [id(4), 3u32.to_le_bytes().to_vec()].concat();
    let later = item(2, "ab", None, (Some("b"), 9, Some(225)));
    [
        (vec![gone, seven, every_table(1), every_rows()], 2),
        (
            vec![items_table("items", "qty", true, 1), earlier_items()],
            3,
        ),
        (vec![op(4, &renamed)], 4),
        (vec![op(5, &dropped)], 5),
        (vec![insert(4, 3, &LIVE, &later)], 5),
        (vec![op(2, &id(1))], 6),
        (vec![op(3, &[id(4), name("goods")].concat())], 7),
        (Vec::new(), 7),
    ]
}

/// Checks one fixed-size record: its magic, each field at its offset, zero
/// everywhere else, and the digest of what precedes it.
fn record(bytes: &[u8], magic: &[u8; 8], fields: &[(usize, &[u8])]) {
    let mut expected = vec![0; bytes.len()];
    set(&mut expected, 0, magic);
    for (at, value) in fields {
        set(&mut expected, *at, value);
    }
    seal(&mut expected);
    assert_eq!(bytes, expected, "{}", String::from_utf8_lossy(magic));
}

#[test]
fn golden_files_match_literal_offsets() {
    for (store, fill, closed) in STORES {
        let files = files(&golden(store));
        let names: Vec<&str> = files.keys().map(String::as_str).collect();
        let mut expected = vec![
            "LOCK",
            "boot-0",
            "boot-1",
            "frontier-0",
            "frontier-1",
            LOG,
            "notices",
        ];
        if closed {
            expected.insert(3, CHECKPOINT);
        }
        assert_eq!(names, expected, "{store}");
        assert!(files["LOCK"].is_empty());
        let database = [fill; 16];
        let le = |value: u64| value.to_le_bytes();

        // The log: a header of 96 bytes, then one frame for each commit.
        let log = &files[LOG];
        let ones = [le(1), le(1)].concat();
        let mut header = vec![0; 96];
        set(&mut header, 0, b"BNDSLOGS");
        set(&mut header, 16, &database);
        set(&mut header, 32, &ones);
        let header_digest = sha256(&header[..64]);
        set(&mut header, 64, &header_digest);
        assert_eq!(log[..96], header, "{store}");
        let mut previous = header_digest;
        // Where each revision ends, and its digest.
        let mut ends = vec![(96u64, previous)];
        let mut at = 96;
        for (revision, (ops, catalog_version)) in (1u64..).zip(commits()) {
            let body = ops.concat();
            let mut frame = [
                &b"BNDSFRAM"[..],
                &[1, 0],
                &[1, 0],
                &(ops.len() as u32).to_le_bytes(),
                &identity(revision as u8).0,
                &le(revision),
                &le(body.len() as u64),
                &le(catalog_version),
                &[0; 8],
                &previous,
            ]
            .concat();
            assert_eq!(frame.len(), 96);
            frame.extend(body);
            previous = sha256(&frame);
            frame.extend_from_slice(&previous);
            frame.extend_from_slice(b"BNDSCMIT");
            let found = &log[at..(at + frame.len()).min(log.len())];
            let differs = found.iter().zip(&frame).position(|(a, b)| a != b);
            assert!(
                found == frame,
                "{store}: frame {revision} at {at} differs at {differs:?}"
            );
            at += frame.len();
            ends.push((at as u64, previous));
        }
        assert_eq!(at, log.len(), "{store}");

        // Sequences 8 and 9 hold revisions 7 and 8, each in slot sequence mod 2.
        for (slot, sequence, revision) in [(0, 8, 7), (1, 9, 8)] {
            let (log_end, digest) = ends[revision];
            record(
                &files[&format!("frontier-{slot}")],
                b"BNDSFRNT",
                &[
                    (16, &database),
                    (32, &le(sequence)),
                    (40, &le(revision as u64)),
                    (48, &le(log_end)),
                    (64, &digest),
                ],
            );
            assert_eq!(files[&format!("frontier-{slot}")].len(), 128);
        }

        let (log_end, digest) = ends[8];
        let checkpoint = closed.then(|| {
            let mut ops = vec![
                // The next object ID and the catalog version.
                op(8, &[&16u32.to_le_bytes()[..], &le(7)].concat()),
                every_table(4),
                every_rows(),
                items_table("goods", "amount", false, 4),
            ];
            let rows = [
                item(1, "ab", None, (Some("a"), 5, Some(150))),
                item(1, "cd", None, (None, 0, None)),
                item(2, "ab", None, (Some("b"), 9, Some(225))),
            ];
            ops.push(insert(4, 1, &LIVE, &rows.concat()));
            let mut identities = 8u32.to_le_bytes().to_vec();
            for revision in 1..=8 {
                identities.extend_from_slice(&identity(revision).0);
                identities.extend_from_slice(&le(revision.into()));
            }
            ops.push(op(7, &identities));
            let mut expected = [
                &b"BNDSCKPT"[..],
                &[0; 8],
                &database,
                &le(2),
                &le(8),
                &le(log_end),
                &le(ops.len() as u64),
                &digest,
            ]
            .concat();
            assert_eq!(expected.len(), 96);
            expected.extend(ops.concat());
            let digest = sha256(&expected);
            expected.extend_from_slice(&digest);
            let found = &files[CHECKPOINT];
            let differs = found.iter().zip(&expected).position(|(a, b)| a != b);
            assert!(
                *found == expected,
                "{store}: the checkpoint differs at {differs:?}, {} and {} bytes",
                found.len(),
                expected.len()
            );
            (expected.len() as u64, digest)
        });

        // Generations 0 and 1 name no checkpoint; closing wrote generation 2.
        let newest = if closed { [2, 1] } else { [0, 1] };
        for (slot, generation) in newest.into_iter().enumerate() {
            let slot = &files[&format!("boot-{slot}")];
            assert_eq!(slot.len(), 128);
            let mut fields: Vec<(usize, Vec<u8>)> = vec![
                (8, vec![1, 0]),
                (16, database.to_vec()),
                (32, le(generation).to_vec()),
            ];
            if let Some((length, digest)) = checkpoint.filter(|_| generation == 2) {
                fields.push((40, le(8).to_vec()));
                fields.push((48, le(length).to_vec()));
                fields.push((64, digest.to_vec()));
            }
            let fields: Vec<(usize, &[u8])> =
                fields.iter().map(|(at, v)| (*at, v.as_slice())).collect();
            record(slot, b"BNDSBOOT", &fields);
        }

        // Kind, slot, revision, offset and length; one open adds kinds 3, 1, 2.
        let notice = |kind: u32, slot: u32, offset: u64, length: u64| {
            let numbers = [kind.to_le_bytes(), slot.to_le_bytes()].concat();
            [&numbers[..], &le(8), &le(offset), &le(length)].concat()
        };
        let records = match closed {
            true => Vec::new(),
            false => vec![
                notice(3, 0, 0, 0),
                notice(1, 1, 0, 0),
                notice(2, 0, log_end, 5),
            ],
        };
        let count = (records.len() as u32).to_le_bytes();
        let records = records.concat();
        assert_eq!(files["notices"].len(), 64 + records.len());
        record(
            &files["notices"],
            b"BNDSNOTE",
            &[(8, &count), (16, &database), (32, &records)],
        );
    }
}
