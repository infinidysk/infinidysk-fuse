use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{Cursor, Write};
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use bytes::{Buf, BufMut, BytesMut};
use futures_util::{stream, Stream, StreamExt};
use infinidysk_fuse::path::prelude::*;
use infinidysk_fuse::{Errno, MountOptions, Result};
use libc::mode_t;
use tokio::signal;
use tokio::sync::RwLock;
use tracing::{debug, Level};

const TTL: Duration = Duration::from_secs(1);
const SEPARATOR: char = '/';

// Flags of renameat2(2). libc does not have them on macOS.
const RENAME_NOREPLACE: u32 = 1 << 0;
const RENAME_EXCHANGE: u32 = 1 << 1;

#[derive(Debug)]
enum Entry {
    Dir(Dir),
    /// Shared with the open handles, so the data outlives the name.
    File(Arc<Mutex<File>>),
}

impl Entry {
    fn attr(&self) -> FileAttr {
        match self {
            Entry::Dir(dir) => FileAttr {
                size: 0,
                blocks: 0,
                atime: SystemTime::UNIX_EPOCH,
                mtime: SystemTime::UNIX_EPOCH,
                ctime: SystemTime::UNIX_EPOCH,
                #[cfg(target_os = "macos")]
                crtime: SystemTime::UNIX_EPOCH,
                kind: FileType::Directory,
                perm: infinidysk_fuse::perm_from_mode_and_kind(FileType::Directory, dir.mode),
                nlink: 0,
                uid: 0,
                gid: 0,
                rdev: 0,
                #[cfg(target_os = "macos")]
                flags: 0,
                blksize: 0,
            },

            Entry::File(file) => {
                let file = lock(file);

                FileAttr {
                    size: file.content.len() as _,
                    blocks: 0,
                    atime: SystemTime::UNIX_EPOCH,
                    mtime: SystemTime::UNIX_EPOCH,
                    ctime: SystemTime::UNIX_EPOCH,
                    #[cfg(target_os = "macos")]
                    crtime: SystemTime::UNIX_EPOCH,
                    kind: FileType::RegularFile,
                    perm: infinidysk_fuse::perm_from_mode_and_kind(
                        FileType::RegularFile,
                        file.mode,
                    ),
                    nlink: file.nlink,
                    uid: 0,
                    gid: 0,
                    rdev: 0,
                    #[cfg(target_os = "macos")]
                    flags: 0,
                    blksize: 0,
                }
            }
        }
    }

    fn set_attr(&mut self, set_attr: SetAttr) -> FileAttr {
        match self {
            Entry::Dir(dir) => {
                if let Some(mode) = set_attr.mode {
                    dir.mode = mode;
                }
            }

            Entry::File(file) => {
                let mut file = lock(file);

                if let Some(size) = set_attr.size {
                    file.content.resize(size as _, 0);
                }

                if let Some(mode) = set_attr.mode {
                    file.mode = mode;
                }
            }
        }

        self.attr()
    }

    fn is_dir(&self) -> bool {
        matches!(self, Entry::Dir(_))
    }

    fn is_file(&self) -> bool {
        !self.is_dir()
    }

    fn kind(&self) -> FileType {
        if self.is_dir() {
            FileType::Directory
        } else {
            FileType::RegularFile
        }
    }
}

#[derive(Debug)]
struct Dir {
    children: BTreeMap<OsString, Entry>,
    mode: mode_t,
}

#[derive(Debug)]
struct File {
    content: BytesMut,
    mode: mode_t,
    /// 1, or 0 when the name is gone and only open handles are left. There are no hard links.
    nlink: u32,
}

#[derive(Debug)]
struct InnerFs {
    root: Entry,
    handles: BTreeMap<u64, Arc<Mutex<File>>>,
    last_handle: u64,
}

impl InnerFs {
    /// Keeps `file` until the returned handle is released.
    fn open(&mut self, file: Arc<Mutex<File>>) -> u64 {
        self.last_handle += 1;
        self.handles.insert(self.last_handle, file);

        self.last_handle
    }

    /// Finds the file of an open handle. Its path can be gone, or belong to another file by now.
    fn file(&self, fh: u64) -> Result<&Arc<Mutex<File>>> {
        self.handles
            .get(&fh)
            .ok_or_else(|| Errno::from(libc::EBADF))
    }
}

#[derive(Debug)]
struct Fs(RwLock<InnerFs>);

