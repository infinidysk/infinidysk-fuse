//! notify kernel.

use std::ffi::OsString;
use std::io::{self, IoSlice};
use std::os::unix::ffi::OsStrExt;
use std::sync::Weak;

use bytes::{Buf, Bytes};
use zerocopy::IntoBytes;

use crate::raw::abi::{
    FUSE_EXPIRE_ONLY, FUSE_NOTIFY_DELETE_OUT_SIZE, FUSE_NOTIFY_INVAL_ENTRY_OUT_SIZE,
    FUSE_NOTIFY_INVAL_INODE_OUT_SIZE, FUSE_NOTIFY_POLL_WAKEUP_OUT_SIZE,
    FUSE_NOTIFY_RETRIEVE_OUT_SIZE, FUSE_NOTIFY_STORE_OUT_SIZE, FUSE_OUT_HEADER_SIZE,
    fuse_notify_code, fuse_notify_delete_out, fuse_notify_inval_entry_out,
    fuse_notify_inval_inode_out, fuse_notify_poll_wakeup_out, fuse_notify_retrieve_out,
    fuse_notify_store_out, fuse_out_header,
};
use crate::raw::session::ResponseSender;

/// First protocol 7 minor version with `FUSE_EXPIRE_ONLY` (Linux 6.2).
const EXPIRE_ENTRY_MINOR: u32 = 38;
/// First protocol 7 minor version with `FUSE_NOTIFY_INC_EPOCH` (Linux 6.16).
const INCREMENT_EPOCH_MINOR: u32 = 44;

#[derive(Debug, Clone)]
/// Send notifications to the kernel.
///
/// Every method waits for the notification write and returns its result. A local
/// kernel rejection returns an error without ending the session. A transport
/// failure or incomplete write returns an error and signals session teardown.
/// Notifications never use the ordinary request-reply fallback.
pub struct Notify {
    sender: Weak<ResponseSender>,
    /// Protocol minor version from the kernel's `FUSE_INIT`.
    kernel_minor: u32,
}

impl Notify {
    pub(crate) fn new(sender: Weak<ResponseSender>, kernel_minor: u32) -> Self {
        Self {
            sender,
            kernel_minor,
        }
    }

