//! A file system in memory for crash tests.
//!
//! It keeps the identity of a file apart from its name, its data apart from
//! its length, and through a power loss only what was synced:
//! - a write that was not synced is lost, kept, or kept in part, and so is a
//!   new length, each apart from the other;
//! - any of the directory entries that were made, renamed or removed is lost or
//!   kept until its directory is synced, and a rename is applied whole;
//! - a failed sync may save a part, and loses the rest for good, although reads
//!   still return it until the page is dropped: a later sync that succeeds does
//!   not save it, also not after the same bytes were written again, unless the
//!   range was cut first or the file is new; the length is saved only if it
//!   changed again;
//! - a disk with no free space stays full until something is removed or cut;
//! - a failed sync of a database directory loses its entries for good, except
//!   that of `LOCK`. A failed save of the file system, or sync of any other
//!   directory, stops the file system until the next mount: every create, rename
//!   and sync fails, and `syncfs` saves nothing;
//! - each file has an inode, different on every new disk, and a change time.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs::TryLockError;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use boundsdb_types::sha256;

use crate::{Identity, OwnerMode, Vfs, VfsFile};

/// What happens at the operation a fault is armed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Fault {
    /// The process dies before it.
    Stop,
    /// The process dies after half of a write.
    Torn,
    /// It fails and the process goes on: a write is short, and a sync loses
    /// what it covered.
    Fail,
    /// `Fail`, but a sync saved this much. A sync of a directory keeps all of
    /// its entries, the first or second half of them, or none.
    Partial(Kept),
    /// From this operation on the disk has no free space: writes fail, while
    /// `create`, `rename` and `mkdir` stay allowed.
    Full,
    /// A write stores wrong bytes and reports success.
    Garble,
    /// From this operation on the file system takes no metadata, as after a
    /// failed write of it, and `syncfs` still reports success.
    Halt,
    /// Before this operation the pages that a failed sync lost are dropped, so
    /// reads return what the disk holds.
    Evict,
    /// This operation finds no space and puts nothing on the disk, as on blocks
    /// that a copy shares.
    NoSpace,
}

pub const FAULTS: [Fault; 3] = [Fault::Stop, Fault::Torn, Fault::Fail];

/// What is saved of the writes that were not synced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kept {
    Nothing,
    Everything,
    /// The first half of each write, as a torn sector does.
    FirstHalves,
    /// The second half of each write, over what was there before.
    SecondHalves,
    /// The data, but not a new length of the file.
    DataOnly,
    /// The new length, but not the data.
    SizeOnly,
}

/// Which unsynced directory entries survive a power loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entries {
    Lost,
    Kept,
    /// The `i`th one is kept when bit `i % 64` is set.
    Some(u64),
}

/// One outcome of a power loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Loss {
    pub writes: Kept,
    pub names: Entries,
}

impl Loss {
    /// Only what was synced survives.
    pub const TOTAL: Loss = Loss {
        writes: Kept::Nothing,
        names: Entries::Lost,
    };

    /// The eight outcomes in which the entries survive all or none.
    pub fn all() -> impl Iterator<Item = Loss> {
        use Kept::*;
        [Nothing, Everything, FirstHalves, SecondHalves]
            .into_iter()
            .flat_map(|writes| [Entries::Lost, Entries::Kept].map(|names| Loss { writes, names }))
    }

    /// The further outcomes: data and length apart, and, for a disk with
    /// `entries` unsynced entries, every proper subset of up to six of them and
    /// sixteen seeded ones of more.
    pub fn further(entries: usize) -> impl Iterator<Item = Loss> {
        use Kept::*;
        let apart = [DataOnly, SizeOnly]
            .into_iter()
            .flat_map(|writes| [Entries::Lost, Entries::Kept].map(|names| Loss { writes, names }));
        let subsets = match entries {
            0 | 1 => Vec::new(),
            2..=6 => (1..(1u64 << entries) - 1).collect(),
            _ => {
                // xorshift, so that a failure repeats.
                let mut seed = 0x9e37_79b9_7f4a_7c15_u64 ^ entries as u64;
                let next = || {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed
                };
                std::iter::repeat_with(next).take(16).collect()
            }
        };
        apart.chain(subsets.into_iter().flat_map(|mask| {
            [Nothing, Everything].map(|writes| Loss {
                writes,
                names: Entries::Some(mask),
            })
        }))
    }
}

#[derive(Clone, Default, PartialEq, Eq, Hash)]
struct Node {
    directory: bool,
    /// What a read returns.
    live: Vec<u8>,
    /// The data on the disk, which may be shorter or longer than `size`.
    blocks: Vec<u8>,
    /// The length on the disk.
    size: usize,
    /// Writes since the last sync; `None` cuts at the offset.
    unsynced: Vec<(usize, Option<Vec<u8>>)>,
    /// Whether one of them changed the length.
    resized: bool,
    /// Ranges that a failed sync lost: no later write there reaches the disk
    /// until they are cut.
    lost: Vec<(usize, usize)>,
    inode: u64,
    /// The change time, and the one that the disk holds.
    changed: u64,
    saved_changed: u64,
    /// Copied into the upper layer of an overlay.
    copied: bool,
}

