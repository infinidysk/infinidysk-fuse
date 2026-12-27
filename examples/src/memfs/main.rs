use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Cursor};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use bytes::Buf;
use futures_util::stream;
use futures_util::stream::Stream;
use futures_util::StreamExt;
use infinidysk_fuse::raw::prelude::*;
use infinidysk_fuse::{Errno, Inode, MountOptions, Result};
use libc::mode_t;
use tokio::signal;
use tokio::sync::RwLock;
use tracing::metadata::LevelFilter;
use tracing::{debug, info, subscriber};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::{fmt, Registry};

const TTL: Duration = Duration::from_secs(1);

// Flags of renameat2(2). libc does not have them on macOS.
const RENAME_NOREPLACE: u32 = 1 << 0;
const RENAME_EXCHANGE: u32 = 1 << 1;

#[derive(Debug, Clone)]
enum Entry {
    Dir(Arc<RwLock<Dir>>),
    File(Arc<RwLock<File>>),
}

impl Entry {
    async fn attr(&self) -> FileAttr {
        const BLOCK_SIZE: f64 = 4096f64;

        match self {
            Entry::Dir(dir) => {
                let nlink = Arc::strong_count(dir) - 1;
                let dir = dir.read().await;

                FileAttr {
                    ino: dir.inode,
                    size: 4096,
                    blocks: 1,
                    atime: SystemTime::UNIX_EPOCH.into(),
                    mtime: SystemTime::UNIX_EPOCH.into(),
                    ctime: SystemTime::UNIX_EPOCH.into(),
                    #[cfg(target_os = "macos")]
                    crtime: SystemTime::UNIX_EPOCH.into(),
                    kind: FileType::Directory,
                    perm: infinidysk_fuse::perm_from_mode_and_kind(FileType::Directory, dir.mode),
                    nlink: nlink as _,
                    uid: 0,
                    gid: 0,
                    rdev: 0,
                    #[cfg(target_os = "macos")]
                    flags: 0,
                    blksize: BLOCK_SIZE as _,
                }
            }

            Entry::File(file) => {
                let nlink = Arc::strong_count(file) - 1;
                let file = file.read().await;

                FileAttr {
                    ino: file.inode,
                    size: file.content.len() as _,
                    blocks: (file.content.len() as f64 / BLOCK_SIZE).ceil() as _,
                    atime: SystemTime::UNIX_EPOCH.into(),
                    mtime: SystemTime::UNIX_EPOCH.into(),
                    ctime: SystemTime::UNIX_EPOCH.into(),
                    #[cfg(target_os = "macos")]
                    crtime: SystemTime::UNIX_EPOCH.into(),
                    kind: FileType::RegularFile,
                    perm: infinidysk_fuse::perm_from_mode_and_kind(
                        FileType::RegularFile,
                        file.mode,
                    ),
                    nlink: nlink as _,
                    uid: 0,
                    gid: 0,
                    rdev: 0,
                    #[cfg(target_os = "macos")]
                    flags: 0,
                    blksize: BLOCK_SIZE as _,
                }
            }
        }
    }

    async fn set_attr(&self, set_attr: SetAttr) -> FileAttr {
        match self {
            Entry::Dir(dir) => {
                let mut dir = dir.write().await;

                if let Some(mode) = set_attr.mode {
                    dir.mode = mode;
                }
            }

            Entry::File(file) => {
                let mut file = file.write().await;

                if let Some(size) = set_attr.size {
                    file.content.resize(size as _, 0);
                }

                if let Some(mode) = set_attr.mode {
                    file.mode = mode;
                }
            }
        }

        self.attr().await
    }

    fn is_dir(&self) -> bool {
        matches!(self, Entry::Dir(_))
    }

    async fn inode(&self) -> u64 {
        match self {
            Entry::Dir(dir) => {
                let dir = dir.read().await;

                dir.inode
            }

            Entry::File(file) => {
                let file = file.read().await;

                file.inode
            }
        }
    }

    fn kind(&self) -> FileType {
        if self.is_dir() {
            FileType::Directory
        } else {
            FileType::RegularFile
        }
    }

    async fn name(&self) -> OsString {
        match self {
            Entry::Dir(dir) => dir.read().await.name.clone(),
            Entry::File(file) => file.read().await.name.clone(),
        }
    }
}

#[derive(Debug)]
struct Dir {
    inode: u64,
    parent: u64,
    name: OsString,
    children: BTreeMap<OsString, Entry>,
    mode: mode_t,
}

