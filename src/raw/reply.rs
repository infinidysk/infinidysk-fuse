//! reply structures.
use std::ffi::OsString;
use std::num::{NonZeroU16, NonZeroU32};
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream::{self, Stream};

use crate::helper::mode_from_kind_and_perm;
use crate::raw::abi::{
    fuse_attr, fuse_attr_out, fuse_bmap_out, fuse_entry_out, fuse_kstatfs, fuse_lseek_out,
    fuse_open_out, fuse_poll_out, fuse_statfs_out, fuse_write_out,
};
#[cfg(feature = "file-lock")]
use crate::raw::abi::{fuse_file_lock, fuse_lk_out};
use crate::{FileType, Inode, Result, Timestamp};

/// file attributes
#[derive(Clone, Copy, Debug, Ord, PartialOrd, Eq, PartialEq, Hash)]
pub struct FileAttr {
    /// Inode number
    pub ino: u64,
    /// Size in bytes
    pub size: u64,
    /// Size in blocks
    pub blocks: u64,
    /// Time of last access
    pub atime: Timestamp,
    /// Time of last modification
    pub mtime: Timestamp,
    /// Time of last change
    pub ctime: Timestamp,
    #[cfg(target_os = "macos")]
    /// Time of creation (macOS only)
    pub crtime: Timestamp,
    /// Kind of file (directory, file, pipe, etc)
    pub kind: FileType,
    /// Permissions
    pub perm: u16,
    /// Number of hard links
    pub nlink: u32,
    /// User id
    pub uid: u32,
    /// Group id
    pub gid: u32,
    /// Rdev
    pub rdev: u32,
    #[cfg(target_os = "macos")]
    /// Flags (macOS only, see chflags(2))
    pub flags: u32,
    pub blksize: u32,
}

impl From<FileAttr> for fuse_attr {
    fn from(attr: FileAttr) -> Self {
        fuse_attr {
            ino: attr.ino,
            size: attr.size,
            blocks: attr.blocks,
            // NB: fuse_kernel.h defines the seconds fields as "uint64_t", but
            // they actually get cast to time_t (e.g. int64_t) inside the
            // kernel.
            atime: attr.atime.sec as u64,
            mtime: attr.mtime.sec as u64,
            ctime: attr.ctime.sec as u64,
            #[cfg(target_os = "macos")]
            crtime: attr.crtime.sec as u64,
            atimensec: attr.atime.nsec,
            mtimensec: attr.mtime.nsec,
            ctimensec: attr.ctime.nsec,
            #[cfg(target_os = "macos")]
            crtimensec: attr.crtime.nsec,
            mode: mode_from_kind_and_perm(attr.kind, attr.perm),
            nlink: attr.nlink,
            uid: attr.uid,
            gid: attr.gid,
            rdev: attr.rdev,
            blksize: attr.blksize,
            #[cfg(target_os = "macos")]
            flags: attr.flags,
            _padding: 0,
        }
    }
}

#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[non_exhaustive]
/// init reply
pub struct ReplyInit {
    /// the max write size
    pub max_write: NonZeroU32,

    /// Optional maximum number of pending background FUSE requests.
    ///
    /// The kernel queues background requests (readahead, async direct I/O) up to this
    /// limit. If `None`, defaults to `12` (the Linux kernel default).
    ///
    /// On Linux, mounts without `CAP_SYS_ADMIN` are capped at the `fuse.max_user_bgreq`
    /// module parameter, so the active kernel limit may be lower than requested.
    /// FreeBSD ignores this field. macFUSE kernel behavior is unknown.
    pub max_background: Option<NonZeroU16>,