impl Node {
    /// A sync that saves `kept` and, when that is not all, loses the rest for
    /// good.
    fn sync(&mut self, kept: Kept) {
        let writes = self.unsynced.iter();
        let lost: Vec<_> = writes
            .filter_map(|(at, data)| Some((*at, at + data.as_ref()?.len())))
            .collect();
        self.settle(kept);
        match kept {
            Kept::Everything => self.saved_changed = self.changed,
            _ => self.lost.extend(lost),
        }
    }

    /// Ends the wait of the unsynced writes, of which `kept` reaches the disk.
    fn settle(&mut self, kept: Kept) {
        use Kept::*;
        let mut extent = self.size;
        for (offset, data) in std::mem::take(&mut self.unsynced) {
            let Some(data) = data else {
                // A cut is a change of the length alone.
                if matches!(kept, Everything | FirstHalves | SizeOnly) {
                    self.blocks.resize(offset, 0);
                    extent = offset;
                }
                self.lost.retain_mut(|(from, to)| {
                    *to = offset.min(*to);
                    from < to
                });
                continue;
            };
            let (from, to) = match kept {
                Nothing | SizeOnly => continue,
                Everything | DataOnly => (0, data.len()),
                FirstHalves => (0, data.len() / 2),
                SecondHalves => (data.len() / 2, data.len()),
            };
            let before = self.blocks.clone();
            change(&mut self.blocks, offset + from, Some(&data[from..to]));
            for &(start, end) in &self.lost {
                let (start, end) = (start.max(offset + from), end.min(offset + to));
                for (at, byte) in self.blocks.iter_mut().enumerate().take(end).skip(start) {
                    *byte = before.get(at).copied().unwrap_or(0);
                }
            }
            extent = extent.max(offset + to);
        }
        if std::mem::take(&mut self.resized) {
            match kept {
                Everything | SizeOnly => self.size = self.live.len(),
                FirstHalves | SecondHalves => self.size = extent,
                Nothing | DataOnly => {}
            }
        }
    }
}

type Names = BTreeMap<PathBuf, usize>;

/// The whole content of a disk. Two equal ones behave the same.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Image {
    nodes: Vec<Node>,
    names: Names,
    saved: Names,
    /// Each entry is applied whole, as a rename is.
    unsynced: Vec<Vec<(PathBuf, Option<usize>)>>,
    /// The bytes that the files may hold together; `None` without a limit.
    capacity: Option<u64>,
    clock: u64,
    /// The newest inode number given out.
    inodes: u64,
    /// The change time moves only with `tick`, as before Linux 6.13.
    coarse: bool,
    overlay: bool,
    stopped: bool,
    /// The next `syncfs` reports the old failure of another program's file.
    old_error: bool,
    /// What a full disk says, when not `StorageFull`.
    refusal: Option<ErrorKind>,
    /// Directories that cannot be read.
    denied: BTreeSet<PathBuf>,
}

/// Every new disk has its own inode numbers and times.
static DISKS: AtomicU64 = AtomicU64::new(1);

fn change(bytes: &mut Vec<u8>, offset: usize, data: Option<&[u8]>) {
    let Some(data) = data else {
        return bytes.resize(offset, 0);
    };
    bytes.resize(bytes.len().max(offset + data.len()), 0);
    bytes[offset..offset + data.len()].copy_from_slice(data);
}

fn apply(names: &mut Names, entries: &[(PathBuf, Option<usize>)]) {
    for (name, node) in entries {
        match node {
            Some(node) => names.insert(name.clone(), *node),
            None => names.remove(name),
        };
    }
}

impl Image {
    fn find(&self, path: &Path) -> io::Result<usize> {
        let found = self.names.get(path).copied();
        found.ok_or_else(|| ErrorKind::NotFound.into())
    }

    fn is_directory(&self, path: &Path) -> bool {
        path.parent().is_none() || self.find(path).is_ok_and(|node| self.nodes[node].directory)
    }

    fn touch(&mut self, node: usize) {
        if !self.coarse {
            self.clock += 1;
        }
        self.nodes[node].changed = self.clock;
    }

    fn enter(&mut self, entries: Vec<(PathBuf, Option<usize>)>) {
        apply(&mut self.names, &entries);
        let parent = entries[0].0.parent().and_then(|dir| self.find(dir).ok());
        if let Some(parent) = parent {
            self.touch(parent);
        }
        self.unsynced.push(entries);
    }

    fn add(&mut self, path: &Path, directory: bool) -> io::Result<usize> {
        if self.names.contains_key(path) {
            return Err(ErrorKind::AlreadyExists.into());
        }
        if !path
            .parent()
            .is_some_and(|parent| self.is_directory(parent))
        {
            return Err(ErrorKind::NotFound.into());
        }
        self.inodes += 1;
        self.nodes.push(Node {
            directory,
            inode: self.inodes,
            // Made in the upper layer of an overlay.
            copied: true,
            ..Node::default()
        });
        let node = self.nodes.len() - 1;
        self.touch(node);
        // Its first metadata is saved with whatever saves its entry.
        self.nodes[node].saved_changed = self.nodes[node].changed;
        self.enter(vec![(path.to_owned(), Some(node))]);
        Ok(node)
    }