    /// Send one notification and return the kernel write result.
    async fn notify(&mut self, kind: NotifyKind) -> io::Result<()> {
        let Some(sender) = self.sender.upgrade() else {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        };

        // Ask the version, not the kernel: before 7.38 it drops the entry and reports success, and
        // macFUSE answers an unknown code with an error that ends the session.
        // ponytail: an older kernel with a backported `FUSE_EXPIRE_ONLY` also gets ENOSYS. To
        // support it, read `FUSE_HAS_EXPIRE_ONLY` from `flags2` of `FUSE_INIT`.
        let required_minor = match &kind {
            NotifyKind::InvalidEntry { flags, .. } if flags & FUSE_EXPIRE_ONLY != 0 => {
                EXPIRE_ENTRY_MINOR
            }
            NotifyKind::IncrementEpoch => INCREMENT_EPOCH_MINOR,
            _ => 0,
        };
        if self.kernel_minor < required_minor {
            return Err(io::Error::from_raw_os_error(libc::ENOSYS));
        }

        match &kind {
            NotifyKind::Wakeup { kh } => {
                let out_header = fuse_out_header {
                    len: (FUSE_OUT_HEADER_SIZE + FUSE_NOTIFY_POLL_WAKEUP_OUT_SIZE) as u32,
                    error: fuse_notify_code::FUSE_POLL as i32,
                    unique: 0,
                };

                let wakeup_out = fuse_notify_poll_wakeup_out { kh: *kh };

                sender
                    .send_notification(&[
                        IoSlice::new(out_header.as_bytes()),
                        IoSlice::new(wakeup_out.as_bytes()),
                    ])
                    .await
            }

            NotifyKind::InvalidInode { inode, offset, len } => {
                let out_header = fuse_out_header {
                    len: (FUSE_OUT_HEADER_SIZE + FUSE_NOTIFY_INVAL_INODE_OUT_SIZE) as u32,
                    error: fuse_notify_code::FUSE_NOTIFY_INVAL_INODE as i32,
                    unique: 0,
                };

                let invalid_inode_out = fuse_notify_inval_inode_out {
                    ino: *inode,
                    off: *offset,
                    len: *len,
                };

                sender
                    .send_notification(&[
                        IoSlice::new(out_header.as_bytes()),
                        IoSlice::new(invalid_inode_out.as_bytes()),
                    ])
                    .await
            }

            NotifyKind::InvalidEntry {
                parent,
                name,
                flags,
            } => {
                let out_header = fuse_out_header {
                    len: (FUSE_OUT_HEADER_SIZE + FUSE_NOTIFY_INVAL_ENTRY_OUT_SIZE + name.len() + 1)
                        as u32,
                    error: fuse_notify_code::FUSE_NOTIFY_INVAL_ENTRY as i32,
                    unique: 0,
                };

                let invalid_entry_out = fuse_notify_inval_entry_out {
                    parent: *parent,
                    namelen: name.len() as _,
                    flags: *flags,
                };

                sender
                    .send_notification(&[
                        IoSlice::new(out_header.as_bytes()),
                        IoSlice::new(invalid_entry_out.as_bytes()),
                        IoSlice::new(name.as_bytes()),
                        IoSlice::new(b"\0"),
                    ])
                    .await
            }

            NotifyKind::IncrementEpoch => {
                let out_header = fuse_out_header {
                    len: FUSE_OUT_HEADER_SIZE as u32,
                    error: fuse_notify_code::FUSE_NOTIFY_INC_EPOCH as i32,
                    unique: 0,
                };

                sender
                    .send_notification(&[IoSlice::new(out_header.as_bytes())])
                    .await
            }

            NotifyKind::Delete {
                parent,
                child,
                name,
            } => {
                let out_header = fuse_out_header {
                    len: (FUSE_OUT_HEADER_SIZE + FUSE_NOTIFY_DELETE_OUT_SIZE + name.len() + 1)
                        as u32,
                    error: fuse_notify_code::FUSE_NOTIFY_DELETE as i32,
                    unique: 0,
                };

                let delete_out = fuse_notify_delete_out {
                    parent: *parent,
                    child: *child,
                    namelen: name.len() as _,
                    _padding: 0,
                };

                sender
                    .send_notification(&[
                        IoSlice::new(out_header.as_bytes()),
                        IoSlice::new(delete_out.as_bytes()),
                        IoSlice::new(name.as_bytes()),
                        IoSlice::new(b"\0"),
                    ])
                    .await
            }

            NotifyKind::Store {
                inode,
                offset,
                data,
            } => {
                let out_header = fuse_out_header {
                    len: (FUSE_OUT_HEADER_SIZE + FUSE_NOTIFY_STORE_OUT_SIZE + data.len()) as u32,
                    error: fuse_notify_code::FUSE_NOTIFY_STORE as i32,
                    unique: 0,
                };

                let store_out = fuse_notify_store_out {
                    nodeid: *inode,
                    offset: *offset,
                    size: data.len() as _,
                    _padding: 0,
                };

                sender
                    .send_notification(&[
                        IoSlice::new(out_header.as_bytes()),
                        IoSlice::new(store_out.as_bytes()),
                        IoSlice::new(data),
                    ])
                    .await
            }

            NotifyKind::Retrieve {
                notify_unique,
                inode,
                offset,
                size,
            } => {
                let out_header = fuse_out_header {
                    len: (FUSE_OUT_HEADER_SIZE + FUSE_NOTIFY_RETRIEVE_OUT_SIZE) as u32,
                    error: fuse_notify_code::FUSE_NOTIFY_RETRIEVE as i32,
                    unique: 0,
                };

                let retrieve_out = fuse_notify_retrieve_out {
                    notify_unique: *notify_unique,
                    nodeid: *inode,
                    offset: *offset,
                    size: *size,
                    _padding: 0,
                };

                sender
                    .send_notification(&[
                        IoSlice::new(out_header.as_bytes()),
                        IoSlice::new(retrieve_out.as_bytes()),
                    ])
                    .await
            }
        }
    }

