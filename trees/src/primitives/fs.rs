use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::ops::{Deref, DerefMut, Range};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime};

use fuser::{
    BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, InitFlags, KernelConfig, LockOwner, MountOption, OpenFlags, Owner,
    RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyOpen, ReplyWrite, Request,
    TimeOrNow, WriteFlags,
};
use bytemuck::{Pod, Zeroable};
use serde::{Deserialize, Serialize};

// RUST RULES
// 1. use pattern matching when possible rather than if/elifs, short circuit ifs, etc... Make it exhaustive
// 2. avoid unsafe directly embedded in functions. write a function that wraps the unsafe behavior then write that
// 3. most dependencies are fine, and preferred. Avoid reimplementing std rust data structures or common lib data structures (serde, im, etc...) from scratch
// 4. Avoid clone overuse; if possible, think about how to manipulate borrowing rules and smart ptrs correctly. Clone is not prohibited though, and fine when logical
// 5. Avoid overcommenting or deleting existing comments. Existing comments have been human written for more context. Do not add any other comments
// 6. Do use strong types and enums unless its mostly a one off
// 7. Type aliases (i.e. for ids) are good and encouraged
// 8. Prefer idiomatic Rust: iterators, combinators, `?`, and standard
//    library APIs over manual control flow when they improve clarity.
// 9. Prefer borrowing (&T, &mut T) over ownership in function arguments
//    unless ownership is actually required.
// 10. Avoid excessive Arc/Rc usage. Prefer clear ownership relationships
//     and only introduce shared ownership when necessary.
// 11. result types are fine and encouraged, but dont introduce unnecessary panics and nwindws
// 12. Avoid unnecessary trait abstractions, generic parameters, and
//     boxed trait objects. Introduce abstractions when multiple concrete
//     implementations or real requirements justify them.
// 13. Prefer immutable state and localized mutation. Avoid spreading
//     mutable state across large scopes or unrelated components.
// 14. Keep lifetimes inferred when possible. Do not introduce explicit
//     lifetime annotations unless required or useful for clarity.
// 15. Prefer standard Result/Option APIs instead of manually handling
//     equivalent cases. Avoid converting errors into Option when the
//     error information is meaningful.
// 16. Do not use macros when ordinary functions, traits, or generics
//     can express the same behavior clearly.
// 17. no tests

/*
    goal: implement a userspace filesystem that claude code mounts into
    whenever claude code creates a worktree, instead of copying the whole directory, we can go through our filesystem's cow process
    we still need to manage agents (each agent basically has its own snapshot; root agent has the root snapshot)
    how are we going to enable claude code to tell our fs when a new directory is created so we can track this lazy stuff?
    by interposing the worktree hook and using ioctl
*/

type Result<T> = std::result::Result<T, Errno>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct VirtualIno(u64);

pub type SnapshotID = u64;

// Block size, from TREES_BLOCK_SIZE (bytes; a power of two, at least 4 KiB), 32 KiB by default.
// A FUSE read is up to 128 KiB and costs one pread per block, so 32 KiB blocks read it in 4.
// The store is recreated on every mount, so the size only has to stay fixed for one mount.
fn block_size() -> u64 {
    static SIZE: OnceLock<u64> = OnceLock::new();
    *SIZE.get_or_init(|| match std::env::var("TREES_BLOCK_SIZE") {
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if n >= 4096 && n.is_power_of_two() => n,
            _ => panic!("TREES_BLOCK_SIZE must be a power of two of at least 4096, got {v:?}"),
        },
        Err(_) => 32 * 1024,
    })
}
const NAME_MAX: usize = 255;
const TTL: Duration = Duration::from_secs(1);
const THREADS: usize = 4;
const WRITEBACK_CACHE: bool = false;

const S_IFMT: u32 = libc::S_IFMT as u32;
const S_IFREG: u32 = libc::S_IFREG as u32;
const S_IFIFO: u32 = libc::S_IFIFO as u32;
const S_IFSOCK: u32 = libc::S_IFSOCK as u32;
const S_IFCHR: u32 = libc::S_IFCHR as u32;
const S_IFBLK: u32 = libc::S_IFBLK as u32;

const NO_REPLACE: RenameFlags = RenameFlags::RENAME_NOREPLACE;

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
pub struct ForkRequest {
    pub parent: SnapshotID,
    pub name: [u8; 256],
}

pub const TREES_FORK: u32 = libc::_IOWR::<ForkRequest>(b't' as u32, 1) as u32;

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
pub struct StatsRequest {
    pub path: [u8; 256],
}

pub const TREES_STATS: u32 = libc::_IOW::<StatsRequest>(b't' as u32, 2) as u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
enum Op {
    Lookup,
    Forget,
    Getattr,
    Setattr,
    Readlink,
    Mknod,
    Mkdir,
    Unlink,
    Rmdir,
    Symlink,
    Rename,
    Link,
    Read,
    Write,
    Readdir,
    Create,
    Ioctl,
}

#[derive(Default, Serialize)]
struct OpStats {
    calls: u64,
    wait_ns: u64,
    held_ns: u64,
}

type OpTable = BTreeMap<Op, OpStats>;

struct Held<'a, G> {
    state: G,
    op: Op,
    wait: Duration,
    acquired: Instant,
    stats: &'a Mutex<OpTable>,
}

impl<G: Deref<Target = State>> Deref for Held<'_, G> {
    type Target = State;

    fn deref(&self) -> &State {
        &self.state
    }
}

impl<G: DerefMut<Target = State>> DerefMut for Held<'_, G> {
    fn deref_mut(&mut self) -> &mut State {
        &mut self.state
    }
}

impl<G> Drop for Held<'_, G> {
    fn drop(&mut self) {
        let held = self.acquired.elapsed();
        match self.stats.lock() {
            Ok(mut stats) => {
                let entry = stats.entry(self.op).or_default();
                entry.calls += 1;
                entry.wait_ns += self.wait.as_nanos() as u64;
                entry.held_ns += held.as_nanos() as u64;
            }
            Err(_) => (),
        }
    }
}

#[derive(Debug)]
struct Block {
    offset: u64, // use pread/pwrite here to access the underlying filesystem via file
    len: u64,
    alloc: Arc<Allocator>,
}

impl Block {
    fn new(alloc: &Arc<Allocator>, len: u64) -> Self {
        Block { offset: alloc.take(len), len, alloc: Arc::clone(alloc) }
    }
}