    /// Optional congestion threshold for background FUSE requests.
    ///
    /// On Linux, when the number of pending background requests reaches or exceeds this
    /// threshold, the kernel throttles background I/O (such as async readahead and
    /// non-blocking writeback). If `None`, defaults to 75% of the effective
    /// `max_background` (integer floor, minimum `1`; for example `9` for `12`, `48` for
    /// `64`, and `1` for `1`).
    ///
    /// Values above the effective `max_background` are clamped to `max_background`.
    /// On Linux, mounts without `CAP_SYS_ADMIN` are capped at the
    /// `fuse.max_user_congthresh` module parameter, so the active kernel threshold may
    /// be lower than requested. FreeBSD ignores this field. macFUSE kernel behavior is
    /// unknown.
    pub congestion_threshold: Option<NonZeroU16>,
}

impl ReplyInit {
    /// Create a new `ReplyInit` with the given max write size.
    ///
    /// Optional fields default to `None` (`max_background = 12`,
    /// `congestion_threshold = 75%` of the effective `max_background`, minimum `1`).
    pub fn new(max_write: NonZeroU32) -> Self {
        Self {
            max_write,
            max_background: None,
            congestion_threshold: None,
        }
    }
}

#[derive(Debug, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[non_exhaustive]
/// entry reply.
pub struct ReplyEntry {
    /// the entry TTL: how long the kernel may cache the name.
    pub entry_ttl: Duration,
    /// the attribute TTL: how long the kernel may cache `attr`.
    pub attr_ttl: Duration,
    /// the attribute.
    pub attr: FileAttr,
    /// the generation.
    pub generation: u64,
}

impl ReplyEntry {
    /// Create a new `ReplyEntry` with separate TTLs for the name and the attributes.
    ///
    /// `generation` is `0`. Set the field to change it.
    pub const fn new(entry_ttl: Duration, attr_ttl: Duration, attr: FileAttr) -> Self {
        Self {
            entry_ttl,
            attr_ttl,
            attr,
            generation: 0,
        }
    }

    /// Create a `lookup` reply for a name that does not exist, which the kernel may cache for `ttl`.
    ///
    /// The kernel does not cache a plain `ENOENT` error: each access to a missing name sends
    /// another `lookup`. After this reply, a name that appears later can stay hidden until `ttl`
    /// ends. Clear it with [`Notify::invalid_entry`](crate::notify::Notify::invalid_entry).
    ///
    /// This is true for Linux and FreeBSD. macFUSE 3 ignores `ttl` and treats this like `ENOENT`.
    ///
    /// Use this only for `lookup`: the other operations that reply with a `ReplyEntry` create a
    /// name, and fail without an inode. The kernel ignores `attr`.
    pub fn negative(ttl: Duration) -> Self {
        let time = Timestamp::new(0, 0);

        Self {
            entry_ttl: ttl,
            attr_ttl: Duration::ZERO,
            attr: FileAttr {
                ino: 0,
                size: 0,
                blocks: 0,
                atime: time,
                mtime: time,
                ctime: time,
                #[cfg(target_os = "macos")]
                crtime: time,
                kind: FileType::RegularFile,
                perm: 0,
                nlink: 0,
                uid: 0,
                gid: 0,
                rdev: 0,
                #[cfg(target_os = "macos")]
                flags: 0,
                blksize: 0,
            },
            generation: 0,
        }
    }
}

impl From<ReplyEntry> for fuse_entry_out {
    fn from(entry: ReplyEntry) -> Self {
        let attr = entry.attr;

        fuse_entry_out {
            nodeid: attr.ino,
            generation: entry.generation,
            entry_valid: entry.entry_ttl.as_secs(),
            attr_valid: entry.attr_ttl.as_secs(),
            entry_valid_nsec: entry.entry_ttl.subsec_nanos(),
            attr_valid_nsec: entry.attr_ttl.subsec_nanos(),
            attr: attr.into(),
        }
    }
}

#[derive(Debug, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[non_exhaustive]
/// reply attr.
pub struct ReplyAttr {
    /// the attribute TTL.
    pub ttl: Duration,
    /// the attribute.
    pub attr: FileAttr,
}

impl ReplyAttr {
    /// Create a new `ReplyAttr`.
    pub const fn new(ttl: Duration, attr: FileAttr) -> Self {
        Self { ttl, attr }
    }
}