    /// try to notify kernel the IO is ready, kernel can wakeup the waiting program.
    pub async fn wakeup(mut self, kh: u64) -> io::Result<()> {
        self.notify(NotifyKind::Wakeup { kh }).await
    }

    /// try to notify the cache invalidation about an inode.
    /// A negative offset invalidates attributes only. A zero length invalidates
    /// all cached data from the offset onward. Success does not drain earlier reads.
    ///
    /// On Linux, invalidating data waits for the reads in flight on those pages. Nothing can
    /// interrupt this wait. A process that is killed during it stays until every read gets a reply
    /// or somebody aborts the FUSE connection. Stop dispatch before you end the process: unmount
    /// successfully, or drop the [`MountHandle`](crate::raw::MountHandle), keep the runtime running
    /// and wait until this call returns. The drop itself does not wait. The handlers then have
    /// [`callback_grace`](crate::MountOptions::callback_grace) to finish. After that they are
    /// cancelled, and each read gets a reply when its handler has stopped. A refused unmount does
    /// not stop dispatch, and a blocked reader keeps its file open, so
    /// [`unmount`](crate::raw::MountHandle::unmount) can return `EBUSY`. A negative offset does
    /// not wait.
    pub async fn invalid_inode(mut self, inode: u64, offset: i64, len: i64) -> io::Result<()> {
        self.notify(NotifyKind::InvalidInode { inode, offset, len })
            .await
    }

    /// try to notify the invalidation about a directory entry.
    /// The next access sends a new `lookup`. On Linux and FreeBSD, this also clears a cached
    /// [`ReplyEntry::negative`](crate::raw::reply::ReplyEntry::negative).
    ///
    /// On Linux:
    /// - It returns `ENOENT` if the kernel does not cache the name. The kernel then does not mark
    ///   the directory as changed. If a name was added, removed or replaced in a directory whose
    ///   listing is cached, also change the `mtime` of the directory and call
    ///   [`invalid_inode(parent, 0, 0)`](Self::invalid_inode). The kernel caches a listing with
    ///   `FOPEN_CACHE_DIR`, and all listings after one `ENOSYS` from `opendir`, which is the
    ///   default. With `MountOptions::explicit_inval_data`, these two steps do not always drop the
    ///   listing. Then do not let the kernel cache listings of directories that change.
    /// - It detaches mounts at or below the name, and can drop the cached data of a file that is
    ///   not open. For changed file bytes, call [`invalid_inode`](Self::invalid_inode) on the file.
    /// - It waits for requests that hold the lock of the directory, such as `lookup`, `readdir` and
    ///   `create` in it. Do not wait for this call in such a handler, and do not hold a lock that
    ///   such a handler needs: both would wait forever. Not even `SIGKILL` interrupts this wait, so
    ///   stop dispatch before you end the process, as described in
    ///   [`invalid_inode`](Self::invalid_inode).
    pub async fn invalid_entry(mut self, parent: u64, name: OsString) -> io::Result<()> {
        self.notify(NotifyKind::InvalidEntry {
            parent,
            name,
            flags: 0,
        })
        .await
    }