    /// Whether a second name leads to the file.
    fn linked(&self, node: usize) -> bool {
        self.names.values().filter(|&&found| found == node).count() > 1
    }

    /// The bytes of the files that have a name.
    fn used(&self) -> u64 {
        let mut nodes: Vec<usize> = self.names.values().copied().collect();
        nodes.sort_unstable();
        nodes.dedup();
        let lengths = nodes.iter().map(|&node| self.nodes[node].live.len() as u64);
        lengths.sum()
    }

    /// Writes or cuts. A full disk takes what fits and refuses the rest.
    fn write(&mut self, node: usize, offset: usize, data: Option<&[u8]>) -> io::Result<()> {
        let length = self.nodes[node].live.len();
        let mut fits = data.map_or(0, <[u8]>::len);
        if let Some(capacity) = self.capacity
            && data.is_some()
        {
            let free = capacity.saturating_sub(self.used()) as usize;
            fits = fits.min((length + free).saturating_sub(offset));
        }
        let full = data.is_some_and(|data| fits < data.len());
        let data = data.map(|data| &data[..fits]);
        if data.is_none_or(|data| !data.is_empty()) {
            self.touch(node);
            let node = &mut self.nodes[node];
            change(&mut node.live, offset, data);
            node.resized |= node.live.len() != length;
            node.unsynced.push((offset, data.map(<[u8]>::to_vec)));
        }
        match full {
            true => Err(self.refusal.unwrap_or(ErrorKind::StorageFull).into()),
            false => Ok(()),
        }
    }

    /// Syncs the entries of `dir`, of which `kept` reaches the disk.
    fn sync_dir(&mut self, dir: &Path, kept: Kept) {
        let (here, other): (Vec<_>, Vec<_>) = std::mem::take(&mut self.unsynced)
            .into_iter()
            .partition(|entries| entries[0].0.parent() == Some(dir));
        self.unsynced = other;
        let half = here.len() / 2;
        let saved = match kept {
            Kept::Everything => &here[..],
            Kept::FirstHalves => &here[..half],
            Kept::SecondHalves => &here[half..],
            Kept::Nothing | Kept::DataOnly | Kept::SizeOnly => &[],
        };
        for entries in saved {
            apply(&mut self.saved, entries);
        }
        if kept == Kept::Everything {
            let entered = saved.iter().flatten().filter_map(|(_, node)| *node);
            for node in entered.chain(self.find(dir).ok()) {
                self.nodes[node].saved_changed = self.nodes[node].changed;
            }
            return;
        }
        // Nothing makes `LOCK` anew, so its entry is not lost for good, as no
        // entry of a directory that holds no database is.
        let database = self.names.contains_key(&dir.join("LOCK"));
        for (index, entries) in here.iter().enumerate() {
            let saved = match kept {
                Kept::FirstHalves => index < half,
                Kept::SecondHalves => index >= half,
                _ => false,
            };
            if !saved && (!database || entries[0].0.ends_with("LOCK")) {
                self.unsynced.push(entries.clone());
            }
        }
        self.stopped |= !database;
    }

    /// What `syncfs` saves.
    fn save_all(&mut self, kept: Kept) {
        for node in &mut self.nodes {
            node.sync(kept);
        }
        if kept == Kept::Everything {
            for entries in std::mem::take(&mut self.unsynced) {
                apply(&mut self.saved, &entries);
            }
        }
    }

    /// Drops the pages that a failed sync lost.
    fn evict(&mut self) {
        for node in &mut self.nodes {
            for &(from, to) in &node.lost {
                for at in from..to.min(node.live.len()) {
                    node.live[at] = node.blocks.get(at).copied().unwrap_or(0);
                }
            }
        }
    }

    /// The first open for writing in an overlay copies the file up: its change
    /// time and that of its directory move, and the directories above are made
    /// in the upper layer, without a sync.
    fn copy_up(&mut self, path: &Path, node: usize) {
        if !self.overlay || std::mem::replace(&mut self.nodes[node].copied, true) {
            return;
        }
        self.touch(node);
        for (above, dir) in path.ancestors().skip(1).enumerate() {
            let Ok(node) = self.find(dir) else { continue };
            if above == 0 {
                self.touch(node);
            }
            let first = !std::mem::replace(&mut self.nodes[node].copied, true);
            if first && self.saved.remove(dir).is_some() {
                self.unsynced.push(vec![(dir.to_owned(), Some(node))]);
            }
        }
    }

