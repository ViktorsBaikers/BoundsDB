use std::ffi::OsString;
use std::fmt::Write;

use boundsdb::{Error, ErrorCode, limits};

const CHARGE: &str = "
MAX_HELD_BYTES counts what the catalog and the rows that are in memory cost, not what they take on
disk:
- 32 bytes for each value, NULL included, plus 32 and the length for a TEXT or BYTES value that
  is not empty;
- for each block of rows (those of one INSERT, 65536 to a block at most) 320 bytes plus 16 for
  each of its columns;
- 256 bytes for each table, column, key, key column and CHECK, 128 for each expression node, and
  the length of each name and of each TEXT or BYTES literal;
- for each entry of a key index 64 bytes plus the charge of its values. A key value with a NULL
  has no entry and no charge;
- 64 bytes for each version of a row that a later commit changed or removed, besides the version
  itself, which stays so that every retained revision can be read.
DROP TABLE frees all of the charge of the table. DROP COLUMN frees only what the catalog held for
the column, because the rows keep its values until the database is opened again. A change of the
catalog is refused only when it raises the charge above the limit.
The limit is on what is held, not on the peak of the process. Measured at the limit, an open needs
up to about 1.35 times as much memory. A write that drops a table and loads another at least once
in one transaction needs up to about 3.1 times, and the open that replays it about 3.0 times, so
leave room for more than that. A session keeps the rows that it began with until it ends.
A limit on a total refuses only the next call that adds to it: a database above one still opens,
is read and can shrink. MAX_STORE_BYTES and MAX_COMMITS are refusal thresholds and not tested
capacity.";

const PAGING: &str = "
With ORDER BY, the rows that OFFSET skips are held while the query runs, so a WHERE bound on the
sort key pages further than OFFSET.
A statement over MAX_STATEMENT_BYTES can end a terminal session, and its open transaction with it,
because the rest of it cannot always be skipped.";

const INDEX: &str = "boundsdb help TOPIC, where TOPIC is one of:
  commands     what each command takes
  sql          the supported statements and expressions
  types        the column types
  errors       every error code, its exit code and its action
  recovery     what a commit survives, and what to do after a failed commit or init
  history      old snapshots, corrections, and what upgrades a database to format 1.1
  maintenance  retention, compaction, backups and repair
  json         the output lines
  limits       the fixed limits";

const COMMANDS: &str =
    "boundsdb init PATH                  create a database in an absent or empty directory
boundsdb sql PATH [-c SQL]          run statements from -c or standard input
boundsdb compare PATH --table T --baseline EXPR --candidate EXPR [--where EXPR] [--snapshot N]
                                    total two rules over the rows that --where picks
boundsdb catalog PATH               list the tables
boundsdb doctor PATH [--transaction ID]
                                    check a database, and look a transaction up
boundsdb snapshots PATH [--limit N] [--offset N]
                                    list the retained revisions, newest first
boundsdb checkpoint PATH            write a checkpoint, so that opening replays less
boundsdb retention set PATH [--revisions N] [--age-seconds N]
                                    state which revisions are kept
boundsdb retention clear PATH       keep every revision
boundsdb retention preview PATH     list what a compaction would remove
boundsdb compact PATH [--preview ID]
                                    merge files, and remove the previewed revisions
boundsdb pins PATH [--open REVISION [--seconds N] | --cancel ID]
                                    list, open or cancel pins of revisions
boundsdb backup PATH DEST           copy the database to an absent or empty directory
boundsdb check PATH                 read every stored byte
boundsdb repair PATH --from COPY --to NEW
                                    rebuild a damaged database from a backup
boundsdb help [TOPIC]
boundsdb --version
`--table` takes the stored name, exact in case, as `boundsdb catalog` prints it.

An example, which makes the database `shop` in the current directory:
  boundsdb init shop
  boundsdb sql shop -c \"CREATE TABLE usage (class TEXT PRIMARY KEY, units BIGINT NOT NULL)\"
  boundsdb sql shop -c \"BEGIN; INSERT INTO usage (class, units) VALUES ('L', 1); ROLLBACK\"
  boundsdb sql shop -c \"BEGIN; INSERT INTO usage (class, units) VALUES ('L', 220), ('M', 600), ('H', 180); COMMIT\"
  boundsdb sql shop -c \"SELECT class, units FROM usage ORDER BY class\"
  boundsdb sql shop -c \"SELECT SUM(2 * units) AS baseline, SUM(CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units) AS candidate FROM usage\"
  boundsdb compare shop --table usage --baseline \"2 * units\" --candidate \"CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units\"";