    /// try to notify the kernel to check a directory entry again on its next use.
    ///
    /// Unlike [`invalid_entry`](Self::invalid_entry), this keeps the mounts at or below the name
    /// and the cached data, if the next `lookup` returns the same inode. A new size or `mtime` in
    /// that reply can still drop the data. The notes there about `ENOENT` and about waiting also
    /// apply here.
    ///
    /// A `lookup` reply from before the change that is still in flight can renew the old entry. Use
    /// [`invalid_entry`](Self::invalid_entry) for a name that was removed or replaced.
    ///
    /// # Errors
    ///
    /// `ENOSYS`, without sending anything, if the kernel does not support this: Linux before 6.2,
    /// macOS and FreeBSD. [`invalid_entry`](Self::invalid_entry) works there, but on Linux it
    /// detaches mounts at or below the name.
    pub async fn expire_entry(mut self, parent: u64, name: OsString) -> io::Result<()> {
        self.notify(NotifyKind::InvalidEntry {
            parent,
            name,
            flags: FUSE_EXPIRE_ONLY,
        })
        .await
    }

    /// try to notify the kernel to look up every cached name again, also names cached as missing.
    ///
    /// Use this for a change that is too large to report name by name, because it has a cost: on
    /// the next access to a name, the kernel sends a `lookup`, can drop the cached data of a file
    /// that is not open, and detaches mounts at or below the name. Do not rely on it to drop
    /// attributes or data: use [`invalid_inode`](Self::invalid_inode) for those.
    ///
    /// - Before Linux 7.2, cached listings can stay stale. Also change the `mtime` of these
    ///   directories and call [`invalid_inode(dir, 0, 0)`](Self::invalid_inode). The limit of
    ///   `MountOptions::explicit_inval_data` in [`invalid_entry`](Self::invalid_entry) also
    ///   applies.
    /// - A `readdirplus` reply from before the change that is still in flight can bring old names
    ///   back.
    /// - Linux 6.16, and 6.17 before 6.17.4, can leak a memory page on each call.
    ///
    /// # Errors
    ///
    /// `ENOSYS`, without sending anything, if the kernel does not support this: Linux before 6.16,
    /// macOS and FreeBSD.
    pub async fn increment_epoch(mut self) -> io::Result<()> {
        self.notify(NotifyKind::IncrementEpoch).await
    }

    /// try to notify a directory entry has been deleted.
    pub async fn delete(mut self, parent: u64, child: u64, name: OsString) -> io::Result<()> {
        self.notify(NotifyKind::Delete {
            parent,
            child,
            name,
        })
        .await
    }

    /// try to push the data in an inode for updating the kernel cache.
    /// An error may leave part of the data stored in the kernel cache.
    pub async fn store(mut self, inode: u64, offset: u64, mut data: impl Buf) -> io::Result<()> {
        self.notify(NotifyKind::Store {
            inode,
            offset,
            data: data.copy_to_bytes(data.remaining()),
        })
        .await
    }

    /// try to retrieve data in an inode from the kernel cache.
    /// Success submits the request; the data arrives later through `Filesystem::notify_reply`.
    pub async fn retrieve(
        mut self,
        notify_unique: u64,
        inode: u64,
        offset: u64,
        size: u32,
    ) -> io::Result<()> {
        self.notify(NotifyKind::Retrieve {
            notify_unique,
            inode,
            offset,
            size,
        })
        .await
    }
}

#[derive(Debug)]
/// the kind of notify.
enum NotifyKind {
    /// notify the IO is ready.
    Wakeup { kh: u64 },

    // TODO need check is right or not
    /// notify the cache invalidation about an inode.
    InvalidInode { inode: u64, offset: i64, len: i64 },

    /// notify the invalidation about a directory entry.
    InvalidEntry {
        parent: u64,
        name: OsString,
        flags: u32,
    },

    /// notify that all cached names may have changed.
    IncrementEpoch,

    /// notify a directory entry has been deleted.
    Delete {
        parent: u64,
        child: u64,
        name: OsString,
    },

    /// push the data in an inode for updating the kernel cache.
    Store {
        inode: u64,
        offset: u64,
        data: Bytes,
    },

    /// retrieve data in an inode from the kernel cache.
    Retrieve {
        notify_unique: u64,
        inode: u64,
        offset: u64,
        size: u32,
    },
}