impl Fs {
    pub fn new() -> Self {
        Self(RwLock::new(InnerFs {
            root: Entry::Dir(Dir {
                children: Default::default(),
                mode: 0o755,
            }),
            handles: Default::default(),
            last_handle: 0,
        }))
    }

    /// Swaps two entries. Both must exist.
    async fn exchange(
        &self,
        origin_parent: &OsStr,
        origin_name: &OsStr,
        parent: &OsStr,
        name: &OsStr,
    ) -> Result<()> {
        let root = &mut self.0.write().await.root;

        if !dir_mut(root, parent)?.children.contains_key(name) {
            return Err(Errno::new_not_exist());
        }

        // `parent` is still there after this: the kernel refuses to exchange a directory with
        // something inside it.
        let entry = dir_mut(root, origin_parent)?
            .children
            .remove(origin_name)
            .ok_or_else(Errno::new_not_exist)?;

        if let Some(replaced) = dir_mut(root, parent)?
            .children
            .insert(name.to_owned(), entry)
        {
            dir_mut(root, origin_parent)?
                .children
                .insert(origin_name.to_owned(), replaced);
        }

        Ok(())
    }
}

impl Default for Fs {
    fn default() -> Self {
        Self::new()
    }
}

impl PathFilesystem for Fs {
    async fn init(&self, _req: Request) -> Result<ReplyInit> {
        Ok(ReplyInit::new(NonZeroU32::new(16 * 1024).unwrap()))
    }

    async fn destroy(&self, _req: Request) {}

    async fn lookup(&self, _req: Request, parent: &OsStr, name: &OsStr) -> Result<ReplyEntry> {
        let parent = parent.to_string_lossy();
        let name = name.to_string_lossy();
        let mut paths = split_path(&parent);
        paths.push(name.as_ref());

        let mut entry = &self.0.read().await.root;

        for path in paths {
            if let Entry::Dir(dir) = entry {
                entry = dir
                    .children
                    .get(OsStr::new(path))
                    .ok_or_else(Errno::new_not_exist)?;
            } else {
                return Err(Errno::new_is_not_dir());
            }
        }

        Ok(ReplyEntry::new(TTL, TTL, entry.attr()))
    }

    async fn forget(&self, _req: Request, _parent: &OsStr, _nlookup: u64) {}

    async fn getattr(
        &self,
        _req: Request,
        path: Option<&OsStr>,
        fh: Option<u64>,
        _flags: u32,
    ) -> Result<ReplyAttr> {
        if let Some(fh) = fh {
            let file = Entry::File(self.0.read().await.file(fh)?.clone());

            return Ok(ReplyAttr::new(TTL, file.attr()));
        }

        let path = path.ok_or_else(Errno::new_not_exist)?.to_string_lossy();

        debug!("get attr path {}", path);

        let paths = split_path(&path);

        let mut entry = &self.0.read().await.root;

        for path in paths {
            if let Entry::Dir(dir) = entry {
                entry = dir
                    .children
                    .get(OsStr::new(path))
                    .ok_or_else(Errno::new_not_exist)?;
            } else {
                return Err(Errno::new_is_not_dir());
            }
        }

        Ok(ReplyAttr::new(TTL, entry.attr()))
    }

    async fn setattr(
        &self,
        _req: Request,
        path: Option<&OsStr>,
        fh: Option<u64>,
        set_attr: SetAttr,
    ) -> Result<ReplyAttr> {
        if let Some(fh) = fh {
            let mut file = Entry::File(self.0.read().await.file(fh)?.clone());

            return Ok(ReplyAttr::new(TTL, file.set_attr(set_attr)));
        }

        let path = path.ok_or_else(Errno::new_not_exist)?.to_string_lossy();
        let paths = split_path(&path);

        let mut entry = &mut self.0.write().await.root;

        for path in paths {
            if let Entry::Dir(dir) = entry {
                entry = dir
                    .children
                    .get_mut(OsStr::new(path))
                    .ok_or_else(Errno::new_not_exist)?;
            } else {
                return Err(Errno::new_is_not_dir());
            }
        }

        Ok(ReplyAttr::new(TTL, entry.set_attr(set_attr)))
    }