const SQL: &str = "Statements end with `;`, which the last one may leave out. A write outside BEGIN
commits on success.
CREATE TABLE name (column type [[NOT] NULL] [DEFAULT constant] [PRIMARY KEY] [UNIQUE]
  [CHECK (rule)], ...,
  PRIMARY KEY (columns), UNIQUE (columns), CHECK (rule))
ALTER TABLE name RENAME TO name
ALTER TABLE name RENAME COLUMN column TO name
ALTER TABLE name DROP COLUMN column     (not a column of a key or CHECK, nor the last one)
DROP TABLE name
SHOW TABLES
DESCRIBE name
INSERT INTO name [(columns)] VALUES (values), ...
BEGIN [TRANSACTION]
BEGIN TRANSACTION ID '32 hex digits'
COMMIT [TRANSACTION]
ROLLBACK [TRANSACTION]
SELECT [ALL] items FROM name [[AS] alias] [WHERE condition] [GROUP BY expressions]
  [ORDER BY expression [ASC|DESC] [NULLS FIRST|LAST], ...] [LIMIT n] [OFFSET n]
EXPLAIN SELECT ...
UPDATE name SET column = expression, ... [WHERE condition]
DELETE FROM name [WHERE condition]
INSERT INTO name [(columns)] SELECT ...
INSERT INTO name ... ON CONFLICT (columns) DO UPDATE SET column = expression, ...
ALTER TABLE name ADD COLUMN column type [NOT NULL] [DEFAULT constant]
ALTER TABLE name ALTER COLUMN column SET NOT NULL | SET DEFAULT constant | DROP DEFAULT | TYPE type
CREATE [UNIQUE] INDEX name ON name (columns)
DROP INDEX name
CREATE VIEW name AS SELECT ...
DROP VIEW name
BEGIN [TRANSACTION] AS OF SNAPSHOT n
SHOW SNAPSHOTS [LIMIT n] [OFFSET m]
An item is `*` or an expression, with an optional [AS] name.
Expressions: literals, columns, also as table.column, parentheses, + - *, - before a value,
= <> != < <= > >=, AND, OR, NOT, [NOT] IN (values), [NOT] BETWEEN low AND high, IS [NOT] NULL,
CASE, CAST(value AS type), COALESCE, NULLIF, and in a SELECT also COUNT(*), COUNT, SUM, MIN and
MAX.
In table.column, table is the alias of FROM when there is one.
A rule (a CHECK, --baseline, --candidate or --where) is one expression without aggregates.
INSERT converts a number to the type of its column only when nothing is lost; any other value
must have the type of its column.
After a refused statement inside BEGIN, run ROLLBACK and begin again.
In a terminal session, do so also after any refused statement that contains the letters BEGIN, in
upper or lower case.
A name in double quotes is taken as written and may be a reserved word; write \"\" for a quote
inside it.
A statement may hold `--` and `/* */` comments.
`?` is a parameter of the library's Session; the tool has no way to give it a value.
UPDATE and DELETE read the rows as they were when the statement began, and keys are checked for
the whole statement. A column that an INSERT does not name takes its DEFAULT, or NULL.
ON CONFLICT names the columns of a primary key, UNIQUE key or unique index; excluded.column is the
new row.
A transaction that reads AS OF a snapshot takes no write; COMMIT and ROLLBACK both end it.
TYPE takes a wider integer type, or a DECIMAL with more digits of the same scale.
A view reads one table, names its columns and takes no write.
Unquoted names fold to lower case. NULL sorts last unless NULLS FIRST. Anything else is refused.";