impl From<ReplyAttr> for fuse_attr_out {
    fn from(attr: ReplyAttr) -> Self {
        fuse_attr_out {
            attr_valid: attr.ttl.as_secs(),
            attr_valid_nsec: attr.ttl.subsec_nanos(),
            dummy: 0,
            attr: attr.attr.into(),
        }
    }
}

#[derive(Debug, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[non_exhaustive]
/// data reply.
pub struct ReplyData {
    /// the data.
    pub data: Bytes,
}

impl ReplyData {
    /// Create a new `ReplyData`.
    pub const fn new(data: Bytes) -> Self {
        Self { data }
    }
}

impl From<Bytes> for ReplyData {
    fn from(data: Bytes) -> Self {
        Self { data }
    }
}

#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[non_exhaustive]
/// open reply.
pub struct ReplyOpen {
    /// the file handle id.
    ///
    /// # Notes:
    ///
    /// if set fh 0, means use stateless IO.
    pub fh: u64,
    /// the `FOPEN_*` flags from [`raw::flags`](crate::raw::flags), such as
    /// [`FOPEN_KEEP_CACHE`](crate::raw::flags::FOPEN_KEEP_CACHE), or 0 for none.
    ///
    /// These are not the `open(2)` flags from the request. Do not copy those here: `O_WRONLY` has
    /// the value of `FOPEN_DIRECT_IO`, and `O_RDWR` has the value of `FOPEN_KEEP_CACHE`.
    ///
    /// Not every kernel supports every flag. FreeBSD 15.0, for example, ignores
    /// `FOPEN_NONSEEKABLE`.
    pub flags: u32,
}

impl ReplyOpen {
    /// Create a new `ReplyOpen`. `flags` are the `FOPEN_*` flags, see [`ReplyOpen::flags`].
    pub const fn new(fh: u64, flags: u32) -> Self {
        Self { fh, flags }
    }
}

impl From<ReplyOpen> for fuse_open_out {
    fn from(opened: ReplyOpen) -> Self {
        fuse_open_out {
            fh: opened.fh,
            open_flags: opened.flags,
            _padding: 0,
        }
    }
}

#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[non_exhaustive]
/// write reply.
pub struct ReplyWrite {
    /// the data written.
    pub written: u32,
}

impl ReplyWrite {
    /// Create a new `ReplyWrite`.
    pub const fn new(written: u32) -> Self {
        Self { written }
    }
}

impl From<ReplyWrite> for fuse_write_out {
    fn from(written: ReplyWrite) -> Self {
        fuse_write_out {
            size: written.written,
            _padding: 0,
        }
    }
}

#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[non_exhaustive]
/// statfs reply.
pub struct ReplyStatFs {
    /// the number of blocks in the filesystem.
    pub blocks: u64,
    /// the number of free blocks.
    pub bfree: u64,
    /// the number of free blocks for non-priviledge users.
    pub bavail: u64,
    /// the number of inodes.
    pub files: u64,
    /// the number of free inodes.
    pub ffree: u64,
    /// the block size.
    pub bsize: u32,
    /// the maximum length of file name.
    pub namelen: u32,
    /// the fragment size, which is the unit of `blocks`, `bfree` and `bavail`.
    ///
    /// Avoid `0`: Linux then uses `bsize`, but FreeBSD reports a block size of 0.
    pub frsize: u32,
}

impl ReplyStatFs {
    /// Create a new `ReplyStatFs` with `bsize` and `frsize` 512, and `namelen` 255.
    ///
    /// The other fields are `0`. Set the fields that differ. Set `frsize` to the size in bytes of
    /// the units that `blocks`, `bfree` and `bavail` count.
    pub const fn new() -> Self {
        Self {
            blocks: 0,
            bfree: 0,
            bavail: 0,
            files: 0,
            ffree: 0,
            bsize: 512,
            namelen: 255,
            frsize: 512,
        }
    }
}

impl Default for ReplyStatFs {
    fn default() -> Self {
        Self::new()
    }
}