#[derive(Debug)]
struct File {
    inode: u64,
    name: OsString,
    content: Vec<u8>,
    mode: mode_t,
}

/// What the kernel holds of an inode.
#[derive(Debug, Default)]
struct Refs {
    lookups: u64,
    opens: u64,
}

#[derive(Debug)]
struct InnerFs {
    inode_map: BTreeMap<u64, Entry>,
    /// Only inodes that the kernel holds. Has its own lock, because callbacks that share the outer
    /// one count too, and `readdirplus` gives lookups back in a destructor, which cannot await.
    refs: Mutex<BTreeMap<u64, Refs>>,
    inode_gen: AtomicU64,
}

impl InnerFs {
    fn refs(&self) -> MutexGuard<'_, BTreeMap<u64, Refs>> {
        self.refs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add_refs(&self, inode: u64, lookups: u64, opens: u64) {
        let mut refs = self.refs();
        let held = refs.entry(inode).or_default();

        held.lookups += lookups;
        held.opens += opens;
    }

    fn sub_refs(&self, inode: u64, lookups: u64, opens: u64) {
        let mut refs = self.refs();

        if let Some(held) = refs.get_mut(&inode) {
            held.lookups = held.lookups.saturating_sub(lookups);
            held.opens = held.opens.saturating_sub(opens);

            if held.lookups == 0 && held.opens == 0 {
                refs.remove(&inode);
            }
        }
    }

    /// Names change only under the exclusive lock, so the shared one is enough to ask.
    fn has_name(&self, inode: u64) -> bool {
        // each name has one `Arc`, and `inode_map` has one more
        let arcs = match self.inode_map.get(&inode) {
            Some(Entry::Dir(dir)) => Arc::strong_count(dir),
            Some(Entry::File(file)) => Arc::strong_count(file),
            None => 0,
        };

        // nothing names the root, but it always stays
        inode == 1 || arcs > 1
    }

    fn is_unused(&self, inode: u64) -> bool {
        !self.has_name(inode) && !self.refs().contains_key(&inode)
    }

    /// Removes the inode if it has no name and the kernel does not hold it.
    fn reclaim(&mut self, inode: u64) {
        if self.is_unused(inode) {
            self.inode_map.remove(&inode);
        }
    }

    /// The parent for a new name. FreeBSD also asks for one in a removed directory, where the name
    /// would keep the inode after the directory is gone.
    fn new_parent(&self, inode: u64) -> Result<&Entry> {
        self.inode_map
            .get(&inode)
            .filter(|_| self.has_name(inode))
            .ok_or_else(Errno::new_not_exist)
    }
}

#[derive(Debug)]
struct Fs(RwLock<InnerFs>);

impl Default for Fs {
    fn default() -> Self {
        let root = Entry::Dir(Arc::new(RwLock::new(Dir {
            inode: 1,
            parent: 1,
            name: OsString::from("/"),
            children: BTreeMap::new(),
            mode: 0o755,
        })));

        let mut inode_map = BTreeMap::new();

        inode_map.insert(1, root);

        Self(RwLock::new(InnerFs {
            inode_map,
            refs: Mutex::default(),
            inode_gen: AtomicU64::new(2),
        }))
    }
}

impl Fs {
    /// Takes references back from the kernel, and removes the inode if nothing uses it any more.
    async fn put_refs(&self, inode: u64, lookups: u64, opens: u64) {
        let inner = self.0.read().await;
        inner.sub_refs(inode, lookups, opens);
        let unused = inner.is_unused(inode);
        drop(inner);

        // Most inodes still have a name. A wait for the exclusive lock would also stop every read
        // that comes after it, for as long as a listing runs.
        if unused {
            self.0.write().await.reclaim(inode);
        }
    }

