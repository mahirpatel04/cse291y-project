use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::ops::Range;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use fuser::{
    BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, LockOwner, MountOption, OpenFlags, Owner, RenameFlags, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyWrite, Request,
    TimeOrNow, WriteFlags,
};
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BackingIno(u64);

pub type SnapshotID = u64;
type Tag = u64;

const BLOCK_SIZE: u64 = 4096;
const NAME_MAX: usize = 255;
const TTL: Duration = Duration::from_secs(1);
const ROOT_VINO: VirtualIno = VirtualIno(1);
const SNAPSHOT_SHIFT: u32 = 40;
const VINO_MASK: u64 = (1 << SNAPSHOT_SHIFT) - 1;
const MAX_SNAPSHOT: SnapshotID = (1 << (u64::BITS - SNAPSHOT_SHIFT)) - 2;

const S_IFMT: u32 = libc::S_IFMT as u32;
const S_IFREG: u32 = libc::S_IFREG as u32;
const S_IFIFO: u32 = libc::S_IFIFO as u32;
const S_IFSOCK: u32 = libc::S_IFSOCK as u32;
const S_IFCHR: u32 = libc::S_IFCHR as u32;
const S_IFBLK: u32 = libc::S_IFBLK as u32;

#[cfg(target_os = "linux")]
const NO_REPLACE: RenameFlags = RenameFlags::RENAME_NOREPLACE;
#[cfg(target_os = "macos")]
const NO_REPLACE: RenameFlags = RenameFlags::RENAME_EXCL;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const NO_REPLACE: RenameFlags = RenameFlags::empty();

#[derive(Clone, Copy, Debug)]
struct Block {
    offset: u64, // use pread/pwrite here to access the underlying filesystem via file
    tag: Tag,
}

#[derive(Clone, Copy, Debug)]
struct Attr {
    kind: FileType,
    perm: u16,
    nlink: u32,
    uid: u32,
    gid: u32,
    rdev: u32,
    size: u64,
    atime: SystemTime,
    mtime: SystemTime,
    ctime: SystemTime,
}

impl Attr {
    fn new(kind: FileType, perm: u16, owner: Owner, rdev: u32) -> Self {
        let now = SystemTime::now();
        Attr {
            kind,
            perm,
            nlink: match kind {
                FileType::Directory => 2,
                _ => 1,
            },
            uid: owner.uid,
            gid: owner.gid,
            rdev,
            size: 0,
            atime: now,
            mtime: now,
            ctime: now,
        }
    }

    fn to_fuse(&self, ino: INodeNo) -> FileAttr {
        FileAttr {
            ino,
            size: self.size,
            blocks: self.size.div_ceil(512),
            atime: self.atime,
            mtime: self.mtime,
            ctime: self.ctime,
            crtime: self.ctime,
            kind: self.kind,
            perm: self.perm,
            nlink: self.nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: self.rdev,
            blksize: BLOCK_SIZE as u32,
            flags: 0,
        }
    }
}

struct AttrChange {
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    size: Option<u64>,
    atime: Option<TimeOrNow>,
    mtime: Option<TimeOrNow>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct DirEntry {
    ino: VirtualIno,
    kind: FileType,
}

type Directory = BTreeMap<Vec<u8>, DirEntry>;
type Listing = (INodeNo, FileType, OsString);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Mount,
    Node(SnapshotID, VirtualIno),
}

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
    tag: Tag,
    inode_mappings: im::HashMap<VirtualIno, BackingIno>, // virtual inode -> backing inodes
    // why indirection for these inodes?
    // we need to clone our "virtual inodes" when an agent makes a new directory it still needs to make new "inodes"
    // but we can lazily allocate the fuse inodes until something maeks an actual change
    // this is the cow part (along with the blocks part)

}

#[derive(Clone, Debug)]
struct InodeBlock {
    tag: Tag,
    attr: Attr,
    // store vec blocks?
    blocks: Vec<Option<Block>>,
}

struct Store {
    file: File,
    len: u64,
}

impl Store {
    fn read(&self, block: &Block, within: u64, buf: &mut [u8]) -> Result<()> {
        Ok(self.file.read_exact_at(buf, block.offset + within)?)
    }

    fn write(&self, block: &Block, within: u64, data: &[u8]) -> Result<()> {
        Ok(self.file.write_all_at(data, block.offset + within)?)
    }