    async fn mkdir(
        &self,
        _req: Request,
        parent: &OsStr,
        name: &OsStr,
        mode: u32,
        _umask: u32,
    ) -> Result<ReplyEntry> {
        let path = parent.to_string_lossy();
        let paths = split_path(&path);

        let mut entry = &mut self.0.write().await.root;

        for path in paths {
            if let Entry::Dir(dir) = entry {
                entry = dir
                    .children
                    .get_mut(OsStr::new(path))
                    .ok_or_else(Errno::new_not_exist)?;
            } else {
                return Err(Errno::new_is_not_dir());
            }
        }

        if let Entry::Dir(dir) = entry {
            if dir.children.contains_key(name) {
                return Err(Errno::new_exist());
            }

            let entry = Entry::Dir(Dir {
                children: Default::default(),
                mode: mode as mode_t,
            });
            let attr = entry.attr();

            dir.children.insert(name.to_owned(), entry);

            Ok(ReplyEntry::new(TTL, TTL, attr))
        } else {
            Err(Errno::new_is_not_dir())
        }
    }

    async fn unlink(&self, _req: Request, parent: &OsStr, name: &OsStr) -> Result<()> {
        let path = parent.to_string_lossy();
        let paths = split_path(&path);

        let mut entry = &mut self.0.write().await.root;

        for path in paths {
            if let Entry::Dir(dir) = entry {
                entry = dir
                    .children
                    .get_mut(OsStr::new(path))
                    .ok_or_else(Errno::new_not_exist)?;
            } else {
                return Err(Errno::new_is_not_dir());
            }
        }

        if let Entry::Dir(dir) = entry {
            if dir
                .children
                .get(name)
                .ok_or_else(Errno::new_not_exist)?
                .is_dir()
            {
                return Err(Errno::new_is_dir());
            }

            if let Some(Entry::File(file)) = dir.children.remove(name) {
                lock(&file).nlink = 0;
            }

            Ok(())
        } else {
            Err(Errno::new_is_not_dir())
        }
    }

    async fn rmdir(&self, _req: Request, parent: &OsStr, name: &OsStr) -> Result<()> {
        let path = parent.to_string_lossy();
        let paths = split_path(&path);

        let mut entry = &mut self.0.write().await.root;

        for path in paths {
            if let Entry::Dir(dir) = entry {
                entry = dir
                    .children
                    .get_mut(OsStr::new(path))
                    .ok_or_else(Errno::new_not_exist)?;
            } else {
                return Err(Errno::new_is_not_dir());
            }
        }

        if let Entry::Dir(dir) = entry {
            let child_dir = dir.children.get(name).ok_or_else(Errno::new_not_exist)?;
            if let Entry::Dir(child_dir) = child_dir {
                if !child_dir.children.is_empty() {
                    return Err(Errno::from(libc::ENOTEMPTY));
                }
            } else {
                return Err(Errno::new_is_not_dir());
            }

            dir.children.remove(name);

            Ok(())
        } else {
            Err(Errno::new_is_not_dir())
        }
    }

    async fn rename(
        &self,
        _req: Request,
        origin_parent: &OsStr,
        origin_name: &OsStr,
        parent: &OsStr,
        name: &OsStr,
    ) -> Result<()> {
        let origin_parent = origin_parent.to_string_lossy();
        let origin_parent_paths = split_path(&origin_parent);

        let inner_fs = &mut *self.0.write().await;
        let mut origin_parent_entry = &inner_fs.root;

        for path in &origin_parent_paths {
            if let Entry::Dir(dir) = origin_parent_entry {
                origin_parent_entry = dir
                    .children
                    .get(OsStr::new(path))
                    .ok_or_else(Errno::new_not_exist)?;
            } else {
                return Err(Errno::new_is_not_dir());
            }
        }

        if origin_parent_entry.is_file() {
            return Err(Errno::new_is_not_dir());
        }

        let mut parent_entry = &inner_fs.root;

        let parent = parent.to_string_lossy();
        let parent_paths = split_path(&parent);

        for path in &parent_paths {
            if let Entry::Dir(dir) = parent_entry {
                parent_entry = dir
                    .children
                    .get(OsStr::new(path))
                    .ok_or_else(Errno::new_not_exist)?;
            } else {
                return Err(Errno::new_is_not_dir());
            }
        }

        let Entry::Dir(parent_dir) = parent_entry else {
            return Err(Errno::new_is_not_dir());
        };

        if let Some(Entry::Dir(target)) = parent_dir.children.get(name) {
            if !target.children.is_empty() {
                return Err(libc::ENOTEMPTY.into());
            }
        }

        let mut origin_parent_entry = &mut inner_fs.root;

        for path in origin_parent_paths {
            if let Entry::Dir(dir) = origin_parent_entry {
                origin_parent_entry = dir.children.get_mut(OsStr::new(path)).unwrap();
            } else {
                unreachable!()
            }
        }

        let entry = if let Entry::Dir(dir) = origin_parent_entry {
            dir.children
                .remove(origin_name)
                .ok_or_else(Errno::new_not_exist)?
        } else {
            return Err(Errno::new_is_not_dir());
        };

        let mut parent_entry = &mut inner_fs.root;

        for path in parent_paths {
            if let Entry::Dir(dir) = parent_entry {
                parent_entry = dir.children.get_mut(OsStr::new(path)).unwrap();
            } else {
                unreachable!()
            }
        }

        if let Entry::Dir(dir) = parent_entry {
            if let Some(Entry::File(replaced)) = dir.children.insert(name.to_owned(), entry) {
                lock(&replaced).nlink = 0;
            }
        } else {
            unreachable!()
        }

        Ok(())
    }