    /// Swaps two entries. Both must exist.
    async fn exchange(
        &self,
        parent: u64,
        name: &OsStr,
        new_parent: u64,
        new_name: &OsStr,
    ) -> Result<()> {
        // Keeps every other request out, so each directory can be locked on its own. Both parents
        // can be the same directory.
        let inner = self.0.write().await;

        let dir = inner
            .inode_map
            .get(&parent)
            .ok_or_else(Errno::new_not_exist)?;
        let new_dir = inner
            .inode_map
            .get(&new_parent)
            .ok_or_else(Errno::new_not_exist)?;

        let (Entry::Dir(dir), Entry::Dir(new_dir)) = (dir, new_dir) else {
            return Err(Errno::new_is_not_dir());
        };

        let entry = dir.read().await.children.get(name).cloned();
        let new_entry = new_dir.read().await.children.get(new_name).cloned();

        let (Some(entry), Some(new_entry)) = (entry, new_entry) else {
            return Err(Errno::new_not_exist());
        };

        if let Entry::Dir(dir) = &entry {
            dir.write().await.parent = new_parent;
        }
        if let Entry::Dir(dir) = &new_entry {
            dir.write().await.parent = parent;
        }

        dir.write()
            .await
            .children
            .insert(name.to_os_string(), new_entry);
        new_dir
            .write()
            .await
            .children
            .insert(new_name.to_os_string(), entry);

        Ok(())
    }
}

impl Filesystem for Fs {
    async fn init(&self, _req: Request) -> Result<ReplyInit> {
        Ok(ReplyInit::new(NonZeroU32::new(16 * 1024).unwrap()))
    }

    async fn destroy(&self, _req: Request) {
        info!("destroy done")
    }

    async fn lookup(&self, _req: Request, parent: u64, name: &OsStr) -> Result<ReplyEntry> {
        let inner = self.0.read().await;

        let entry = inner
            .inode_map
            .get(&parent)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;

        if let Entry::Dir(dir) = entry {
            let dir = dir.read().await;

            let attr = dir
                .children
                .get(name)
                .ok_or_else(|| Errno::from(libc::ENOENT))?
                .attr()
                .await;

            inner.add_refs(attr.ino, 1, 0);

            Ok(ReplyEntry::new(TTL, TTL, attr))
        } else {
            Err(libc::ENOTDIR.into())
        }
    }

    async fn forget(&self, _req: Request, inode: u64, nlookup: u64) {
        self.put_refs(inode, nlookup, 0).await;
    }

    async fn getattr(
        &self,
        _req: Request,
        inode: u64,
        _fh: Option<u64>,
        _flags: u32,
    ) -> Result<ReplyAttr> {
        Ok(ReplyAttr::new(
            TTL,
            self.0
                .read()
                .await
                .inode_map
                .get(&inode)
                .ok_or_else(|| Errno::from(libc::ENOENT))?
                .attr()
                .await,
        ))
    }

    async fn setattr(
        &self,
        _req: Request,
        inode: u64,
        _fh: Option<u64>,
        set_attr: SetAttr,
    ) -> Result<ReplyAttr> {
        Ok(ReplyAttr::new(
            TTL,
            self.0
                .read()
                .await
                .inode_map
                .get(&inode)
                .ok_or_else(|| Errno::from(libc::ENOENT))?
                .set_attr(set_attr)
                .await,
        ))
    }

    async fn mkdir(
        &self,
        _req: Request,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
    ) -> Result<ReplyEntry> {
        let mut inner = self.0.write().await;

        let entry = inner.new_parent(parent)?;

        if let Entry::Dir(dir) = entry {
            let mut dir = dir.write().await;

            if dir.children.contains_key(name) {
                return Err(libc::EEXIST.into());
            }

            let new_inode = inner.inode_gen.fetch_add(1, Ordering::Relaxed);

            let entry = Entry::Dir(Arc::new(RwLock::new(Dir {
                inode: new_inode,
                parent,
                name: name.to_owned(),
                children: BTreeMap::new(),
                mode: mode as mode_t,
            })));

            let attr = entry.attr().await;

            dir.children.insert(name.to_os_string(), entry.clone());

            drop(dir); // fix inner can't borrow as mut next line

            inner.inode_map.insert(new_inode, entry);
            inner.add_refs(new_inode, 1, 0);

            Ok(ReplyEntry::new(TTL, TTL, attr))
        } else {
            Err(libc::ENOTDIR.into())
        }
    }

    async fn unlink(&self, _req: Request, parent: u64, name: &OsStr) -> Result<()> {
        let mut inner = self.0.write().await;

        let entry = inner
            .inode_map
            .get(&parent)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;

        if let Entry::Dir(dir) = entry {
            let mut dir = dir.write().await;

            if dir
                .children
                .get(name)
                .ok_or_else(|| Errno::from(libc::ENOENT))?
                .is_dir()
            {
                return Err(libc::EISDIR.into());
            }

            let child_entry = dir.children.remove(name).unwrap();
            let child_inode = child_entry.inode().await;

            drop(dir); // fix inner can't borrow as mut next line
            drop(child_entry); // still counts as a name

            inner.reclaim(child_inode);

            Ok(())
        } else {
            Err(libc::ENOTDIR.into())
        }
    }