    fn power_loss(&mut self, loss: Loss) {
        let mut names = std::mem::take(&mut self.saved);
        for (index, entries) in std::mem::take(&mut self.unsynced).iter().enumerate() {
            let kept = match loss.names {
                Entries::Lost => false,
                Entries::Kept => true,
                Entries::Some(mask) => mask >> (index % 64) & 1 == 1,
            };
            if kept {
                apply(&mut names, entries);
                // The journal saves the change times with the entry.
                let (name, node) = &entries[entries.len() - 1];
                let parent = name.parent().and_then(|dir| self.find(dir).ok());
                for node in parent.into_iter().chain(*node) {
                    self.nodes[node].saved_changed = self.nodes[node].changed;
                }
            }
        }
        // What was in a directory that is gone goes with it. Parents sort first.
        self.names.clear();
        for (name, node) in names {
            if name
                .parent()
                .is_some_and(|parent| self.is_directory(parent))
            {
                self.names.insert(name, node);
            }
        }
        self.saved = self.names.clone();
        for node in &mut self.nodes {
            // A change of metadata alone is lost with the unsynced writes.
            if node.directory || !matches!(loss.writes, Kept::Everything | Kept::SizeOnly) {
                node.changed = node.saved_changed;
            }
            node.saved_changed = node.changed;
            node.settle(loss.writes);
            node.lost.clear();
            node.blocks.resize(node.size, 0);
            node.live = node.blocks.clone();
        }
        self.stopped = false;
    }

    /// Without the files that no name leads to, in an order that only the
    /// content decides.
    fn compact(&self) -> Image {
        let mut kept = Image {
            capacity: self.capacity,
            clock: self.clock,
            inodes: self.inodes,
            coarse: self.coarse,
            overlay: self.overlay,
            stopped: self.stopped,
            old_error: self.old_error,
            refusal: self.refusal,
            denied: self.denied.clone(),
            ..Image::default()
        };
        let mut moved = BTreeMap::new();
        let mut keep = |node: usize, nodes: &mut Vec<Node>| {
            *moved.entry(node).or_insert_with(|| {
                nodes.push(self.nodes[node].clone());
                nodes.len() - 1
            })
        };
        for (name, &node) in &self.names {
            let node = keep(node, &mut kept.nodes);
            kept.names.insert(name.clone(), node);
        }
        for (name, &node) in &self.saved {
            let node = keep(node, &mut kept.nodes);
            kept.saved.insert(name.clone(), node);
        }
        for entries in &self.unsynced {
            let entries = entries.iter().map(|(name, node)| {
                let node = node.map(|node| keep(node, &mut kept.nodes));
                (name.clone(), node)
            });
            kept.unsynced.push(entries.collect());
        }
        kept
    }
}

/// One file operation that a process ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub op: &'static str,
    /// The file or directory name, without its path.
    pub name: String,
    pub offset: u64,
}

/// What the armed faults did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Report {
    pub fired: bool,
    /// Whether the failed operation was a write, a cut or a sync of a file.
    pub wrote: bool,
    /// The last operation that a fault hit.
    pub op: &'static str,
    /// Whether an armed fault was still waiting.
    pub pending: bool,
}

#[derive(Default)]
struct State {
    disk: Image,
    /// For each fault, the operations that still run before it.
    armed: VecDeque<(usize, Fault)>,
    dead: bool,
    report: Report,
    steps: Vec<Step>,
    /// Every `syncfs` of this process fails and saves nothing.
    unsaved: bool,
    /// The questions that are answered before one fails.
    question: Option<usize>,
    /// What `now` answers, from 1970-01-01.
    now: Option<Duration>,
}

impl State {
    /// The question of [`VfsFile::is_at`]. It changes nothing, so it is no
    /// boundary of a stop or a fault, but [`Sim::fail_question`] can fail it.
    fn ask(&mut self, name: &Path) -> io::Result<()> {
        if self.dead {
            return Err(injected());
        }
        self.record("is_at", name, 0);
        match self.question {
            Some(0) => {
                self.question = None;
                (self.report.fired, self.report.op) = (true, "is_at");
                Err(injected())
            }
            left => {
                self.question = left.map(|left| left - 1);
                Ok(())
            }
        }
    }

    fn record(&mut self, op: &'static str, name: &Path, offset: u64) {
        let name = name.file_name().unwrap_or_default();
        let name = name.to_string_lossy().into_owned();
        self.steps.push(Step { op, name, offset });
    }

    /// What the operation that `hit` failed returns.
    fn failure(&self, hit: Option<Fault>) -> io::Error {
        match hit {
            Some(Fault::NoSpace) => self.disk.refusal.unwrap_or(ErrorKind::StorageFull).into(),
            _ => injected(),
        }
    }

    /// Counts one operation and returns the fault that hits it.
    fn hit(&mut self, op: &'static str, name: &Path, offset: u64, writes: bool) -> Option<Fault> {
        if self.dead {
            return Some(Fault::Stop);
        }
        self.record(op, name, offset);
        let metadata = matches!(
            op,
            "create" | "mkdir" | "rename" | "sync" | "sync_dir" | "save_all"
        );
        let halted = (self.disk.stopped && metadata).then_some(Fault::Halt);
        let Some((left, fault)) = self.armed.front_mut() else {
            return halted;
        };
        if *left > 0 {
            *left -= 1;
            return halted;
        }
        let fault = *fault;
        self.armed.pop_front();
        self.report.fired = true;
        self.report.wrote = writes;
        self.report.op = op;
        match fault {
            Fault::Full => {
                self.disk.capacity = Some(self.disk.used());
                halted
            }
            Fault::Garble if op != "write" => halted,
            Fault::Halt => {
                self.disk.stopped = true;
                metadata.then_some(Fault::Halt)
            }
            Fault::Evict => {
                self.disk.evict();
                halted
            }
            _ => {
                self.dead = matches!(fault, Fault::Stop | Fault::Torn);
                Some(fault)
            }
        }
    }
}