const TYPES: &str = "BOOLEAN, SMALLINT, INTEGER, BIGINT, HUGEINT, DECIMAL(p,s) with p up to 38,
TEXT, BYTES, DATE, TIMESTAMP. DECIMAL(p) has scale 0.
Literals are written TRUE, FALSE, 12, -1.50, 'text' with '' for a quote, X'07ff' and NULL, and
dates as CAST('2024-01-31' AS DATE) and CAST('2024-01-31 12:00:00' AS TIMESTAMP).
Integer results are HUGEINT. Decimal results are DECIMAL(38,s). Overflow is an error.";

const RECOVERY: &str = "After an uncertain commit
Every `begin` line names the transaction identity before anything is written.
After COMMIT_UNKNOWN, IO_ERROR or a lost connection, look the identity up:
  boundsdb doctor PATH --transaction ID
If it is not committed, run the same statements again under the same identity. With the database
of `boundsdb help commands` and the identity 00000000000000000000000000000001:
  boundsdb doctor shop --transaction 00000000000000000000000000000001
  boundsdb sql shop -c \"BEGIN TRANSACTION ID '00000000000000000000000000000001'; INSERT INTO usage (class, units) VALUES ('X', 5); COMMIT\"
A committed identity is refused as DUPLICATE_TRANSACTION and adds nothing.
Before you paste a retry into a session, finish any `--` or `/*` comment typed before it: a BEGIN
that a comment swallows does not run, so the statements after it would commit on their own and
could add their rows twice.

What survives
An acknowledged commit survives a process end and a power loss on Linux, on a local file system that
renames files atomically, such as ext4 or XFS, on a disk that keeps what it reported as synced.
BoundsDB assumes of the disk that a power loss during a write leaves the other bytes of that sector
intact, and of the file system that after it failed to save its metadata it saves nothing more until
it is mounted again.

Copies and backups
A database that was just copied, restored or moved is saved where it stands by the first command
that opens it without an error (`sql`, `compare`, `catalog`, `doctor`), also in a container; from
then on it survives a power loss.
That first command on a copy, also in each new container from an image, writes every file again and
waits until the file system has saved what all programs wrote to it; `init` waits for that too.
The first command after a move, after a failed checkpoint, or after a kill or a power loss that
follows a checkpoint, can also wait until the file system has saved what all programs wrote to it.
Keep the original, or a backup, until a command has opened the copy without an error: when saving
failed, the copy can be damaged, and then it has to be made again.
A copy of a whole disk, partition or image file is not recognised as a copy: whoever makes it has
to see that it is saved, for example with `sync` on the machine that holds the image.
The note `settled` in the database directory records what was saved there; it counts only where it
was written.
After a kill, Ctrl-C or a power loss the next command copies the whole log once, and also each
checkpoint that was written after the database was last saved here.
After a failure that stopped writes, the next command can copy the whole log.
Where times are kept in whole seconds, nearly every command does.
Copy the directory only while nothing has the database open.
When the directory is moved, replaced or removed while it is open, writes are refused with IO_ERROR,
except on Windows and while `mv` still copies the directory to another file system: move it only
while nothing has it open.
A commit during that `mv`, or closing or dropping the `Database` during it, can leave the moved
database incomplete or CORRUPT, and `mv` has then removed the original: look up there the identity of each
commit made since that `mv` began, and restore a backup if it does not open.
A restored copy lacks what was committed after it was made: look up there the identity of each of
those commits and run again what is missing.
A hard-link copy, as `cp -al` makes, shares its files with the database until a command has opened
one of the two without an error: until then it is no backup.
`LOCK` stays shared for good, so only one of the two can ever be open at a time; a copy with `cp -a`
has its own.
After a hard-link copy was made or removed, the next command on either of the two, the original
included, writes the files again and can wait until the file system has saved what all programs
wrote to it.
Make a hard-link copy only while nothing has the database open. A long-running holder of one blocks
the other for as long as it runs.