impl From<ReplyStatFs> for fuse_statfs_out {
    fn from(stat_fs: ReplyStatFs) -> Self {
        fuse_statfs_out {
            st: fuse_kstatfs {
                blocks: stat_fs.blocks,
                bfree: stat_fs.bfree,
                bavail: stat_fs.bavail,
                files: stat_fs.files,
                ffree: stat_fs.ffree,
                bsize: stat_fs.bsize,
                namelen: stat_fs.namelen,
                frsize: stat_fs.frsize,
                _padding: 0,
                spare: [0; 6],
            },
        }
    }
}

#[derive(Debug, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
/// xattr reply.
pub enum ReplyXAttr {
    Size(u32),
    Data(Bytes),
}

#[derive(Debug, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
/// directory entry.
pub struct DirectoryEntry {
    /// entry inode.
    pub inode: u64,
    /// entry kind.
    pub kind: FileType,
    /// entry name.
    pub name: OsString,
    /// Directory offset of the _next_ entry
    pub offset: u64,
}

#[non_exhaustive]
/// readdir reply.
pub struct ReplyDirectory<S: Stream<Item = Result<DirectoryEntry>>> {
    pub entries: S,
}

impl<S: Stream<Item = Result<DirectoryEntry>>> ReplyDirectory<S> {
    /// Create a new `ReplyDirectory` from a stream of entries.
    pub const fn new(entries: S) -> Self {
        Self { entries }
    }
}

impl<S: Stream<Item = Result<DirectoryEntry>> + std::fmt::Debug> std::fmt::Debug
    for ReplyDirectory<S>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplyDirectory")
            .field("entries", &self.entries)
            .finish()
    }
}

#[cfg(feature = "file-lock")]
#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[non_exhaustive]
/// file lock reply.
pub struct ReplyLock {
    /// starting offset for lock.
    pub start: u64,
    /// end offset for lock.
    pub end: u64,
    /// type of lock, such as: [`F_RDLCK`], [`F_WRLCK`] and [`F_UNLCK`]
    ///
    /// [`F_RDLCK`]: libc::F_RDLCK
    /// [`F_WRLCK`]: libc::F_WRLCK
    /// [`F_UNLCK`]: libc::F_UNLCK
    pub r#type: u32,
    /// PID of process blocking our lock
    pub pid: u32,
}

#[cfg(feature = "file-lock")]
impl ReplyLock {
    /// Create a new `ReplyLock`.
    pub const fn new(start: u64, end: u64, r#type: u32, pid: u32) -> Self {
        Self {
            start,
            end,
            r#type,
            pid,
        }
    }
}

#[cfg(feature = "file-lock")]
impl From<ReplyLock> for fuse_lk_out {
    fn from(lock: ReplyLock) -> Self {
        fuse_lk_out {
            lk: fuse_file_lock {
                start: lock.start,
                end: lock.end,
                r#type: lock.r#type,
                pid: lock.pid,
            },
        }
    }
}

#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[non_exhaustive]
/// crate reply.
pub struct ReplyCreated {
    /// the entry TTL: how long the kernel may cache the name.
    pub entry_ttl: Duration,
    /// the attribute TTL: how long the kernel may cache `attr`.
    pub attr_ttl: Duration,
    /// the attribute of file.
    pub attr: FileAttr,
    /// the generation of file.
    pub generation: u64,
    /// the file handle.
    pub fh: u64,
    /// the `FOPEN_*` flags, not the `open(2)` flags from the request. See [`ReplyOpen::flags`].
    pub flags: u32,
}

impl ReplyCreated {
    /// Create a new `ReplyCreated` with separate TTLs for the name and the attributes.
    ///
    /// `generation` is `0`. Set the field to change it.
    pub const fn new(
        entry_ttl: Duration,
        attr_ttl: Duration,
        attr: FileAttr,
        fh: u64,
        flags: u32,
    ) -> Self {
        Self {
            entry_ttl,
            attr_ttl,
            attr,
            generation: 0,
            fh,
            flags,
        }
    }
}