    async fn open(&self, _req: Request, path: &OsStr, _flags: u32) -> Result<ReplyOpen> {
        let path = path.to_string_lossy();
        let paths = split_path(&path);

        debug!("open path {}", path);

        let inner = &mut *self.0.write().await;
        let mut entry = &inner.root;

        for path in paths {
            if let Entry::Dir(dir) = entry {
                entry = dir
                    .children
                    .get(OsStr::new(path))
                    .ok_or_else(Errno::new_not_exist)?;
            } else {
                return Err(Errno::new_is_not_dir());
            }
        }

        match entry {
            Entry::Dir(_) => Err(Errno::new_is_dir()),
            Entry::File(file) => {
                let file = file.clone();

                // reply flags are FOPEN_* bits, not the open(2) flags
                Ok(ReplyOpen::new(inner.open(file), 0))
            }
        }
    }

    async fn read(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        fh: u64,
        offset: u64,
        size: u32,
    ) -> Result<ReplyData> {
        debug!(fh, "read");

        let inner = self.0.read().await;
        let file = lock(inner.file(fh)?);

        let mut cursor = Cursor::new(&file.content);
        cursor.set_position(offset);

        let size = cursor.remaining().min(size as _);

        Ok(ReplyData::new(cursor.copy_to_bytes(size)))
    }

    async fn write(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        fh: u64,
        offset: u64,
        data: &[u8],
        _write_flags: u32,
        _flags: u32,
    ) -> Result<ReplyWrite> {
        debug!(fh, "write");

        let inner = self.0.read().await;
        let file = &mut *lock(inner.file(fh)?);

        let offset = offset as usize;

        if offset < file.content.len() {
            let mut content = &mut file.content.as_mut()[offset..];

            if content.len() >= data.len() {
                content.write_all(data).unwrap();
            } else {
                // before the write, which moves the start of `content`
                let written = content.len();
                content.write_all(&data[..written]).unwrap();

                file.content.put(&data[written..]);
            }
        } else {
            file.content.resize(offset, 0);
            file.content.put(data);
        }

        Ok(ReplyWrite::new(data.len() as _))
    }

    async fn release(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        fh: u64,
        _flags: u32,
        _lock_owner: u64,
        _flush: bool,
    ) -> Result<()> {
        self.0.write().await.handles.remove(&fh);

        Ok(())
    }

    async fn fsync(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        _fh: u64,
        _datasync: bool,
    ) -> Result<()> {
        Ok(())
    }

    async fn flush(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        _fh: u64,
        _lock_owner: u64,
    ) -> Result<()> {
        Ok(())
    }

    async fn access(&self, _req: Request, _path: &OsStr, _mask: u32) -> Result<()> {
        Ok(())
    }

    async fn create(
        &self,
        _req: Request,
        parent: &OsStr,
        name: &OsStr,
        mode: u32,
        _flags: u32,
        _umask: u32,
    ) -> Result<ReplyCreated> {
        let path = parent.to_string_lossy();
        let paths = split_path(&path);

        debug!("create parent path {}, name {:?}", path, name);

        let inner = &mut *self.0.write().await;
        let mut entry = &mut inner.root;

        for path in paths {
            if let Entry::Dir(dir) = entry {
                entry = dir
                    .children
                    .get_mut(OsStr::new(path))
                    .ok_or_else(Errno::new_not_exist)?;
            } else {
                return Err(Errno::new_is_not_dir());
            }
        }

        if let Entry::Dir(dir) = entry {
            if dir.children.contains_key(name) {
                return Err(Errno::new_exist());
            }

            let file = Arc::new(Mutex::new(File {
                content: Default::default(),
                mode: mode as mode_t,
                nlink: 1,
            }));
            let entry = Entry::File(file.clone());
            let attr = entry.attr();

            dir.children.insert(name.to_owned(), entry);

            // reply flags are FOPEN_* bits, not the open(2) flags
            Ok(ReplyCreated::new(TTL, TTL, attr, inner.open(file), 0))
        } else {
            Err(Errno::new_is_not_dir())
        }
    }