A full disk
To save a file, a command writes a second copy of it, so it needs that much free space, also below a
file-size limit, until the copy replaces the old file.
A database that was saved here and whose last command ended by itself opens on a disk without any
free block, also after its own load filled it, on ext4 or XFS with their defaults.
That holds only when no hard link to its files was made or removed since.
A database that shares its blocks with a copy, as `cp` makes them by default on XFS and btrfs, needs
free blocks for every write, so it can refuse to open on a full disk until space is freed;
`cp --reflink=never` avoids that.
A hard-link copy, or one that shares its blocks, can need room for all its files.
After a kill, a power loss, a failed sync, or a command that already ran on the full disk without
room to save the files again, it needs a few free blocks; beside a damaged record it can need the
size of the log.
A database whose `LOCK` was changed since it was saved, for example by `chown`, or because a
hard-link copy was made or removed, counts as not saved here: it needs room for its largest file.
Each such refusal is IO_ERROR and names the bytes that are needed: free space or raise the limit and
run the command again.
On a disk that is too full to save a file again, every command that has to save it fills the
remaining free space for a moment and frees it again, so other programs can fail to write then;
free space before you run it again.
When a commit fails on a full disk, free space, end a terminal session, then look the identity up
with `boundsdb doctor PATH --transaction ID`, which also opens the database; run the statements
again, under that identity, only when it is not committed.

When saving fails
When a command cannot save the database as it opens it, it ends with IO_ERROR and runs nothing.
Do what the message says, then run the same command again: it saves the files once more. A file
system that failed to save its metadata has to be mounted again first, or the command fails again.
If `init` failed, run it again with a PATH that does not exist yet. For a first `init` too, give a
PATH that does not exist yet where you can.

Not covered
Network file systems; FAT, exFAT, ext2 and ext4 without a journal; an overlay mounted
`volatile`; on FUSE and eCryptfs, the directories above the one that holds the database directory,
and the entry of the database directory itself when its parent refuses the sync or cannot be read;
file systems in memory; mounts without write barriers; shared folders of virtual machines; a disk
that does not keep what it reported as synced; another program that changes the files of a database
while it is open; on a full disk, files that were restored one by one over a database without its
`LOCK`; a directory that is moved, replaced or removed in the instant of a check of an open
database, or between it and the call before or after it; a symbolic link in PATH that was just made
or changed; macOS and Windows.
After a power loss, a directory that was renamed just before can be back under its old name, with
the whole database in it.
A frontier record damaged on the disk, a commit whose log sync failed, and a power loss before the
next command has opened the database can together leave it CORRUPT.
On a file system that keeps times in whole seconds, a clock that is set back can hide a change, not
only one by another program.

The directory
The database directory belongs to the database: put no files of your own in it, because opening
removes or overwrites `tmp-boot`, `tmp-notices`, `tmp-frontier`, `tmp-checkpoint`, `tmp-log`,
`tmp-data`, `tmp-backup`, `settled` and `settled-files`, and removes each file named `checkpoint-`
and 16 hex digits, and each unnamed `data-` and `log-` file, that it does not use.
When a file is replaced, its owner, group and mode are kept as far as the user of the command may
set them; access control lists are not kept. A file that had one loses it, and its group then gets
the rights of the mask of the list, so check the mode of the group after the first open; a default
list of the directory applies to replaced files. To give other users access, use the mode and the
group, or the permissions of the directory.
When PATH, or a directory above it, is a symbolic link, the commands work where the link leads.";

const HISTORY: &str = "Every commit publishes a revision, and each revision stays readable. A correction is a new commit,
so the earlier result can still be computed. This makes the database `shop` in the current
directory, tries a correction and rolls it back, then moves one unit from class M to class H:
  boundsdb init shop
  boundsdb sql shop -c \"CREATE TABLE usage (class TEXT PRIMARY KEY, units BIGINT NOT NULL)\"
  boundsdb sql shop -c \"INSERT INTO usage (class, units) VALUES ('L', 220), ('M', 600), ('H', 180)\"
  boundsdb sql shop -c \"BEGIN; UPDATE usage SET units = 181 WHERE class = 'H'; SELECT units FROM usage WHERE class = 'H'; ROLLBACK\"
  boundsdb sql shop -c \"BEGIN; UPDATE usage SET units = units - 1 WHERE class = 'M'; UPDATE usage SET units = units + 1 WHERE class = 'H'; COMMIT\"
  boundsdb compare shop --table usage --baseline \"2 * units\" --candidate \"CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units\"
  boundsdb compare shop --table usage --baseline \"2 * units\" --candidate \"CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units\" --snapshot 2
  boundsdb snapshots shop
  boundsdb sql shop -c \"BEGIN AS OF SNAPSHOT 2; SELECT class, units FROM usage ORDER BY class; COMMIT\"