    fn append(&mut self, tag: Tag, data: &[u8]) -> Result<Block> {
        let block = Block { offset: self.len, tag };
        self.file.write_all_at(data, block.offset)?;
        self.len += BLOCK_SIZE;
        Ok(block)
    }
}

struct TreesFS {
    // what do we need to check?

    // global mapping from inode to virtual block
    // inode_block_mappings: HashMap<INode, Block>
    root_snapshot: SnapshotID,
    snapshots: BTreeMap<SnapshotID, Snapshot>,
    inodes: HashMap<BackingIno, InodeBlock>, // real inode -> real inode block?
    store: Store,
    owner: Owner,
    next_snapshot: SnapshotID,
    next_tag: Tag,
    next_vino: u64,
    next_backing: u64,

    // keep track of snapshots
}

fn bump(counter: &mut u64) -> u64 {
    let value = *counter;
    *counter += 1;
    value
}

fn encode(snap: SnapshotID, vino: VirtualIno) -> INodeNo {
    INodeNo(((snap + 1) << SNAPSHOT_SHIFT) | vino.0)
}

fn decode(ino: INodeNo) -> Result<Target> {
    match (ino == INodeNo::ROOT, ino.0 >> SNAPSHOT_SHIFT) {
        (true, _) => Ok(Target::Mount),
        (false, 0) => Err(Errno::ENOENT),
        (false, high) => Ok(Target::Node(high - 1, VirtualIno(ino.0 & VINO_MASK))),
    }
}

fn node(target: Target) -> Result<(SnapshotID, VirtualIno)> {
    match target {
        Target::Mount => Err(Errno::EPERM),
        Target::Node(snap, vino) => Ok((snap, vino)),
    }
}

fn entry_name(name: &OsStr) -> Result<Vec<u8>> {
    match name.len() {
        0 => Err(Errno::EINVAL),
        len if len > NAME_MAX => Err(Errno::ENAMETOOLONG),
        _ => Ok(name.as_bytes().to_vec()),
    }
}