    async fn batch_forget(&self, _req: Request, _paths: &[&OsStr]) {}

    // Not supported by fusefs(5) as of FreeBSD 13.0
    #[cfg(target_os = "linux")]
    async fn fallocate(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        fh: u64,
        offset: u64,
        length: u64,
        mode: u32,
    ) -> Result<()> {
        use std::os::raw::c_int;

        let inner = self.0.read().await;
        let file = &mut *lock(inner.file(fh)?);

        let offset = offset as usize;
        let length = length as usize;

        match mode as c_int {
            0 => {
                if offset + length > file.content.len() {
                    file.content.resize(offset + length, 0);
                }

                Ok(())
            }

            libc::FALLOC_FL_KEEP_SIZE => {
                if offset + length > file.content.len() {
                    file.content.reserve(offset + length - file.content.len());
                }

                Ok(())
            }

            _ => Err(Errno::from(libc::EOPNOTSUPP)),
        }
    }

    async fn readdirplus<'a>(
        &'a self,
        _req: Request,
        parent: &'a OsStr,
        _fh: u64,
        offset: u64,
        _lock_owner: u64,
    ) -> Result<ReplyDirectoryPlus<impl Stream<Item = Result<DirectoryEntryPlus>> + Send + 'a>>
    {
        let path = parent.to_string_lossy();
        let paths = split_path(&path);

        let mut entry = &self.0.read().await.root;
        let mut parent = entry;

        for path in paths {
            parent = entry;

            if let Entry::Dir(dir) = entry {
                entry = dir
                    .children
                    .get(OsStr::new(path))
                    .ok_or_else(Errno::new_not_exist)?;
            } else {
                return Err(Errno::new_is_not_dir());
            }
        }

        if let Entry::Dir(dir) = entry {
            let pre_children = vec![
                (FileType::Directory, OsString::from("."), entry.attr(), 1),
                (FileType::Directory, OsString::from(".."), parent.attr(), 2),
            ];

            let pre_children = stream::iter(pre_children);

            let children =
                pre_children
                    .chain(stream::iter(dir.children.iter()).enumerate().map(
                        |(i, (name, entry))| {
                            let kind = entry.kind();
                            let name = name.to_owned();
                            let attr = entry.attr();

                            (kind, name, attr, i as u64 + 3)
                        },
                    ))
                    .map(|(kind, name, attr, offset)| DirectoryEntryPlus {
                        kind,
                        name,
                        offset,
                        attr,
                        entry_ttl: TTL,
                        attr_ttl: TTL,
                    })
                    .skip(offset as _)
                    .map(Ok)
                    .collect::<Vec<_>>()
                    .await;

            Ok(ReplyDirectoryPlus::new(stream::iter(children)))
        } else {
            Err(Errno::new_is_not_dir())
        }
    }

    async fn rename2(
        &self,
        req: Request,
        origin_parent: &OsStr,
        origin_name: &OsStr,
        parent: &OsStr,
        name: &OsStr,
        flags: u32,
    ) -> Result<()> {
        match flags {
            0 => {}

            // The kernel checks this too, and keeps both directories locked until the reply.
            RENAME_NOREPLACE => {
                if self.lookup(req, parent, name).await.is_ok() {
                    return Err(Errno::new_exist());
                }
            }

            RENAME_EXCHANGE => {
                return self
                    .exchange(origin_parent, origin_name, parent, name)
                    .await;
            }

            _ => return Err(libc::EINVAL.into()),
        }

        self.rename(req, origin_parent, origin_name, parent, name)
            .await
    }

    async fn lseek(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        fh: u64,
        offset: u64,
        whence: u32,
    ) -> Result<ReplyLSeek> {
        let inner = self.0.read().await;
        let file = lock(inner.file(fh)?);

        let size = file.content.len() as u64;

        // The kernel sends only these two. The content has no holes, so the only hole is its end.
        let offset = match whence as i32 {
            libc::SEEK_DATA | libc::SEEK_HOLE if offset >= size => return Err(libc::ENXIO.into()),
            libc::SEEK_DATA => offset,
            libc::SEEK_HOLE => size,
            _ => return Err(libc::EINVAL.into()),
        };

        Ok(ReplyLSeek::new(offset))
    }

    async fn copy_file_range(
        &self,
        req: Request,
        from_path: Option<&OsStr>,
        fh_in: u64,
        offset_in: u64,
        to_path: Option<&OsStr>,
        fh_out: u64,
        offset_out: u64,
        length: u64,
        flags: u64,
    ) -> Result<ReplyCopyFileRange> {
        let data = self
            .read(req, from_path, fh_in, offset_in, length as _)
            .await?;

        // write_flags set to 0 because we don't care it in this example implement
        let ReplyWrite { written, .. } = self
            .write(req, to_path, fh_out, offset_out, &data.data, 0, flags as _)
            .await?;

        Ok(ReplyCopyFileRange::new(u64::from(written)))
    }
}