impl Clone for Block {
    fn clone(&self) -> Self {
        Block::new(&self.alloc, self.len)
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        self.alloc.give(self.offset, self.len)
    }
}

fn new_attr(kind: FileType, perm: u16, owner: Owner, rdev: u32) -> FileAttr {
    let now = SystemTime::now();
    FileAttr {
        ino: INodeNo(0),
        size: 0,
        blocks: 0,
        atime: now,
        mtime: now,
        ctime: now,
        crtime: now,
        kind,
        perm,
        nlink: match kind {
            FileType::Directory => 2,
            _ => 1,
        },
        uid: owner.uid,
        gid: owner.gid,
        rdev,
        blksize: block_size() as u32,
        flags: 0,
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct DirEntry {
    ino: VirtualIno,
    kind: FileType,
}

type Directory = BTreeMap<Vec<u8>, DirEntry>;
type Entries = BTreeMap<Vec<u8>, Arc<Vino>>;
type Listing = (INodeNo, FileType, OsString);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Removal {
    File,
    Directory,
}

// in a tree??
struct Snapshot {
    id: SnapshotID,
    parent: Option<SnapshotID>,
    children: Vec<SnapshotID>,
    root: Arc<Vino>,
}

#[derive(Clone, Debug)]
struct InodeBlock {
    attr: FileAttr,
    // store vec blocks?
    blocks: Vec<Option<Arc<Block>>>,
    entries: Entries,
}

#[derive(Debug)]
struct Vino {
    ino: VirtualIno,
    inode: Mutex<Arc<InodeBlock>>,
}

impl Vino {
    fn new(ino: VirtualIno, inode: InodeBlock) -> Arc<Self> {
        Arc::new(Vino { ino, inode: Mutex::new(Arc::new(inode)) })
    }

    fn inode(&self) -> MutexGuard<'_, Arc<InodeBlock>> {
        self.inode.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update<R>(&self, f: impl FnOnce(&mut InodeBlock) -> R) -> R {
        f(Arc::make_mut(&mut self.inode()))
    }

    fn attr(&self) -> FileAttr {
        let attr = self.inode().attr;
        FileAttr { ino: INodeNo(self.ino.0), blocks: attr.size.div_ceil(512), ..attr }
    }
}

struct Store {
    file: File,
    alloc: Arc<Allocator>,
}

impl Store {
    fn read(&self, block: &Block, within: u64, buf: &mut [u8]) -> Result<()> {
        Ok(self.file.read_exact_at(buf, block.offset + within)?)
    }

    fn write(&self, block: &Block, within: u64, data: &[u8]) -> Result<()> {
        Ok(self.file.write_all_at(data, block.offset + within)?)
    }

    fn block(&self, len: u64) -> Block {
        Block::new(&self.alloc, len)
    }
}

#[derive(Debug, Default)]
struct FreeRanges {
    by_offset: BTreeMap<u64, u64>,
    by_size: BTreeSet<(u64, u64)>,
    end: u64,
}

impl FreeRanges {
    fn insert(&mut self, offset: u64, len: u64) {
        self.by_offset.insert(offset, len);
        self.by_size.insert((len, offset));
    }

    fn remove(&mut self, offset: u64, len: u64) {
        self.by_offset.remove(&offset);
        self.by_size.remove(&(len, offset));
    }

    fn take(&mut self, len: u64) -> u64 {
        match self.by_size.range((len, 0)..).next().copied() {
            Some((size, offset)) => {
                self.remove(offset, size);
                match size - len {
                    0 => (),
                    rest => self.insert(offset + len, rest),
                }
                offset
            }
            None => {
                let offset = self.end;
                self.end += len;
                offset
            }
        }
    }

    fn give(&mut self, offset: u64, len: u64) {
        let before = self.by_offset.range(..offset).next_back().map(|(&start, &size)| (start, size));
        let start = match before {
            Some((start, size)) if start + size == offset => {
                self.remove(start, size);
                start
            }
            _ => offset,
        };
        let after = offset + len;
        let end = match self.by_offset.get(&after).copied() {
            Some(size) => {
                self.remove(after, size);
                after + size
            }
            None => after,
        };
        match end == self.end {
            true => self.end = start,
            false => self.insert(start, end - start),
        }
    }
}

#[derive(Debug, Default)]
struct Allocator {
    ranges: Mutex<FreeRanges>,
}

impl Allocator {
    fn ranges(&self) -> MutexGuard<'_, FreeRanges> {
        self.ranges.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&self, len: u64) -> u64 {
        self.ranges().take(len)
    }

    fn give(&self, offset: u64, len: u64) {
        self.ranges().give(offset, len)
    }
}

pub struct TreesFS {
    // what do we need to check?

    // global mapping from inode to virtual block
    // inode_block_mappings: HashMap<INode, Block>
    // Shared for operations that leave the tree's structure alone (data goes through each
    // inode's own mutex); exclusive for the rest.
    state: RwLock<State>,

    // keep track of snapshots
    stats: Mutex<OpTable>,
}

struct State {
    snapshots: BTreeMap<SnapshotID, Snapshot>,
    inode_mappings: Mappings, // virtual inode -> backing inodes
    // why indirection for these inodes?
    // we need to clone our "virtual inodes" when an agent makes a new directory it still needs to make new "inodes"
    // but we can lazily allocate the fuse inodes until something maeks an actual change
    // this is the cow part (along with the blocks part)
    store: Store,
    next_snapshot: SnapshotID,
    next_vino: u64,
}

fn entry_name(name: &OsStr) -> Result<Vec<u8>> {
    match name.len() {
        0 => Err(Errno::EINVAL),
        len if len > NAME_MAX => Err(Errno::ENAMETOOLONG),
        _ => Ok(name.as_bytes().to_vec()),
    }
}

fn new_perm(mode: u32, umask: u32) -> u16 {
    (mode & !S_IFMT & !umask) as u16
}

fn kind_of(mode: u32) -> Result<FileType> {
    match mode & S_IFMT {
        0 | S_IFREG => Ok(FileType::RegularFile),
        S_IFIFO => Ok(FileType::NamedPipe),
        S_IFSOCK => Ok(FileType::Socket),
        S_IFCHR => Ok(FileType::CharDevice),
        S_IFBLK => Ok(FileType::BlockDevice),
        _ => Err(Errno::EINVAL),
    }
}

fn resolve_time(time: TimeOrNow, now: SystemTime) -> SystemTime {
    match time {
        TimeOrNow::SpecificTime(time) => time,
        TimeOrNow::Now => now,
    }
}


struct Span {
    index: usize,
    within: u64,
    range: Range<usize>,
}

fn spans(offset: u64, len: usize) -> impl Iterator<Item = Span> {
    let end = offset + len as u64;
    let first = offset / block_size();
    let last = match len {
        0 => first,
        _ => end.div_ceil(block_size()),
    };
    (first..last).map(move |index| {
        let block_start = index * block_size();
        let start = offset.max(block_start);
        let stop = end.min(block_start + block_size());
        Span {
            index: index as usize,
            within: start - block_start,
            range: (start - offset) as usize..(stop - offset) as usize,
        }
    })
}

fn write_block(store: &Store, slot: &mut Option<Arc<Block>>, within: u64, chunk: &[u8]) -> Result<()> {
    // A block only this file holds already has every byte written, so write just the changed range.
    // A shared block (after a fork) is copied below, and a new one may reuse a freed range, so both
    // are written whole: the old contents or zeros around the chunk.
    if let Some(block) = slot.as_mut().and_then(Arc::get_mut) {
        return store.write(block, within, chunk);
    }
    let mut buf = vec![0; block_size() as usize];
    match slot {
        Some(block) if (chunk.len() as u64) < block_size() => store.read(block, 0, &mut buf)?,
        _ => (),
    }
    let start = within as usize;
    buf[start..start + chunk.len()].copy_from_slice(chunk);
    let block = slot.get_or_insert_with(|| Arc::new(store.block(block_size())));
    store.write(Arc::make_mut(block), 0, &buf)
}

#[derive(Default)]
struct Mappings(HashMap<VirtualIno, (Arc<Vino>, u64)>);

impl Mappings {
    fn resolve(&self, ino: VirtualIno) -> Result<&Arc<Vino>> {
        self.0.get(&ino).map(|(vino, _)| vino).ok_or(Errno::ENOENT)
    }

    fn remember(&mut self, vino: &Arc<Vino>) {
        self.0.entry(vino.ino).or_insert_with(|| (Arc::clone(vino), 0)).1 += 1;
    }

    fn forget(&mut self, ino: VirtualIno, nlookup: u64) {
        match self.0.get_mut(&ino) {
            Some((_, count)) if *count > nlookup => *count -= nlookup,
            Some(_) if ino.0 != INodeNo::ROOT.0 => {
                self.0.remove(&ino);
            }
            Some(_) | None => (),
        }
    }
}

impl State {
    fn new(store_path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(store_path)?;
        let meta = file.metadata()?;
        let owner = Owner { uid: meta.uid(), gid: meta.gid() };
        let attr = new_attr(FileType::Directory, 0o755, owner, 0);
        let root_vino = Vino::new(VirtualIno(INodeNo::ROOT.0), InodeBlock { attr, blocks: Vec::new(), entries: Entries::new() });
        let mut inode_mappings = Mappings::default();
        inode_mappings.remember(&root_vino);
        let root = Snapshot {
            id: 0,
            parent: None,
            children: Vec::new(),
            root: root_vino,
        };
        Ok(State {
            snapshots: BTreeMap::from([(root.id, root)]),
            inode_mappings,
            store: Store { file, alloc: Arc::default() },
            next_snapshot: 1,
            next_vino: INodeNo::ROOT.0 + 1,
        })
    }

    fn fresh_vino(&mut self) -> VirtualIno {
        let vino = VirtualIno(self.next_vino);
        self.next_vino += 1;
        vino
    }

    fn fork(&mut self, dir: INodeNo, name: &OsStr, parent: SnapshotID) -> Result<SnapshotID> {
        let dir = Arc::clone(self.inode_mappings.resolve(VirtualIno(dir.0))?);
        let mut entries = self.read_dir(&dir)?;
        let Entry::Vacant(slot) = entries.entry(entry_name(name)?) else {
            return Err(Errno::EEXIST);
        };
        let source = Arc::clone(&self.snapshots.get(&parent).ok_or(Errno::ENOENT)?.root);
        let root = self.clone_tree(&source, &mut HashMap::new())?;
        let id = self.next_snapshot;
        self.next_snapshot += 1;
        self.snapshots.get_mut(&parent).ok_or(Errno::ENOENT)?.children.push(id);
        slot.insert(Arc::clone(&root));
        self.snapshots.insert(id, Snapshot { id, parent: Some(parent), children: Vec::new(), root });
        self.write_dir(&dir, entries)?;
        dir.update(|inode| inode.attr.nlink += 1);
        Ok(id)
    }

    fn clone_tree(&mut self, vino: &Vino, seen: &mut HashMap<VirtualIno, Arc<Vino>>) -> Result<Arc<Vino>> {
        match seen.get(&vino.ino) {
            Some(fresh) => return Ok(Arc::clone(fresh)),
            None => (),
        }
        let backing = Arc::clone(&vino.inode());
        let kind = backing.attr.kind;
        let fresh = Arc::new(Vino { ino: self.fresh_vino(), inode: Mutex::new(backing) });
        seen.insert(vino.ino, Arc::clone(&fresh));
        match kind {
            FileType::Directory => {
                let mut entries = self.read_dir(vino)?;
                for child in entries.values_mut() {
                    *child = self.clone_tree(child, seen)?;
                }
                self.write_dir(&fresh, entries)?;
            }
            _ => (),
        }
        Ok(fresh)
    }

    fn read_data(&self, vino: &Vino, offset: u64, len: u64) -> Result<Vec<u8>> {
        let inode = vino.inode();
        let end = inode.attr.size.min(offset.saturating_add(len));
        let mut out = vec![0; end.saturating_sub(offset) as usize];
        for span in spans(offset, out.len()) {
            match inode.blocks.get(span.index) {
                Some(Some(block)) => self.store.read(block, span.within, &mut out[span.range])?,
                Some(None) | None => (),
            }
        }
        Ok(out)
    }

    fn write_data(&self, vino: &Vino, offset: u64, data: &[u8]) -> Result<()> {
        let end = offset.checked_add(data.len() as u64).ok_or(Errno::EFBIG)?;
        vino.update(|inode| {
            let needed = inode.blocks.len().max(end.div_ceil(block_size()) as usize);
            inode.blocks.resize(needed, None);
            for span in spans(offset, data.len()) {
                let chunk = &data[span.range];
                write_block(&self.store, &mut inode.blocks[span.index], span.within, chunk)?;
            }
            let now = SystemTime::now();
            inode.attr.size = inode.attr.size.max(end);
            inode.attr.mtime = now;
            inode.attr.ctime = now;
            Ok(())
        })
    }

    fn truncate(&self, vino: &Vino, size: u64) -> Result<()> {
        vino.update(|inode| {
            inode.blocks.truncate(size.div_ceil(block_size()) as usize);
            let tail = size % block_size();
            match inode.blocks.get_mut((size / block_size()) as usize) {
                Some(slot) if tail > 0 && slot.is_some() => {
                    let zeros = vec![0; (block_size() - tail) as usize];
                    write_block(&self.store, slot, tail, &zeros)?
                }
                _ => (),
            }
            let now = SystemTime::now();
            inode.attr.size = size;
            inode.attr.mtime = now;
            inode.attr.ctime = now;
            Ok(())
        })
    }

    fn read_dir(&self, vino: &Vino) -> Result<Entries> {
        let inode = vino.inode();
        match inode.attr.kind {
            FileType::Directory => Ok(inode.entries.clone()),
            _ => Err(Errno::ENOTDIR),
        }
    }

    fn write_dir(&self, vino: &Vino, entries: Entries) -> Result<()> {
        let dir: Directory = entries
            .iter()
            .map(|(name, child)| (name.clone(), DirEntry { ino: child.ino, kind: child.inode().attr.kind }))
            .collect();
        let bytes = postcard::to_allocvec(&dir).map_err(|_| Errno::EIO)?;
        vino.update(|inode| {
            inode.entries = entries;
            inode.blocks.resize(bytes.len().div_ceil(block_size() as usize), None);
            for (slot, chunk) in inode.blocks.iter_mut().zip(bytes.chunks(block_size() as usize)) {
                write_block(&self.store, slot, 0, chunk)?;
            }
            let now = SystemTime::now();
            inode.attr.size = bytes.len() as u64;
            inode.attr.mtime = now;
            inode.attr.ctime = now;
            Ok(())
        })
    }

    fn lookup(&mut self, parent: INodeNo, name: &OsStr) -> Result<FileAttr> {
        let vino = {
            let inode = self.inode_mappings.resolve(VirtualIno(parent.0))?.inode();
            match inode.attr.kind {
                FileType::Directory => inode.entries.get(name.as_bytes()).map(Arc::clone).ok_or(Errno::ENOENT)?,
                _ => return Err(Errno::ENOTDIR),
            }
        };
        self.inode_mappings.remember(&vino);
        Ok(vino.attr())
    }

    fn list(&self, ino: INodeNo) -> Result<Vec<Listing>> {
        let entries = self.read_dir(self.inode_mappings.resolve(VirtualIno(ino.0))?)?;
        let up = match ino == INodeNo::ROOT {
            true => INodeNo::ROOT,
            false => ino,
        };
        Ok([
            (ino, FileType::Directory, OsString::from(".")),
            (up, FileType::Directory, OsString::from("..")),
        ]
            .into_iter()
            .chain(entries.into_iter().map(|(name, child)| {
                (INodeNo(child.ino.0), child.inode().attr.kind, OsString::from_vec(name))
            }))
            .collect())
    }

    fn create_node(&mut self, parent: INodeNo, name: &OsStr, attr: FileAttr) -> Result<Arc<Vino>> {
        let dir = Arc::clone(self.inode_mappings.resolve(VirtualIno(parent.0))?);
        let mut entries = self.read_dir(&dir)?;
        let Entry::Vacant(slot) = entries.entry(entry_name(name)?) else {
            return Err(Errno::EEXIST);
        };
        let vino = Vino::new(self.fresh_vino(), InodeBlock { attr, blocks: Vec::new(), entries: Entries::new() });
        slot.insert(Arc::clone(&vino));
        self.write_dir(&dir, entries)?;
        match attr.kind {
            FileType::Directory => dir.update(|inode| inode.attr.nlink += 1),
            _ => (),
        }
        self.inode_mappings.remember(&vino);
        Ok(vino)
    }

    fn drop_link(&self, dir: &Vino, entry: Arc<Vino>) {
        let kind = entry.inode().attr.kind;
        match kind {
            FileType::Directory => {
                entry.update(|inode| inode.attr.nlink = 0);
                dir.update(|inode| inode.attr.nlink = inode.attr.nlink.saturating_sub(1));
            }
            _ => entry.update(|inode| {
                inode.attr.nlink = inode.attr.nlink.saturating_sub(1);
                inode.attr.ctime = SystemTime::now();
            }),
        }
    }

    fn ensure_removable(entry: &Vino, removal: Removal) -> Result<()> {
        let inode = entry.inode();
        match (inode.attr.kind, removal) {
            (FileType::Directory, Removal::Directory) => match inode.entries.is_empty() {
                true => Ok(()),
                false => Err(Errno::ENOTEMPTY),
            },
            (FileType::Directory, Removal::File) => Err(Errno::EISDIR),
            (_, Removal::Directory) => Err(Errno::ENOTDIR),
            (_, Removal::File) => Ok(()),
        }
    }

    fn remove(&mut self, parent: INodeNo, name: &OsStr, removal: Removal) -> Result<()> {
        let dir = Arc::clone(self.inode_mappings.resolve(VirtualIno(parent.0))?);
        let mut entries = self.read_dir(&dir)?;
        let entry = entries.remove(name.as_bytes()).ok_or(Errno::ENOENT)?;
        Self::ensure_removable(&entry, removal)?;
        self.write_dir(&dir, entries)?;
        self.drop_link(&dir, entry);
        Ok(())
    }

    fn rename(
        &mut self,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
    ) -> Result<()> {
        let no_replace = match flags.difference(NO_REPLACE).is_empty() {
            true => flags.contains(NO_REPLACE),
            false => return Err(Errno::EINVAL),
        };
        let from = Arc::clone(self.inode_mappings.resolve(VirtualIno(parent.0))?);
        let to = Arc::clone(self.inode_mappings.resolve(VirtualIno(newparent.0))?);
        let same = Arc::ptr_eq(&from, &to);
        let key = entry_name(newname)?;
        let mut source = self.read_dir(&from)?;
        let entry = source.remove(name.as_bytes()).ok_or(Errno::ENOENT)?;
        let mut dest = match same {
            true => std::mem::take(&mut source),
            false => self.read_dir(&to)?,
        };
        let kind = entry.inode().attr.kind;
        match (dest.get(&key), no_replace) {
            (Some(_), true) => return Err(Errno::EEXIST),
            (Some(old), false) if Arc::ptr_eq(old, &entry) => return Ok(()),
            (Some(old), false) => {
                let old_kind = old.inode().attr.kind;
                match (kind, old_kind) {
                    (FileType::Directory, FileType::Directory) => Self::ensure_removable(old, Removal::Directory)?,
                    (FileType::Directory, _) => return Err(Errno::ENOTDIR),
                    (_, FileType::Directory) => return Err(Errno::EISDIR),
                    _ => (),
                }
            }
            (None, _) => (),
        }
        let replaced = dest.insert(key, Arc::clone(&entry));
        match same {
            true => self.write_dir(&to, dest)?,
            false => {
                self.write_dir(&from, source)?;
                self.write_dir(&to, dest)?;
            }
        }
        match replaced {
            Some(old) => self.drop_link(&to, old),
            None => (),
        }
        match (kind, same) {
            (FileType::Directory, false) => {
                from.update(|inode| inode.attr.nlink = inode.attr.nlink.saturating_sub(1));
                to.update(|inode| inode.attr.nlink += 1);
            }
            _ => (),
        }
        entry.update(|inode| inode.attr.ctime = SystemTime::now());
        Ok(())
    }

    fn link(&mut self, target: INodeNo, newparent: INodeNo, newname: &OsStr) -> Result<FileAttr> {
        let vino = Arc::clone(self.inode_mappings.resolve(VirtualIno(target.0))?);
        let dir = Arc::clone(self.inode_mappings.resolve(VirtualIno(newparent.0))?);
        match vino.inode().attr.kind {
            FileType::Directory => return Err(Errno::EPERM),
            _ => (),
        }
        let mut entries = self.read_dir(&dir)?;
        let Entry::Vacant(slot) = entries.entry(entry_name(newname)?) else {
            return Err(Errno::EEXIST);
        };
        slot.insert(Arc::clone(&vino));
        self.write_dir(&dir, entries)?;
        vino.update(|inode| {
            inode.attr.nlink += 1;
            inode.attr.ctime = SystemTime::now();
        });
        self.inode_mappings.remember(&vino);
        Ok(vino.attr())
    }

    fn set_attr(
        &mut self,
        target: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
    ) -> Result<FileAttr> {
        let vino = self.inode_mappings.resolve(VirtualIno(target.0))?;
        let kind = vino.inode().attr.kind;
        match (size, kind) {
            (None, _) => (),
            (Some(size), FileType::RegularFile) => self.truncate(vino, size)?,
            (Some(_), FileType::Directory) => return Err(Errno::EISDIR),
            (Some(_), _) => return Err(Errno::EINVAL),
        }
        let now = SystemTime::now();
        vino.update(|inode| {
            let attr = &mut inode.attr;
            attr.perm = mode.map_or(attr.perm, |mode| new_perm(mode, 0));
            attr.uid = uid.unwrap_or(attr.uid);
            attr.gid = gid.unwrap_or(attr.gid);
            attr.atime = atime.map_or(attr.atime, |time| resolve_time(time, now));
            attr.mtime = mtime.map_or(attr.mtime, |time| resolve_time(time, now));
            attr.ctime = now;
        });
        Ok(vino.attr())
    }

    fn read(&self, target: INodeNo, offset: u64, size: u32) -> Result<Vec<u8>> {
        let vino = self.inode_mappings.resolve(VirtualIno(target.0))?;
        let kind = vino.inode().attr.kind;
        match kind {
            FileType::Directory => Err(Errno::EISDIR),
            _ => self.read_data(vino, offset, size as u64),
        }
    }

    fn write(&self, target: INodeNo, offset: u64, data: &[u8]) -> Result<u32> {
        let vino = self.inode_mappings.resolve(VirtualIno(target.0))?;
        let kind = vino.inode().attr.kind;
        match kind {
            FileType::Directory => Err(Errno::EISDIR),
            _ => self.write_data(vino, offset, data).map(|()| data.len() as u32),
        }
    }

    fn readlink(&self, target: INodeNo) -> Result<Vec<u8>> {
        let vino = self.inode_mappings.resolve(VirtualIno(target.0))?;
        let FileAttr { kind, size, .. } = vino.inode().attr;
        match kind {
            FileType::Symlink => self.read_data(vino, 0, size),
            _ => Err(Errno::EINVAL),
        }
    }

    fn symlink(&mut self, parent: INodeNo, name: &OsStr, dest: &Path, owner: Owner) -> Result<FileAttr> {
        let vino = self.create_node(parent, name, new_attr(FileType::Symlink, 0o777, owner, 0))?;
        self.write_data(&vino, 0, dest.as_os_str().as_bytes())?;
        Ok(vino.attr())
    }

}

impl TreesFS {
    pub fn new(store_path: &Path) -> io::Result<Self> {
        Ok(TreesFS { state: RwLock::new(State::new(store_path)?), stats: Mutex::default() })
    }

    fn shared(&self, op: Op) -> std::result::Result<Held<'_, RwLockReadGuard<'_, State>>, ()> {
        let start = Instant::now();
        let state = self.state.read().map_err(|_| ())?;
        Ok(Held { state, op, wait: start.elapsed(), acquired: Instant::now(), stats: &self.stats })
    }

    fn lock(&self, op: Op) -> std::result::Result<Held<'_, RwLockWriteGuard<'_, State>>, ()> {
        let start = Instant::now();
        let state = self.state.write().map_err(|_| ())?;
        Ok(Held { state, op, wait: start.elapsed(), acquired: Instant::now(), stats: &self.stats })
    }

    fn dump_stats(&self, path: &Path) -> io::Result<()> {
        let table = std::mem::take(&mut *self.stats.lock().map_err(|_| io::Error::other("stats lock poisoned"))?);
        serde_json::to_writer(File::create(path)?, &table).map_err(io::Error::other)
    }

    fn fork_ioctl(&self, ino: INodeNo, in_data: &[u8], reply: fuser::ReplyIoctl) {
        let Ok(mut state) = self.lock(Op::Ioctl) else {
            return reply.error(Errno::EIO);
        };
        let Ok(request) = bytemuck::try_pod_read_unaligned::<ForkRequest>(in_data) else {
            return reply.error(Errno::EINVAL);
        };
        let name = OsStr::from_bytes(request.name.split(|&byte| byte == 0).next().unwrap_or(&[]));
        match state.fork(ino, name, request.parent) {
            Ok(snapshot) => reply.ioctl(0, &snapshot.to_ne_bytes()),
            Err(err) => reply.error(err),
        }
    }

    fn stats_ioctl(&self, in_data: &[u8], reply: fuser::ReplyIoctl) {
        let Ok(request) = bytemuck::try_pod_read_unaligned::<StatsRequest>(in_data) else {
            return reply.error(Errno::EINVAL);
        };
        let path = OsStr::from_bytes(request.path.split(|&byte| byte == 0).next().unwrap_or(&[]));
        match self.dump_stats(Path::new(path)) {
            Ok(()) => reply.ioctl(0, &[]),
            Err(_) => reply.error(Errno::EIO),
        }
    }

    pub fn mount(self, mountpoint: &Path) -> io::Result<BackgroundSession> {
        let mut config = Config::default();
        config.mount_options = vec![MountOption::FSName("trees".into()), MountOption::DefaultPermissions];
        config.n_threads = Some(THREADS);
        config.clone_fd = true;
        fuser::spawn_mount(self, mountpoint, &config)
    }
}

impl Filesystem for TreesFS {
    // The kernel merges small writes into large ones. Dirty pages can reach us late, so
    // callers flush the mount (syncfs) before forking it.
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        if WRITEBACK_CACHE {
            let _ = config.add_capabilities(InitFlags::FUSE_WRITEBACK_CACHE);
        }
        Ok(())
    }

    // File data only changes through this mount, so the kernel may keep its cache across opens.
    fn open(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, _kill_suid_gid: bool, reply: ReplyOpen) {
        reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE);
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Ok(mut state) = self.lock(Op::Lookup) else {
            return reply.error(Errno::EIO);
        };
        match state.lookup(parent, name) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(err) => reply.error(err),
        }
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        match self.lock(Op::Forget) {
            Ok(mut state) => state.inode_mappings.forget(VirtualIno(ino.0), nlookup),
            Err(_) => (),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let Ok(state) = self.shared(Op::Getattr) else {
            return reply.error(Errno::EIO);
        };
        match state.inode_mappings.resolve(VirtualIno(ino.0)).map(|vino| vino.attr()) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(err) => reply.error(err),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let Ok(mut state) = self.lock(Op::Setattr) else {
            return reply.error(Errno::EIO);
        };
        match state.set_attr(ino, mode, uid, gid, size, atime, mtime) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(err) => reply.error(err),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let Ok(state) = self.shared(Op::Readlink) else {
            return reply.error(Errno::EIO);
        };
        match state.readlink(ino) {
            Ok(data) => reply.data(&data),
            Err(err) => reply.error(err),
        }
    }

    fn mknod(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let Ok(mut state) = self.lock(Op::Mknod) else {
            return reply.error(Errno::EIO);
        };
        let kind = match kind_of(mode) {
            Ok(kind) => kind,
            Err(err) => return reply.error(err),
        };
        let attr = new_attr(kind, new_perm(mode, umask), owner, rdev);
        match state.create_node(parent, name, attr).map(|vino| vino.attr()) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(err) => reply.error(err),
        }
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let Ok(mut state) = self.lock(Op::Mkdir) else {
            return reply.error(Errno::EIO);
        };
        let attr = new_attr(FileType::Directory, new_perm(mode, umask), owner, 0);
        match state.create_node(parent, name, attr).map(|vino| vino.attr()) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(err) => reply.error(err),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let Ok(mut state) = self.lock(Op::Unlink) else {
            return reply.error(Errno::EIO);
        };
        match state.remove(parent, name, Removal::File) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let Ok(mut state) = self.lock(Op::Rmdir) else {
            return reply.error(Errno::EIO);
        };
        match state.remove(parent, name, Removal::Directory) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err),
        }
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let Ok(mut state) = self.lock(Op::Symlink) else {
            return reply.error(Errno::EIO);
        };
        match state.symlink(parent, link_name, target, owner) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(err) => reply.error(err),
        }
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let Ok(mut state) = self.lock(Op::Rename) else {
            return reply.error(Errno::EIO);
        };
        match state.rename(parent, name, newparent, newname, flags) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err),
        }
    }

    fn link(&self, _req: &Request, ino: INodeNo, newparent: INodeNo, newname: &OsStr, reply: ReplyEntry) {
        let Ok(mut state) = self.lock(Op::Link) else {
            return reply.error(Errno::EIO);
        };
        match state.link(ino, newparent, newname) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(err) => reply.error(err),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    )
    {
        let Ok(state) = self.shared(Op::Read) else {
            return reply.error(Errno::EIO);
        };
        match state.read(ino, offset, size) {
            Ok(data) => reply.data(&data),
            Err(err) => reply.error(err),
        }
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    )
    {
        let Ok(state) = self.shared(Op::Write) else {
            return reply.error(Errno::EIO);
        };
        match state.write(ino, offset, data) {
            Ok(written) => reply.written(written),
            Err(err) => reply.error(err),
        }
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let Ok(state) = self.shared(Op::Readdir) else {
            return reply.error(Errno::EIO);
        };
        match state.list(ino) {
            Ok(entries) => {
                for (index, (ino, kind, name)) in entries.iter().enumerate().skip(offset as usize) {
                    match reply.add(*ino, index as u64 + 1, *kind, name) {
                        true => break,
                        false => (),
                    }
                }
                reply.ok();
            }
            Err(err) => reply.error(err),
        }
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        _kill_suid_gid: bool,
        owner: Owner,
        reply: ReplyCreate,
    ) {
        let Ok(mut state) = self.lock(Op::Create) else {
            return reply.error(Errno::EIO);
        };
        let attr = new_attr(FileType::RegularFile, new_perm(mode, umask), owner, 0);
        match state.create_node(parent, name, attr).map(|vino| vino.attr()) {
            Ok(attr) => reply.created(&TTL, &attr, Generation(0), FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE),
            Err(err) => reply.error(err),
        }
    }

    fn ioctl(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _flags: fuser::IoctlFlags,
        cmd: u32,
        in_data: &[u8],
        _out_size: u32,
        reply: fuser::ReplyIoctl,
    ) {
        match cmd {
            TREES_FORK => self.fork_ioctl(ino, in_data, reply),
            TREES_STATS => self.stats_ioctl(in_data, reply),
            _ => reply.error(Errno::ENOTTY),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::collection::vec;
    use proptest::prelude::*;
    use proptest::sample::Index;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_STORE: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        state: State,
        path: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let id = NEXT_STORE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("trees-test-{}-{id}", std::process::id()));
            let state = State::new(&path).unwrap();
            Fixture { state, path }
        }

        fn forked(data: &[u8]) -> (Self, INodeNo, INodeNo) {
            let mut fixture = Fixture::new();
            let state = &mut fixture.state;
            let attr = new_attr(FileType::RegularFile, 0o644, Owner { uid: 0, gid: 0 }, 0);
            let parent = create(state, INodeNo::ROOT, "file", attr);
            state.write(parent, 0, data).unwrap();
            state.fork(INodeNo::ROOT, OsStr::new("child"), 0).unwrap();
            let child_root = state.lookup(INodeNo::ROOT, OsStr::new("child")).unwrap().ino;
            let child = state.lookup(child_root, OsStr::new("file")).unwrap().ino;
            (fixture, parent, child)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn create(state: &mut State, parent: INodeNo, name: &str, attr: FileAttr) -> INodeNo {
        INodeNo(state.create_node(parent, OsStr::new(name), attr).unwrap().ino.0)
    }

    fn attr(state: &State, ino: INodeNo) -> FileAttr {
        state.inode_mappings.resolve(VirtualIno(ino.0)).unwrap().attr()
    }

    #[test]
    fn cow_isolation() {
        let (mut fixture, parent, child) = Fixture::forked(b"base");
        let state = &mut fixture.state;
        assert_eq!(state.read(parent, 0, 64).unwrap(), b"base");
        assert_eq!(state.read(child, 0, 64).unwrap(), b"base");

        state.write(child, 0, b"kid").unwrap();
        assert_eq!(state.read(parent, 0, 64).unwrap(), b"base");
        assert_eq!(state.read(child, 0, 64).unwrap(), b"kide");

        state.write(parent, 0, b"parent").unwrap();
        assert_eq!(state.read(parent, 0, 64).unwrap(), b"parent");
        assert_eq!(state.read(child, 0, 64).unwrap(), b"kide");
    }

    fn names(state: &State, dir: INodeNo) -> Vec<Vec<u8>> {
        state.read_dir(state.inode_mappings.resolve(VirtualIno(dir.0)).unwrap()).unwrap().into_keys().collect()
    }

    #[test]
    fn cow_isolation_dirs() {
        let (mut fixture, _, _) = Fixture::forked(b"base");
        let state = &mut fixture.state;
        let attr = new_attr(FileType::RegularFile, 0o644, Owner { uid: 0, gid: 0 }, 0);
        let parent = INodeNo::ROOT;
        let child = state.lookup(parent, OsStr::new("child")).unwrap().ino;
        assert_eq!(names(state, parent), [b"child".as_slice(), b"file"]);
        assert_eq!(names(state, child), [b"file".as_slice()]);

        state.create_node(child, OsStr::new("new"), attr).unwrap();
        state.rename(child, OsStr::new("file"), child, OsStr::new("moved"), RenameFlags::empty()).unwrap();
        assert_eq!(names(state, parent), [b"child".as_slice(), b"file"]);
        assert_eq!(names(state, child), [b"moved".as_slice(), b"new"]);

        state.create_node(parent, OsStr::new("other"), attr).unwrap();
        state.remove(parent, OsStr::new("file"), Removal::File).unwrap();
        assert_eq!(names(state, parent), [b"child".as_slice(), b"other"]);
        assert_eq!(names(state, child), [b"moved".as_slice(), b"new"]);
        let moved = state.lookup(child, OsStr::new("moved")).unwrap().ino;
        assert_eq!(state.read(moved, 0, 64).unwrap(), b"base");
    }

    #[test]
    fn cow_isolation_attrs() {
        let (mut fixture, parent, child) = Fixture::forked(b"base");
        let state = &mut fixture.state;
        let perm_size = |state: &State, ino| {
            let attr = attr(state, ino);
            (attr.perm, attr.size)
        };
        assert_eq!(perm_size(state, parent), (0o644, 4));
        assert_eq!(perm_size(state, child), (0o644, 4));

        state.set_attr(child, Some(0o600), None, None, Some(2), None, None).unwrap();
        assert_eq!(perm_size(state, parent), (0o644, 4));
        assert_eq!(perm_size(state, child), (0o600, 2));

        state.set_attr(parent, Some(0o640), None, None, Some(8), None, None).unwrap();
        assert_eq!(perm_size(state, parent), (0o640, 8));
        assert_eq!(perm_size(state, child), (0o600, 2));
    }

    #[test]
    fn hardlinks() {
        let mut fixture = Fixture::new();
        let state = &mut fixture.state;
        let root = INodeNo::ROOT;
        let file = new_attr(FileType::RegularFile, 0o644, Owner { uid: 0, gid: 0 }, 0);
        let a = create(state, root, "a", file);
        state.write(a, 0, b"one").unwrap();
        let b = state.link(a, root, OsStr::new("b")).unwrap().ino;
        assert_eq!(a.0, b.0);
        assert_eq!(attr(state, a).nlink, 2);

        state.write(a, 0, b"two").unwrap();
        assert_eq!(state.read(b, 0, 64).unwrap(), b"two");
        state.write(b, 0, b"six").unwrap();
        assert_eq!(state.read(a, 0, 64).unwrap(), b"six");

        state.remove(root, OsStr::new("a"), Removal::File).unwrap();
        assert!(state.lookup(root, OsStr::new("a")).is_err());
        assert_eq!(state.read(b, 0, 64).unwrap(), b"six");
        assert_eq!(attr(state, b).nlink, 1);
    }

    #[test]
    fn fork_hardlinks() {
        let mut fixture = Fixture::new();
        let state = &mut fixture.state;
        let root = INodeNo::ROOT;
        let attr = new_attr(FileType::RegularFile, 0o644, Owner { uid: 0, gid: 0 }, 0);
        let a = create(state, root, "a", attr);
        state.write(a, 0, b"one").unwrap();
        let b = state.link(a, root, OsStr::new("b")).unwrap().ino;
        state.fork(root, OsStr::new("child"), 0).unwrap();
        let child_root = state.lookup(root, OsStr::new("child")).unwrap().ino;
        let child_a = state.lookup(child_root, OsStr::new("a")).unwrap().ino;
        let child_b = state.lookup(child_root, OsStr::new("b")).unwrap().ino;

        state.write(child_a, 0, b"two").unwrap();
        assert_eq!(state.read(child_b, 0, 64).unwrap(), b"two");
        assert_eq!(state.read(a, 0, 64).unwrap(), b"one");
        assert_eq!(state.read(b, 0, 64).unwrap(), b"one");
    }

    #[test]
    fn cow_truncate() {
        let (len, cut) = (5 * block_size() / 2, 3 * block_size() / 2);
        let data: Vec<u8> = (0..len).map(|i| (i % 251 + 1) as u8).collect();
        let (mut fixture, parent, child) = Fixture::forked(&data);
        let state = &mut fixture.state;

        state.set_attr(child, None, None, None, Some(cut), None, None).unwrap();
        state.set_attr(child, None, None, None, Some(len), None, None).unwrap();
        let mut child_expected = data.clone();
        child_expected[cut as usize..].fill(0);
        assert_eq!(state.read(child, 0, u32::MAX).unwrap(), child_expected);
        assert_eq!(state.read(parent, 0, u32::MAX).unwrap(), data);

        state.set_attr(parent, None, None, None, Some(block_size() / 2), None, None).unwrap();
        state.set_attr(parent, None, None, None, Some(len), None, None).unwrap();
        let mut parent_expected = data.clone();
        parent_expected[(block_size() / 2) as usize..].fill(0);
        assert_eq!(state.read(parent, 0, u32::MAX).unwrap(), parent_expected);
        assert_eq!(state.read(child, 0, u32::MAX).unwrap(), child_expected);
    }

    #[test]
    fn cow_shares_blocks() {
        let data: Vec<u8> = (0..10 * block_size()).map(|i| (i % 251 + 1) as u8).collect();
        let (mut fixture, parent, child) = Fixture::forked(&data);
        let state = &mut fixture.state;
        let offsets = |state: &State, ino: INodeNo| -> Vec<Option<u64>> {
            let inode = state.inode_mappings.resolve(VirtualIno(ino.0)).unwrap().inode();
            inode.blocks.iter().map(|block| block.as_ref().map(|block| block.offset)).collect()
        };
        let end = |state: &State| state.store.alloc.ranges().end;
        let shared = offsets(state, parent);
        assert_eq!(offsets(state, child), shared);

        let before = end(state);
        state.write(child, 3 * block_size() + 7, b"x").unwrap();
        assert_eq!(end(state) - before, block_size());
        assert_eq!(offsets(state, parent), shared);
        let written = offsets(state, child);
        let changed: Vec<usize> = (0..shared.len()).filter(|&index| written[index] != shared[index]).collect();
        assert_eq!(changed, [3]);
    }

    #[test]
    fn unshared_writes_reuse_backing_inode() {
        let mut fixture = Fixture::new();
        let state = &mut fixture.state;
        let attr = new_attr(FileType::RegularFile, 0o644, Owner { uid: 0, gid: 0 }, 0);
        let file = create(state, INodeNo::ROOT, "file", attr);
        state.write(file, 0, b"x").unwrap();
        let backing = |state: &State| Arc::as_ptr(&state.inode_mappings.resolve(VirtualIno(file.0)).unwrap().inode());
        let (before, end) = (backing(state), state.store.alloc.ranges().end);
        for offset in 0..8 {
            state.write(file, offset, b"x").unwrap();
        }
        assert_eq!(backing(state), before);
        assert_eq!(state.store.alloc.ranges().end, end);
    }

    #[derive(Clone, Debug)]
    enum Op {
        Write { tree: Index, file: Index, offset: u64, data: Vec<u8> },
        Truncate { tree: Index, file: Index, size: u64 },
        Fork { tree: Index },
    }

    struct Tree {
        snapshot: SnapshotID,
        files: Vec<INodeNo>,
        contents: Vec<Vec<u8>>,
    }

    const NAMES: [&str; 2] = ["a", "b"];

    fn op() -> impl Strategy<Value = Op> {
        let span = 3 * block_size();
        prop_oneof![
            4 => (any::<Index>(), any::<Index>(), 0..span, vec(1..=u8::MAX, 1..2 * block_size() as usize))
                .prop_map(|(tree, file, offset, data)| Op::Write { tree, file, offset, data }),
            2 => (any::<Index>(), any::<Index>(), 0..span)
                .prop_map(|(tree, file, size)| Op::Truncate { tree, file, size }),
            1 => any::<Index>().prop_map(|tree| Op::Fork { tree }),
        ]
    }

    fn apply(state: &mut State, trees: &mut Vec<Tree>, op: Op) {
        match op {
            Op::Write { tree, file, offset, data } => {
                let index = tree.index(trees.len());
                let tree = &mut trees[index];
                let file = file.index(NAMES.len());
                state.write(tree.files[file], offset, &data).unwrap();
                let (start, end) = (offset as usize, offset as usize + data.len());
                let model = &mut tree.contents[file];
                model.resize(model.len().max(end), 0);
                model[start..end].copy_from_slice(&data);
            }
            Op::Truncate { tree, file, size } => {
                let index = tree.index(trees.len());
                let tree = &mut trees[index];
                let file = file.index(NAMES.len());
                state.set_attr(tree.files[file], None, None, None, Some(size), None, None).unwrap();
                tree.contents[file].resize(size as usize, 0);
            }
            Op::Fork { tree } => {
                let source = &trees[tree.index(trees.len())];
                let (parent, contents) = (source.snapshot, source.contents.clone());
                let name = format!("fork{}", trees.len());
                let snapshot = state.fork(INodeNo::ROOT, OsStr::new(&name), parent).unwrap();
                let root = state.lookup(INodeNo::ROOT, OsStr::new(&name)).unwrap().ino;
                let files = NAMES
                    .iter()
                    .map(|name| state.lookup(root, OsStr::new(name)).unwrap().ino)
                    .collect();
                trees.push(Tree { snapshot, files, contents });
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        #[test]
        fn matches_model(ops in vec(op(), 1..48)) {
            let mut fixture = Fixture::new();
            let state = &mut fixture.state;
            let file = new_attr(FileType::RegularFile, 0o644, Owner { uid: 0, gid: 0 }, 0);
            let files = NAMES
                .iter()
                .map(|name| create(state, INodeNo::ROOT, name, file))
                .collect();
            let mut trees = vec![Tree { snapshot: 0, files, contents: vec![Vec::new(); NAMES.len()] }];
            for op in ops {
                apply(state, &mut trees, op);
                for tree in &trees {
                    for (&ino, model) in tree.files.iter().zip(&tree.contents) {
                        prop_assert_eq!(&state.read(ino, 0, u32::MAX).unwrap(), model);
                        prop_assert_eq!(attr(state, ino).size, model.len() as u64);
                    }
                }
            }
        }
    }
}