impl From<ReplyCreated> for (fuse_entry_out, fuse_open_out) {
    fn from(created: ReplyCreated) -> Self {
        let attr = created.attr;

        let entry_out = fuse_entry_out {
            nodeid: attr.ino,
            generation: created.generation,
            entry_valid: created.entry_ttl.as_secs(),
            attr_valid: created.attr_ttl.as_secs(),
            entry_valid_nsec: created.entry_ttl.subsec_nanos(),
            attr_valid_nsec: created.attr_ttl.subsec_nanos(),
            attr: attr.into(),
        };

        let open_out = fuse_open_out {
            fh: created.fh,
            open_flags: created.flags,
            _padding: 0,
        };

        (entry_out, open_out)
    }
}

#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[non_exhaustive]
// TODO need more detail
/// bmap reply.
pub struct ReplyBmap {
    pub block: u64,
}

impl ReplyBmap {
    /// Create a new `ReplyBmap`.
    pub const fn new(block: u64) -> Self {
        Self { block }
    }
}

impl From<ReplyBmap> for fuse_bmap_out {
    fn from(bmap: ReplyBmap) -> Self {
        fuse_bmap_out { block: bmap.block }
    }
}

/*#[derive(Debug)]
pub struct ReplyIoctl {
    pub result: i32,
    pub flags: u32,
    pub in_iovs: u32,
    pub out_iovs: u32,
}*/

#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[non_exhaustive]
// TODO need more detail
/// poll reply
pub struct ReplyPoll {
    pub revents: u32,
}

impl ReplyPoll {
    /// Create a new `ReplyPoll`.
    pub const fn new(revents: u32) -> Self {
        Self { revents }
    }
}

impl From<ReplyPoll> for fuse_poll_out {
    fn from(poll: ReplyPoll) -> Self {
        fuse_poll_out {
            revents: poll.revents,
            _padding: 0,
        }
    }
}

#[derive(Debug, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
/// directory entry with attribute
pub struct DirectoryEntryPlus {
    /// the entry inode.
    pub inode: u64,
    /// the entry generation.
    pub generation: u64,
    /// the entry kind.
    pub kind: FileType,
    /// the entry name.
    pub name: OsString,
    /// Directory offset of the _next_ entry
    pub offset: u64,
    /// the entry attribute.
    pub attr: FileAttr,
    /// the entry TTL.
    pub entry_ttl: Duration,
    /// the attribute TTL.
    pub attr_ttl: Duration,
}

impl DirectoryEntryPlus {
    /// Whether the kernel counts a lookup of `attr.ino` for this entry.
    fn counts_as_lookup(&self) -> bool {
        self.attr.ino != 0 && self.name != "." && self.name != ".."
    }
}

#[non_exhaustive]
/// the readdirplus reply.
pub struct ReplyDirectoryPlus<S: Stream<Item = Result<DirectoryEntryPlus>>> {
    pub entries: S,
}

impl<S: Stream<Item = Result<DirectoryEntryPlus>>> ReplyDirectoryPlus<S> {
    /// Create a new `ReplyDirectoryPlus` from a stream of entries.
    pub const fn new(entries: S) -> Self {
        Self { entries }
    }