fn lock(file: &Mutex<File>) -> MutexGuard<'_, File> {
    file.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Finds the directory at `path`.
fn dir_mut<'a>(mut entry: &'a mut Entry, path: &OsStr) -> Result<&'a mut Dir> {
    // the first component is the root
    for name in Path::new(path).iter().skip(1) {
        let Entry::Dir(dir) = entry else {
            return Err(Errno::new_is_not_dir());
        };

        entry = dir
            .children
            .get_mut(name)
            .ok_or_else(Errno::new_not_exist)?;
    }

    match entry {
        Entry::Dir(dir) => Ok(dir),
        Entry::File(_) => Err(Errno::new_is_not_dir()),
    }
}

fn split_path(path: &str) -> Vec<&str> {
    if path == "/" {
        vec![]
    } else {
        path.split(SEPARATOR).skip(1).collect()
    }
}

fn log_init() {
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(Level::DEBUG)
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    log_init();

    let args = env::args_os().skip(1).take(1).collect::<Vec<_>>();

    let mount_path = args.first();

    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };

    let mut mount_options = MountOptions::default();
    // .allow_other(true)
    mount_options.force_readdir_plus(true).uid(uid).gid(gid);

    let mount_path = mount_path.expect("no mount point specified");
    let not_unprivileged = env::var("NOT_UNPRIVILEGED").ok().as_deref() == Some("1");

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

    #[tokio::test]
    async fn an_unlinked_file_lives_until_its_last_release() {
        let fs = Fs::new();
        let req = Request::default();
        let [root, name, path] = ["/", "file", "/file"].map(OsStr::new);

        let first = fs.create(req, root, name, 0o600, 0, 0).await.unwrap().fh;
        let second = fs.open(req, path, 0).await.unwrap().fh;
        let file = Arc::downgrade(fs.0.read().await.file(first).unwrap());

        fs.unlink(req, root, name).await.unwrap();
        fs.release(req, None, first, 0, 0, false).await.unwrap();
        assert_eq!(file.strong_count(), 1);
        fs.write(req, None, second, 0, b"data", 0, 0).await.unwrap();
        let released = fs.write(req, None, first, 0, b"data", 0, 0).await;
        assert_eq!(released.unwrap_err(), libc::EBADF.into());

        fs.release(req, None, second, 0, 0, false).await.unwrap();
        assert_eq!(file.strong_count(), 0);
    }

    #[tokio::test]
    async fn a_file_has_one_link_until_its_name_is_gone() {
        let fs = Fs::new();
        let req = Request::default();
        let [root, a, b, path] = ["/", "a", "b", "/a"].map(OsStr::new);
        // as `ftruncate` does, which also works without the name
        let links = async |fh| {
            let reply = fs.setattr(req, None, Some(fh), SetAttr::default()).await;
            reply.unwrap().attr.nlink
        };

        let first = fs.create(req, root, a, 0o600, 0, 0).await.unwrap();
        fs.open(req, path, 0).await.unwrap();
        assert_eq!(first.attr.nlink, 1);
        assert_eq!(fs.lookup(req, root, a).await.unwrap().attr.nlink, 1);
        assert_eq!(links(first.fh).await, 1);

        let second = fs.create(req, root, b, 0o600, 0, 0).await.unwrap();
        fs.rename(req, root, b, root, a).await.unwrap();
        assert_eq!([links(first.fh).await, links(second.fh).await], [0, 1]);

        fs.unlink(req, root, a).await.unwrap();
        assert_eq!(links(second.fh).await, 0);
    }
}