fn injected() -> io::Error {
    io::Error::other("injected")
}

/// What a sync hit by `fault` saves; `None` when it never ran.
fn saved_by(fault: Option<Fault>) -> Option<Kept> {
    match fault {
        None => Some(Kept::Everything),
        Some(Fault::Stop | Fault::Torn | Fault::Halt) => None,
        Some(Fault::Partial(kept)) => Some(kept),
        Some(_) => Some(Kept::Nothing),
    }
}

/// A disk and the one process that uses it. Clones share both.
#[derive(Clone, Default)]
pub struct Sim(Arc<Mutex<State>>);

impl Sim {
    /// An empty disk with its root directory.
    pub fn new() -> Sim {
        let sim = Sim::default();
        let first = DISKS.fetch_add(1, Relaxed) << 32;
        let disk = &mut sim.state().disk;
        (disk.clock, disk.inodes) = (first, first);
        sim.clone()
    }

    /// Sets what `now` answers from here on; it moves only by this.
    pub fn set_time(&self, since_1970: Duration) {
        self.state().now = Some(since_1970);
    }

    /// From now on the change time moves only when the store waits.
    pub fn coarse(&self) {
        self.state().disk.coarse = true;
    }

    /// Makes the disk an overlay that holds all of it in its lower layer.
    pub fn overlay(&self) {
        let disk = &mut self.state().disk;
        disk.overlay = true;
        disk.nodes.iter_mut().for_each(|node| node.copied = false);
    }

    /// Makes a directory one that cannot be read.
    pub fn deny(&self, dir: &Path) {
        self.state().disk.denied.insert(dir.to_owned());
    }

    /// The next `syncfs` saves everything and reports the failure of another
    /// program's file.
    pub fn report_old_error(&self) {
        self.state().disk.old_error = true;
    }

    /// Whether the file system takes no metadata until it is mounted again.
    pub fn is_stopped(&self) -> bool {
        self.state().disk.stopped
    }

    /// The disk, mounted again when it takes no metadata any more. A mount
    /// keeps everything that was written.
    pub fn mounted(self) -> Sim {
        let clean = Loss {
            writes: Kept::Everything,
            names: Entries::Kept,
        };
        match self.is_stopped() {
            true => self.crash(Some(clean)),
            false => self,
        }
    }

    /// Every `syncfs` of this process fails and saves nothing, while all else works.
    pub fn fail_saves(&self) {
        self.state().unsaved = true;
    }

    /// The error that a full disk gives from now on.
    pub fn refuse_with(&self, kind: ErrorKind) {
        self.state().disk.refusal = Some(kind);
    }