The first compare reads the newest revision, the second the revision before the correction.

The format upgrade
A database that `init` made, or that the first release wrote, has format 1.0. The first of these
that writes turns it into format 1.1, which builds of the first release refuse: `sql` with a
commit, or with a write to a database whose held charge or log starts the automatic checkpoint,
also when that write is refused or rolled back; `checkpoint`; `retention set`, `retention clear`
and `retention preview`; `compact`; `pins --open`; and `backup`, which also writes a 1.1 copy.
`pins --cancel` upgrades nothing, because a 1.0 database holds no pin. `repair` changes no input
and writes NEW in format 1.1. Every other command keeps format 1.0, also `sql` that only reads.
The command that upgraded a database says so with a FORMAT_UPGRADED notice.

A 1.0 copy
There is no way back to 1.0 and no command makes a 1.0 copy. To keep one, copy the directory with a
file tool while no process has the database open, before the first of the commands above:
  cp -a PATH COPY";

const MAINTENANCE: &str = "Retention and compaction
`retention set` states the whole policy, so a limit that is left out is dropped and the next preview
can remove more. `compact` without a preview removes no revision and finishes an interrupted run.

Backups
Only the newest backup is sure to roll forward, so keep it until the next one has passed `check`.
Use only `check` on a backup, or work on a file copy of it, because any write makes it unfit for a
repair. Replace a backup that fails `check` by a new backup of the source, keep the old one until
the new one has passed `check`, and do not repair it.

Repair
A recorded backup never reaches an uncertain last revision. After a repair use NEW alone: point
every client at it and never write to PATH again.

Damage
Every page is checked when it is read, and `check` reads every stored byte. Damage that appears
after that in the same process is found when the page is read again or by the next command. A
change of every local file at once, such as a rollback of the whole directory, is not detected.";

const JSON: &str = "Standard output carries one JSON object per line. Its fields, in order:
boundsdb.init/1: schema, database, format, revision
boundsdb.sql/1: schema, statement, kind, and by its kind
  begin: transaction, revision, implicit
  rows: revision, uncommitted, columns, rows
    columns: name, type
  write: rows
  commit: transaction, revision, rows
  rollback: revision
boundsdb.compare/1: schema, table, revision, type, baseline, candidate, difference
boundsdb.catalog/1: schema, revision, catalog_version, tables
  tables: id, name, rows, columns, keys, checks
    columns: id, name, type, nullable
    keys: id, kind (primary or unique), columns
    checks: id, sql
  Only when they have a value: default after nullable, indexes (name, unique, columns) after
  checks, and views (name, table, columns, sql) after tables.
boundsdb.snapshots/1, one line per revision: schema, revision, committed_at (null for a commit of
  format 1.0), transaction, kind (transaction or maintenance), pinned
boundsdb.checkpoint/1: schema, revision, generation, files, log_segments
boundsdb.retention/1: schema, revision, revisions, age_seconds, and for a preview: preview, ranges,
  bytes
boundsdb.compact/1: schema, revision, removed, skipped, files_written, files_removed,
  bytes_reclaimed, log_bytes, blocked (kind, pin, revision, bytes)
boundsdb.pins/1: schema, pins (id, kind, revision, expires_at)
boundsdb.backup/1 and boundsdb.repair/1: schema, database, revision, files, bytes
boundsdb.check/1: schema, status (ok), format, revision, checkpoint_revision, generation, files,
  bytes, log_bytes, repairable (backup_revision, log_from, to) or null, retention, blocked,
  derived_invalid
boundsdb.doctor/1: schema, status (ok), database, format, revision, checkpoint_revision, log_bytes, tables, notices, transaction (only with --transaction)
  notices: kind, slot, revision, offset, length
  transaction: id, status (committed or not_committed), revision (only when committed)
Standard error carries
boundsdb.error/1: schema, code, message, action, statement, span, row, details, transaction, revision
  span: start, end, line, column