fn perm(mode: u32, umask: u32) -> u16 {
    (mode & !umask & 0o7777) as u16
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

fn no_replace(flags: RenameFlags) -> Result<bool> {
    match flags.difference(NO_REPLACE).is_empty() {
        true => Ok(flags.contains(NO_REPLACE)),
        false => Err(Errno::EINVAL),
    }
}

fn to_io(err: Errno) -> io::Error {
    io::Error::from_raw_os_error(err.code())
}

struct Span {
    index: usize,
    within: u64,
    range: Range<usize>,
}

fn spans(offset: u64, len: usize) -> impl Iterator<Item = Span> {
    let end = offset + len as u64;
    let first = offset / BLOCK_SIZE;
    let last = match len {
        0 => first,
        _ => end.div_ceil(BLOCK_SIZE),
    };
    (first..last).map(move |index| {
        let block_start = index * BLOCK_SIZE;
        let start = offset.max(block_start);
        let stop = end.min(block_start + BLOCK_SIZE);
        Span {
            index: index as usize,
            within: start - block_start,
            range: (start - offset) as usize..(stop - offset) as usize,
        }
    })
}

fn write_block(
    store: &mut Store,
    slot: &mut Option<Block>,
    tag: Tag,
    within: u64,
    chunk: &[u8],
) -> Result<()> {
    *slot = Some(match *slot {
        Some(block) if block.tag == tag => {
            store.write(&block, within, chunk)?;
            block
        }
        existing => {
            let mut buf = vec![0; BLOCK_SIZE as usize];
            match existing {
                Some(block) if (chunk.len() as u64) < BLOCK_SIZE => store.read(&block, 0, &mut buf)?,
                _ => (),
            }
            let start = within as usize;
            buf[start..start + chunk.len()].copy_from_slice(chunk);
            store.append(tag, &buf)?
        }
    });
    Ok(())
}

impl TreesFS {
    fn new(store_path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(store_path)?;
        let meta = file.metadata()?;
        let owner = Owner { uid: meta.uid(), gid: meta.gid() };
        let root = Snapshot {
            id: 0,
            parent: None,
            children: Vec::new(),
            tag: 0,
            inode_mappings: im::HashMap::new(),
        };
        let mut fs = TreesFS {
            root_snapshot: root.id,
            snapshots: BTreeMap::from([(root.id, root)]),
            inodes: HashMap::new(),
            store: Store { file, len: 0 },
            owner,
            next_snapshot: 1,
            next_tag: 1,
            next_vino: ROOT_VINO.0 + 1,
            next_backing: 0,
        };
        fs.insert_inode(fs.root_snapshot, ROOT_VINO, Attr::new(FileType::Directory, 0o755, owner, 0))
            .map_err(to_io)?;
        Ok(fs)
    }

    fn snapshot(&self, snap: SnapshotID) -> Result<&Snapshot> {
        self.snapshots.get(&snap).ok_or(Errno::ENOENT)
    }

    fn fresh_vino(&mut self) -> Result<VirtualIno> {
        (self.next_vino <= VINO_MASK)
            .then(|| VirtualIno(bump(&mut self.next_vino)))
            .ok_or(Errno::ENOSPC)
    }

    fn fork(&mut self, parent: SnapshotID) -> Result<SnapshotID> {
        self.snapshot(parent)?;
        let id = (self.next_snapshot <= MAX_SNAPSHOT)
            .then(|| bump(&mut self.next_snapshot))
            .ok_or(Errno::ENOSPC)?;
        let child_tag = bump(&mut self.next_tag);
        let parent_tag = bump(&mut self.next_tag);
        let source = self.snapshots.get_mut(&parent).ok_or(Errno::ENOENT)?;
        source.tag = parent_tag;
        source.children.push(id);
        let child = Snapshot {
            id,
            parent: Some(parent),
            children: Vec::new(),
            tag: child_tag,
            inode_mappings: source.inode_mappings.clone(),
        };
        self.snapshots.insert(id, child);
        Ok(id)
    }

    fn insert_inode(&mut self, snap: SnapshotID, vino: VirtualIno, attr: Attr) -> Result<()> {
        let backing = BackingIno(bump(&mut self.next_backing));
        let snapshot = self.snapshots.get_mut(&snap).ok_or(Errno::ENOENT)?;
        self.inodes.insert(backing, InodeBlock { tag: snapshot.tag, attr, blocks: Vec::new() });
        snapshot.inode_mappings.insert(vino, backing);
        Ok(())
    }

    fn inode(&self, snap: SnapshotID, vino: VirtualIno) -> Result<&InodeBlock> {
        let backing = self.snapshot(snap)?.inode_mappings.get(&vino).ok_or(Errno::ENOENT)?;
        self.inodes.get(backing).ok_or(Errno::EIO)
    }

    fn own(&mut self, snap: SnapshotID, vino: VirtualIno) -> Result<BackingIno> {
        let snapshot = self.snapshots.get_mut(&snap).ok_or(Errno::ENOENT)?;
        let backing = *snapshot.inode_mappings.get(&vino).ok_or(Errno::ENOENT)?;
        let current = self.inodes.get(&backing).ok_or(Errno::EIO)?;
        match current.tag == snapshot.tag {
            true => Ok(backing),
            false => {
                let copy = InodeBlock { tag: snapshot.tag, ..current.clone() };
                let fresh = BackingIno(bump(&mut self.next_backing));
                self.inodes.insert(fresh, copy);
                snapshot.inode_mappings.insert(vino, fresh);
                Ok(fresh)
            }
        }
    }

    fn attr_mut(&mut self, snap: SnapshotID, vino: VirtualIno) -> Result<&mut Attr> {
        let backing = self.own(snap, vino)?;
        self.inodes.get_mut(&backing).map(|inode| &mut inode.attr).ok_or(Errno::EIO)
    }

    fn attr(&self, target: Target) -> Result<FileAttr> {
        match target {
            Target::Mount => Ok(FileAttr {
                nlink: 2 + self.snapshots.len() as u32,
                ..Attr::new(FileType::Directory, 0o555, self.owner, 0).to_fuse(INodeNo::ROOT)
            }),
            Target::Node(snap, vino) => Ok(self.inode(snap, vino)?.attr.to_fuse(encode(snap, vino))),
        }
    }

    fn read_data(&self, snap: SnapshotID, vino: VirtualIno, offset: u64, len: u64) -> Result<Vec<u8>> {
        let inode = self.inode(snap, vino)?;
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

    fn write_data(&mut self, snap: SnapshotID, vino: VirtualIno, offset: u64, data: &[u8]) -> Result<()> {
        let tag = self.snapshot(snap)?.tag;
        let end = offset.checked_add(data.len() as u64).ok_or(Errno::EFBIG)?;
        let backing = self.own(snap, vino)?;
        let inode = self.inodes.get_mut(&backing).ok_or(Errno::EIO)?;
        let needed = inode.blocks.len().max(end.div_ceil(BLOCK_SIZE) as usize);
        inode.blocks.resize(needed, None);
        for span in spans(offset, data.len()) {
            let chunk = &data[span.range];
            write_block(&mut self.store, &mut inode.blocks[span.index], tag, span.within, chunk)?;
        }
        let now = SystemTime::now();
        inode.attr.size = inode.attr.size.max(end);
        inode.attr.mtime = now;
        inode.attr.ctime = now;
        Ok(())
    }

    fn truncate(&mut self, snap: SnapshotID, vino: VirtualIno, size: u64) -> Result<()> {
        let tag = self.snapshot(snap)?.tag;
        let backing = self.own(snap, vino)?;
        let inode = self.inodes.get_mut(&backing).ok_or(Errno::EIO)?;
        inode.blocks.truncate(size.div_ceil(BLOCK_SIZE) as usize);
        let tail = size % BLOCK_SIZE;
        match inode.blocks.get_mut((size / BLOCK_SIZE) as usize) {
            Some(slot) if tail > 0 && slot.is_some() => {
                let zeros = vec![0; (BLOCK_SIZE - tail) as usize];
                write_block(&mut self.store, slot, tag, tail, &zeros)?
            }
            _ => (),
        }
        let now = SystemTime::now();
        inode.attr.size = size;
        inode.attr.mtime = now;
        inode.attr.ctime = now;
        Ok(())
    }

    fn read_dir(&self, snap: SnapshotID, vino: VirtualIno) -> Result<Directory> {
        let inode = self.inode(snap, vino)?;
        match inode.attr.kind {
            FileType::Directory => (),
            _ => return Err(Errno::ENOTDIR),
        }
        match self.read_data(snap, vino, 0, inode.attr.size)?.as_slice() {
            [] => Ok(Directory::new()),
            bytes => postcard::from_bytes(bytes).map_err(|_| Errno::EIO),
        }
    }

    fn write_dir(&mut self, snap: SnapshotID, vino: VirtualIno, dir: &Directory) -> Result<()> {
        let bytes = postcard::to_allocvec(dir).map_err(|_| Errno::EIO)?;
        self.write_data(snap, vino, 0, &bytes)?;
        self.truncate(snap, vino, bytes.len() as u64)
    }

    fn lookup(&self, parent: Target, name: &OsStr) -> Result<FileAttr> {
        match parent {
            Target::Mount => {
                let snap = name.to_str().and_then(|id| id.parse().ok()).ok_or(Errno::ENOENT)?;
                self.snapshot(snap)?;
                self.attr(Target::Node(snap, ROOT_VINO))
            }
            Target::Node(snap, dir) => {
                let entry = self.read_dir(snap, dir)?.get(name.as_bytes()).copied().ok_or(Errno::ENOENT)?;
                self.attr(Target::Node(snap, entry.ino))
            }
        }
    }

    fn list(&self, target: Target) -> Result<Vec<Listing>> {
        let dots = |this: INodeNo, up: INodeNo| {
            [(this, "."), (up, "..")].map(|(ino, name)| (ino, FileType::Directory, OsString::from(name)))
        };
        match target {
            Target::Mount => Ok(dots(INodeNo::ROOT, INodeNo::ROOT)
                .into_iter()
                .chain(self.snapshots.keys().map(|&id| {
                    (encode(id, ROOT_VINO), FileType::Directory, OsString::from(id.to_string()))
                }))
                .collect()),
            Target::Node(snap, dir) => {
                let this = encode(snap, dir);
                let up = match dir == ROOT_VINO {
                    true => INodeNo::ROOT,
                    false => this,
                };
                Ok(dots(this, up)
                    .into_iter()
                    .chain(self.read_dir(snap, dir)?.into_iter().map(|(name, entry)| {
                        (encode(snap, entry.ino), entry.kind, OsString::from_vec(name))
                    }))
                    .collect())
            }
        }
    }

    fn create_node(&mut self, parent: Target, name: &OsStr, attr: Attr) -> Result<Target> {
        let (snap, dir) = node(parent)?;
        let mut entries = self.read_dir(snap, dir)?;
        let Entry::Vacant(slot) = entries.entry(entry_name(name)?) else {
            return Err(Errno::EEXIST);
        };
        let vino = self.fresh_vino()?;
        self.insert_inode(snap, vino, attr)?;
        slot.insert(DirEntry { ino: vino, kind: attr.kind });
        self.write_dir(snap, dir, &entries)?;
        match attr.kind {
            FileType::Directory => self.attr_mut(snap, dir)?.nlink += 1,
            _ => (),
        }
        Ok(Target::Node(snap, vino))
    }

    fn drop_link(&mut self, snap: SnapshotID, dir: VirtualIno, entry: DirEntry) -> Result<()> {
        match entry.kind {
            FileType::Directory => {
                self.attr_mut(snap, entry.ino)?.nlink = 0;
                let parent = self.attr_mut(snap, dir)?;
                parent.nlink = parent.nlink.saturating_sub(1);
            }
            _ => {
                let attr = self.attr_mut(snap, entry.ino)?;
                attr.nlink = attr.nlink.saturating_sub(1);
                attr.ctime = SystemTime::now();
            }
        }
        Ok(())
    }

    fn ensure_removable(&self, snap: SnapshotID, entry: DirEntry, removal: Removal) -> Result<()> {
        match (entry.kind, removal) {
            (FileType::Directory, Removal::Directory) => match self.read_dir(snap, entry.ino)?.is_empty() {
                true => Ok(()),
                false => Err(Errno::ENOTEMPTY),
            },
            (FileType::Directory, Removal::File) => Err(Errno::EISDIR),
            (_, Removal::Directory) => Err(Errno::ENOTDIR),
            (_, Removal::File) => Ok(()),
        }
    }

    fn remove(&mut self, parent: Target, name: &OsStr, removal: Removal) -> Result<()> {
        let (snap, dir) = node(parent)?;
        let mut entries = self.read_dir(snap, dir)?;
        let entry = entries.remove(name.as_bytes()).ok_or(Errno::ENOENT)?;
        self.ensure_removable(snap, entry, removal)?;
        self.write_dir(snap, dir, &entries)?;
        self.drop_link(snap, dir, entry)
    }

    fn rename(
        &mut self,
        parent: Target,
        name: &OsStr,
        newparent: Target,
        newname: &OsStr,
        flags: RenameFlags,
    ) -> Result<()> {
        let no_replace = no_replace(flags)?;
        let ((snap, from), (to_snap, to)) = (node(parent)?, node(newparent)?);
        match snap == to_snap {
            true => (),
            false => return Err(Errno::EXDEV),
        }
        let key = entry_name(newname)?;
        let mut source = self.read_dir(snap, from)?;
        let entry = source.remove(name.as_bytes()).ok_or(Errno::ENOENT)?;
        let mut dest = match from == to {
            true => std::mem::take(&mut source),
            false => self.read_dir(snap, to)?,
        };
        let replaced = dest.get(&key).copied();
        match (replaced, no_replace) {
            (Some(_), true) => return Err(Errno::EEXIST),
            (Some(old), false) if old.ino == entry.ino => return Ok(()),
            (Some(old), false) => match (entry.kind, old.kind) {
                (FileType::Directory, FileType::Directory) => self.ensure_removable(snap, old, Removal::Directory)?,
                (FileType::Directory, _) => return Err(Errno::ENOTDIR),
                (_, FileType::Directory) => return Err(Errno::EISDIR),
                _ => (),
            },
            (None, _) => (),
        }
        dest.insert(key, entry);
        match from == to {
            true => self.write_dir(snap, to, &dest)?,
            false => {
                self.write_dir(snap, from, &source)?;
                self.write_dir(snap, to, &dest)?;
            }
        }
        match replaced {
            Some(old) => self.drop_link(snap, to, old)?,
            None => (),
        }
        match (entry.kind, from == to) {
            (FileType::Directory, false) => {
                let old_parent = self.attr_mut(snap, from)?;
                old_parent.nlink = old_parent.nlink.saturating_sub(1);
                self.attr_mut(snap, to)?.nlink += 1;
            }
            _ => (),
        }
        self.attr_mut(snap, entry.ino)?.ctime = SystemTime::now();
        Ok(())
    }

    fn link(&mut self, target: Target, newparent: Target, newname: &OsStr) -> Result<FileAttr> {
        let ((snap, vino), (dir_snap, dir)) = (node(target)?, node(newparent)?);
        match snap == dir_snap {
            true => (),
            false => return Err(Errno::EXDEV),
        }
        let kind = self.inode(snap, vino)?.attr.kind;
        match kind {
            FileType::Directory => return Err(Errno::EPERM),
            _ => (),
        }
        let mut entries = self.read_dir(snap, dir)?;
        let Entry::Vacant(slot) = entries.entry(entry_name(newname)?) else {
            return Err(Errno::EEXIST);
        };
        slot.insert(DirEntry { ino: vino, kind });
        self.write_dir(snap, dir, &entries)?;
        let attr = self.attr_mut(snap, vino)?;
        attr.nlink += 1;
        attr.ctime = SystemTime::now();
        self.attr(target)
    }

    fn set_attr(&mut self, target: Target, change: AttrChange) -> Result<FileAttr> {
        let (snap, vino) = node(target)?;
        match (change.size, self.inode(snap, vino)?.attr.kind) {
            (None, _) => (),
            (Some(size), FileType::RegularFile) => self.truncate(snap, vino, size)?,
            (Some(_), FileType::Directory) => return Err(Errno::EISDIR),
            (Some(_), _) => return Err(Errno::EINVAL),
        }
        let now = SystemTime::now();
        let attr = self.attr_mut(snap, vino)?;
        attr.perm = change.mode.map_or(attr.perm, |mode| (mode & 0o7777) as u16);
        attr.uid = change.uid.unwrap_or(attr.uid);
        attr.gid = change.gid.unwrap_or(attr.gid);
        attr.atime = change.atime.map_or(attr.atime, |time| resolve_time(time, now));
        attr.mtime = change.mtime.map_or(attr.mtime, |time| resolve_time(time, now));
        attr.ctime = now;
        self.attr(target)
    }

    fn read(&self, target: Target, offset: u64, size: u32) -> Result<Vec<u8>> {
        let (snap, vino) = match target {
            Target::Mount => return Err(Errno::EISDIR),
            Target::Node(snap, vino) => (snap, vino),
        };
        match self.inode(snap, vino)?.attr.kind {
            FileType::Directory => Err(Errno::EISDIR),
            _ => self.read_data(snap, vino, offset, size as u64),
        }
    }

    fn write(&mut self, target: Target, offset: u64, data: &[u8]) -> Result<u32> {
        let (snap, vino) = match target {
            Target::Mount => return Err(Errno::EISDIR),
            Target::Node(snap, vino) => (snap, vino),
        };
        match self.inode(snap, vino)?.attr.kind {
            FileType::Directory => Err(Errno::EISDIR),
            _ => self.write_data(snap, vino, offset, data).map(|()| data.len() as u32),
        }
    }

    fn readlink(&self, target: Target) -> Result<Vec<u8>> {
        let (snap, vino) = node(target)?;
        let inode = self.inode(snap, vino)?;
        match inode.attr.kind {
            FileType::Symlink => self.read_data(snap, vino, 0, inode.attr.size),
            _ => Err(Errno::EINVAL),
        }
    }

    fn symlink(&mut self, parent: Target, name: &OsStr, dest: &Path, owner: Owner) -> Result<FileAttr> {
        let target = self.create_node(parent, name, Attr::new(FileType::Symlink, 0o777, owner, 0))?;
        let (snap, vino) = node(target)?;
        self.write_data(snap, vino, 0, dest.as_os_str().as_bytes())?;
        self.attr(target)
    }

    fn import(&mut self, snap: SnapshotID, dir: VirtualIno, host: &Path) -> Result<()> {
        for entry in fs::read_dir(host)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            let kind = FileType::from_std(meta.file_type()).ok_or(Errno::EIO)?;
            let owner = Owner { uid: meta.uid(), gid: meta.gid() };
            let attr = Attr::new(kind, (meta.mode() & 0o7777) as u16, owner, meta.rdev() as u32);
            let (_, vino) = node(self.create_node(Target::Node(snap, dir), &entry.file_name(), attr)?)?;
            let path = entry.path();
            match kind {
                FileType::Directory => self.import(snap, vino, &path)?,
                FileType::RegularFile => self.write_data(snap, vino, 0, &fs::read(&path)?)?,
                FileType::Symlink => self.write_data(snap, vino, 0, fs::read_link(&path)?.as_os_str().as_bytes())?,
                FileType::NamedPipe | FileType::CharDevice | FileType::BlockDevice | FileType::Socket => (),
            }
            let attr = self.attr_mut(snap, vino)?;
            attr.atime = meta.accessed()?;
            attr.mtime = meta.modified()?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct TreesMount(Arc<Mutex<TreesFS>>);

impl TreesMount {
    pub fn new(store_path: &Path, source: Option<&Path>) -> io::Result<Self> {
        let mut fs = TreesFS::new(store_path)?;
        match source {
            Some(host) => fs.import(fs.root_snapshot, ROOT_VINO, host).map_err(to_io)?,
            None => (),
        }
        Ok(TreesMount(Arc::new(Mutex::new(fs))))
    }

    fn with<T>(&self, op: impl FnOnce(&mut TreesFS) -> Result<T>) -> Result<T> {
        let mut fs = self.0.lock().map_err(|_| Errno::EIO)?;
        op(&mut fs)
    }

    pub fn root_snapshot(&self) -> io::Result<SnapshotID> {
        self.with(|fs| Ok(fs.root_snapshot)).map_err(to_io)
    }

    pub fn fork(&self, parent: SnapshotID) -> io::Result<SnapshotID> {
        self.with(|fs| fs.fork(parent)).map_err(to_io)
    }

    pub fn mount(&self, mountpoint: &Path) -> io::Result<BackgroundSession> {
        let config = Config {
            mount_options: vec![MountOption::FSName("trees".into()), MountOption::DefaultPermissions],
            ..Config::default()
        };
        fuser::spawn_mount(self.clone(), mountpoint, &config)
    }
}

impl Filesystem for TreesMount {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.with(|fs| fs.lookup(decode(parent)?, name)) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(err) => reply.error(err),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.with(|fs| fs.attr(decode(ino)?)) {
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
        let change = AttrChange { mode, uid, gid, size, atime, mtime };
        match self.with(|fs| fs.set_attr(decode(ino)?, change)) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(err) => reply.error(err),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.with(|fs| fs.readlink(decode(ino)?)) {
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
        let created = self.with(|fs| {
            let attr = Attr::new(kind_of(mode)?, perm(mode, umask), owner, rdev);
            let target = fs.create_node(decode(parent)?, name, attr)?;
            fs.attr(target)
        });
        match created {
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
        let created = self.with(|fs| {
            let attr = Attr::new(FileType::Directory, perm(mode, umask), owner, 0);
            let target = fs.create_node(decode(parent)?, name, attr)?;
            fs.attr(target)
        });
        match created {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(err) => reply.error(err),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match self.with(|fs| fs.remove(decode(parent)?, name, Removal::File)) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match self.with(|fs| fs.remove(decode(parent)?, name, Removal::Directory)) {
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
        match self.with(|fs| fs.symlink(decode(parent)?, link_name, target, owner)) {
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
        match self.with(|fs| fs.rename(decode(parent)?, name, decode(newparent)?, newname, flags)) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err),
        }
    }

    fn link(&self, _req: &Request, ino: INodeNo, newparent: INodeNo, newname: &OsStr, reply: ReplyEntry) {
        match self.with(|fs| fs.link(decode(ino)?, decode(newparent)?, newname)) {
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
        match self.with(|fs| fs.read(decode(ino)?, offset, size)) {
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
        match self.with(|fs| fs.write(decode(ino)?, offset, data)) {
            Ok(written) => reply.written(written),
            Err(err) => reply.error(err),
        }
    }

    fn flush(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _lock_owner: LockOwner, reply: ReplyEmpty) {
        reply.ok();
    }

    fn fsync(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        reply.ok();
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        match self.with(|fs| fs.list(decode(ino)?)) {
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
        let created = self.with(|fs| {
            let attr = Attr::new(FileType::RegularFile, perm(mode, umask), owner, 0);
            let target = fs.create_node(decode(parent)?, name, attr)?;
            fs.attr(target)
        });
        match created {
            Ok(attr) => reply.created(&TTL, &attr, Generation(0), FileHandle(0), FopenFlags::empty()),
            Err(err) => reply.error(err),
        }
    }

    // need more functions here
}