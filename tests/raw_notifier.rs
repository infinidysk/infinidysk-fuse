//! Opt-in Linux kernel regression, independent of path bridge and directory replies.
#![cfg(all(
    target_os = "linux",
    feature = "tokio-runtime",
    not(feature = "async-io-runtime"),
    feature = "unprivileged"
))]
use std::{
    ffi::OsStr,
    io::{Read, Seek, SeekFrom},
    num::NonZeroU32,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, UNIX_EPOCH},
};

use bytes::Bytes;
use infinidysk_fuse::{FileType, MountOptions, Result, raw::prelude::*};
struct State {
    content: Mutex<Vec<u8>>,
    entry: Mutex<Option<u64>>,
    /// Whether the name "late" exists. Until then, `lookup` lets the kernel cache that it does not.
    late_exists: AtomicBool,
    lookups: AtomicUsize,
    /// GETATTR requests for the file, inode 2.
    getattrs: AtomicUsize,
    notifier: Mutex<Option<Notify>>,
    initialized: AtomicUsize,
    callbacks: AtomicUsize,
    ready: tokio::sync::Notify,
}
struct Probe(Arc<State>);
fn attr(ino: u64) -> FileAttr {
    FileAttr {
        ino,
        size: if ino == 2 { 6 } else { 0 },
        blocks: 1,
        atime: UNIX_EPOCH.into(),
        mtime: UNIX_EPOCH.into(),
        ctime: UNIX_EPOCH.into(),
        kind: if ino == 1 {
            FileType::Directory
        } else {
            FileType::RegularFile
        },
        perm: if ino == 1 { 0o755 } else { 0o644 },
        nlink: if ino == 1 { 2 } else { 1 },
        uid: unsafe { libc::geteuid() },
        gid: unsafe { libc::getegid() },
        rdev: 0,
        blksize: 4096,
    }
}
impl Filesystem for Probe {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        self.0.initialized.fetch_add(1, Ordering::SeqCst);
        Ok(ReplyInit::new(NonZeroU32::new(65536).unwrap()))
    }
    async fn ready(&self, notify: Notify) {
        assert_eq!(self.0.initialized.load(Ordering::SeqCst), 1);
        self.0.callbacks.fetch_add(1, Ordering::SeqCst);
        *self.0.notifier.lock().unwrap() = Some(notify);
        self.0.ready.notify_one();
    }
    async fn destroy(&self, _: Request) {}
    #[cfg(feature = "file-lock")]
    async fn getlk(
        &self,
        _: Request,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u32,
        _: u32,
    ) -> Result<ReplyLock> {
        Err(libc::ENOSYS.into())
    }
    #[cfg(feature = "file-lock")]
    async fn setlk(
        &self,
        _: Request,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u32,
        _: u32,
        _: bool,
    ) -> Result<()> {
        Err(libc::ENOSYS.into())
    }
    async fn lookup(&self, _: Request, parent: u64, name: &OsStr) -> Result<ReplyEntry> {
        self.0.lookups.fetch_add(1, Ordering::SeqCst);
        if parent == 1 && name == "late" && !self.0.late_exists.load(Ordering::SeqCst) {
            return Ok(ReplyEntry::negative(Duration::from_secs(60)));
        }
        if parent != 1 || (name != "file" && name != "late") {
            return Err(libc::ENOENT.into());
        }
        let ino = self.0.entry.lock().unwrap().ok_or(libc::ENOENT)?;
        Ok(ReplyEntry::new(
            Duration::from_secs(60),
            Duration::from_secs(60),
            attr(ino),
        ))
    }
    async fn getattr(&self, _: Request, ino: u64, _: Option<u64>, _: u32) -> Result<ReplyAttr> {
        if ino == 2 {
            self.0.getattrs.fetch_add(1, Ordering::SeqCst);
        }
        if ino != 1 && ino != 2 && ino != 3 {
            return Err(libc::ENOENT.into());
        }
        Ok(ReplyAttr {
            ttl: Duration::from_secs(60),
            attr: attr(ino),
        })
    }
    async fn open(&self, _: Request, _: u64, _: u32) -> Result<ReplyOpen> {
        Ok(ReplyOpen { fh: 1, flags: 0 })
    }
    async fn read(
        &self,
        _: Request,
        ino: u64,
        _: u64,
        offset: u64,
        size: u32,
    ) -> Result<ReplyData> {
        if ino != 2 {
            return Err(libc::EINVAL.into());
        }
        let content = self.0.content.lock().unwrap();
        let start = (offset as usize).min(content.len());
        let end = start.saturating_add(size as usize).min(content.len());
        Ok(ReplyData {
            data: Bytes::copy_from_slice(&content[start..end]),
        })
    }
    async fn flush(&self, _: Request, _: u64, _: u64, _: u64) -> Result<()> {
        Ok(())
    }
    async fn release(&self, _: Request, _: u64, _: u64, _: u32, _: u64, _: bool) -> Result<()> {
        Ok(())
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn invalidate_cached_data_without_poll() {
    with_mounted_probe(|root, state| {
        let mut file = std::fs::File::open(root.join("file")).unwrap();
        let mut bytes = [0; 6];
        file.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"before");
        *state.content.lock().unwrap() = b"after!".to_vec();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_exact(&mut bytes).unwrap();
        assert_eq!(
            &bytes, b"before",
            "the page cache must be demonstrated before invalidation"
        );
        // No poll implementation and no lock held while notifying the kernel.
        let notify = state.notifier.lock().unwrap().clone().unwrap();
        tokio::runtime::Handle::current()
            .block_on(notify.invalid_inode(2, 0, 0))
            .unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"after!");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux 5.2, /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn explicit_invalidation_skips_getattr_before_cached_reads() {
    let mut explicit = MountOptions::default();
    explicit.explicit_inval_data(true);
    // The default mode is the control: it proves that the counter sees the request.
    for (options, expected) in [(MountOptions::default(), 1), (explicit, 0)] {
        with_mounted_probe_options(options, move |root, state| {
            let mut file = std::fs::File::open(root.join("file")).unwrap();
            // Never read past the end: that refreshes expired attributes in both modes.
            let mut bytes = [0; 6];
            file.read_exact(&mut bytes).unwrap();
            *state.content.lock().unwrap() = b"after!".to_vec();
            let getattrs = state.getattrs.load(Ordering::SeqCst);

            // A negative offset expires the attributes and keeps the pages.
            let notify = state.notifier.lock().unwrap().clone().unwrap();
            tokio::runtime::Handle::current()
                .block_on(notify.invalid_inode(2, -1, 0))
                .unwrap();
            file.seek(SeekFrom::Start(0)).unwrap();
            file.read_exact(&mut bytes).unwrap();

            assert_eq!(&bytes, b"before", "the page cache must serve the read");
            assert_eq!(
                state.getattrs.load(Ordering::SeqCst) - getattrs,
                expected,
                "GETATTR requests before the cached read"
            );
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn store_cached_data_without_poll() {
    with_mounted_probe(|root, state| {
        let mut file = std::fs::File::open(root.join("file")).unwrap();
        let mut bytes = [0; 6];
        file.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"before");

        let notify = state.notifier.lock().unwrap().clone().unwrap();
        tokio::runtime::Handle::current()
            .block_on(notify.store(2, 2, Bytes::from_static(b"\0\xff!")))
            .unwrap();

        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"be\0\xff!e");
        assert_eq!(&*state.content.lock().unwrap(), b"before");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn invalidate_cached_entry_without_poll() {
    with_mounted_probe(|root, state| {
        let path = root.join("file");
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), 2);
        let lookups = state.lookups.load(Ordering::SeqCst);
        assert!(lookups > 0, "the initial lookup must reach the filesystem");

        *state.entry.lock().unwrap() = Some(3);
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), 2);
        assert_eq!(
            state.lookups.load(Ordering::SeqCst),
            lookups,
            "the old directory entry must be cached before invalidation"
        );

        let notify = state.notifier.lock().unwrap().clone().unwrap();
        tokio::runtime::Handle::current()
            .block_on(notify.invalid_entry(1, "file".into()))
            .unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), 3);
        assert!(
            state.lookups.load(Ordering::SeqCst) > lookups,
            "invalidating the entry must force a fresh lookup"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn delete_cached_entry_without_poll() {
    with_mounted_probe(|root, state| {
        let path = root.join("file");
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), 2);
        let lookups = state.lookups.load(Ordering::SeqCst);
        assert!(lookups > 0, "the initial lookup must reach the filesystem");

        *state.entry.lock().unwrap() = None;
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), 2);
        assert_eq!(
            state.lookups.load(Ordering::SeqCst),
            lookups,
            "the deleted directory entry must still be cached before notification"
        );

        let notify = state.notifier.lock().unwrap().clone().unwrap();
        tokio::runtime::Handle::current()
            .block_on(notify.delete(1, 2, "file".into()))
            .unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap_err().raw_os_error(),
            Some(libc::ENOENT)
        );
        assert!(
            state.lookups.load(Ordering::SeqCst) > lookups,
            "deleting the entry must force a fresh lookup"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux 6.16 or newer, /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn epoch_makes_the_kernel_look_up_a_cached_name_once() {
    with_mounted_probe(|root, state| {
        let path = root.join("file");
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), 2);
        *state.entry.lock().unwrap() = Some(3);
        let lookups = state.lookups.load(Ordering::SeqCst);
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), 2);
        assert_eq!(
            state.lookups.load(Ordering::SeqCst),
            lookups,
            "the old name must be cached before the notification"
        );

        let notify = state.notifier.lock().unwrap().clone().unwrap();
        tokio::runtime::Handle::current()
            .block_on(notify.increment_epoch())
            .unwrap();
        for _ in 0..2 {
            assert_eq!(std::fs::metadata(&path).unwrap().ino(), 3);
        }
        assert_eq!(state.lookups.load(Ordering::SeqCst), lookups + 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux 6.2 or newer, /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn missing_name_is_cached_until_it_expires() {
    with_mounted_probe(|root, state| {
        let path = root.join("late");
        let is_missing =
            || std::fs::metadata(&path).is_err_and(|err| err.raw_os_error() == Some(libc::ENOENT));
        assert!(is_missing());
        let lookups = state.lookups.load(Ordering::SeqCst);
        state.late_exists.store(true, Ordering::SeqCst);
        assert!(is_missing(), "the kernel must still use its cached answer");
        assert_eq!(state.lookups.load(Ordering::SeqCst), lookups);

        let notify = state.notifier.lock().unwrap().clone().unwrap();
        tokio::runtime::Handle::current()
            .block_on(notify.expire_entry(1, "late".into()))
            .unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), 2);
        assert_eq!(state.lookups.load(Ordering::SeqCst), lookups + 1);
    })
    .await;
}

// Keep blocking filesystem calls off the runtime workers serving FUSE requests,
// and unmount even when an assertion in the probe fails.
async fn with_mounted_probe(probe: impl FnOnce(PathBuf, Arc<State>) + Send + 'static) {
    with_mounted_probe_options(MountOptions::default(), probe).await;
}

async fn with_mounted_probe_options(
    mut options: MountOptions,
    probe: impl FnOnce(PathBuf, Arc<State>) + Send + 'static,
) {
    // One mount at a time: between fork and exec, a `fusermount3` child of another test holds a
    // copy of this test's open file, and the unmount then fails with EBUSY.
    static MOUNTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = MOUNTS.lock().await;

    let directory = tempfile::tempdir().unwrap();
    let state = Arc::new(State {
        content: Mutex::new(b"before".to_vec()),
        entry: Mutex::new(Some(2)),
        late_exists: AtomicBool::new(false),
        lookups: AtomicUsize::new(0),
        getattrs: AtomicUsize::new(0),
        notifier: Mutex::new(None),
        initialized: AtomicUsize::new(0),
        callbacks: AtomicUsize::new(0),
        ready: tokio::sync::Notify::new(),
    });
    options.fs_name("fuse3-notifier-test").write_back(false);
    let mut mount = Session::new(options)
        .mount_with_unprivileged(Probe(state.clone()), directory.path())
        .await
        .expect("explicitly requested kernel test requires working FUSE");
    let initialized = tokio::time::timeout(Duration::from_secs(10), state.ready.notified()).await;
    let result = if initialized.is_ok() {
        let root = directory.path().to_path_buf();
        let state = state.clone();
        Some(tokio::task::spawn_blocking(move || probe(root, state)).await)
    } else {
        None
    };
    let unmounted = tokio::time::timeout(Duration::from_secs(10), mount.unmount()).await;
    assert!(initialized.is_ok(), "notifier callback did not run");
    result.expect("initialized mount").unwrap();
    unmounted.unwrap().unwrap();
    assert_eq!(state.callbacks.load(Ordering::SeqCst), 1);
}