    /// Call `undo` with the inodes of the entries that the session took from the stream but left
    /// out of the reply, so that the filesystem can give their lookup counts back.
    ///
    /// [`Filesystem::readdirplus`][crate::raw::Filesystem::readdirplus] explains which entries
    /// count as a lookup, and when the session leaves entries out. `undo` gets the `attr.ino` of:
    ///
    /// - the last entry, if it did not fit in the reply;
    /// - all entries of this reply, if the stream yields an error, if it panics when it is polled,
    ///   or if the session cancels the request while the stream waits.
    ///
    /// Entries that do not count as a lookup are not in the list. An inode is in the list once for
    /// each count, so it can be there twice if it has two names.
    ///
    /// # How to use it
    ///
    /// - Count the lookup in the stream, as the last step before it yields the entry. The list has
    ///   only yielded entries. A count is left over if the stream takes it and then fails, panics
    ///   or is cancelled before it yields the entry, or if the filesystem counts entries that the
    ///   session never asks for. If a `forget` can remove an inode from the filesystem, get the
    ///   inode number and count the lookup under the same lock.
    /// - Call `on_unsent` last and return its result. Another adapter on top of it, such as `take`,
    ///   can end the stream without telling it. Then it takes a sent entry for an unsent one.
    /// - `undo` runs when the stream is dropped, at most once, and not at all if the list is empty.
    ///   The reply can already be sent by then. So use it only to give counts back, not to take
    ///   them.
    /// - Keep `undo` short, and do not let it panic. It runs in a destructor, also while a panic
    ///   unwinds, and a second panic aborts the process. If the counts are behind an async lock,
    ///   move the `Vec` into a task. At shutdown, that task may not run to its end.
    ///
    /// `on_unsent` only knows what the session put in the reply. The counts of these entries can be
    /// left over if the request is cancelled while the reply is written, if the write fails, or if
    /// the kernel does not process the reply.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::collections::HashMap;
    /// use std::sync::{Mutex, PoisonError};
    ///
    /// use futures_util::stream::{self, Stream};
    /// use infinidysk_fuse::raw::prelude::*;
    /// use infinidysk_fuse::{Inode, Result};
    ///
    /// /// The end of a `readdirplus` in a filesystem with fixed inode numbers.
    /// fn count_and_reply<'a>(
    ///     lookups: &'a Mutex<HashMap<Inode, u64>>,
    ///     entries: Vec<DirectoryEntryPlus>,
    /// ) -> ReplyDirectoryPlus<impl Stream<Item = Result<DirectoryEntryPlus>> + Send + 'a> {
    ///     let lookups = move || lookups.lock().unwrap_or_else(PoisonError::into_inner);
    ///
    ///     let entries = stream::iter(entries.into_iter().map(move |entry| {
    ///         // the kernel does not count a lookup for the others
    ///         if entry.attr.ino != 0 && entry.name != "." && entry.name != ".." {
    ///             *lookups().entry(entry.attr.ino).or_insert(0) += 1;
    ///         }
    ///         Ok(entry)
    ///     }));
    ///
    ///     ReplyDirectoryPlus::new(entries).on_unsent(move |inodes| {
    ///         let mut lookups = lookups();
    ///         for inode in inodes {
    ///             // like a `forget` of one lookup
    ///             if let Some(count) = lookups.get_mut(&inode) {
    ///                 *count -= 1;
    ///                 if *count == 0 {
    ///                     lookups.remove(&inode);
    ///                 }
    ///             }
    ///         }
    ///     })
    /// }
    /// ```
    #[must_use]
    pub fn on_unsent<F>(
        self,
        undo: F,
    ) -> ReplyDirectoryPlus<impl Stream<Item = Result<DirectoryEntryPlus>>>
    where
        F: FnOnce(Vec<Inode>),
    {
        let mut listing = Listing {
            entries: Box::pin(self.entries),
            unsent: Unsent {
                taken: Vec::new(),
                sent: 0,
                undo: Some(undo),
            },
        };

        // The method call moves the whole `Listing` into the closure, not its two fields, whose
        // drop order would then not be fixed.
        ReplyDirectoryPlus::new(stream::poll_fn(move |cx| listing.poll_next(cx)))
    }
}

/// The stream behind [`ReplyDirectoryPlus::on_unsent`].
struct Listing<S, F: FnOnce(Vec<Inode>)> {
    // Dropped first, so `undo` can take a lock that the stream still held.
    entries: Pin<Box<S>>,
    unsent: Unsent<F>,
}