    /// The content for a comparison of states: of inodes and change times only
    /// what the note says of them, because no two runs share the values.
    pub fn state_key(&self) -> Image {
        let mut disk = self.image();
        let notes: Vec<PathBuf> = disk
            .names
            .keys()
            .filter(|name| name.ends_with("settled"))
            .cloned()
            .collect();
        let mut changed = Vec::new();
        for note in notes {
            let dir = note.parent().unwrap_or(Path::new("/"));
            let node = disk.names[&note];
            let matched = |bytes: &[u8]| matches_of(&disk, dir, bytes);
            let from = &disk.nodes[node];
            let unsynced = from.unsynced.iter();
            let unsynced = unsynced.map(|(at, data)| (*at, data.as_deref().map(&matched)));
            let unsynced: Vec<_> = unsynced.collect();
            changed.push((node, matched(&from.live), matched(&from.blocks), unsynced));
        }
        for (node, live, blocks, unsynced) in changed {
            let node = &mut disk.nodes[node];
            (node.live, node.blocks, node.unsynced) = (live, blocks, unsynced);
        }
        for node in &mut disk.nodes {
            let saved = u64::from(node.changed == node.saved_changed);
            (node.inode, node.changed, node.saved_changed) = (0, 0, saved);
        }
        (disk.clock, disk.inodes) = (0, 0);
        disk
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self, op: &'static str, name: &Path) -> io::Result<MutexGuard<'_, State>> {
        let mut state = self.state();
        match state.hit(op, name, 0, false) {
            None => Ok(state),
            hit => Err(state.failure(hit)),
        }
    }

    /// Lets `after` more operations run and hits the next one with `fault`.
    /// A further fault counts from the one armed before it.
    pub fn arm(&self, after: usize, fault: Fault) {
        self.state().armed.push_back((after, fault));
    }

    /// Ends the faults, brings a dead process back and returns what happened.
    /// A full disk stays full.
    pub fn disarm(&self) -> Report {
        let mut state = self.state();
        let pending = !state.armed.is_empty() || state.question.is_some();
        state.armed.clear();
        state.question = None;
        state.dead = false;
        let report = std::mem::take(&mut state.report);
        Report { pending, ..report }
    }

    /// Leaves `free` bytes on the disk, or takes the limit away.
    pub fn set_free(&self, free: Option<u64>) {
        let disk = &mut self.state().disk;
        disk.capacity = free.map(|free| disk.used() + free);
    }

    /// The directory entries that no sync has saved.
    pub fn unsynced_entries(&self) -> usize {
        self.state().disk.unsynced.len()
    }

    pub fn is_dead(&self) -> bool {
        self.state().dead
    }

    /// Lets `after` more questions be answered and fails the next one.
    pub fn fail_question(&self, after: usize) {
        self.state().question = Some(after);
    }

    /// The operations of this process, the failed ones included: those that
    /// [`Sim::arm`] counts.
    pub fn steps(&self) -> Vec<Step> {
        let mut steps = self.calls();
        steps.retain(|step| step.op != "is_at");
        steps
    }

    /// `steps` with the questions of [`VfsFile::is_at`].
    pub fn calls(&self) -> Vec<Step> {
        self.state().steps.clone()
    }

    pub fn image(&self) -> Image {
        self.state().disk.compact()
    }

    /// The disk that the next process finds after this one ends: as it is, or
    /// after a power loss.
    pub fn crash(&self, loss: Option<Loss>) -> Sim {
        let mut disk = self.image();
        if let Some(loss) = loss {
            disk.power_loss(loss);
        }
        Sim(Arc::new(Mutex::new(State {
            disk,
            ..State::default()
        })))
    }

    /// Makes a directory that is durable from the start.
    pub fn add_dir(&self, path: &Path) {
        let disk = &mut self.state().disk;
        disk.add(path, true)
            .expect("a new directory in a directory");
        let entries = disk.unsynced.pop().expect("just entered");
        apply(&mut disk.saved, &entries);
    }

    /// Puts the change time of a file ahead of the clock, as a copy has it that
    /// was made while the clock was ahead.
    pub fn set_ahead(&self, path: &Path) {
        let disk = &mut self.state().disk;
        let node = disk.find(path).expect("a file");
        let ahead = disk.clock + (1 << 20);
        (disk.nodes[node].changed, disk.nodes[node].saved_changed) = (ahead, ahead);
    }

    /// Gives the file at `from` the further name `to`, as `cp -al` does.
    pub fn hard_link(&self, from: &Path, to: &Path) {
        let disk = &mut self.state().disk;
        let node = disk.find(from).expect("a file");
        disk.touch(node);
        disk.enter(vec![(to.to_owned(), Some(node))]);
    }

    /// Removes `path` and all in it, as another program would, without a sync.
    pub fn remove_tree(&self, path: &Path) {
        let disk = &mut self.state().disk;
        let inside: Vec<PathBuf> = disk
            .names
            .keys()
            .filter(|name| name.starts_with(path))
            .cloned()
            .collect();
        for name in inside.into_iter().rev() {
            disk.enter(vec![(name, None)]);
        }
    }

    /// The content of a file as a read returns it.
    pub fn read(&self, path: &Path) -> Option<Vec<u8>> {
        let disk = &self.state().disk;
        let node = &disk.nodes[disk.find(path).ok()?];
        (!node.directory).then(|| node.live.clone())
    }

    /// Damages or plants a file: `bytes` are then its whole content, durably.
    pub fn put(&self, path: &Path, bytes: &[u8]) {
        let disk = &mut self.state().disk;
        let node = match disk.find(path) {
            Ok(node) => node,
            Err(_) => {
                let node = disk.add(path, false).expect("in a directory");
                let entries = disk.unsynced.pop().expect("just entered");
                apply(&mut disk.saved, &entries);
                node
            }
        };
        // As damage of the disk: the inode and the change time stay.
        let node = &mut disk.nodes[node];
        *node = Node {
            live: bytes.to_vec(),
            blocks: bytes.to_vec(),
            size: bytes.len(),
            inode: node.inode,
            changed: node.changed,
            saved_changed: node.changed,
            copied: node.copied,
            ..Node::default()
        };
    }

    /// Every file of a directory with its content.
    pub fn files(&self, dir: &Path) -> BTreeMap<String, Vec<u8>> {
        let disk = &self.state().disk;
        let inside = disk
            .names
            .iter()
            .filter(|(name, _)| name.parent() == Some(dir));
        inside
            .map(|(name, &node)| {
                let name = name.file_name().unwrap_or_default();
                let name = name.to_string_lossy().into_owned();
                (name, disk.nodes[node].live.clone())
            })
            .collect()
    }
}

struct Handle {
    sim: Sim,
    node: usize,
    name: PathBuf,
}

impl Sim {
    fn handle(&self, node: usize, name: &Path) -> Box<dyn VfsFile> {
        Box::new(Handle {
            sim: self.clone(),
            node,
            name: name.to_owned(),
        })
    }
}

impl Vfs for Sim {
    fn now(&self) -> SystemTime {
        // 2026-01-01, so that stores written by tests do not depend on the day.
        let unset = Duration::from_secs(1_767_225_600);
        UNIX_EPOCH + self.state().now.unwrap_or(unset)
    }

