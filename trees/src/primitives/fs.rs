use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::ops::Range;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use fuser::{
    BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, LockOwner, MountOption, OpenFlags, Owner, RenameFlags, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyWrite, Request,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BackingIno(u64);

pub type SnapshotID = u64;

const BLOCK_SIZE: u64 = 4096;
const NAME_MAX: usize = 255;
const TTL: Duration = Duration::from_secs(1);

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

#[derive(Clone, Copy, Debug)]
struct Block {
    offset: u64, // use pread/pwrite here to access the underlying filesystem via file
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
        blksize: BLOCK_SIZE as u32,
        flags: 0,
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct DirEntry {
    ino: VirtualIno,
    kind: FileType,
}

type Directory = BTreeMap<Vec<u8>, DirEntry>;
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
    root: VirtualIno,
}

#[derive(Clone, Debug)]
struct InodeBlock {
    attr: FileAttr,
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

    fn append(&mut self, data: &[u8]) -> Result<Block> {
        let block = Block { offset: self.len };
        self.file.write_all_at(data, block.offset)?;
        self.len += BLOCK_SIZE;
        Ok(block)
    }
}

pub struct TreesFS {
    // what do we need to check?

    // global mapping from inode to virtual block
    // inode_block_mappings: HashMap<INode, Block>
    state: Mutex<State>,

    // keep track of snapshots
}

struct State {
    snapshots: BTreeMap<SnapshotID, Snapshot>,
    inode_mappings: HashMap<VirtualIno, BackingIno>, // virtual inode -> backing inodes
    // why indirection for these inodes?
    // we need to clone our "virtual inodes" when an agent makes a new directory it still needs to make new "inodes"
    // but we can lazily allocate the fuse inodes until something maeks an actual change
    // this is the cow part (along with the blocks part)
    inodes: HashMap<BackingIno, InodeBlock>, // real inode -> real inode block?
    store: Store,
    next_snapshot: SnapshotID,
    next_vino: u64,
    next_backing: u64,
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

fn write_block(store: &mut Store, slot: &mut Option<Block>, within: u64, chunk: &[u8]) -> Result<()> {
    let mut buf = vec![0; BLOCK_SIZE as usize];
    match *slot {
        Some(block) if (chunk.len() as u64) < BLOCK_SIZE => store.read(&block, 0, &mut buf)?,
        _ => (),
    }
    let start = within as usize;
    buf[start..start + chunk.len()].copy_from_slice(chunk);
    *slot = Some(store.append(&buf)?);
    Ok(())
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
        let root_vino = VirtualIno(INodeNo::ROOT.0);
        let root = Snapshot {
            id: 0,
            parent: None,
            children: Vec::new(),
            root: root_vino,
        };
        let mut fs = State {
            snapshots: BTreeMap::from([(root.id, root)]),
            inode_mappings: HashMap::new(),
            inodes: HashMap::new(),
            store: Store { file, len: 0 },
            next_snapshot: 1,
            next_vino: root_vino.0 + 1,
            next_backing: 0,
        };
        fs.insert_inode(root_vino, new_attr(FileType::Directory, 0o755, owner, 0))
            .map_err(|err| io::Error::from_raw_os_error(err.code()))?;
        Ok(fs)
    }

    fn fresh_vino(&mut self) -> VirtualIno {
        let vino = VirtualIno(self.next_vino);
        self.next_vino += 1;
        vino
    }

    fn fork(&mut self, dir: INodeNo, name: &OsStr, parent: SnapshotID) -> Result<SnapshotID> {
        let dir = VirtualIno(dir.0);
        let mut entries = self.read_dir(dir)?;
        let Entry::Vacant(slot) = entries.entry(entry_name(name)?) else {
            return Err(Errno::EEXIST);
        };
        let source = self.snapshots.get(&parent).ok_or(Errno::ENOENT)?.root;
        let root = self.clone_tree(source, &mut HashMap::new())?;
        let id = self.next_snapshot;
        self.next_snapshot += 1;
        self.snapshots.get_mut(&parent).ok_or(Errno::ENOENT)?.children.push(id);
        self.snapshots.insert(id, Snapshot { id, parent: Some(parent), children: Vec::new(), root });
        slot.insert(DirEntry { ino: root, kind: FileType::Directory });
        self.write_dir(dir, &entries)?;
        self.attr_mut(dir)?.nlink += 1;
        Ok(id)
    }

    fn clone_tree(&mut self, vino: VirtualIno, seen: &mut HashMap<VirtualIno, VirtualIno>) -> Result<VirtualIno> {
        match seen.get(&vino) {
            Some(&fresh) => return Ok(fresh),
            None => (),
        }
        let backing = *self.inode_mappings.get(&vino).ok_or(Errno::ENOENT)?;
        let fresh = self.fresh_vino();
        seen.insert(vino, fresh);
        self.inode_mappings.insert(fresh, backing);
        match self.inodes.get(&backing).ok_or(Errno::EIO)?.attr.kind {
            FileType::Directory => {
                let mut entries = self.read_dir(vino)?;
                for entry in entries.values_mut() {
                    entry.ino = self.clone_tree(entry.ino, seen)?;
                }
                self.write_dir(fresh, &entries)?;
            }
            _ => (),
        }
        Ok(fresh)
    }

    fn insert_inode(&mut self, vino: VirtualIno, attr: FileAttr) -> Result<()> {
        let backing = BackingIno(self.next_backing);
        self.next_backing += 1;
        self.inodes.insert(backing, InodeBlock { attr, blocks: Vec::new() });
        self.inode_mappings.insert(vino, backing);
        Ok(())
    }

    fn inode(&self, vino: VirtualIno) -> Result<&InodeBlock> {
        let backing = self.inode_mappings.get(&vino).ok_or(Errno::ENOENT)?;
        self.inodes.get(backing).ok_or(Errno::EIO)
    }

    fn remap(&mut self, vino: VirtualIno) -> Result<BackingIno> {
        let copy = self.inode(vino)?.clone();
        let fresh = BackingIno(self.next_backing);
        self.next_backing += 1;
        self.inodes.insert(fresh, copy);
        self.inode_mappings.insert(vino, fresh);
        Ok(fresh)
    }

    fn attr_mut(&mut self, vino: VirtualIno) -> Result<&mut FileAttr> {
        let backing = self.remap(vino)?;
        self.inodes.get_mut(&backing).map(|inode| &mut inode.attr).ok_or(Errno::EIO)
    }

    fn attr(&self, ino: INodeNo) -> Result<FileAttr> {
        let attr = self.inode(VirtualIno(ino.0))?.attr;
        Ok(FileAttr { ino, blocks: attr.size.div_ceil(512), ..attr })
    }

    fn read_data(&self, vino: VirtualIno, offset: u64, len: u64) -> Result<Vec<u8>> {
        let inode = self.inode(vino)?;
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

    fn write_data(&mut self, vino: VirtualIno, offset: u64, data: &[u8]) -> Result<()> {
        let end = offset.checked_add(data.len() as u64).ok_or(Errno::EFBIG)?;
        let backing = self.remap(vino)?;
        let inode = self.inodes.get_mut(&backing).ok_or(Errno::EIO)?;
        let needed = inode.blocks.len().max(end.div_ceil(BLOCK_SIZE) as usize);
        inode.blocks.resize(needed, None);
        for span in spans(offset, data.len()) {
            let chunk = &data[span.range];
            write_block(&mut self.store, &mut inode.blocks[span.index], span.within, chunk)?;
        }
        let now = SystemTime::now();
        inode.attr.size = inode.attr.size.max(end);
        inode.attr.mtime = now;
        inode.attr.ctime = now;
        Ok(())
    }

    fn truncate(&mut self, vino: VirtualIno, size: u64) -> Result<()> {
        let backing = self.remap(vino)?;
        let inode = self.inodes.get_mut(&backing).ok_or(Errno::EIO)?;
        inode.blocks.truncate(size.div_ceil(BLOCK_SIZE) as usize);
        let tail = size % BLOCK_SIZE;
        match inode.blocks.get_mut((size / BLOCK_SIZE) as usize) {
            Some(slot) if tail > 0 && slot.is_some() => {
                let zeros = vec![0; (BLOCK_SIZE - tail) as usize];
                write_block(&mut self.store, slot, tail, &zeros)?
            }
            _ => (),
        }
        let now = SystemTime::now();
        inode.attr.size = size;
        inode.attr.mtime = now;
        inode.attr.ctime = now;
        Ok(())
    }

    fn read_dir(&self, vino: VirtualIno) -> Result<Directory> {
        let inode = self.inode(vino)?;
        match inode.attr.kind {
            FileType::Directory => (),
            _ => return Err(Errno::ENOTDIR),
        }
        match self.read_data(vino, 0, inode.attr.size)?.as_slice() {
            [] => Ok(Directory::new()),
            bytes => postcard::from_bytes(bytes).map_err(|_| Errno::EIO),
        }
    }

    fn write_dir(&mut self, vino: VirtualIno, dir: &Directory) -> Result<()> {
        let bytes = postcard::to_allocvec(dir).map_err(|_| Errno::EIO)?;
        let backing = self.remap(vino)?;
        let inode = self.inodes.get_mut(&backing).ok_or(Errno::EIO)?;
        inode.blocks = bytes
            .chunks(BLOCK_SIZE as usize)
            .map(|chunk| {
                let mut buf = vec![0; BLOCK_SIZE as usize];
                buf[..chunk.len()].copy_from_slice(chunk);
                self.store.append(&buf).map(Some)
            })
            .collect::<Result<_>>()?;
        let now = SystemTime::now();
        inode.attr.size = bytes.len() as u64;
        inode.attr.mtime = now;
        inode.attr.ctime = now;
        Ok(())
    }

    fn lookup(&self, parent: INodeNo, name: &OsStr) -> Result<FileAttr> {
        let entry = self.read_dir(VirtualIno(parent.0))?.get(name.as_bytes()).copied().ok_or(Errno::ENOENT)?;
        self.attr(INodeNo(entry.ino.0))
    }

    fn list(&self, ino: INodeNo) -> Result<Vec<Listing>> {
        let dir = VirtualIno(ino.0);
        let up = match ino == INodeNo::ROOT {
            true => INodeNo::ROOT,
            false => ino,
        };
        Ok([
            (ino, FileType::Directory, OsString::from(".")),
            (up, FileType::Directory, OsString::from("..")),
        ]
            .into_iter()
            .chain(self.read_dir(dir)?.into_iter().map(|(name, entry)| {
                (INodeNo(entry.ino.0), entry.kind, OsString::from_vec(name))
            }))
            .collect())
    }

    fn create_node(&mut self, parent: INodeNo, name: &OsStr, attr: FileAttr) -> Result<INodeNo> {
        let dir = VirtualIno(parent.0);
        let mut entries = self.read_dir(dir)?;
        let Entry::Vacant(slot) = entries.entry(entry_name(name)?) else {
            return Err(Errno::EEXIST);
        };
        let vino = self.fresh_vino();
        self.insert_inode(vino, attr)?;
        slot.insert(DirEntry { ino: vino, kind: attr.kind });
        self.write_dir(dir, &entries)?;
        match attr.kind {
            FileType::Directory => self.attr_mut(dir)?.nlink += 1,
            _ => (),
        }
        Ok(INodeNo(vino.0))
    }

    fn drop_link(&mut self, dir: VirtualIno, entry: DirEntry) -> Result<()> {
        match entry.kind {
            FileType::Directory => {
                self.attr_mut(entry.ino)?.nlink = 0;
                let parent = self.attr_mut(dir)?;
                parent.nlink = parent.nlink.saturating_sub(1);
            }
            _ => {
                let attr = self.attr_mut(entry.ino)?;
                attr.nlink = attr.nlink.saturating_sub(1);
                attr.ctime = SystemTime::now();
            }
        }
        Ok(())
    }

    fn ensure_removable(&self, entry: DirEntry, removal: Removal) -> Result<()> {
        match (entry.kind, removal) {
            (FileType::Directory, Removal::Directory) => match self.read_dir(entry.ino)?.is_empty() {
                true => Ok(()),
                false => Err(Errno::ENOTEMPTY),
            },
            (FileType::Directory, Removal::File) => Err(Errno::EISDIR),
            (_, Removal::Directory) => Err(Errno::ENOTDIR),
            (_, Removal::File) => Ok(()),
        }
    }

    fn remove(&mut self, parent: INodeNo, name: &OsStr, removal: Removal) -> Result<()> {
        let dir = VirtualIno(parent.0);
        let mut entries = self.read_dir(dir)?;
        let entry = entries.remove(name.as_bytes()).ok_or(Errno::ENOENT)?;
        self.ensure_removable(entry, removal)?;
        self.write_dir(dir, &entries)?;
        self.drop_link(dir, entry)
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
        let (from, to) = (VirtualIno(parent.0), VirtualIno(newparent.0));
        let key = entry_name(newname)?;
        let mut source = self.read_dir(from)?;
        let entry = source.remove(name.as_bytes()).ok_or(Errno::ENOENT)?;
        let mut dest = match from == to {
            true => std::mem::take(&mut source),
            false => self.read_dir(to)?,
        };
        let replaced = dest.get(&key).copied();
        match (replaced, no_replace) {
            (Some(_), true) => return Err(Errno::EEXIST),
            (Some(old), false) if old.ino == entry.ino => return Ok(()),
            (Some(old), false) => match (entry.kind, old.kind) {
                (FileType::Directory, FileType::Directory) => self.ensure_removable(old, Removal::Directory)?,
                (FileType::Directory, _) => return Err(Errno::ENOTDIR),
                (_, FileType::Directory) => return Err(Errno::EISDIR),
                _ => (),
            },
            (None, _) => (),
        }
        dest.insert(key, entry);
        match from == to {
            true => self.write_dir(to, &dest)?,
            false => {
                self.write_dir(from, &source)?;
                self.write_dir(to, &dest)?;
            }
        }
        match replaced {
            Some(old) => self.drop_link(to, old)?,
            None => (),
        }
        match (entry.kind, from == to) {
            (FileType::Directory, false) => {
                let old_parent = self.attr_mut(from)?;
                old_parent.nlink = old_parent.nlink.saturating_sub(1);
                self.attr_mut(to)?.nlink += 1;
            }
            _ => (),
        }
        self.attr_mut(entry.ino)?.ctime = SystemTime::now();
        Ok(())
    }

    fn link(&mut self, target: INodeNo, newparent: INodeNo, newname: &OsStr) -> Result<FileAttr> {
        let (vino, dir) = (VirtualIno(target.0), VirtualIno(newparent.0));
        let kind = self.inode(vino)?.attr.kind;
        match kind {
            FileType::Directory => return Err(Errno::EPERM),
            _ => (),
        }
        let mut entries = self.read_dir(dir)?;
        let Entry::Vacant(slot) = entries.entry(entry_name(newname)?) else {
            return Err(Errno::EEXIST);
        };
        slot.insert(DirEntry { ino: vino, kind });
        self.write_dir(dir, &entries)?;
        let attr = self.attr_mut(vino)?;
        attr.nlink += 1;
        attr.ctime = SystemTime::now();
        self.attr(target)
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
        let vino = VirtualIno(target.0);
        match (size, self.inode(vino)?.attr.kind) {
            (None, _) => (),
            (Some(size), FileType::RegularFile) => self.truncate(vino, size)?,
            (Some(_), FileType::Directory) => return Err(Errno::EISDIR),
            (Some(_), _) => return Err(Errno::EINVAL),
        }
        let now = SystemTime::now();
        let attr = self.attr_mut(vino)?;
        attr.perm = mode.map_or(attr.perm, |mode| (mode & 0o7777) as u16);
        attr.uid = uid.unwrap_or(attr.uid);
        attr.gid = gid.unwrap_or(attr.gid);
        attr.atime = atime.map_or(attr.atime, |time| resolve_time(time, now));
        attr.mtime = mtime.map_or(attr.mtime, |time| resolve_time(time, now));
        attr.ctime = now;
        self.attr(target)
    }

    fn read(&self, target: INodeNo, offset: u64, size: u32) -> Result<Vec<u8>> {
        let vino = VirtualIno(target.0);
        match self.inode(vino)?.attr.kind {
            FileType::Directory => Err(Errno::EISDIR),
            _ => self.read_data(vino, offset, size as u64),
        }
    }

    fn write(&mut self, target: INodeNo, offset: u64, data: &[u8]) -> Result<u32> {
        let vino = VirtualIno(target.0);
        match self.inode(vino)?.attr.kind {
            FileType::Directory => Err(Errno::EISDIR),
            _ => self.write_data(vino, offset, data).map(|()| data.len() as u32),
        }
    }

    fn readlink(&self, target: INodeNo) -> Result<Vec<u8>> {
        let vino = VirtualIno(target.0);
        let inode = self.inode(vino)?;
        match inode.attr.kind {
            FileType::Symlink => self.read_data(vino, 0, inode.attr.size),
            _ => Err(Errno::EINVAL),
        }
    }

    fn symlink(&mut self, parent: INodeNo, name: &OsStr, dest: &Path, owner: Owner) -> Result<FileAttr> {
        let target = self.create_node(parent, name, new_attr(FileType::Symlink, 0o777, owner, 0))?;
        self.write_data(VirtualIno(target.0), 0, dest.as_os_str().as_bytes())?;
        self.attr(target)
    }

}

impl TreesFS {
    pub fn new(store_path: &Path) -> io::Result<Self> {
        Ok(TreesFS { state: Mutex::new(State::new(store_path)?) })
    }

    pub fn mount(self, mountpoint: &Path) -> io::Result<BackgroundSession> {
        let mut config = Config::default();
        config.mount_options = vec![MountOption::FSName("trees".into()), MountOption::DefaultPermissions];
        fuser::spawn_mount(self, mountpoint, &config)
    }
}

impl Filesystem for TreesFS {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Ok(state) = self.state.lock() else {
            return reply.error(Errno::EIO);
        };
        match state.lookup(parent, name) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(err) => reply.error(err),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let Ok(state) = self.state.lock() else {
            return reply.error(Errno::EIO);
        };
        match state.attr(ino) {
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
        let Ok(mut state) = self.state.lock() else {
            return reply.error(Errno::EIO);
        };
        match state.set_attr(ino, mode, uid, gid, size, atime, mtime) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(err) => reply.error(err),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let Ok(state) = self.state.lock() else {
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
        let Ok(mut state) = self.state.lock() else {
            return reply.error(Errno::EIO);
        };
        let kind = match kind_of(mode) {
            Ok(kind) => kind,
            Err(err) => return reply.error(err),
        };
        let attr = new_attr(kind, perm(mode, umask), owner, rdev);
        match state.create_node(parent, name, attr).and_then(|ino| state.attr(ino)) {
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
        let Ok(mut state) = self.state.lock() else {
            return reply.error(Errno::EIO);
        };
        let attr = new_attr(FileType::Directory, perm(mode, umask), owner, 0);
        match state.create_node(parent, name, attr).and_then(|ino| state.attr(ino)) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(err) => reply.error(err),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let Ok(mut state) = self.state.lock() else {
            return reply.error(Errno::EIO);
        };
        match state.remove(parent, name, Removal::File) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let Ok(mut state) = self.state.lock() else {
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
        let Ok(mut state) = self.state.lock() else {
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
        let Ok(mut state) = self.state.lock() else {
            return reply.error(Errno::EIO);
        };
        match state.rename(parent, name, newparent, newname, flags) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err),
        }
    }

    fn link(&self, _req: &Request, ino: INodeNo, newparent: INodeNo, newname: &OsStr, reply: ReplyEntry) {
        let Ok(mut state) = self.state.lock() else {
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
        let Ok(state) = self.state.lock() else {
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
        let Ok(mut state) = self.state.lock() else {
            return reply.error(Errno::EIO);
        };
        match state.write(ino, offset, data) {
            Ok(written) => reply.written(written),
            Err(err) => reply.error(err),
        }
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let Ok(state) = self.state.lock() else {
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
        let Ok(mut state) = self.state.lock() else {
            return reply.error(Errno::EIO);
        };
        let attr = new_attr(FileType::RegularFile, perm(mode, umask), owner, 0);
        match state.create_node(parent, name, attr).and_then(|ino| state.attr(ino)) {
            Ok(attr) => reply.created(&TTL, &attr, Generation(0), FileHandle(0), FopenFlags::empty()),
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
        let Ok(mut state) = self.state.lock() else {
            return reply.error(Errno::EIO);
        };
        let request = match (cmd, bytemuck::try_pod_read_unaligned::<ForkRequest>(in_data)) {
            (TREES_FORK, Ok(request)) => request,
            (TREES_FORK, Err(_)) => return reply.error(Errno::EINVAL),
            _ => return reply.error(Errno::ENOTTY),
        };
        let name = OsStr::from_bytes(request.name.split(|&byte| byte == 0).next().unwrap_or(&[]));
        match state.fork(ino, name, request.parent) {
            Ok(snapshot) => reply.ioctl(0, &snapshot.to_ne_bytes()),
            Err(err) => reply.error(err),
        }
    }

    // need more functions here
}