    async fn rmdir(&self, _req: Request, parent: u64, name: &OsStr) -> Result<()> {
        let mut inner = self.0.write().await;

        let entry = inner
            .inode_map
            .get(&parent)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;

        if let Entry::Dir(dir) = entry {
            let mut dir = dir.write().await;

            if let Entry::Dir(child_dir) =
                dir.children.get(name).ok_or_else(Errno::new_not_exist)?
            {
                if !child_dir.read().await.children.is_empty() {
                    return Err(Errno::from(libc::ENOTEMPTY));
                }
            } else {
                return Err(Errno::new_is_not_dir());
            }

            let child_entry = dir.children.remove(name).unwrap();
            let child_inode = child_entry.inode().await;

            drop(dir); // fix inner can't borrow as mut next line
            drop(child_entry); // still counts as a name

            inner.reclaim(child_inode);

            Ok(())
        } else {
            Err(libc::ENOTDIR.into())
        }
    }

    async fn rename(
        &self,
        _req: Request,
        parent: u64,
        name: &OsStr,
        new_parent: u64,
        new_name: &OsStr,
    ) -> Result<()> {
        // Keeps out every other request that uses the tree, so the check and the move are one step,
        // and each directory can be locked on its own: both parents can be the same directory, and
        // the target can be the source's parent.
        let mut inner = self.0.write().await;

        let dir = inner
            .inode_map
            .get(&parent)
            .ok_or_else(Errno::new_not_exist)?;
        let new_dir = inner.new_parent(new_parent)?;

        let (Entry::Dir(dir), Entry::Dir(new_dir)) = (dir, new_dir) else {
            return Err(Errno::new_is_not_dir());
        };

        if let Some(Entry::Dir(target)) = new_dir.read().await.children.get(new_name) {
            if !target.read().await.children.is_empty() {
                return Err(libc::ENOTEMPTY.into());
            }
        }

        let entry = dir
            .write()
            .await
            .children
            .remove(name)
            .ok_or_else(Errno::new_not_exist)?;

        if let Entry::Dir(dir) = &entry {
            dir.write().await.parent = new_parent;
        }

        let replaced = new_dir
            .write()
            .await
            .children
            .insert(new_name.to_os_string(), entry);

        if let Some(replaced) = replaced {
            let replaced_inode = replaced.inode().await;

            drop(replaced); // still counts as a name

            inner.reclaim(replaced_inode);
        }

        Ok(())
    }

    async fn link(
        &self,
        _req: Request,
        inode: Inode,
        new_parent: Inode,
        new_name: &OsStr,
    ) -> Result<ReplyEntry> {
        let inner = self.0.write().await;

        let entry = inner
            .inode_map
            .get(&inode)
            .ok_or_else(Errno::new_not_exist)?;

        let entry_name = entry.name().await;
        debug!(?entry_name, "get entry");

        let new_parent_entry = inner.new_parent(new_parent)?;
        let new_parent_entry_name = new_parent_entry.name().await;
        debug!(?new_parent_entry_name, "get new parent entry");

        match new_parent_entry {
            Entry::File(_) => {
                return Err(Errno::new_is_not_dir());
            }

            Entry::Dir(dir) => {
                let mut dir = dir.write().await;
                if dir.children.contains_key(new_name) {
                    return Err(Errno::new_exist());
                }

                dir.children.insert(new_name.to_os_string(), entry.clone());
            }
        }

        let attr = entry.attr().await;

        // FreeBSD does not count this reply as a lookup (`fuse_vnop_link`), so it never forgets it
        if cfg!(not(target_os = "freebsd")) {
            inner.add_refs(inode, 1, 0);
        }

        Ok(ReplyEntry::new(TTL, TTL, attr))
    }

    async fn open(&self, _req: Request, inode: u64, flags: u32) -> Result<ReplyOpen> {
        let inner = self.0.read().await;

        let entry = inner
            .inode_map
            .get(&inode)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;

        if let Entry::File(file) = entry {
            // atomic_o_trunc is enabled, so the kernel sends O_TRUNC here instead of a setattr
            if flags as i32 & libc::O_TRUNC != 0 {
                file.write().await.content.clear();
            }

            inner.add_refs(inode, 0, 1);

            Ok(ReplyOpen::new(0, 0))
        } else {
            Err(libc::EISDIR.into())
        }
    }