    /// Only absolute paths without links exist here.
    fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
        let state = self.run("resolve", path)?;
        if path.parent().is_some() {
            state.disk.find(path)?;
        }
        Ok(path.to_owned())
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        self.run("mkdir", path)?.disk.add(path, true).map(drop)
    }

    fn create(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        let node = self.run("create", path)?.disk.add(path, false)?;
        Ok(self.handle(node, path))
    }

    fn create_private(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        self.create(path)
    }

    fn open(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        let node = {
            let mut state = self.run("open", path)?;
            let node = state.disk.find(path)?;
            if state.disk.nodes[node].directory {
                return Err(ErrorKind::InvalidData.into());
            }
            state.disk.copy_up(path, node);
            node
        };
        Ok(self.handle(node, path))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let disk = &mut self.run("rename", to)?.disk;
        let node = disk.find(from)?;
        disk.touch(node);
        // A link of the replaced file goes, as its change time tells.
        if let Ok(replaced) = disk.find(to)
            && disk.linked(replaced)
        {
            disk.touch(replaced);
        }
        disk.enter(vec![(from.to_owned(), None), (to.to_owned(), Some(node))]);
        Ok(())
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        let disk = &mut self.run("remove", path)?.disk;
        let node = disk.find(path)?;
        if disk.nodes[node].directory {
            return Err(ErrorKind::IsADirectory.into());
        }
        disk.touch(node);
        disk.enter(vec![(path.to_owned(), None)]);
        Ok(())
    }

    fn list(&self, path: &Path) -> io::Result<Vec<OsString>> {
        let state = self.run("list", path)?;
        state.disk.find(path)?;
        if !state.disk.is_directory(path) {
            return Err(ErrorKind::NotADirectory.into());
        }
        let names = state.disk.names.keys();
        let inside = names.filter(|name| name.parent() == Some(path));
        Ok(inside
            .filter_map(|name| name.file_name())
            .map(OsString::from)
            .collect())
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        let mut state = self.state();
        let hit = state.hit("sync_dir", path, 0, false);
        if !state.disk.is_directory(path) {
            return Err(ErrorKind::NotFound.into());
        }
        if state.disk.denied.contains(path) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        if let Some(kept) = saved_by(hit) {
            state.disk.sync_dir(path, kept);
        }
        hit.map_or(Ok(()), |_| Err(state.failure(hit)))
    }

    fn open_dir(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        let node = {
            let state = self.run("open_dir", path)?;
            let node = state.disk.find(path)?;
            if !state.disk.nodes[node].directory {
                return Err(ErrorKind::NotADirectory.into());
            }
            node
        };
        Ok(self.handle(node, path))
    }

    fn place(&self, dir: &Path) -> io::Result<Identity> {
        let state = self.run("place", dir)?;
        let disk = &state.disk;
        let node = &disk.nodes[disk.find(dir)?];
        Ok(Identity {
            file: digest_of(disk, dir),
            length: None,
            changed: (node.changed as i64, 0),
            linked: false,
        })
    }

    fn tick(&self) {
        self.state().disk.clock += 1;
    }
}

