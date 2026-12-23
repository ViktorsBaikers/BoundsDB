//! A file system in memory for crash tests.
//!
//! It keeps the identity of a file apart from its name, its data apart from
//! its length, and through a power loss only what was synced:
//! - a write that was not synced is lost, kept, or kept in part, and so is a
//!   new length, each apart from the other;
//! - any of the directory entries that were made, renamed or removed is lost or
//!   kept until its directory is synced, and a rename is applied whole;
//! - a failed sync may save a part, and loses the rest for good, although reads
//!   still return it: a later sync that succeeds does not save it, and saves the
//!   length only if it changed again;
//! - a disk with no free space stays full until something is removed or cut.
//!
//! The rule of a failed sync covers directories. So after a failed sync of the
//! parent in `init`, the entry of PATH is saved only once PATH is made anew.
//! No later sync saves what a failed one lost, and init cannot know of a sync
//! that another program ran. So a model of legal outcomes must leave out a sync
//! of the parent by another program that failed before PATH existed for init,
//! or between init's creation of PATH and its own sync. Entries of the
//! ancestors of the parent are taken as durable.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fs::TryLockError;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::{Vfs, VfsFile};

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
}

impl Node {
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
                continue;
            };
            let (from, to) = match kept {
                Nothing | SizeOnly => continue,
                Everything | DataOnly => (0, data.len()),
                FirstHalves => (0, data.len() / 2),
                SecondHalves => (data.len() / 2, data.len()),
            };
            change(&mut self.blocks, offset + from, Some(&data[from..to]));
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
}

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

    fn enter(&mut self, entries: Vec<(PathBuf, Option<usize>)>) {
        apply(&mut self.names, &entries);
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
        self.nodes.push(Node {
            directory,
            ..Node::default()
        });
        let node = self.nodes.len() - 1;
        self.enter(vec![(path.to_owned(), Some(node))]);
        Ok(node)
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
            let node = &mut self.nodes[node];
            change(&mut node.live, offset, data);
            node.resized |= node.live.len() != length;
            node.unsynced.push((offset, data.map(<[u8]>::to_vec)));
        }
        match full {
            true => Err(ErrorKind::StorageFull.into()),
            false => Ok(()),
        }
    }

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
            node.settle(loss.writes);
            node.blocks.resize(node.size, 0);
            node.live = node.blocks.clone();
        }
    }

    /// Without the files that no name leads to, in an order that only the
    /// content decides.
    fn compact(&self) -> Image {
        let mut kept = Image {
            capacity: self.capacity,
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
}

impl State {
    /// Counts one operation and returns the fault that hits it.
    fn hit(&mut self, op: &'static str, name: &Path, offset: u64, writes: bool) -> Option<Fault> {
        if self.dead {
            return Some(Fault::Stop);
        }
        let name = name.file_name().unwrap_or_default();
        let name = name.to_string_lossy().into_owned();
        self.steps.push(Step { op, name, offset });
        let (left, fault) = self.armed.front_mut()?;
        if *left > 0 {
            *left -= 1;
            return None;
        }
        let fault = *fault;
        self.armed.pop_front();
        self.report.fired = true;
        self.report.wrote = writes;
        self.report.op = op;
        match fault {
            Fault::Full => {
                self.disk.capacity = Some(self.disk.used());
                None
            }
            Fault::Garble if op != "write" => None,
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
        Some(Fault::Stop | Fault::Torn) => None,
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
        Sim::default()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self, op: &'static str, name: &Path) -> io::Result<MutexGuard<'_, State>> {
        let mut state = self.state();
        match state.hit(op, name, 0, false) {
            None => Ok(state),
            Some(_) => Err(injected()),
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
        let pending = !state.armed.is_empty();
        state.armed.clear();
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

    /// The operations of this process, the failed ones included.
    pub fn steps(&self) -> Vec<Step> {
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
        disk.nodes[node] = Node {
            live: bytes.to_vec(),
            blocks: bytes.to_vec(),
            size: bytes.len(),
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
            let state = self.run("open", path)?;
            let node = state.disk.find(path)?;
            if state.disk.nodes[node].directory {
                return Err(ErrorKind::InvalidData.into());
            }
            node
        };
        Ok(self.handle(node, path))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let disk = &mut self.run("rename", to)?.disk;
        let node = disk.find(from)?;
        disk.enter(vec![(from.to_owned(), None), (to.to_owned(), Some(node))]);
        Ok(())
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        let disk = &mut self.run("remove", path)?.disk;
        let node = disk.find(path)?;
        if disk.nodes[node].directory {
            return Err(ErrorKind::IsADirectory.into());
        }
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
        if let Some(kept) = saved_by(hit) {
            state.disk.sync_dir(path, kept);
        }
        hit.map_or(Ok(()), |_| Err(injected()))
    }
}

impl VfsFile for Handle {
    /// Never taken: real processes prove the lock.
    fn try_lock(&self) -> Result<(), TryLockError> {
        let run = self.sim.run("lock", &self.name);
        run.map(drop).map_err(TryLockError::Error)
    }

    fn is_at(&self, path: &Path) -> io::Result<bool> {
        let state = self.sim.run("is_at", &self.name)?;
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
            Some(Fault::Stop) => bytes.clear(),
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
            Some(_) => Err(injected()),
        }
    }

    fn sync(&self) -> io::Result<()> {
        let mut state = self.sim.state();
        let hit = state.hit("sync", &self.name, 0, true);
        if let Some(kept) = saved_by(hit) {
            state.disk.nodes[self.node].settle(kept);
        }
        hit.map_or(Ok(()), |_| Err(injected()))
    }

    fn truncate(&self, length: u64) -> io::Result<()> {
        let mut state = self.sim.state();
        if state.hit("truncate", &self.name, length, true).is_some() {
            return Err(injected());
        }
        state.disk.write(self.node, length as usize, None)
    }

    fn keep_owner_and_mode(&self, path: &Path) -> io::Result<()> {
        let state = self.sim.run("keep_mode", &self.name)?;
        let node = state.disk.find(path)?;
        match state.disk.nodes[node].directory {
            true => Err(ErrorKind::InvalidData.into()),
            false => Ok(()),
        }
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