impl<S, F> Listing<S, F>
where
    S: Stream<Item = Result<DirectoryEntryPlus>>,
    F: FnOnce(Vec<Inode>),
{
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<DirectoryEntryPlus>>> {
        let Unsent { taken, sent, .. } = &mut self.unsent;

        // Nothing is sent if this poll panics, yields an error, or waits and is then cancelled.
        *sent = 0;

        let entry = ready!(self.entries.as_mut().poll_next(cx));

        match &entry {
            // The session asks for the next entry only after it packed the one before. If it does
            // not ask again, this entry did not fit.
            Some(Ok(entry)) => {
                *sent = taken.len();
                if entry.counts_as_lookup() {
                    taken.push(entry.attr.ino);
                }
            }
            Some(Err(_)) => {}
            None => *sent = taken.len(),
        }

        Poll::Ready(entry)
    }
}

/// Calls `undo` when it is dropped.
struct Unsent<F: FnOnce(Vec<Inode>)> {
    /// The inodes of the entries that the session took and that count as a lookup, in order.
    taken: Vec<Inode>,
    /// How many of `taken` are in the reply if the session does not poll again.
    sent: usize,
    undo: Option<F>,
}

impl<F: FnOnce(Vec<Inode>)> Drop for Unsent<F> {
    fn drop(&mut self) {
        let mut unsent = std::mem::take(&mut self.taken);
        unsent.drain(..self.sent);

        if !unsent.is_empty()
            && let Some(undo) = self.undo.take()
        {
            undo(unsent);
        }
    }
}

impl<S: Stream<Item = Result<DirectoryEntryPlus>> + std::fmt::Debug> std::fmt::Debug
    for ReplyDirectoryPlus<S>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplyDirectoryPlus")
            .field("entries", &self.entries)
            .finish()
    }
}

#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[non_exhaustive]
/// the lseek reply.
pub struct ReplyLSeek {
    /// lseek offset.
    pub offset: u64,
}

impl ReplyLSeek {
    /// Create a new `ReplyLSeek`.
    pub const fn new(offset: u64) -> Self {
        Self { offset }
    }
}

impl From<ReplyLSeek> for fuse_lseek_out {
    fn from(seek: ReplyLSeek) -> Self {
        fuse_lseek_out {
            offset: seek.offset,
        }
    }
}

#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[non_exhaustive]
/// copy_file_range reply.
pub struct ReplyCopyFileRange {
    /// data copied size.
    pub copied: u64,
}

impl ReplyCopyFileRange {
    /// Create a new `ReplyCopyFileRange`.
    pub const fn new(copied: u64) -> Self {
        Self { copied }
    }
}