boundsdb.notice/1: schema, message, action, kind, slot, revision, offset, length
An error has the fields after action only when they are known, and details holds strings under
names such as table, columns, constraint and limit. A notice of kind TAIL_DISCARDED,
FRONTIER_RECORD_DAMAGED or NOTICES_DAMAGED is what an open found; one of kind CHECKPOINT_FAILED
has no field after kind. FORMAT_UPGRADED follows the statement that upgraded the database;
NO_BACKUP, MANY_FILES, KEEP_BACKUP, REMOVAL_IS_PERMANENT and STORE_REPLACED come from `check`,
`backup`, `retention preview` and `repair`.
Exact numbers, identities and counts are strings; only statement is a number. A DECIMAL has as
many digits after the point as its scale. BYTES is lowercase hexadecimal, two digits a byte, DATE
is YYYY-MM-DD and TIMESTAMP is YYYY-MM-DD HH:MM:SS.ffffff. NULL is null, and BOOLEAN,
uncommitted, implicit and nullable are true or false. In a string, `\"`, `\\` and each character
that acts on a terminal, a control character or a mark of the writing direction, are escaped, as
in \\n and \\u202e.";

fn errors() -> String {
    let lines = ErrorCode::ALL.iter().map(|&code| {
        let mut action = Error::new(code, "").action().to_owned();
        if code == ErrorCode::LimitExceeded {
            action.push_str(" An error about certain limits prints its own next step.");
        }
        format!("{} (exit {}): {action}", code.as_str(), code.exit())
    });
    let others = [
        "exit 0: success, also the end of a terminal session in which statements were refused.",
        "exit 130 (interrupted): look the identity up as in `boundsdb help recovery`.",
    ];
    let lines = lines.chain(others.map(String::from));
    lines.collect::<Vec<_>>().join("\n")
}

fn limits_text() -> String {
    macro_rules! table {
        ($($name:ident),*) => {{
            let mut text = String::new();
            $(let _ = writeln!(text, "{} = {}", stringify!($name), limits::$name);)*
            text.push_str(CHARGE);
            text.push_str(PAGING);
            text
        }};
    }
    table!(
        MAX_STATEMENT_BYTES,
        MAX_TOKENS,
        MAX_EXPR_DEPTH,
        MAX_EXPR_NODES,
        MAX_IDENTIFIER_BYTES,
        MAX_PARAMETERS,
        MAX_TABLES,
        MAX_COLUMNS,
        MAX_SELECT_ITEMS,
        MAX_KEYS,
        MAX_CHECKS,
        MAX_KEY_COLUMNS,
        MAX_VALUE_BYTES,
        MAX_ROW_BYTES,
        MAX_TRANSACTION_BYTES,
        MAX_OPS,
        MAX_LOG_SINCE_CHECKPOINT,
        MAX_STORE_BYTES,
        MAX_RESULT_BYTES,
        MAX_COMMITS,
        CHECKPOINT_AFTER_BYTES,
        CHECKPOINT_AFTER_CHARGE,
        MAX_HELD_BYTES,
        MAX_WORK_BYTES,
        MAX_CATALOG_BYTES,
        MAX_CATALOG_CHANGES,
        MAX_FILES,
        MAX_INDEXES,
        MAX_VIEWS,
        MAX_PINS,
        PIN_SECONDS,
        MAX_PIN_SECONDS,
        MAX_DEPENDENCIES,
        MAX_GRANT_BYTES,
        MAX_GRANTS,
        MAX_FRAME_BYTES,
        MAX_SOURCES,
        MAX_SOURCE_BYTES,
        MAX_OPEN_FILES,
        FILES_NOTICE
    )
}

pub fn run(topic: Option<&OsString>) -> Result<(), Error> {
    let Some(topic) = topic else {
        return crate::emit(INDEX);
    };
    match topic.to_str() {
        Some("commands") => crate::emit(COMMANDS),
        Some("sql") => crate::emit(SQL),
        Some("types") => crate::emit(TYPES),
        Some("errors") => crate::emit(errors()),
        Some("recovery") => crate::emit(RECOVERY),
        Some("history") => crate::emit(HISTORY),
        Some("maintenance") => crate::emit(MAINTENANCE),
        Some("json") => crate::emit(JSON),
        Some("limits") => crate::emit(limits_text()),
        _ => Err(Error::new(
            ErrorCode::InvalidArgument,
            format!(
                "`{}` was not understood; run `boundsdb help` for the list",
                topic.display()
            ),
        )),
    }
}
