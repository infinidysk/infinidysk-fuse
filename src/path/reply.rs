//! reply structures.
use std::ffi::OsString;
use std::num::{NonZeroU16, NonZeroU32};
use std::time::{Duration, SystemTime};

use futures_util::stream::Stream;

#[cfg(feature = "file-lock")]
pub use crate::raw::reply::ReplyLock;
pub use crate::raw::reply::{
    ReplyBmap, ReplyCopyFileRange, ReplyData, ReplyLSeek, ReplyOpen, ReplyPoll, ReplyStatFs,
    ReplyWrite, ReplyXAttr,
};
use crate::{FileType, Inode, Result};

/// file attributes
#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
pub struct FileAttr {
    /// Size in bytes
    pub size: u64,
    /// Size in blocks
    pub blocks: u64,
    /// Time of last access
    pub atime: SystemTime,
    /// Time of last modification
    pub mtime: SystemTime,
    /// Time of last change
    pub ctime: SystemTime,
    #[cfg(target_os = "macos")]
    /// Time of creation (macOS only)
    pub crtime: SystemTime,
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

impl From<(Inode, FileAttr)> for crate::raw::reply::FileAttr {
    fn from((inode, attr): (u64, FileAttr)) -> Self {
        crate::raw::reply::FileAttr {
            ino: inode,
            size: attr.size,
            blocks: attr.blocks,
            atime: attr.atime.into(),
            mtime: attr.mtime.into(),
            ctime: attr.ctime.into(),
            #[cfg(target_os = "macos")]
            crtime: attr.crtime.into(),
            kind: attr.kind,
            perm: attr.perm,
            nlink: attr.nlink,
            uid: attr.uid,
            gid: attr.gid,
            rdev: attr.rdev,
            #[cfg(target_os = "macos")]
            flags: attr.flags,
            blksize: attr.blksize,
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
}

impl ReplyEntry {
    /// Create a new `ReplyEntry` with separate TTLs for the name and the attributes.
    pub const fn new(entry_ttl: Duration, attr_ttl: Duration, attr: FileAttr) -> Self {
        Self {
            entry_ttl,
            attr_ttl,
            attr,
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
    /// `generation` is `0`. The path layer always sends `0`.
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

#[derive(Debug, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
/// directory entry.
pub struct DirectoryEntry {
    /// entry kind.
    pub kind: FileType,
    /// entry name.
    pub name: OsString,
    /// Directory offset of the _next_ entry
    pub offset: i64,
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

/*#[derive(Debug)]
pub struct ReplyIoctl {
    pub result: i32,
    pub flags: u32,
    pub in_iovs: u32,
    pub out_iovs: u32,
}*/

#[derive(Debug, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
/// directory entry with attribute
pub struct DirectoryEntryPlus {
    /// the entry kind.
    pub kind: FileType,
    /// the entry name.
    pub name: OsString,
    /// Directory offset of the _next_ entry
    pub offset: i64,
    /// the entry attribute.
    pub attr: FileAttr,
    /// the entry TTL.
    pub entry_ttl: Duration,
    /// the attribute TTL.
    pub attr_ttl: Duration,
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
}
