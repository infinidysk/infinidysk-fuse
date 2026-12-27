//! Builds the reply structs from outside the crate, where `#[non_exhaustive]` forbids literals.
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use futures_util::stream;
#[cfg(feature = "file-lock")]
use infinidysk_fuse::raw::reply::ReplyLock;
use infinidysk_fuse::raw::reply::{
    ReplyBmap, ReplyCopyFileRange, ReplyData, ReplyLSeek, ReplyOpen, ReplyPoll, ReplyStatFs,
    ReplyWrite,
};
use infinidysk_fuse::{FileType, Timestamp, path, raw};

const TTL: Duration = Duration::from_millis(1_500);

#[test]
fn raw_replies() {
    let time = Timestamp::new(0, 0);
    let attr = raw::reply::FileAttr {
        ino: 1,
        size: 0,
        blocks: 0,
        atime: time,
        mtime: time,
        ctime: time,
        #[cfg(target_os = "macos")]
        crtime: time,
        kind: FileType::Directory,
        perm: 0o755,
        nlink: 2,
        uid: 0,
        gid: 0,
        rdev: 0,
        #[cfg(target_os = "macos")]
        flags: 0,
        blksize: 4096,
    };
    let reply = raw::reply::ReplyAttr::new(TTL, attr);
    assert_eq!((reply.ttl, reply.attr), (TTL, attr));

    let _ = raw::reply::ReplyDirectory::new(stream::empty()).entries;
    let _ = raw::reply::ReplyDirectoryPlus::new(stream::empty()).entries;
}

#[test]
fn path_replies() {
    let time = SystemTime::UNIX_EPOCH;
    let attr = path::reply::FileAttr {
        size: 0,
        blocks: 0,
        atime: time,
        mtime: time,
        ctime: time,
        #[cfg(target_os = "macos")]
        crtime: time,
        kind: FileType::Directory,
        perm: 0o755,
        nlink: 2,
        uid: 0,
        gid: 0,
        rdev: 0,
        #[cfg(target_os = "macos")]
        flags: 0,
        blksize: 4096,
    };
    let reply = path::reply::ReplyAttr::new(TTL, attr);
    assert_eq!((reply.ttl, reply.attr), (TTL, attr));

    let _ = path::reply::ReplyDirectory::new(stream::empty()).entries;
    let _ = path::reply::ReplyDirectoryPlus::new(stream::empty()).entries;
}

#[test]
fn replies_of_both_layers() {
    let data = Bytes::from_static(b"data");
    assert_eq!(ReplyData::new(data.clone()).data, data);

    let open = ReplyOpen::new(1, 2);
    assert_eq!((open.fh, open.flags), (1, 2));

    assert_eq!(ReplyWrite::new(3).written, 3);
    assert_eq!(ReplyBmap::new(4).block, 4);
    assert_eq!(ReplyPoll::new(5).revents, 5);
    assert_eq!(ReplyLSeek::new(6).offset, 6);
    assert_eq!(ReplyCopyFileRange::new(7).copied, 7);

    #[cfg(feature = "file-lock")]
    {
        let lock = ReplyLock::new(1, 2, 3, 4);
        assert_eq!((lock.start, lock.end, lock.r#type, lock.pid), (1, 2, 3, 4));
    }
}

#[test]
fn statfs_starts_with_usable_limits() {
    const STATFS: ReplyStatFs = ReplyStatFs::new();

    assert_eq!(
        (STATFS.bsize, STATFS.frsize, STATFS.namelen),
        (512, 512, 255)
    );
    assert_eq!((STATFS.blocks, STATFS.bfree, STATFS.bavail), (0, 0, 0));
    assert_eq!((STATFS.files, STATFS.ffree), (0, 0));
    assert_eq!(ReplyStatFs::default(), STATFS);
}