    async fn read(
        &self,
        _req: Request,
        inode: u64,
        _fh: u64,
        offset: u64,
        size: u32,
    ) -> Result<ReplyData> {
        let inner = self.0.read().await;

        let entry = inner
            .inode_map
            .get(&inode)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;

        if let Entry::File(file) = entry {
            let file = file.read().await;

            let mut cursor = Cursor::new(&file.content);
            cursor.set_position(offset);

            let size = cursor.remaining().min(size as _);

            Ok(ReplyData::new(cursor.copy_to_bytes(size)))
        } else {
            Err(libc::EISDIR.into())
        }
    }

    async fn write(
        &self,
        _req: Request,
        inode: u64,
        _fh: u64,
        offset: u64,
        data: &[u8],
        _write_flags: u32,
        _flags: u32,
    ) -> Result<ReplyWrite> {
        let inner = self.0.read().await;

        let entry = inner
            .inode_map
            .get(&inode)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;

        if let Entry::File(file) = entry {
            let mut file = file.write().await;

            if file.content.len() > offset as _ {
                let mut content = &mut file.content[offset as _..];

                if content.len() > data.len() {
                    content[..data.len()].copy_from_slice(data);

                    return Ok(ReplyWrite::new(data.len() as _));
                }

                let n = io::copy(&mut (&data[..content.len()]), &mut content).unwrap();

                file.content.extend_from_slice(&data[n as _..]);

                Ok(ReplyWrite::new(data.len() as _))
            } else {
                file.content.resize(offset as _, 0);

                file.content.extend_from_slice(data);

                Ok(ReplyWrite::new(data.len() as _))
            }
        } else {
            Err(libc::EISDIR.into())
        }
    }

    async fn release(
        &self,
        _req: Request,
        inode: u64,
        _fh: u64,
        _flags: u32,
        _lock_owner: u64,
        _flush: bool,
    ) -> Result<()> {
        self.put_refs(inode, 0, 1).await;

        Ok(())
    }

    async fn fsync(&self, _req: Request, _inode: u64, _fh: u64, _datasync: bool) -> Result<()> {
        Ok(())
    }

    async fn flush(&self, _req: Request, _inode: u64, _fh: u64, _lock_owner: u64) -> Result<()> {
        Ok(())
    }

    async fn access(&self, _req: Request, _inode: u64, _mask: u32) -> Result<()> {
        Ok(())
    }

    async fn create(
        &self,
        _req: Request,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _flags: u32,
        _umask: u32,
    ) -> Result<ReplyCreated> {
        let mut inner = self.0.write().await;

        let entry = inner.new_parent(parent)?;

        if let Entry::Dir(dir) = entry {
            let mut dir = dir.write().await;

            if dir.children.contains_key(name) {
                return Err(libc::EEXIST.into());
            }

            let new_inode = inner.inode_gen.fetch_add(1, Ordering::Relaxed);

            let entry = Entry::File(Arc::new(RwLock::new(File {
                inode: new_inode,
                name: name.to_os_string(),
                content: vec![],
                mode: mode as mode_t,
            })));

            dir.children.insert(name.to_os_string(), entry.clone());

            // counts the names, so the new one has to be there
            let attr = entry.attr().await;

            drop(dir);

            inner.inode_map.insert(new_inode, entry);
            inner.add_refs(new_inode, 1, 1);

            // reply flags are FOPEN_* bits, not the open(2) flags
            Ok(ReplyCreated::new(TTL, TTL, attr, 0, 0))
        } else {
            Err(libc::ENOTDIR.into())
        }
    }

    async fn interrupt(&self, _req: Request, _unique: u64) -> Result<()> {
        Ok(())
    }

