//! The commands that the help prints, run by a shell exactly as printed.
#![cfg(unix)]

mod common;

use common::Temp;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use boundsdb::{Error, ErrorCode};

fn help(topic: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_boundsdb"))
        .args(["help", topic])
        .output()
        .unwrap();
    assert!(out.status.success(), "{topic}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// The command lines of a topic that name no placeholder.
fn commands(topic: &str) -> Vec<String> {
    let text = help(topic);
    let lines = text.lines().filter_map(|line| line.strip_prefix("  "));
    lines
        .filter(|line| line.starts_with("boundsdb ") && !line.contains(" PATH "))
        .map(String::from)
        .collect()
}

/// Runs a line with the tool on `PATH`, in this directory.
fn shell(dir: &Path, line: &str) -> Output {
    let tool = Path::new(env!("CARGO_BIN_EXE_boundsdb"));
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = [tool.parent().unwrap().to_path_buf()];
    let path = std::env::join_paths(dirs.into_iter().chain(std::env::split_paths(&path)));
    Command::new("sh")
        .args(["-c", line])
        .current_dir(dir)
        .env("PATH", path.unwrap())
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn said(dir: &Path, line: &str) -> String {
    let out = shell(dir, line);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!((out.status.code(), &*err), (Some(0), ""), "{line}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn journey_from_help() {
    let temp = Temp::new("journey");
    let commands = commands("commands");
    let [setup @ .., rows, sums, compare] = &commands[..] else {
        panic!("{commands:?}");
    };
    let [init, create, rolled_back, committed] = setup else {
        panic!("{commands:?}");
    };
    said(&temp.0, init);
    said(&temp.0, create);
    let found = said(&temp.0, rolled_back);
    assert!(
        found.contains(r#""kind":"rollback","revision":"1""#),
        "{found}"
    );
    said(&temp.0, committed);
    // Each command is a new process, so the second round reads after a restart.
    for _ in 0..2 {
        let found = said(&temp.0, rows);
        let classes = r#""rows":[["H","180"],["L","220"],["M","600"]]"#;
        assert!(found.contains(classes), "{found}");
        assert!(found.contains(r#""revision":"2""#), "{found}");
        let found = said(&temp.0, sums);
        assert!(found.contains(r#""rows":[["2000","2500"]]"#), "{found}");
        let found = said(&temp.0, compare);
        let totals = r#""baseline":"2000","candidate":"2500","difference":"500""#;
        assert!(found.contains(totals), "{found}");
    }
}

#[test]
fn help_lists_every_error_code() {
    let errors = help("errors");
    let expected: Vec<String> = ErrorCode::ALL
        .iter()
        .map(|&code| {
            let mut action = Error::new(code, "").action().to_owned();
            if code == ErrorCode::LimitExceeded {
                action.push_str(" An error about certain limits prints its own next step.");
            }
            format!("{} (exit {}): {action}", code.as_str(), code.exit())
        })
        .collect();
    let lines: Vec<&str> = errors.lines().collect();
    let (codes, others) = lines.split_at(expected.len());
    assert_eq!(codes, expected);
    assert_eq!(
        others,
        [
            "exit 0: success, also the end of a terminal session in which statements were refused.",
            "exit 130 (interrupted): look the identity up as in `boundsdb help recovery`.",
        ]
    );
}

#[test]
fn recovery_example_runs() {
    let temp = Temp::new("recovery");
    for line in &commands("commands")[..4] {
        said(&temp.0, line);
    }
    let example = commands("recovery");
    let [lookup, retry] = &example[..] else {
        panic!("{example:?}");
    };
    let found = said(&temp.0, lookup);
    assert!(found.contains(r#""status":"not_committed""#), "{found}");
    let found = said(&temp.0, retry);
    let commit = r#""kind":"commit","transaction":"00000000000000000000000000000001","revision":"3","rows":"1""#;
    assert!(found.contains(commit), "{found}");
    let found = said(&temp.0, lookup);
    assert!(found.contains(r#""status":"committed""#), "{found}");

    let again = shell(&temp.0, retry);
    let error = String::from_utf8_lossy(&again.stderr);
    assert_eq!(
        again.status.code(),
        Some(ErrorCode::DuplicateTransaction.exit().into()),
        "{error}"
    );
    assert!(
        error.contains(r#""code":"DUPLICATE_TRANSACTION""#),
        "{error}"
    );
    let found = said(&temp.0, lookup);
    assert!(found.contains(r#""revision":"3""#), "{found}");

    let text = help("recovery").replace('\n', " ");
    for sentence in [
        "If it is not committed, run the same statements again under the same identity.",
        "Before you paste a retry into a session, finish any `--` or `/*` comment typed before it: \
         a BEGIN that a comment swallows does not run, so the statements after it would commit on \
         their own and could add their rows twice.",
        "An acknowledged commit survives a process end and a power loss on Linux, on a local file \
         system that renames files atomically, such as ext4 or XFS, on a disk that keeps what it \
         reported as synced.",
        "BoundsDB assumes of the disk that a power loss during a write leaves the other bytes of \
         that sector intact, and of the file system that after it failed to save its metadata it \
         saves nothing more until it is mounted again.",
        "A database that was just copied, restored or moved is saved where it stands by the first \
         command that opens it without an error (`sql`, `compare`, `catalog`, `doctor`), also in \
         a container; from then on it survives a power loss.",
        "That first command on a copy, also in each new container from an image, writes every \
         file again and waits until the file system has saved what all programs wrote to it; \
         `init` waits for that too.",
        "The first command after a move, after a failed checkpoint, or after a kill or a power loss \
         that follows a checkpoint, can also wait until the file system has saved what all \
         programs wrote to it.",
        "Keep the original, or a backup, until a command has opened the copy without an error: \
         when saving failed, the copy can be damaged, and then it has to be made again.",
        "A copy of a whole disk, partition or image file is not recognised as a copy: whoever \
         makes it has to see that it is saved, for example with `sync` on the machine that holds \
         the image.",
        "The note `settled` in the database directory records what was saved there; it counts \
         only where it was written.",
        "After a kill, Ctrl-C or a power loss the next command copies the whole log once, and also \
         each checkpoint that was written after the database was last saved here. After a failure \
         that stopped writes, the next command can copy the whole log. Where times are kept in \
         whole seconds, nearly every command does.",
        "Copy the directory only while nothing has the database open.",
        "When the directory is moved, replaced or removed while it is open, writes are refused \
         with IO_ERROR, except on Windows and while `mv` still copies the directory to another \
         file system: move it only while nothing has it open.",
        "A commit during that `mv`, or closing or dropping the `Database` during it, can leave the \
         moved database incomplete or CORRUPT, and `mv` has then removed the original: look up \
         there the identity of each commit made since that `mv` began, and restore a backup if it \
         does not open.",
        "A restored copy lacks what was committed after it was made: look up there the identity of \
         each of those commits and run again what is missing.",
        "A hard-link copy, as `cp -al` makes, shares its files with the database until a command \
         has opened one of the two without an error: until then it is no backup.",
        "`LOCK` stays shared for good, so only one of the two can ever be open at a time; a copy \
         with `cp -a` has its own.",
        "After a hard-link copy was made or removed, the next command on either of the two, the \
         original included, writes the files again and can wait until the file system has saved \
         what all programs wrote to it.",
        "Make a hard-link copy only while nothing has the database open. A long-running holder of one blocks \
         the other for as long as it runs.",
        "To save a file, a command writes a second copy of it, so it needs that much free space, \
         also below a file-size limit, until the copy replaces the old file.",
        "A database that was saved here and whose last command ended by itself opens on a disk \
         without any free block, also after its own load filled it, on ext4 or XFS with their \
         defaults.",
        "That holds only when no hard link to its files was made or removed since.",
        "A database that shares its blocks with a copy, as `cp` makes them by default on XFS and \
         btrfs, needs free blocks for every write, so it can refuse to open on a full disk until \
         space is freed; `cp --reflink=never` avoids that.",
        "On a disk that is too full to save a file again, every command that has to save it fills \
         the remaining free space for a moment and frees it again, so other programs can fail to \
         write then; free space before you run it again.",
        "When a commit fails on a full disk, free space, end a terminal session, then look the \
         identity up with `boundsdb doctor PATH --transaction ID`, which also opens the \
         database; run the statements again, under that identity, only when it is not committed.",
        "After a kill, a power loss, a failed sync, or a command that already ran on the full disk \
         without room to save the files again, it needs a few free blocks; beside a damaged \
         record it can need the size of the log.",
        "A database whose `LOCK` was changed since it was saved, for example by `chown`, or \
         because a hard-link copy was made or removed, counts as not saved here: it needs room \
         for its largest file.",
        "Each such refusal is IO_ERROR and names the bytes that are needed: free space or raise \
         the limit and run the command again.",
        "When a command cannot save the database as it opens it, it ends with IO_ERROR and runs \
         nothing. Do what the message says, then run the same command again: it saves the files \
         once more. A file system that failed to save its metadata has to be mounted again first, \
         or the command fails again.",
        "If `init` failed, run it again with a PATH that does not exist yet. For a first `init` \
         too, give a PATH that does not exist yet where you can.",
        "Network file systems; FAT, exFAT, ext2 and ext4 without a journal; an \
         overlay mounted `volatile`; on FUSE and eCryptfs, the directories above the one that \
         holds the database directory, and the entry of the database directory itself when its \
         parent refuses the sync or cannot be read; file systems in memory; mounts without write \
         barriers; shared folders of virtual machines; a disk that does not keep what it reported \
         as synced; another program that changes the files of a database while it is open; on a \
         full disk, files that were restored one by one over a database without its `LOCK`; a \
         directory that is moved, replaced or removed in the instant of a check of an open \
         database, or between it and the call before or after it; a symbolic link in PATH that \
         was just made or changed; macOS and Windows.",
        "After a power loss, a directory that was renamed just before can be back under its old \
         name, with the whole database in it.",
        "A frontier record damaged on the disk, a commit whose log sync failed, and a power loss \
         before the next command has opened the database can together leave it CORRUPT.",
        "On a file system that keeps times in whole seconds, a clock that is set back can hide a \
         change, not only one by another program.",
        "The database directory belongs to the database: put no files of your own in it, because \
         opening removes or overwrites `tmp-boot`, `tmp-notices`, `tmp-frontier`, \
         `tmp-checkpoint`, `tmp-log`, `tmp-data`, `tmp-backup`, `settled` and `settled-files`, and \
         removes each file named `checkpoint-` and 16 hex digits, and each unnamed `data-` and \
         `log-` file, that it does not use.",
        "A hard-link copy, or one that shares its blocks, can need room for all its files.",
        "When a file is replaced, its owner, group and mode are kept as far as the user of the \
         command may set them; access control lists are not kept.",
        "A file that had one loses it, and its group then gets the rights of the mask of the list, \
         so check the mode of the group after the first open; a default list of the directory \
         applies to replaced files.",
        "To give other users access, use the mode and the group, or the permissions of the \
         directory.",
        "When PATH, or a directory above it, is a symbolic link, the commands work where the link \
         leads.",
    ] {
        assert!(text.contains(sentence), "{text}");
    }
    for heading in [
        "After an uncertain commit",
        "What survives",
        "Copies and backups",
        "A full disk",
        "When saving fails",
        "Not covered",
        "The directory",
    ] {
        let found = help("recovery").lines().any(|line| line == heading);
        assert!(found, "{heading}");
    }
}

/// The keys of every object of a line, in order, under the keys that lead to it.
fn keys(line: &str) -> BTreeMap<String, Vec<String>> {
    let mut found = BTreeMap::<String, Vec<String>>::new();
    // The open objects and arrays: the path of each, and whether it is an array.
    let mut open: Vec<(String, bool)> = Vec::new();
    let mut key = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' | '[' => {
                let path = match open.last() {
                    None => String::new(),
                    Some((path, true)) => path.clone(),
                    Some((path, false)) => format!("{path}.{key}"),
                };
                open.push((path, c == '['));
            }
            '}' | ']' => {
                open.pop();
            }
            '"' => {
                let mut text = String::new();
                while let Some(c) = chars.next().filter(|&c| c != '"') {
                    text.push(c);
                    if c == '\\' {
                        text.extend(chars.next());
                    }
                }
                if chars.peek() == Some(&':') {
                    let (path, _) = open.last().expect("a key stands in an object");
                    let at = found.entry(path.clone()).or_default();
                    if !at.contains(&text) {
                        at.push(text.clone());
                    }
                    key = text;
                }
            }
            _ => {}
        }
    }
    found
}

/// The names on the first line, from `section` on, that starts with `start`.
fn listed(text: &str, section: &str, start: &str) -> Vec<String> {
    let from = text
        .find(section)
        .unwrap_or_else(|| panic!("{section}: {text}"));
    let mut lines = text[from..]
        .lines()
        .filter_map(|line| line.strip_prefix(start));
    let line = lines.next().unwrap_or_else(|| panic!("{start}: {text}"));
    let names = line.split(", and by its kind").next().unwrap().split(", ");
    names
        .map(|name| name.split(" (").next().unwrap().to_owned())
        .collect()
}

#[test]
fn help_json_names_the_fields_of_the_output() {
    let temp = Temp::new("json");
    let text = help("json");
    let top = |schema: &str| {
        let schema = format!("boundsdb.{schema}/1: ");
        listed(&text, &schema, &schema)
    };
    let init = said(&temp.0, "boundsdb init db");
    assert_eq!(keys(&init)[""], top("init"));

    let id = "000000000000000000000000000000aa";
    let script = format!(
        "CREATE TABLE t (a BIGINT PRIMARY KEY CHECK (a > 0), b TEXT UNIQUE); \
         BEGIN TRANSACTION ID \"{id}\"; INSERT INTO t (a) VALUES (1); SELECT a FROM t; COMMIT; \
         BEGIN; ROLLBACK"
    )
    .replace('"', "'");
    let lines = said(&temp.0, &format!("boundsdb sql db -c \"{script}\""));
    let mut kinds = BTreeSet::new();
    for line in lines.lines() {
        let (_, rest) = line.split_once(r#""kind":""#).unwrap();
        let kind = rest.split('"').next().unwrap();
        kinds.insert(kind);
        let mut expected = top("sql");
        expected.extend(listed(&text, "boundsdb.sql/1", &format!("  {kind}: ")));
        let found = keys(line);
        assert_eq!(found[""], expected, "{line}");
        if kind == "rows" {
            let columns = listed(&text, "boundsdb.sql/1", "    columns: ");
            assert_eq!(found[".columns"], columns);
        }
    }
    let all = ["begin", "commit", "rollback", "rows", "write"];
    assert_eq!(kinds.into_iter().collect::<Vec<_>>(), all);

    let compare = "boundsdb compare db --table t --baseline a --candidate a";
    assert_eq!(keys(&said(&temp.0, compare))[""], top("compare"));

    let catalog = said(&temp.0, "boundsdb catalog db");
    for kind in [r#""kind":"primary""#, r#""kind":"unique""#] {
        assert!(catalog.contains(kind), "{catalog}");
    }
    let found = keys(&catalog);
    assert_eq!(found[""], top("catalog"));
    for (path, start) in [
        (".tables", "  tables: "),
        (".tables.columns", "    columns: "),
        (".tables.keys", "    keys: "),
        (".tables.checks", "    checks: "),
    ] {
        assert_eq!(found[path], listed(&text, "boundsdb.catalog/1", start));
    }

    // A torn end of the log, so that the next open has a notice.
    let log = temp.0.join("db").join("log-00000001");
    let mut log = std::fs::File::options().append(true).open(log).unwrap();
    log.write_all(b"torn").unwrap();
    let doctor = |id: &str| {
        let out = shell(&temp.0, &format!("boundsdb doctor db --transaction {id}"));
        assert!(out.status.success(), "{out:?}");
        let said = String::from_utf8(out.stdout).unwrap();
        (keys(&said), String::from_utf8(out.stderr).unwrap())
    };
    let (found, notice) = doctor(id);
    assert_eq!(keys(&notice)[""], top("notice"), "{notice}");
    assert_eq!(found[""], top("doctor"));
    let notices = listed(&text, "boundsdb.doctor/1", "  notices: ");
    assert_eq!(found[".notices"], notices);
    let transaction = listed(&text, "boundsdb.doctor/1", "  transaction: ");
    assert_eq!(found[".transaction"], transaction);
    let (found, _) = doctor("000000000000000000000000000000bb");
    assert_eq!(found[".transaction"], transaction[..2]);

    // Between them these errors have every field.
    let all = top("error");
    let mut seen = BTreeSet::new();
    for statement in [
        "SELECT c FROM t".to_owned(),
        "INSERT INTO t (a) VALUES (1)".to_owned(),
        format!("BEGIN TRANSACTION ID \"{id}\"").replace('"', "'"),
    ] {
        let out = shell(&temp.0, &format!("boundsdb sql db -c \"{statement}\""));
        let said = String::from_utf8(out.stderr).unwrap();
        let line = said.lines().last().unwrap();
        let found = keys(line);
        let mut names = all.iter();
        for key in &found[""] {
            assert!(names.any(|name| name == key), "{key} in {line}");
            seen.insert(key.clone());
        }
        if let Some(span) = found.get(".span") {
            assert_eq!(*span, listed(&text, "boundsdb.error/1", "  span: "));
        }
    }
    assert_eq!(seen, all.into_iter().collect());
}

/// Every statement form that `help sql` lists, as listed, with one instance.
const FORMS: [(&str, &str); 14] = [
    (
        "CREATE TABLE name (column type [[NOT] NULL] [DEFAULT constant] [PRIMARY KEY] [UNIQUE]\n  \
         [CHECK (rule)], ...,\n  PRIMARY KEY (columns), UNIQUE (columns), CHECK (rule))",
        "CREATE TABLE a (k BIGINT NOT NULL PRIMARY KEY, u TEXT UNIQUE CHECK (u <> ''), v BIGINT, \
         w BIGINT NULL, UNIQUE (k, v), CHECK (w > 0))",
    ),
    (
        "ALTER TABLE name RENAME TO name",
        "ALTER TABLE a RENAME TO b",
    ),
    (
        "ALTER TABLE name RENAME COLUMN column TO name",
        "ALTER TABLE b RENAME COLUMN v TO n",
    ),
    (
        "ALTER TABLE name DROP COLUMN column     (not a column of a key or CHECK, nor the last one)",
        "CREATE TABLE c (x BIGINT, y BIGINT); ALTER TABLE c DROP COLUMN y",
    ),
    ("DROP TABLE name", "DROP TABLE c"),
    ("SHOW TABLES", "SHOW TABLES"),
    ("DESCRIBE name", "DESCRIBE b"),
    (
        "INSERT INTO name [(columns)] VALUES (values), ...",
        "INSERT INTO b VALUES (1, 'x', 2, 3); INSERT INTO b (k, w) VALUES (2, 1), (3, 1)",
    ),
    (
        "BEGIN [TRANSACTION]",
        "BEGIN; COMMIT; BEGIN TRANSACTION; COMMIT",
    ),
    (
        "BEGIN TRANSACTION ID '32 hex digits'",
        "BEGIN TRANSACTION ID '000000000000000000000000000000aa'; COMMIT",
    ),
    (
        "COMMIT [TRANSACTION]",
        "BEGIN; COMMIT; BEGIN; COMMIT TRANSACTION",
    ),
    (
        "ROLLBACK [TRANSACTION]",
        "BEGIN; ROLLBACK; BEGIN; ROLLBACK TRANSACTION",
    ),
    (
        "SELECT [ALL] items FROM name [[AS] alias] [WHERE condition] [GROUP BY expressions]\n  \
         [ORDER BY expression [ASC|DESC] [NULLS FIRST|LAST], ...] [LIMIT n] [OFFSET n]",
        "SELECT *, k AS a, u b FROM b WHERE (k + 1 - 1) * 1 = k AND NOT k <> k OR k != 0 AND \
         k < 9 AND k <= 9 AND k > 0 AND k >= 0 AND k IN (1, 2) AND k NOT IN (7) AND k BETWEEN 0 \
         AND 9 AND k NOT BETWEEN 7 AND 8 AND u IS NULL OR u IS NOT NULL ORDER BY a DESC NULLS \
         FIRST, k ASC LIMIT 2 OFFSET 0; SELECT COUNT(*), COUNT(u), SUM(k), MIN(k), MAX(k), \
         COALESCE(NULLIF(u, ''), 'n'), CASE WHEN u IS NULL THEN CAST(1 AS TEXT) END FROM b \
         GROUP BY u ORDER BY u NULLS LAST",
    ),
    ("EXPLAIN SELECT ...", "EXPLAIN SELECT k FROM b"),
];

/// The lines of H12 that are only checked for being listed: the slice that
/// completes each runs it in its own test.
const STUBS: [&str; 22] = [
    "UPDATE name SET column = expression, ... [WHERE condition]",
    "DELETE FROM name [WHERE condition]",
    "INSERT INTO name [(columns)] SELECT ...",
    "INSERT INTO name ... ON CONFLICT (columns) DO UPDATE SET column = expression, ...",
    "ALTER TABLE name ADD COLUMN column type [NOT NULL] [DEFAULT constant]",
    "ALTER TABLE name ALTER COLUMN column SET NOT NULL | SET DEFAULT constant | DROP DEFAULT | TYPE type",
    "CREATE [UNIQUE] INDEX name ON name (columns)",
    "DROP INDEX name",
    "CREATE VIEW name AS SELECT ...",
    "DROP VIEW name",
    "BEGIN [TRANSACTION] AS OF SNAPSHOT n",
    "SHOW SNAPSHOTS [LIMIT n] [OFFSET m]",
    "boundsdb snapshots PATH [--limit N] [--offset N]",
    "boundsdb checkpoint PATH",
    "boundsdb retention set PATH [--revisions N] [--age-seconds N]",
    "boundsdb retention clear PATH",
    "boundsdb retention preview PATH",
    "boundsdb compact PATH [--preview ID]",
    "boundsdb pins PATH [--open REVISION [--seconds N] | --cancel ID]",
    "boundsdb backup PATH DEST",
    "boundsdb check PATH",
    "boundsdb repair PATH --from COPY --to NEW",
];

fn sql_stubs() -> impl Iterator<Item = &'static str> {
    STUBS
        .into_iter()
        .filter(|line| !line.starts_with("boundsdb "))
}

/// The forms that `help sql` names in its sentences.
const SENTENCES: [&str; 6] = [
    "SELECT ALL * FROM b; SELECT t.k FROM b AS t WHERE t.k > 0",
    "SELECT ALL t.k FROM b t WHERE (t.k) = -(-t.k); SELECT b.k FROM b",
    "SELECT CASE k WHEN 1 THEN 2 END, CASE WHEN k = 1 THEN 2 ELSE 3 END FROM b",
    "CREATE TABLE \"Select\" (\"a\"\"b\" BIGINT); SELECT \"a\"\"b\" FROM \"Select\"",
    "SELECT k -- to the end of the line\n FROM /* inside */ b",
    "SELECT \"b\".\"k\" FROM b",
];

/// Runs statements through `sql -c`; the error line of a refusal.
fn sql(db: &str, statements: &str) -> Result<(), String> {
    let out = Command::new(env!("CARGO_BIN_EXE_boundsdb"))
        .args(["sql", db, "-c", statements])
        .output()
        .unwrap();
    match out.status.success() {
        true => Ok(()),
        false => Err(String::from_utf8(out.stderr).unwrap()),
    }
}

fn refused(db: &str, statements: &str, code: ErrorCode) {
    let error = sql(db, statements).expect_err(statements);
    let code = format!("\"code\":\"{}\"", code.as_str());
    assert!(error.contains(&code), "{statements}: {error}");
}

#[test]
fn every_form_of_help_sql_runs() {
    let temp = Temp::new("sql");
    let db = temp.0.join("db");
    let db = db.to_str().unwrap();
    said(&temp.0, "boundsdb init db");

    let text = help("sql");
    let (_, listed) = text.split_once("commits on success.\n").unwrap();
    let (listed, rules) = listed.split_once("\nAn item is ").unwrap();
    let forms = FORMS.iter().map(|(form, _)| *form);
    let forms: Vec<&str> = forms.chain(sql_stubs()).collect();
    assert_eq!(listed, forms.join("\n"));
    for (form, instance) in FORMS {
        sql(db, instance).unwrap_or_else(|error| panic!("{form}: {error}"));
    }
    for instance in SENTENCES {
        sql(db, instance).unwrap_or_else(|error| panic!("{instance}: {error}"));
    }

    // The DROP COLUMN rule of the list.
    refused(
        db,
        "ALTER TABLE b DROP COLUMN k",
        ErrorCode::DependentObject,
    );
    refused(
        db,
        "ALTER TABLE b DROP COLUMN w",
        ErrorCode::DependentObject,
    );
    sql(db, "CREATE TABLE one (x BIGINT)").unwrap();
    refused(
        db,
        "ALTER TABLE one DROP COLUMN x",
        ErrorCode::InvalidArgument,
    );

    let whole = text.replace('\n', " ");
    for sentence in [
        "An item is `*` or an expression, with an optional [AS] name.",
        "Expressions: literals, columns, also as table.column, parentheses, + - *, - before a value, \
         = <> != < <= > >=, AND, OR, NOT, [NOT] IN (values), [NOT] BETWEEN low AND high, IS [NOT] \
         NULL, CASE, CAST(value AS type), COALESCE, NULLIF, and in a SELECT also COUNT(*), COUNT, \
         SUM, MIN and MAX.",
        "In table.column, table is the alias of FROM when there is one.",
        "A name in double quotes is taken as written and may be a reserved word; write \"\" for a \
         quote inside it.",
        "A statement may hold `--` and `/* */` comments.",
        "NULL sorts last unless NULLS FIRST.",
    ] {
        assert!(whole.contains(sentence), "{whole}");
    }
    let types = help("types").replace('\n', " ");
    let results = "Integer results are HUGEINT. Decimal results are DECIMAL(38,s).";
    assert!(types.contains(results), "{types}");
    assert!(types.contains("DECIMAL(p) has scale 0."), "{types}");
    sql(
        db,
        "CREATE TABLE d (x DECIMAL(3)); INSERT INTO d VALUES (999)",
    )
    .unwrap();
    refused(db, "INSERT INTO d VALUES (0.5)", ErrorCode::TypeMismatch);

    let rules = rules.replace('\n', " ");
    for sentence in [
        "A rule (a CHECK, --baseline, --candidate or --where) is one expression without \
         aggregates.",
        "INSERT converts a number to the type of its column only when nothing is lost; any other \
         value must have the type of its column.",
        "After a refused statement inside BEGIN, run ROLLBACK and begin again. In a terminal \
         session, do so also after any refused statement that contains the letters BEGIN, in upper or lower case.",
    ] {
        assert!(rules.contains(sentence), "{rules}");
    }
    refused(
        db,
        "CREATE TABLE r (x BIGINT CHECK (SUM(x) > 0))",
        ErrorCode::InvalidArgument,
    );
    sql(db, "INSERT INTO one VALUES (2.00)").unwrap();
    refused(db, "INSERT INTO one VALUES (2.5)", ErrorCode::TypeMismatch);
    refused(db, "INSERT INTO one VALUES ('2')", ErrorCode::TypeMismatch);
}

/// Only a debug build takes piped input for a terminal session.
#[cfg(debug_assertions)]
#[test]
fn rollback_advice_holds_in_a_terminal_session() {
    let temp = Temp::new("terminal");
    said(&temp.0, "boundsdb init db");
    said(&temp.0, "boundsdb sql db -c 'CREATE TABLE t (x BIGINT)'");
    for refused in ["BEGIN;\nSELECT y FROM t;\n", "SELECT 1begin;\n"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_boundsdb"))
            .args(["sql", "db"])
            .current_dir(&temp.0)
            .env("BOUNDSDB_TEST_TERMINAL", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let input = format!("{refused}SELECT x FROM t;\nROLLBACK;\nSELECT x FROM t;\n");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let errors = String::from_utf8(out.stderr).unwrap();
        assert!(
            errors.contains(r#""code":"TXN_ABORTED""#),
            "{refused}: {errors}"
        );
        assert_eq!(errors.lines().count(), 2, "{refused}: {errors}");
        let said = String::from_utf8(out.stdout).unwrap();
        assert!(
            said.lines().last().unwrap().contains(r#""kind":"rows""#),
            "{refused}: {said}"
        );
    }
}

/// The usage lines of `help commands`, without what they explain.
fn usage_lines() -> Vec<String> {
    let text = help("commands");
    let lines = text.lines().filter(|line| line.starts_with("boundsdb "));
    lines
        .map(|line| line.split("  ").next().unwrap().to_owned())
        .collect()
}

/// A usage line or template with its placeholders filled in.
fn filled(line: &str) -> String {
    let line = line.replace("--where EXPR", "--where 'units>0'");
    let words = line.split(' ').map(|word| {
        let bare = word.trim_matches(['[', ']']);
        let value = match bare {
            "PATH" => "db",
            "N" => "1",
            "SQL" => "'SELECT units FROM usage'",
            "T" => "usage",
            "EXPR" => "units",
            "ID" => "00000000000000000000000000000000",
            "TOPIC" => "types",
            _ => bare,
        };
        value.to_owned()
    });
    words.collect::<Vec<_>>().join(" ")
}

#[test]
fn usage_lines_and_literals_run() {
    let temp = Temp::new("usage");
    let lines = usage_lines();
    assert_eq!(lines.len(), 17, "{lines:?}");
    let stubs = STUBS.iter().filter(|line| line.starts_with("boundsdb "));
    for stub in stubs.clone() {
        assert!(lines.iter().any(|line| line == stub), "{stub}: {lines:?}");
    }
    let lines: Vec<&String> = lines
        .iter()
        .filter(|line| !stubs.clone().any(|stub| stub == line))
        .collect();
    let (init, others) = lines.split_first().unwrap();
    said(&temp.0, &filled(init));
    said(
        &temp.0,
        "boundsdb sql db -c 'CREATE TABLE usage (units BIGINT); INSERT INTO usage VALUES (3)'",
    );
    for line in others {
        // With every optional part, and with none.
        said(&temp.0, &filled(line));
        let short = line.split(" [").next().unwrap();
        said(&temp.0, &filled(short));
    }
    let templates = help("recovery");
    let templates: Vec<&str> = templates
        .lines()
        .filter_map(|line| line.strip_prefix("  "))
        .filter(|line| line.contains(" PATH "))
        .collect();
    let [lookup] = templates[..] else {
        panic!("{templates:?}");
    };
    let found = said(&temp.0, &filled(lookup));
    assert!(found.contains(r#""status":"not_committed""#), "{found}");

    let sentence = "Literals are written TRUE, FALSE, 12, -1.50, 'text' with '' for a quote, X'07ff' and \
                    NULL, and dates as CAST('2024-01-31' AS DATE) and CAST('2024-01-31 12:00:00' \
                    AS TIMESTAMP).";
    let types = help("types").replace('\n', " ");
    assert!(types.contains(sentence), "{types}");
    let found = said(
        &temp.0,
        "boundsdb sql db -c \"SELECT TRUE, FALSE, 12, -1.50, 'text', 'it''s', X'07ff', NULL, \
         CAST('2024-01-31' AS DATE), CAST('2024-01-31 12:00:00' AS TIMESTAMP) FROM usage\"",
    );
    let values = r#"[true,false,"12","-1.50","text","it's","07ff",null,"2024-01-31","2024-01-31 12:00:00.000000"]"#;
    assert!(found.contains(values), "{found}");

    let limits = help("limits").replace('\n', " ");
    for factor in [
        "an open needs up to about 1.35 times as much memory.",
        "A write that drops a table and loads another at least once in one transaction needs up \
         to about 3.1 times, and the open that replays it about 3.0 times",
    ] {
        assert!(limits.contains(factor), "{limits}");
    }
}