/// The digest of a path and of the inodes of it and of those above it.
fn digest_of(disk: &Image, dir: &Path) -> String {
    let mut place = dir.as_os_str().as_encoded_bytes().to_vec();
    for above in dir.ancestors().filter_map(|dir| disk.find(dir).ok()) {
        place.extend(disk.nodes[above].inode.to_le_bytes());
    }
    let digest = sha256(&place);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// For each line of a note, whether it is what its file is now and what the disk
/// holds of it, under its live name and under its saved one.
fn matches_of(disk: &Image, dir: &Path, bytes: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(bytes);
    let mut found = String::new();
    for (name, is) in text.lines().filter_map(|line| line.split_once(' ')) {
        found += name;
        for (names, saved) in [(&disk.names, false), (&disk.saved, true)] {
            let path = if name == "." {
                dir.to_owned()
            } else {
                dir.join(name)
            };
            let Some(node) = names.get(&path).map(|&node| &disk.nodes[node]) else {
                found += " -";
                continue;
            };
            let changed = if saved {
                node.saved_changed
            } else {
                node.changed
            };
            let (file, length) = match name {
                "." => (digest_of(disk, dir), String::new()),
                "LOCK" => (node.inode.to_string(), String::new()),
                _ => (node.inode.to_string(), format!(" {}", node.live.len())),
            };
            let now = format!("{file}{length} {changed}.000000000");
            found += if is == now { " =" } else { " x" };
        }
        found += "\n";
    }
    found.into_bytes()
}

impl VfsFile for Handle {
    /// Never taken: real processes prove the lock.
    fn try_lock(&self) -> Result<(), TryLockError> {
        let run = self.sim.run("lock", &self.name);
        run.map(drop).map_err(TryLockError::Error)
    }

    fn is_at(&self, path: &Path) -> io::Result<bool> {
        let mut state = self.sim.state();
        state.ask(&self.name)?;
        Ok(state.disk.names.get(path) == Some(&self.node))
    }

    fn length(&self) -> io::Result<u64> {
        let state = self.sim.run("length", &self.name)?;
        Ok(state.disk.nodes[self.node].live.len() as u64)
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        let state = self.sim.run("read", &self.name)?;
        let end = offset as usize + buffer.len();
        let found = state.disk.nodes[self.node].live.get(offset as usize..end);
        buffer.copy_from_slice(found.ok_or(ErrorKind::UnexpectedEof)?);
        Ok(())
    }

    fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()> {
        let mut state = self.sim.state();
        let hit = state.hit("write", &self.name, offset, true);
        let mut bytes = data.to_vec();
        match hit {
            None => {}
            Some(Fault::Stop | Fault::NoSpace) => bytes.clear(),
            Some(Fault::Garble) => {
                if let Some(last) = bytes.last_mut() {
                    *last ^= 1;
                }
            }
            Some(_) => bytes.truncate(data.len() / 2),
        }
        let written = match bytes.is_empty() {
            true => Ok(()),
            false => state.disk.write(self.node, offset as usize, Some(&bytes)),
        };
        match hit {
            None | Some(Fault::Garble) => written,
            Some(_) => Err(state.failure(hit)),
        }
    }

    fn identity(&self) -> io::Result<Identity> {
        let state = self.sim.run("identity", &self.name)?;
        let node = &state.disk.nodes[self.node];
        Ok(Identity {
            file: node.inode.to_string(),
            length: Some(node.live.len() as u64),
            changed: (node.changed as i64, 0),
            linked: state.disk.linked(self.node),
        })
    }

    fn save_all(&self) -> io::Result<()> {
        let mut state = self.sim.state();
        let hit = state.hit("save_all", &self.name, 0, false);
        if state.unsaved {
            return Err(injected());
        }
        match hit {
            // It reports success on a file system that takes no metadata.
            Some(Fault::Halt) => Ok(()),
            None => {
                state.disk.save_all(Kept::Everything);
                match std::mem::take(&mut state.disk.old_error) {
                    true => Err(injected()),
                    false => Ok(()),
                }
            }
            Some(_) => {
                if let Some(kept) = saved_by(hit) {
                    state.disk.save_all(kept);
                    state.disk.stopped = true;
                }
                Err(state.failure(hit))
            }
        }
    }

    fn sync(&self) -> io::Result<()> {
        // The handle of a directory syncs what `sync_dir` does, faults included.
        if self.sim.state().disk.nodes[self.node].directory {
            return self.sim.sync_dir(&self.name);
        }
        let mut state = self.sim.state();
        let hit = state.hit("sync", &self.name, 0, true);
        if let Some(kept) = saved_by(hit) {
            state.disk.nodes[self.node].sync(kept);
        }
        hit.map_or(Ok(()), |_| Err(state.failure(hit)))
    }

    fn truncate(&self, length: u64) -> io::Result<()> {
        let mut state = self.sim.state();
        let hit = state.hit("truncate", &self.name, length, true);
        if hit.is_some() {
            return Err(state.failure(hit));
        }
        state.disk.write(self.node, length as usize, None)
    }

    fn owner_and_mode(&self) -> io::Result<OwnerMode> {
        drop(self.sim.run("owner_and_mode", &self.name)?);
        Ok(OwnerMode::default())
    }

    fn keep_owner_and_mode(&self, _: OwnerMode) -> io::Result<()> {
        let mut state = self.sim.run("keep_mode", &self.name)?;
        state.disk.touch(self.node);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_what_a_real_disk_refuses() {
        let sim = Sim::new();
        let dir = Path::new("/d");
        sim.add_dir(dir);
        let refused = sim.remove(dir).map_err(|error| error.kind());
        assert_eq!(refused, Err(ErrorKind::IsADirectory));
        let absent = sim.sync_dir(Path::new("/absent"));
        assert_eq!(
            absent.map_err(|error| error.kind()),
            Err(ErrorKind::NotFound)
        );
        sim.sync_dir(dir).unwrap();
    }

    #[test]
    fn a_loss_keeps_data_and_length_apart() {
        let sim = Sim::new();
        let file = Path::new("/f");
        sim.put(file, b"abcd");
        let handle = sim.open(file).unwrap();
        handle.write_at(b"XY", 0).unwrap();
        handle.write_at(b"ef", 4).unwrap();
        let after = |writes| {
            let names = Entries::Kept;
            sim.crash(Some(Loss { writes, names })).read(file).unwrap()
        };
        assert_eq!(after(Kept::DataOnly), b"XYcd");
        assert_eq!(after(Kept::SizeOnly), b"abcd\0\0");
        // A cut is a change of the length alone.
        sim.put(file, b"abcd");
        handle.truncate(2).unwrap();
        assert_eq!(after(Kept::DataOnly), b"abcd");
        assert_eq!(after(Kept::SizeOnly), b"ab");
    }
}