    // Not on macOS: the mode bits have another meaning there.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    async fn fallocate(
        &self,
        _req: Request,
        inode: u64,
        _fh: u64,
        offset: u64,
        length: u64,
        mode: u32,
    ) -> Result<()> {
        let inner = self.0.read().await;

        let entry = inner
            .inode_map
            .get(&inode)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;

        if let Entry::File(file) = entry {
            let mut file = file.write().await;

            let new_size = (offset + length) as usize;

            let size = file.content.len();

            match mode as i32 {
                0 => {
                    if new_size > size {
                        file.content.resize(new_size, 0);
                    }

                    Ok(())
                }

                #[cfg(target_os = "linux")]
                libc::FALLOC_FL_KEEP_SIZE => {
                    if new_size > size {
                        file.content.reserve(new_size - size);
                    }

                    Ok(())
                }

                _ => Err(libc::EOPNOTSUPP.into()),
            }
        } else {
            Err(libc::EISDIR.into())
        }
    }

    async fn readdirplus(
        &self,
        _req: Request,
        parent: u64,
        _fh: u64,
        offset: u64,
        _lock_owner: u64,
    ) -> Result<ReplyDirectoryPlus<impl Stream<Item = Result<DirectoryEntryPlus>> + Send + '_>>
    {
        let inner = self.0.read().await;

        let entry = inner
            .inode_map
            .get(&parent)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;

        if let Entry::Dir(dir) = entry {
            let attr = entry.attr().await;

            let dir = dir.read().await;

            let parent_attr = if dir.parent == dir.inode {
                attr
            } else {
                inner
                    .inode_map
                    .get(&dir.parent)
                    .ok_or_else(Errno::new_not_exist)?
                    .attr()
                    .await
            };

            let pre_children = stream::iter(vec![
                (dir.inode, FileType::Directory, OsString::from("."), attr, 1),
                (
                    dir.parent,
                    FileType::Directory,
                    OsString::from(".."),
                    parent_attr,
                    2,
                ),
            ]);

            let children = pre_children
                .chain(stream::iter(dir.children.iter()).enumerate().filter_map(
                    |(i, (name, entry))| async move {
                        let inode = entry.inode().await;
                        let attr = entry.attr().await;

                        Some((inode, entry.kind(), name.to_os_string(), attr, i as u64 + 3))
                    },
                ))
                .map(|(inode, kind, name, attr, offset)| DirectoryEntryPlus {
                    inode,
                    generation: 0,
                    kind,
                    name,
                    offset,
                    attr,
                    entry_ttl: TTL,
                    attr_ttl: TTL,
                })
                .skip(offset as _)
                .collect::<Vec<_>>()
                .await;

            drop(dir);

            // The stream and the undo keep the lock, so each entry still has its name when the undo
            // runs, and the undo never has to remove an inode.
            let inner = Arc::new(inner);
            let counts = inner.clone();

            let children = stream::iter(children).map(move |entry| {
                if entry.name != "." && entry.name != ".." {
                    counts.add_refs(entry.attr.ino, 1, 0);
                }

                Ok(entry)
            });

            Ok(ReplyDirectoryPlus::new(children).on_unsent(move |inodes| {
                for inode in inodes {
                    inner.sub_refs(inode, 1, 0);
                }
            }))
        } else {
            Err(libc::ENOTDIR.into())
        }
    }

    async fn rename2(
        &self,
        req: Request,
        parent: u64,
        name: &OsStr,
        new_parent: u64,
        new_name: &OsStr,
        flags: u32,
    ) -> Result<()> {
        match flags {
            0 => {}

            // The kernel checks this too, and keeps both directories locked until the reply.
            RENAME_NOREPLACE => {
                if let Ok(entry) = self.lookup(req, new_parent, new_name).await {
                    // the kernel does not know of this lookup, so it will not forget it
                    self.forget(req, entry.attr.ino, 1).await;

                    return Err(Errno::new_exist());
                }
            }

            RENAME_EXCHANGE => {
                return self.exchange(parent, name, new_parent, new_name).await;
            }

            _ => return Err(libc::EINVAL.into()),
        }

        self.rename(req, parent, name, new_parent, new_name).await
    }

    async fn lseek(
        &self,
        _req: Request,
        inode: u64,
        _fh: u64,
        offset: u64,
        whence: u32,
    ) -> Result<ReplyLSeek> {
        let inner = self.0.read().await;

        let entry = inner
            .inode_map
            .get(&inode)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;

        if let Entry::File(file) = entry {
            let size = file.read().await.content.len() as u64;

            // The kernel sends only these two. The content has no holes, so the only hole is its end.
            let offset = match whence as i32 {
                libc::SEEK_DATA | libc::SEEK_HOLE if offset >= size => {
                    return Err(libc::ENXIO.into())
                }
                libc::SEEK_DATA => offset,
                libc::SEEK_HOLE => size,
                _ => return Err(libc::EINVAL.into()),
            };

            Ok(ReplyLSeek::new(offset))
        } else {
            Err(libc::EISDIR.into())
        }
    }

    async fn copy_file_range(
        &self,
        req: Request,
        inode: u64,
        fh_in: u64,
        off_in: u64,
        inode_out: u64,
        fh_out: u64,
        off_out: u64,
        length: u64,
        flags: u64,
    ) -> Result<ReplyCopyFileRange> {
        let data = self.read(req, inode, fh_in, off_in, length as _).await?;

        let data = data.data.as_ref();

        let ReplyWrite { written, .. } = self
            .write(req, inode_out, fh_out, off_out, data, 0, flags as _)
            .await?;

        Ok(ReplyCopyFileRange::new(u64::from(written)))
    }
}