impl From<ReplyCopyFileRange> for fuse_write_out {
    fn from(copied: ReplyCopyFileRange) -> Self {
        fuse_write_out {
            size: copied.copied as u32,
            _padding: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::pin::pin;
    use std::task::Waker;

    use super::*;

    const ENTRY_TTL: Duration = Duration::from_millis(1_250);
    const ATTR_TTL: Duration = Duration::from_millis(30_750);

    fn attr() -> FileAttr {
        let time = Timestamp::new(0, 0);
        FileAttr {
            ino: 2,
            size: 0,
            blocks: 0,
            atime: time,
            mtime: time,
            ctime: time,
            #[cfg(target_os = "macos")]
            crtime: time,
            kind: FileType::RegularFile,
            perm: 0o644,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            #[cfg(target_os = "macos")]
            flags: 0,
            blksize: 4096,
        }
    }

    fn assert_separate_ttls(entry_out: &fuse_entry_out) {
        assert_eq!(entry_out.entry_valid, 1);
        assert_eq!(entry_out.entry_valid_nsec, 250_000_000);
        assert_eq!(entry_out.attr_valid, 30);
        assert_eq!(entry_out.attr_valid_nsec, 750_000_000);
    }

    #[test]
    fn entry_reply_sends_separate_name_and_attribute_ttls() {
        let entry = ReplyEntry::new(ENTRY_TTL, ATTR_TTL, attr());

        assert_separate_ttls(&entry.into());
    }

    #[test]
    fn negative_entry_has_no_inode_and_keeps_its_ttl() {
        let entry_out = fuse_entry_out::from(ReplyEntry::negative(ENTRY_TTL));

        assert_eq!(entry_out.nodeid, 0);
        assert_eq!(entry_out.entry_valid, 1);
        assert_eq!(entry_out.entry_valid_nsec, 250_000_000);
        assert_eq!((entry_out.attr_valid, entry_out.attr_valid_nsec), (0, 0));
    }

    #[test]
    fn create_reply_sends_separate_name_and_attribute_ttls() {
        let created = ReplyCreated::new(ENTRY_TTL, ATTR_TTL, attr(), 5, 3);

        let (entry_out, open_out) = <(fuse_entry_out, fuse_open_out)>::from(created);

        assert_separate_ttls(&entry_out);
        assert_eq!((open_out.fh, open_out.open_flags), (5, 3));
    }

    /// What one poll of a listing does.
    #[derive(Clone, Copy)]
    enum Step {
        /// Yields an entry with this name and `attr.ino`.
        Yield(&'static str, Inode),
        Fail,
        Wait,
        Panic,
    }

    impl Step {
        fn poll(self) -> Poll<Option<Result<DirectoryEntryPlus>>> {
            match self {
                Step::Yield(name, ino) => Poll::Ready(Some(Ok(DirectoryEntryPlus {
                    // not the inode that counts
                    inode: ino + 100,
                    generation: 0,
                    kind: FileType::RegularFile,
                    name: name.into(),
                    offset: 0,
                    attr: FileAttr { ino, ..attr() },
                    entry_ttl: ENTRY_TTL,
                    attr_ttl: ATTR_TTL,
                }))),
                Step::Fail => Poll::Ready(Some(Err(libc::EIO.into()))),
                Step::Wait => Poll::Pending,
                Step::Panic => panic!("the listing panics to test on_unsent"),
            }
        }
    }

    #[test]
    fn on_unsent_gets_the_inodes_of_the_entries_that_were_not_sent() {
        use Step::{Fail, Panic, Wait, Yield};

        let (a, b, link_to_a) = (Yield("a", 10), Yield("b", 11), Yield("link", 10));

        // The listing ends after the steps. The session polls it this often and then drops it.
        let cases: [(&str, &[Step], usize, &[Inode]); 11] = [
            ("not polled", &[a], 0, &[]),
            ("all entries fit", &[a, b], 3, &[]),
            ("b does not fit", &[a, b], 2, &[11]),
            ("a second name does not fit", &[a, link_to_a], 2, &[10]),
            ("`..` does not fit", &[a, Yield("..", 1)], 2, &[]),
            ("an error", &[a, b, link_to_a, Fail], 4, &[10, 11, 10]),
            ("cancelled", &[a, b, Wait], 3, &[10, 11]),
            ("waits, then all entries fit", &[a, Wait, b], 4, &[]),
            ("waits, then b does not fit", &[a, Wait, b], 3, &[11]),
            ("a panic", &[a, b, Panic], 3, &[10, 11]),
            (
                "entries without a lookup",
                &[Yield(".", 1), Yield("..", 1), Yield("zero", 0), a, Fail],
                5,
                &[10],
            ),
        ];

        for (case, steps, polls, expected) in cases {
            let mut undone = None;

            let mut steps = steps.iter();
            let listing = stream::poll_fn(|_| steps.next().map_or(Poll::Ready(None), |s| s.poll()));
            let entries = ReplyDirectoryPlus::new(listing)
                .on_unsent(|inodes| undone = Some(inodes))
                .entries;

            // As in the session, a panic of the listing drops the stream while it unwinds.
            let outcome = catch_unwind(AssertUnwindSafe(move || {
                let mut entries = pin!(entries);
                let mut cx = Context::from_waker(Waker::noop());
                for _ in 0..polls {
                    let _ = entries.as_mut().poll_next(&mut cx);
                }
            }));

            let expected = (!expected.is_empty()).then(|| expected.to_vec());
            assert_eq!(undone, expected, "{case}");
            assert_eq!(outcome.is_err(), case == "a panic", "{case}");
        }
    }
}