fn log_init() {
    let layer = fmt::layer()
        .pretty()
        .with_target(true)
        .with_writer(io::stderr);

    let layered = Registry::default().with(layer).with(LevelFilter::DEBUG);

    subscriber::set_global_default(layered).unwrap();
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    log_init();

    let args = env::args_os().skip(1).take(1).collect::<Vec<_>>();

    let mount_path = args.first();

    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };

    let not_unprivileged = env::var("NOT_UNPRIVILEGED").ok().as_deref() == Some("1");

    let mut mount_options = MountOptions::default();
    // .allow_other(true)
    mount_options
        .fs_name("memfs")
        .force_readdir_plus(true)
        .atomic_o_trunc(true)
        .uid(uid)
        .gid(gid);

    let mount_path = mount_path.expect("no mount point specified");

    let mut mount_handle = if !not_unprivileged {
        Session::new(mount_options)
            .mount_with_unprivileged(Fs::default(), mount_path)
            .await
            .unwrap()
    } else {
        Session::new(mount_options)
            .mount(Fs::default(), mount_path)
            .await
            .unwrap()
    };

    loop {
        tokio::select! {
            res = &mut mount_handle => {
                res?;
                return Ok(());
            }
            _ = signal::ctrl_c() => match mount_handle.unmount().await {
                Ok(()) => return Ok(()),
                Err(err) if err.raw_os_error() == Some(libc::EBUSY) => {
                    eprintln!("mount is busy ({err}); close open files and press Ctrl-C again");
                }
                Err(err) => return Err(err),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The inode numbers in the map, and how many lookups the kernel has to give back.
    async fn inodes(fs: &Fs) -> Vec<(u64, u64)> {
        let inner = fs.0.read().await;
        let refs = inner.refs();
        let lookups = |inode| refs.get(inode).map_or(0, |held| held.lookups);

        inner.inode_map.keys().map(|i| (*i, lookups(i))).collect()
    }

    /// Creates and closes a file. The kernel keeps one lookup.
    async fn file(fs: &Fs, name: &str) -> u64 {
        let req = Request::default();
        let reply = fs.create(req, 1, name.as_ref(), 0o644, 0, 0).await.unwrap();
        let inode = reply.attr.ino;
        fs.release(req, inode, 0, 0, 0, false).await.unwrap();
        inode
    }

    async fn dir(fs: &Fs, parent: u64, name: &str) -> u64 {
        let reply = fs.mkdir(Request::default(), parent, name.as_ref(), 0o755, 0);
        reply.await.unwrap().attr.ino
    }

    #[tokio::test]
    async fn removed_file_stays_until_its_last_handle_is_closed() {
        let (fs, req) = (Fs::default(), Request::default());
        let name = OsStr::new("file");
        let reply = fs.create(req, 1, name, 0o644, 0, 0).await.unwrap();
        assert_eq!(reply.attr.nlink, 1);
        let inode = reply.attr.ino;
        fs.open(req, inode, 0).await.unwrap();
        fs.write(req, inode, 0, 0, b"12345", 0, 0).await.unwrap();
        let content = match &fs.0.read().await.inode_map[&inode] {
            Entry::File(file) => Arc::downgrade(file),
            Entry::Dir(_) => unreachable!(),
        };

        fs.unlink(req, 1, name).await.unwrap();
        fs.release(req, inode, 0, 0, 0, false).await.unwrap();
        fs.forget(req, inode, 1).await;
        let read = fs.read(req, inode, 0, 0, 5).await.unwrap();
        assert_eq!(&read.data[..], b"12345");

        fs.release(req, inode, 0, 0, 0, false).await.unwrap();
        assert_eq!(inodes(&fs).await, [(1, 0)]);
        assert!(content.upgrade().is_none(), "the bytes are still there");
    }

    #[tokio::test]
    async fn removed_inodes_stay_until_the_last_forget() {
        let (fs, req) = (Fs::default(), Request::default());
        let file = file(&fs, "file").await;
        fs.lookup(req, 1, "file".as_ref()).await.unwrap();
        let dir = dir(&fs, 1, "dir").await;

        fs.unlink(req, 1, "file".as_ref()).await.unwrap();
        fs.rmdir(req, 1, "dir".as_ref()).await.unwrap();
        fs.forget(req, file, 1).await;
        assert_eq!(inodes(&fs).await, [(1, 0), (file, 1), (dir, 1)]);

        // a name here would be lost with the directory, and keep its inode
        let child = fs.create(req, dir, "child".as_ref(), 0o644, 0, 0).await;
        assert_eq!(child.unwrap_err(), Errno::new_not_exist());

        fs.batch_forget(req, &[(file, 1), (1, 1), (dir, 1)]).await;
        assert_eq!(inodes(&fs).await, [(1, 0)]);
    }

    #[tokio::test]
    async fn file_stays_while_it_has_a_second_name() {
        let (fs, req) = (Fs::default(), Request::default());
        let inode = file(&fs, "a").await;
        fs.link(req, inode, 1, "b".as_ref()).await.unwrap();
        let lookups = if cfg!(target_os = "freebsd") { 1 } else { 2 };
        assert_eq!(inodes(&fs).await, [(1, 0), (inode, lookups)]);

        fs.forget(req, inode, lookups).await;
        fs.unlink(req, 1, "a".as_ref()).await.unwrap();
        assert_eq!(inodes(&fs).await, [(1, 0), (inode, 0)]);

        fs.unlink(req, 1, "b".as_ref()).await.unwrap();
        assert_eq!(inodes(&fs).await, [(1, 0)]);
    }

    #[tokio::test]
    async fn rename_reclaims_the_replaced_file() {
        let (fs, req) = (Fs::default(), Request::default());
        let [a, b] = [file(&fs, "a").await, file(&fs, "b").await];
        fs.forget(req, b, 1).await;

        fs.rename(req, 1, "a".as_ref(), 1, "b".as_ref())
            .await
            .unwrap();
        assert_eq!(inodes(&fs).await, [(1, 0), (a, 1)]);
    }

    #[tokio::test]
    async fn moved_directory_can_be_listed_without_its_old_parent() {
        let (fs, req) = (Fs::default(), Request::default());
        let [old, new] = [dir(&fs, 1, "old").await, dir(&fs, 1, "new").await];
        let moved = dir(&fs, old, "dir").await;

        // `old` has a child, so this changes nothing
        let refused = fs.rename(req, 1, "new".as_ref(), 1, "old".as_ref()).await;
        assert_eq!(refused.unwrap_err(), Errno::from(libc::ENOTEMPTY));
        let all = [(1, 0), (old, 1), (new, 1), (moved, 1)];
        assert_eq!(inodes(&fs).await, all);
        for (name, inode) in [("old", old), ("new", new)] {
            let found = fs.lookup(req, 1, name.as_ref()).await.unwrap();
            assert_eq!(found.attr.ino, inode);
            fs.forget(req, inode, 1).await;
        }

        fs.rename(req, old, "dir".as_ref(), new, "dir".as_ref())
            .await
            .unwrap();
        fs.forget(req, old, 1).await;
        fs.rmdir(req, 1, "old".as_ref()).await.unwrap();
        assert_eq!(inodes(&fs).await, [(1, 0), (new, 1), (moved, 1)]);

        let reply = fs.readdirplus(req, moved, 0, 0, 0).await.unwrap();
        let entries: Vec<_> = reply
            .entries
            .map(|entry| entry.unwrap().inode)
            .collect()
            .await;
        assert_eq!(entries, [moved, new]);
    }

    #[tokio::test]
    async fn listing_counts_only_the_entries_that_are_sent() {
        let (fs, req) = (Fs::default(), Request::default());
        let [a, b, c] = [
            file(&fs, "a").await,
            file(&fs, "b").await,
            file(&fs, "c").await,
        ];

        // `.`, `..`, `a` and `b`. No more after `b`, as if it did not fit.
        let reply = fs.readdirplus(req, 1, 0, 0, 0).await.unwrap();
        let taken: Vec<_> = Box::pin(reply.entries).take(4).collect().await;
        assert_eq!(taken.len(), 4);
        assert_eq!(inodes(&fs).await, [(1, 0), (a, 2), (b, 1), (c, 1)]);
    }
}
