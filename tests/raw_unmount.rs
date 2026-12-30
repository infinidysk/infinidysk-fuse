//! Opt-in Linux checks that a failed session still unmounts.
#![cfg(all(target_os = "linux", feature = "unprivileged"))]
use std::assert_matches;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt::Debug;
use std::num::NonZeroU32;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use infinidysk_fuse::raw::MountHandle;
use infinidysk_fuse::{FileType, Inode, MountOptions, Result, Timestamp, raw::prelude::*};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

mod common;
use common::{escape_mountinfo_path, is_mounted, mountinfo_contains, try_is_mounted};

const WAIT: Duration = Duration::from_secs(10);
const PRE_INIT_CHILD_ENV: &str = "INFINIDYSK_PRE_INIT_CHILD";
const PRE_INIT_DIR_ENV: &str = "INFINIDYSK_PRE_INIT_DIR";

/// Serializes mounted tests within this test binary. Concurrent tests calling `fusermount3`
/// (`fork` + `exec`) can otherwise briefly inherit another test's `O_CLOEXEC` busy descriptor
/// across `close()`, causing transient `EBUSY` on unmount.
async fn mount_test_guard() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

struct DropTeardownTracker {
    next_id: AtomicU64,
    completed: Mutex<HashSet<String>>,
    notify: Notify,
    on_busy_retry: Mutex<HashMap<String, Box<dyn FnOnce() + Send>>>,
}

#[derive(Default)]
struct TeardownEventVisitor {
    message: Option<String>,
    path: Option<String>,
    on_drop: Option<bool>,
}

impl Visit for TeardownEventVisitor {
    fn record_bool(&mut self, field: &Field, value: bool) {
        if field.name() == "on_drop" {
            self.on_drop = Some(value);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message = Some(value.to_owned()),
            "path" => self.path = Some(value.to_owned()),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        match field.name() {
            "message" => self.message = Some(format!("{value:?}")),
            "path" => self.path = Some(format!("{value:?}")),
            _ => {}
        }
    }
}

impl Subscriber for &'static DropTeardownTracker {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut visitor = TeardownEventVisitor::default();
        event.record(&mut visitor);
        if visitor.message.as_deref()
            == Some("mount still busy after the session failed, trying again")
            && let Some(path) = &visitor.path
        {
            let action = self
                .on_busy_retry
                .lock()
                .expect("teardown tracker mutex")
                .remove(path);
            if let Some(action) = action {
                action();
            }
        }
        if visitor.message.as_deref() == Some("mount teardown finished")
            && visitor.on_drop == Some(true)
            && let Some(path) = visitor.path
        {
            self.completed
                .lock()
                .expect("teardown tracker mutex")
                .insert(path);
            self.notify.notify_waiters();
        }
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

fn installed_drop_teardown_tracker() -> &'static DropTeardownTracker {
    static INSTALLED: OnceLock<&'static DropTeardownTracker> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let leaked: &'static DropTeardownTracker = Box::leak(Box::new(DropTeardownTracker {
            next_id: AtomicU64::new(1),
            completed: Mutex::new(HashSet::new()),
            notify: Notify::new(),
            on_busy_retry: Mutex::new(HashMap::new()),
        }));
        tracing::subscriber::set_global_default(leaked)
            .expect("raw_unmount installs the global drop teardown tracker once");
        leaked
    })
}

/// Runs `action` when the unmount of the failed session at this path was refused with `EBUSY` and is
/// about to try again. It runs on the unmount thread, so the next attempt waits for it.
fn on_busy_retry(canonical_path: &Path, action: impl FnOnce() + Send + 'static) {
    installed_drop_teardown_tracker()
        .on_busy_retry
        .lock()
        .expect("teardown tracker mutex")
        .insert(canonical_path.display().to_string(), Box::new(action));
}

async fn wait_for_drop_teardown(canonical_path: &Path) {
    let tracker = installed_drop_teardown_tracker();
    let target = canonical_path.display().to_string();
    loop {
        let mut notified = pin!(tracker.notify.notified());
        notified.as_mut().enable();
        if tracker
            .completed
            .lock()
            .expect("teardown tracker mutex")
            .contains(&target)
        {
            return;
        }
        notified.await;
    }
}

/// Fails INIT, which leaves a disconnected mount behind until someone unmounts it.
struct FailingInit {
    init_called: Arc<Notify>,
    gate: Option<Arc<Notify>>,
}

impl Filesystem for FailingInit {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        self.init_called.notify_one();
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }
        Err(libc::EXDEV.into())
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
}

/// Guard around [`tempfile::TempDir`] that leaves the directory in place on drop when its
/// canonical path is still mounted, so unwinding after a wedged-mount timeout never hangs inside
/// `remove_dir_all`.
struct MountedTempDir {
    dir: Option<tempfile::TempDir>,
    canonical: PathBuf,
}

impl Drop for MountedTempDir {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take()
            && try_is_mounted(&self.canonical).unwrap_or(true)
        {
            let _ = dir.keep();
        }
    }
}

fn temp_mount_dir() -> (MountedTempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let canonical = std::fs::canonicalize(dir.path()).unwrap();
    (
        MountedTempDir {
            dir: Some(dir),
            canonical: canonical.clone(),
        },
        canonical,
    )
}

/// Runs a blocking filesystem call on a standalone OS thread (outside Tokio's blocking pool)
/// with an async timeout, so a wedged mount neither starves the test runtime nor hangs runtime
/// shutdown on failure.
async fn bounded_fs_call<T: Send + 'static>(
    thread_name: &'static str,
    wait: Duration,
    context: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .expect("spawn probe thread");
    timeout(wait, rx)
        .await
        .unwrap_or_else(|_| panic!("{context} timed out after {wait:?}"))
        .expect("probe thread exited without sending")
}

async fn bounded_metadata(
    path: PathBuf,
    wait: Duration,
    context: &str,
) -> std::io::Result<std::fs::Metadata> {
    bounded_fs_call("fuse-probe-metadata", wait, context, move || {
        std::fs::metadata(path)
    })
    .await
}

async fn bounded_open(
    path: PathBuf,
    wait: Duration,
    context: &str,
) -> std::io::Result<DetachedCloseFile> {
    bounded_fs_call("fuse-probe-open", wait, context, move || {
        std::fs::File::open(path).map(|file| DetachedCloseFile(Some(file)))
    })
    .await
}

async fn bounded_close(file: std::fs::File, wait: Duration, context: &str) {
    let (handoff_tx, handoff_rx) = std::sync::mpsc::sync_channel::<std::fs::File>(1);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("fuse-probe-close".into())
        .spawn(move || {
            if let Ok(file) = handoff_rx.recv() {
                drop(file);
            }
            let _ = done_tx.send(());
        });
    match spawned {
        Ok(_) => {
            if let Err(std::sync::mpsc::SendError(file)) = handoff_tx.send(file) {
                // Never synchronously close a potentially wedged FUSE fd on the test thread.
                std::mem::forget(file);
                panic!("{context}: close thread exited before receiving file");
            }
        }
        Err(err) => {
            // Never synchronously close a potentially wedged FUSE fd on the test thread.
            std::mem::forget(file);
            panic!("{context}: spawn probe close thread: {err}");
        }
    }
    timeout(wait, done_rx)
        .await
        .unwrap_or_else(|_| panic!("{context} timed out after {wait:?}"))
        .expect("probe close thread exited without sending");
}

/// Keeps a FUSE file descriptor off the test thread if a test unwinds (or a timed-out open drops
/// an unreceived channel value) before calling [`Self::close`], so a wedged `FUSE_FLUSH` cannot
/// block unwinding before `MountHandle` drops.
struct DetachedCloseFile(Option<std::fs::File>);

impl DetachedCloseFile {
    async fn close(mut self, wait: Duration, context: &str) {
        if let Some(file) = self.0.take() {
            bounded_close(file, wait, context).await;
        }
    }
}

impl Drop for DetachedCloseFile {
    fn drop(&mut self) {
        if let Some(file) = self.0.take() {
            let (tx, rx) = std::sync::mpsc::sync_channel::<std::fs::File>(1);
            let spawned = std::thread::Builder::new()
                .name("fuse-probe-unwind-close".into())
                .spawn(move || {
                    let _ = rx.recv();
                });
            match spawned {
                Ok(_) => {
                    if let Err(std::sync::mpsc::SendError(file)) = tx.send(file) {
                        // Never close a potentially wedged FUSE fd synchronously on the test thread.
                        std::mem::forget(file);
                    }
                }
                Err(_) => {
                    // Thread creation failed during unwinding; leak the fd rather than blocking
                    // the test thread in FUSE_FLUSH before MountHandle drops.
                    std::mem::forget(file);
                }
            }
        }
    }
}

fn fusectl_dir(path: &Path) -> Option<PathBuf> {
    let mountinfo = std::fs::read("/proc/self/mountinfo").ok()?;
    let expected = escape_mountinfo_path(path.as_os_str().as_bytes());
    mountinfo.split(|&b| b == b'\n').find_map(|line| {
        let mut fields = line.split(|&b| b == b' ');
        let device = fields.nth(2)?;
        if fields.nth(1)? != expected {
            return None;
        }
        let minor = std::str::from_utf8(device).ok()?.strip_prefix("0:")?;
        Some(Path::new("/sys/fs/fuse/connections").join(minor))
    })
}

/// Hold a mount reference across the failed INIT so automatic cleanup sees EBUSY.
/// Audit can block O_PATH in FUSE_GETXATTR. In that case the kernel already holds
/// the reference, but open cannot return until we release INIT.
async fn pin_mount_and_release_init(path: &Path, gate: &Notify) -> OwnedFd {
    use nix::fcntl::{OFlag, open};
    use nix::sys::stat::Mode;

    let connection = fusectl_dir(path);
    let waiting = || {
        std::fs::read_to_string(connection.as_ref()?.join("waiting"))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    let before = waiting();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let path = path.to_owned();
    let mut opening = pin!(bounded_fs_call("fuse-pin", WAIT, "pin mount", move || {
        let _ = tx.send(std::fs::canonicalize("/proc/thread-self/wchan").ok());
        open(
            &path,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
    }));
    let blocked_in_fuse = async {
        let wchan = rx.await.expect("pin thread started");
        loop {
            // INIT is gated and the pin is the only other request on this mount.
            if before.zip(waiting()).is_some_and(|(n, now)| now > n)
                || wchan
                    .as_ref()
                    .and_then(|p| std::fs::read_to_string(p).ok())
                    .is_some_and(|w| w.contains("fuse_") || w.contains("request_wait_answer"))
            {
                return;
            }
            sleep(Duration::from_millis(5)).await;
        }
    };
    let result = tokio::select! {
        fd = &mut opening => Some(fd),
        () = blocked_in_fuse => None,
    };
    gate.notify_one();
    match result {
        Some(fd) => fd,
        None => opening.await,
    }
    .expect("open O_PATH to keep the mount busy")
}

/// Mounts [`FailingInit`] and returns once INIT reached it.
async fn mount_failing(path: &Path) -> MountHandle {
    let init_called = Arc::new(Notify::new());
    let mut options = MountOptions::default();
    options.fs_name("infinidysk-fuse-unmount-test");
    let handle = Session::new(options)
        .mount_with_unprivileged(
            FailingInit {
                init_called: init_called.clone(),
                gate: None,
            },
            path,
        )
        .await
        .expect("explicitly requested kernel test requires working FUSE");
    timeout(WAIT, init_called.notified())
        .await
        .expect("INIT within the timeout");
    handle
}

/// Mounts [`FailingInit`] gated before returning `EXDEV`, so the caller can pin the mount busy
/// before the session exits and automatic cleanup runs.
async fn mount_failing_gated(path: &Path) -> (MountHandle, Arc<Notify>) {
    let init_called = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let mut options = MountOptions::default();
    options.fs_name("infinidysk-fuse-unmount-test");
    let handle = Session::new(options)
        .mount_with_unprivileged(
            FailingInit {
                init_called: init_called.clone(),
                gate: Some(gate.clone()),
            },
            path,
        )
        .await
        .expect("explicitly requested kernel test requires working FUSE");
    timeout(WAIT, init_called.notified())
        .await
        .expect("INIT within the timeout");
    assert!(is_mounted(path));
    (handle, gate)
}

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn unmount_after_a_session_error_unmounts() {
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let mut handle = mount_failing(&path).await;

    let err = timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within the timeout")
        .expect_err("init failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
    assert!(!is_mounted(&path));
}

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn awaiting_handle_after_session_error_detaches_automatically() {
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let mut handle = mount_failing(&path).await;

    let err = timeout(WAIT, &mut handle)
        .await
        .expect("session ends within the timeout")
        .expect_err("init failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");

    assert!(
        !is_mounted(&path),
        "automatic cleanup must detach dead mount before handle future resolves"
    );
    timeout(WAIT, handle.unmount())
        .await
        .expect("idempotent unmount within timeout")
        .expect("idempotent unmount succeeds");
}

/// The mount is busy when the session fails, but not for long.
async fn automatic_unmount_waits_for_a_busy_failed_mount() {
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let (pin, pinned) = std::sync::mpsc::channel::<OwnedFd>();
    on_busy_retry(&path, move || drop(pinned.recv_timeout(WAIT)));
    let (mut handle, gate) = mount_failing_gated(&path).await;
    pin.send(pin_mount_and_release_init(&path, &gate).await)
        .expect("the retry waits for the pin");

    let err = timeout(WAIT, &mut handle)
        .await
        .expect("session ends within the timeout")
        .expect_err("init failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
    assert!(!is_mounted(&path), "the dead mount is still attached");
}

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn a_busy_mount_of_a_failed_session_unmounts() {
    automatic_unmount_waits_for_a_busy_failed_mount().await;
}

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn unmount_after_polled_session_error_handles_closed_descriptor() {
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let has_unique_ids = supports_unique_mount_ids();
    let (mut handle, gate) = mount_failing_gated(&path).await;

    // Pin the mount so automatic cleanup hits EBUSY and leaves the failed mount attached while
    // the session exits and drops `/dev/fuse`.
    let busy_fd = pin_mount_and_release_init(&path, &gate).await;

    let err = timeout(WAIT, &mut handle)
        .await
        .expect("session ends within the timeout")
        .expect_err("init failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
    assert!(is_mounted(&path));
    drop(busy_fd);

    let unmount_result = timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within the timeout");
    if has_unique_ids {
        unmount_result.expect("unmount detaches failed mount with a unique ID");
        assert!(!is_mounted(&path));
    } else {
        let err =
            unmount_result.expect_err("unmount fails closed without a unique ID after fd closed");
        assert_eq!(err.kind(), std::io::ErrorKind::Other, "{err}");
        assert!(is_mounted(&path));
        let path_for_unmount = path.clone();
        tokio::task::spawn_blocking(move || external_unmount(&path_for_unmount))
            .await
            .unwrap();
        assert!(!is_mounted(&path));
    }
}

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn dropping_the_handle_after_a_session_error_unmounts() {
    let _guard = mount_test_guard().await;
    let (_directory, canonical_path) = temp_mount_dir();
    let has_unique_ids = supports_unique_mount_ids();
    let _ = installed_drop_teardown_tracker();
    let (mut handle, gate) = mount_failing_gated(&canonical_path).await;

    // Pin the mount across automatic cleanup so dropping the handle performs the final cleanup.
    let busy_fd = pin_mount_and_release_init(&canonical_path, &gate).await;

    let err = timeout(WAIT, &mut handle)
        .await
        .expect("session ends within the timeout")
        .expect_err("init failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
    assert!(is_mounted(&canonical_path));
    drop(busy_fd);

    drop(handle);
    timeout(WAIT, wait_for_drop_teardown(&canonical_path))
        .await
        .expect("drop teardown finishes within the timeout");
    if has_unique_ids {
        assert!(!is_mounted(&canonical_path));
    } else {
        assert!(is_mounted(&canonical_path));
        let path_for_unmount = canonical_path.clone();
        tokio::task::spawn_blocking(move || external_unmount(&path_for_unmount))
            .await
            .unwrap();
        assert!(!is_mounted(&canonical_path));
    }
}

/// Filesystem whose `init` waits for `gate` (when set) and serves a regular file at `probe`
/// while counting lookups and `destroy` calls.
struct ProbeFs {
    init_gate: Option<Arc<Notify>>,
    lookup_gate: Option<Arc<Notify>>,
    lookup_entered: Arc<Notify>,
    /// `ready` panics, and `destroy` too.
    panic_on_ready: bool,
    panic_on_release: bool,
    ready: Arc<Notify>,
    destroyed: Arc<Notify>,
    lookups: Arc<AtomicUsize>,
    destroy_calls: Arc<AtomicUsize>,
    notifier: Arc<Mutex<Option<infinidysk_fuse::notify::Notify>>>,
    entry_ttl: Duration,
    /// Dropped last when the session releases its final `Arc<ProbeFs>`.
    _dropped: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Default for ProbeFs {
    fn default() -> Self {
        Self {
            init_gate: None,
            lookup_gate: None,
            lookup_entered: Arc::new(Notify::new()),
            panic_on_ready: false,
            panic_on_release: false,
            ready: Arc::new(Notify::new()),
            destroyed: Arc::new(Notify::new()),
            lookups: Arc::new(AtomicUsize::new(0)),
            destroy_calls: Arc::new(AtomicUsize::new(0)),
            notifier: Arc::new(Mutex::new(None)),
            entry_ttl: Duration::from_secs(1),
            _dropped: None,
        }
    }
}

fn probe_file_attr() -> FileAttr {
    let time = Timestamp::new(0, 0);
    FileAttr {
        ino: 2,
        size: 0,
        blocks: 0,
        atime: time,
        mtime: time,
        ctime: time,
        kind: FileType::RegularFile,
        perm: 0o644,
        nlink: 1,
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: 4096,
    }
}

fn root_dir_attr() -> FileAttr {
    let time = Timestamp::new(0, 0);
    FileAttr {
        ino: 1,
        size: 0,
        blocks: 0,
        atime: time,
        mtime: time,
        ctime: time,
        kind: FileType::Directory,
        perm: 0o755,
        nlink: 2,
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: 4096,
    }
}

impl Filesystem for ProbeFs {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        if let Some(gate) = &self.init_gate {
            gate.notified().await;
        }
        Ok(ReplyInit::new(
            NonZeroU32::new(16 * 1024).expect("16 KiB is non-zero"),
        ))
    }

    async fn ready(&self, notify: infinidysk_fuse::notify::Notify) {
        *self.notifier.lock().expect("probe notifier mutex") = Some(notify);
        self.ready.notify_one();
        assert!(!self.panic_on_ready, "ready panic for the regression test");
    }

    async fn destroy(&self, _: Request) {
        self.destroy_calls.fetch_add(1, Ordering::SeqCst);
        self.destroyed.notify_one();
        assert!(
            !self.panic_on_ready,
            "destroy panic for the regression test"
        );
    }

    async fn getattr(&self, _: Request, inode: Inode, _: Option<u64>, _: u32) -> Result<ReplyAttr> {
        let attr = match inode {
            1 => root_dir_attr(),
            2 => probe_file_attr(),
            _ => return Err(libc::ENOENT.into()),
        };
        Ok(ReplyAttr::new(self.entry_ttl, attr))
    }

    async fn lookup(&self, _: Request, parent: Inode, name: &OsStr) -> Result<ReplyEntry> {
        if parent == 1 && name == "probe" {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            self.lookup_entered.notify_one();
            if let Some(gate) = &self.lookup_gate {
                gate.notified().await;
            }
            return Ok(ReplyEntry::new(
                self.entry_ttl,
                self.entry_ttl,
                probe_file_attr(),
            ));
        }
        assert!(name != "panic", "handler panic for the regression test");
        Err(libc::ENOENT.into())
    }

    async fn open(&self, _: Request, inode: Inode, _: u32) -> Result<ReplyOpen> {
        if inode == 2 {
            return Ok(ReplyOpen::new(1, 0));
        }
        Err(libc::ENOENT.into())
    }

    async fn release(&self, _: Request, _: Inode, _: u64, _: u32, _: u64, _: bool) -> Result<()> {
        assert!(
            !self.panic_on_release,
            "handler panic for the regression test"
        );
        Ok(())
    }

    async fn opendir(&self, _: Request, inode: Inode, _: u32) -> Result<ReplyOpen> {
        if inode == 1 {
            return Ok(ReplyOpen::new(2, 0));
        }
        Err(libc::ENOENT.into())
    }

    async fn releasedir(&self, _: Request, _: Inode, _: u64, _: u32) -> Result<()> {
        Ok(())
    }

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
}

fn external_unmount(path: &Path) {
    let output = std::process::Command::new("fusermount3")
        .args([OsStr::new("-u"), OsStr::new("--"), path.as_os_str()])
        .output()
        .expect("run fusermount3 -u");
    assert!(
        output.status.success(),
        "external fusermount3 -u failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
}

/// Both syscalls are needed to confirm ownership after the connection dies. Containers
/// can filter either syscall independently of the host kernel version.
fn supports_unique_mount_ids() -> bool {
    use linux_raw_sys::general::{
        __NR_listmount, __NR_statmount, MNT_ID_REQ_SIZE_VER0, STATMOUNT_MNT_BASIC,
        STATMOUNT_SB_BASIC, mnt_id_req, statmount,
    };

    let mut req = mnt_id_req {
        size: MNT_ID_REQ_SIZE_VER0,
        spare: 0,
        mnt_id: u64::MAX, // LSMT_ROOT
        param: 0,
        mnt_ns_id: 0,
    };
    let mut id = 0u64;
    // SAFETY: req is a valid v0 mnt_id_req and id has room for one mount ID.
    let count = unsafe {
        libc::syscall(
            __NR_listmount as libc::c_long,
            &raw const req,
            &raw mut id,
            1usize,
            0 as libc::c_uint,
        )
    };
    if count != 1 {
        return false;
    }

    req.mnt_id = id;
    req.param = u64::from(STATMOUNT_MNT_BASIC | STATMOUNT_SB_BASIC);
    let mut buf = std::mem::MaybeUninit::<statmount>::uninit();
    // SAFETY: req selects only fixed-size fields and buf has room for a statmount.
    let res = unsafe {
        libc::syscall(
            __NR_statmount as libc::c_long,
            &raw const req,
            buf.as_mut_ptr(),
            size_of_val(&buf),
            0 as libc::c_uint,
        )
    };
    res == 0
}

/// Runs `test` on a thread where `listmount` and `statmount` return ENOSYS, as on Linux before
/// 6.8. Needs root, because without it the filter also takes the setuid right of `fusermount3`.
fn run_without_unique_mount_ids<F: Future<Output = ()> + 'static>(test: fn() -> F) {
    use linux_raw_sys::general::{__NR_listmount, __NR_statmount};

    if !nix::unistd::geteuid().is_root() {
        eprintln!("skipped: needs root");
        return;
    }

    // Threads inherit the filter. All tests of this process share the threads of this executor, so
    // they must start before the filter.
    #[cfg(feature = "async-io-runtime")]
    async_global_executor::init();

    let run = move || {
        let op = |code: u32, k: u32, jt: u8, jf: u8| libc::sock_filter {
            code: code as u16,
            jt,
            jf,
            k,
        };
        // Load the syscall number, then return ENOSYS for the two calls and allow the others.
        let equal = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
        let ret = libc::BPF_RET | libc::BPF_K;
        let mut filter = [
            op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, 0),
            op(equal, __NR_statmount, 1, 0),
            op(equal, __NR_listmount, 0, 1),
            op(ret, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32, 0, 0),
            op(ret, libc::SECCOMP_RET_ALLOW, 0, 0),
        ];
        let program = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_mut_ptr(),
        };
        // SAFETY: `program` points to `filter`, and both live until the call returns. The filter
        // applies to this thread and to the threads and processes that it starts.
        let result = unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                0,
                &raw const program,
            )
        };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
        assert!(!supports_unique_mount_ids());

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(test());
    };
    std::thread::spawn(run).join().unwrap();
}

async fn mount_probe_fs(fs: ProbeFs, path: &Path) -> MountHandle {
    let ready = fs.ready.clone();
    let mut options = MountOptions::default();
    options.fs_name("infinidysk-fuse-no-unique-id");
    let handle = Session::new(options)
        .mount_with_unprivileged(fs, path)
        .await
        .expect("explicitly requested kernel test requires working FUSE");
    timeout(WAIT, ready.notified()).await.expect("ready");
    handle
}

#[test]
#[ignore = "requires root, Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn without_unique_mount_ids_a_handler_panic_unmounts() {
    run_without_unique_mount_ids(|| async {
        let _guard = mount_test_guard().await;
        let (_directory, path) = temp_mount_dir();
        // Nobody waits for the reply to `release`. A request that is still pending when the device
        // closes can keep the mount busy for a moment.
        let fs = ProbeFs {
            panic_on_release: true,
            ..Default::default()
        };
        let mut handle = mount_probe_fs(fs, &path).await;

        bounded_open(path.join("probe"), WAIT, "open before the panic")
            .await
            .unwrap()
            .close(WAIT, "close that panics")
            .await;
        timeout(WAIT, &mut handle)
            .await
            .expect("the session ends within the timeout")
            .expect_err("a handler panicked");
        assert!(!is_mounted(&path));
        timeout(WAIT, handle.unmount())
            .await
            .expect("unmount within the timeout")
            .expect("the mount is already gone");
    });
}

#[test]
#[ignore = "requires root, Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn without_unique_mount_ids_a_busy_mount_of_a_failed_session_unmounts() {
    run_without_unique_mount_ids(automatic_unmount_waits_for_a_busy_failed_mount);
}

/// Before the unmount tries again, another mount takes the place and the numbers of the dead one.
#[test]
#[ignore = "requires root, Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn without_unique_mount_ids_a_retry_does_not_detach_a_replacement() {
    use nix::mount::{MntFlags, MsFlags, mount, umount2};

    run_without_unique_mount_ids(|| async {
        let _guard = mount_test_guard().await;
        let (_directory, path) = temp_mount_dir();
        let (pin, pinned) = std::sync::mpsc::channel::<OwnedFd>();
        let (replaced, was_replaced) = std::sync::mpsc::channel();
        let target = path.clone();
        on_busy_retry(&path, move || {
            let pin = pinned.recv_timeout(WAIT).expect("the test pins the mount");
            umount2(&target, MntFlags::MNT_DETACH).expect("detach the dead mount");
            drop(pin);
            let (fstype, flags) = (Some("tmpfs"), MsFlags::empty());
            mount(Some("replacement"), &target, fstype, flags, None::<&str>)
                .expect("mount the replacement");
            let _ = replaced.send(());
        });
        let (mut handle, gate) = mount_failing_gated(&path).await;
        let _replacement = ForeignMount(path.clone());
        pin.send(pin_mount_and_release_init(&path, &gate).await)
            .expect("the retry waits for the pin");

        timeout(WAIT, &mut handle)
            .await
            .expect("session ends within the timeout")
            .expect_err("init failed");
        was_replaced
            .try_recv()
            .expect("the dead mount was replaced");
        assert!(is_mounted(&path), "the replacement was detached");
    });
}

#[test]
#[ignore = "requires root, Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn without_unique_mount_ids_a_panic_in_destroy_unmounts() {
    run_without_unique_mount_ids(|| async {
        let _guard = mount_test_guard().await;
        let (_directory, path) = temp_mount_dir();
        let fs = ProbeFs {
            panic_on_ready: true,
            ..Default::default()
        };
        let mut handle = mount_probe_fs(fs, &path).await;

        timeout(WAIT, &mut handle)
            .await
            .expect("the session ends within the timeout")
            .expect_err("ready and destroy panicked");
        let left = is_mounted(&path);
        if left {
            external_unmount(&path);
        }
        assert!(!left, "the dead mount is still attached");
    });
}

#[test]
#[ignore = "requires root, Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn without_unique_mount_ids_an_aborted_connection_is_an_error() {
    run_without_unique_mount_ids(|| async {
        let _guard = mount_test_guard().await;
        let (_directory, path) = temp_mount_dir();
        let mut handle = mount_probe_fs(ProbeFs::default(), &path).await;

        let connection = fusectl_dir(&path).expect("the mount is in mountinfo");
        std::fs::write(connection.join("abort"), "1").expect("abort the connection of this mount");
        let result = timeout(WAIT, &mut handle)
            .await
            .expect("the session ends within the timeout");
        // The ID could belong to another mount by now, so the library must not detach it.
        assert!(is_mounted(&path));
        result.expect_err("the dead mount is still attached");
        timeout(WAIT, handle.unmount())
            .await
            .expect("unmount within the timeout")
            .expect_err("the ownership cannot be verified");
        assert!(is_mounted(&path));

        external_unmount(&path);
        assert!(!is_mounted(&path));
    });
}

#[test]
#[ignore = "requires root, Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn without_unique_mount_ids_an_external_unmount_is_not_an_error() {
    run_without_unique_mount_ids(|| async {
        let _guard = mount_test_guard().await;
        let (_directory, path) = temp_mount_dir();
        let handle = mount_probe_fs(ProbeFs::default(), &path).await;

        let mount_path = path.clone();
        tokio::task::spawn_blocking(move || external_unmount(&mount_path))
            .await
            .unwrap();
        timeout(WAIT, handle)
            .await
            .expect("the session ends within the timeout")
            .expect("the mount is gone");
    });
}

/// The runtime stops after the session failed, but before the owner of the mount knows it. Nobody
/// serves the device any more, so the unmount must not keep it open: the helper inherits the open
/// file, and `exec` waits for the reply to its flush. The global executor of async-io does not stop.
#[cfg(feature = "tokio-runtime")]
#[test]
#[ignore = "requires root, Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn without_unique_mount_ids_dropping_the_runtime_closes_the_device() {
    // On its own thread, which inherits the filter, because it blocks on its own runtimes.
    run_without_unique_mount_ids(|| async {
        std::thread::spawn(drop_the_runtime_after_a_session_error)
            .join()
            .unwrap();
    });
}

#[cfg(feature = "tokio-runtime")]
fn drop_the_runtime_after_a_session_error() {
    let _ = installed_drop_teardown_tracker();
    let checks = tokio::runtime::Runtime::new().unwrap();
    let _guard = checks.block_on(mount_test_guard());
    let (_directory, path) = temp_mount_dir();

    // With this interval the runtime polls the future below after every task. The session releases
    // the filesystem as its last step, so the owner cannot run between that and the drop.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .event_interval(1)
        .build()
        .unwrap();
    let (handle, file, lookup) = runtime.block_on(async {
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let fs = ProbeFs {
            _dropped: Some(dropped_tx),
            ..Default::default()
        };
        let handle = mount_probe_fs(fs, &path).await;
        let file = bounded_open(path.join("probe"), WAIT, "open before the panic")
            .await
            .unwrap();
        let panics = path.join("panic");
        let lookup = std::thread::spawn(move || std::fs::metadata(panics));
        timeout(WAIT, dropped_rx)
            .await
            .expect("the session ends within the timeout")
            .expect_err("the filesystem is dropped");
        (handle, file, lookup)
    });
    drop(handle);
    drop(runtime);

    let finished = checks.block_on(async { timeout(WAIT, wait_for_drop_teardown(&path)).await });
    if finished.is_err() {
        // Ends the helper of this mount.
        let connection = fusectl_dir(&path).expect("the mount is in mountinfo");
        let _ = std::fs::write(connection.join("abort"), "1");
        let _ = checks.block_on(async { timeout(WAIT, wait_for_drop_teardown(&path)).await });
    }
    checks.block_on(file.close(WAIT, "close the file of the dead mount"));
    let _ = lookup.join();
    if is_mounted(&path) {
        external_unmount(&path);
    }
    finished.expect("the unmount waits for a device that nobody serves");
}

/// Panics in INIT without sending a reply, so only closing `/dev/fuse` wakes pending kernel access.
struct PanickingInit {
    init_called: Arc<Notify>,
    gate: Arc<Notify>,
}

impl Filesystem for PanickingInit {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        self.init_called.notify_one();
        self.gate.notified().await;
        panic!("init panic for regression test");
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
}

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn connection_info_names_the_connection() {
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let mut handle = mount_probe_fs(ProbeFs::default(), &path).await;

    let id = handle
        .connection_info()
        .expect("set before ready")
        .connection_id
        .expect("the mount was identified");
    let device = bounded_metadata(path.clone(), WAIT, "stat of the mount point")
        .await
        .expect("stat the mount point")
        .dev();
    assert_eq!(
        (libc::major(device), libc::minor(device)),
        (0, id),
        "device of the mount point"
    );
    let bdi = PathBuf::from(format!("/sys/class/bdi/0:{id}"));
    assert!(bdi.exists(), "{} is missing", bdi.display());

    timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within timeout")
        .expect("unmount succeeds");
}

/// Run in a disposable VM with an openat audit rule to exercise the FUSE_GETXATTR
/// path, even when the rule watches a file outside the mount.
#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn mount_identity_capture_does_not_block_before_init() {
    let _guard = mount_test_guard().await;
    if std::env::var_os(PRE_INIT_CHILD_ENV).is_none() {
        // Run the mount attempt in a child process behind an independent OS-level watchdog so
        // a synchronous deadlock during pre-INIT capture cannot hang this test runner.
        let (_directory, canonical_path) = temp_mount_dir();
        let exe = std::env::current_exe().expect("locate current test binary");
        let mut child = std::process::Command::new(exe)
            .args([
                "--exact",
                "mount_identity_capture_does_not_block_before_init",
                "--ignored",
                "--nocapture",
            ])
            .env(PRE_INIT_CHILD_ENV, "1")
            .env(PRE_INIT_DIR_ENV, &canonical_path)
            .spawn()
            .expect("spawn pre-INIT watchdog child");

        let cleanup_if_mounted = |path: &Path| {
            if is_mounted(path) {
                let _ = std::process::Command::new("fusermount3")
                    .args([OsStr::new("-uz"), OsStr::new("--"), path.as_os_str()])
                    .status();
            }
        };

        let deadline = Instant::now() + WAIT;
        let status = loop {
            if let Some(status) = child.try_wait().expect("poll child") {
                break Some(status);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            sleep(Duration::from_millis(20)).await;
        };

        let Some(status) = status else {
            cleanup_if_mounted(&canonical_path);
            panic!("mount and identity capture deadlocked before INIT");
        };
        if !status.success() {
            cleanup_if_mounted(&canonical_path);
            panic!("pre-INIT child test failed: {status}");
        }
        assert!(!is_mounted(&canonical_path));
        return;
    }

    let path = PathBuf::from(
        std::env::var_os(PRE_INIT_DIR_ENV).expect("parent sets mount dir for pre-INIT child"),
    );
    let gate = Arc::new(Notify::new());
    let fs = ProbeFs {
        init_gate: Some(gate.clone()),
        ..Default::default()
    };
    let ready = fs.ready.clone();
    let mut options = MountOptions::default();
    options.fs_name("infinidysk-fuse-pre-init-capture");

    // Mount (including identity capture) must return while `init` is still blocked on `gate`.
    let mut handle = timeout(
        WAIT,
        Session::new(options).mount_with_unprivileged(fs, &path),
    )
    .await
    .expect("mount and identity capture must not deadlock before INIT")
    .expect("explicitly requested kernel test requires working FUSE");

    gate.notify_one();
    timeout(WAIT, ready.notified())
        .await
        .expect("filesystem becomes ready after INIT gate is released");
    timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within timeout")
        .expect("unmount succeeds");
    assert!(!is_mounted(&path));
}

/// No client has looked up the root yet. With Linux audit enabled, fusermount3 -u can be
/// the first process to request its file capabilities after dispatch has stopped.
#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn dropping_an_untouched_mount_detaches_it() {
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let _ = installed_drop_teardown_tracker();
    let fs = ProbeFs::default();
    let ready = fs.ready.clone();
    let handle = Session::new(MountOptions::default())
        .mount_with_unprivileged(fs, &path)
        .await
        .expect("mount");
    timeout(WAIT, ready.notified()).await.expect("ready");
    drop(handle);
    timeout(WAIT, wait_for_drop_teardown(&path))
        .await
        .expect("drop teardown must finish without dispatch");
    assert!(!is_mounted(&path));
}

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn cleanup_of_externally_unmounted_a_does_not_detach_replacement_b() {
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let has_unique_ids = supports_unique_mount_ids();

    let fs_a = ProbeFs::default();
    let ready_a = fs_a.ready.clone();
    let mut opts_a = MountOptions::default();
    opts_a.fs_name("infinidysk-fuse-mount-a");
    let mut handle_a = Session::new(opts_a)
        .mount_with_unprivileged(fs_a, &path)
        .await
        .expect("mount A");
    timeout(WAIT, ready_a.notified()).await.expect("A ready");

    // Externally unmount A, then mount B at the same path.
    let path_for_unmount = path.clone();
    tokio::task::spawn_blocking(move || external_unmount(&path_for_unmount))
        .await
        .unwrap();
    assert!(!is_mounted(&path));

    let fs_b = ProbeFs::default();
    let ready_b = fs_b.ready.clone();
    let lookups_b = fs_b.lookups.clone();
    let mut opts_b = MountOptions::default();
    opts_b.fs_name("infinidysk-fuse-mount-b");
    let mut handle_b = Session::new(opts_b)
        .mount_with_unprivileged(fs_b, &path)
        .await
        .expect("mount B");
    timeout(WAIT, ready_b.notified()).await.expect("B ready");

    // Finishing cleanup for A must confirm external unmount with a unique ID (or fail closed
    // without unique mount ID / statmount on older kernels) and always leave B untouched.
    let cleanup_a = timeout(WAIT, handle_a.unmount())
        .await
        .expect("cleanup A within timeout");
    if has_unique_ids {
        cleanup_a.expect("cleanup A succeeds without detaching B");
    } else {
        let err =
            cleanup_a.expect_err("cleanup A fails closed without unique mount ID and statmount");
        assert_eq!(err.kind(), std::io::ErrorKind::Other, "{err}");
    }

    assert!(is_mounted(&path), "replacement mount B was detached");
    let meta = bounded_metadata(
        path.join("probe"),
        WAIT,
        "replacement mount B liveness probe",
    )
    .await
    .expect("B must still serve requests");
    assert!(meta.is_file());
    assert!(lookups_b.load(Ordering::SeqCst) >= 1);

    timeout(WAIT, handle_b.unmount())
        .await
        .expect("unmount B within timeout")
        .expect("unmount B succeeds");
    assert!(!is_mounted(&path));
}

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn dropping_handle_after_session_error_does_not_detach_replacement_b() {
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let _ = installed_drop_teardown_tracker();

    let (mut handle_a, gate_a) = mount_failing_gated(&path).await;
    // Pin A while INIT fails so automatic cleanup hits EBUSY and drop(handle_a) runs against B.
    let busy_fd = pin_mount_and_release_init(&path, &gate_a).await;

    let err = timeout(WAIT, &mut handle_a)
        .await
        .expect("session A ends within timeout")
        .expect_err("init failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
    assert!(is_mounted(&path));
    drop(busy_fd);

    // Externally unmount failed A, then mount working B at the same path.
    let path_for_unmount = path.clone();
    tokio::task::spawn_blocking(move || external_unmount(&path_for_unmount))
        .await
        .unwrap();
    assert!(!is_mounted(&path));

    let fs_b = ProbeFs::default();
    let ready_b = fs_b.ready.clone();
    let lookups_b = fs_b.lookups.clone();
    let mut opts_b = MountOptions::default();
    opts_b.fs_name("infinidysk-fuse-mount-b-drop");
    let mut handle_b = Session::new(opts_b)
        .mount_with_unprivileged(fs_b, &path)
        .await
        .expect("mount B");
    timeout(WAIT, ready_b.notified()).await.expect("B ready");

    // Wait for A's drop cleanup completion event before verifying replacement B.
    drop(handle_a);
    timeout(WAIT, wait_for_drop_teardown(&path))
        .await
        .expect("A's drop cleanup completes within timeout");

    assert!(
        is_mounted(&path),
        "replacement mount B was detached on drop"
    );
    let meta = bounded_metadata(
        path.join("probe"),
        WAIT,
        "replacement mount B liveness probe after drop",
    )
    .await
    .expect("B must still serve requests after A dropped");
    assert!(meta.is_file());
    assert!(lookups_b.load(Ordering::SeqCst) >= 1);

    timeout(WAIT, handle_b.unmount())
        .await
        .expect("unmount B within timeout")
        .expect("unmount B succeeds");
    assert!(!is_mounted(&path));
}

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn retained_handle_after_init_panic_does_not_hang_mount_access() {
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let has_unique_ids = supports_unique_mount_ids();

    let init_called = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let mut options = MountOptions::default();
    options.fs_name("infinidysk-fuse-init-panic");
    let mut handle = Session::new(options)
        .mount_with_unprivileged(
            PanickingInit {
                init_called: init_called.clone(),
                gate: gate.clone(),
            },
            &path,
        )
        .await
        .expect("explicitly requested kernel test requires working FUSE");

    timeout(WAIT, init_called.notified())
        .await
        .expect("INIT within timeout");
    let busy_fd = pin_mount_and_release_init(&path, &gate).await;

    let err = timeout(WAIT, &mut handle)
        .await
        .expect("panicking session ends within timeout")
        .expect_err("panicking init returns a session error");
    assert_eq!(err.kind(), std::io::ErrorKind::Other, "{err}");
    assert!(is_mounted(&path));

    // Even while `handle` is still retained and the mount stays attached, the session has closed
    // `/dev/fuse` so mount access must fail promptly instead of hanging.
    let access = bounded_metadata(
        path.join("probe"),
        WAIT,
        "accessing mount after init panic while handle is retained",
    )
    .await;
    assert!(
        access.is_err(),
        "accessing an aborted mount must fail promptly"
    );
    drop(busy_fd);

    let unmount_result = timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within timeout");
    if has_unique_ids {
        unmount_result.expect("unmount detaches dead mount with a unique ID");
    } else {
        let err =
            unmount_result.expect_err("unmount fails closed without unique mount ID and statmount");
        assert_eq!(err.kind(), std::io::ErrorKind::Other, "{err}");
        let path_for_unmount = path.clone();
        tokio::task::spawn_blocking(move || external_unmount(&path_for_unmount))
            .await
            .unwrap();
    }
    assert!(!is_mounted(&path));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn busy_unmount_keeps_serving_and_retries_on_same_handle() {
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let fs = ProbeFs {
        entry_ttl: Duration::from_secs(60),
        ..Default::default()
    };
    let ready = fs.ready.clone();
    let lookups = fs.lookups.clone();
    let destroy_calls = fs.destroy_calls.clone();
    let notifier = fs.notifier.clone();

    let mut options = MountOptions::default();
    options.fs_name("infinidysk-fuse-busy-retry");
    let mut handle = Session::new(options)
        .mount_with_unprivileged(fs, &path)
        .await
        .expect("explicitly requested kernel test requires working FUSE");
    timeout(WAIT, ready.notified()).await.expect("fs ready");
    let notify = notifier
        .lock()
        .expect("probe notifier mutex")
        .clone()
        .expect("ready stores notifier");

    // Hold a file open inside the mount so unmount hits EBUSY, while priming the dentry cache.
    let probe_path = path.join("probe");
    let busy_file = bounded_open(probe_path.clone(), WAIT, "initial probe open")
        .await
        .expect("open probe file");
    let lookups_before = lookups.load(Ordering::SeqCst);
    assert!(lookups_before >= 1, "opening probe must perform a lookup");

    // Unmount fails with EBUSY; mount stays attached and `destroy` has not run.
    let err = timeout(WAIT, handle.unmount())
        .await
        .expect("busy unmount within timeout")
        .expect_err("busy mount must refuse unmount");
    assert_eq!(err.raw_os_error(), Some(libc::EBUSY), "{err}");
    assert!(is_mounted(&path), "mount must stay attached after EBUSY");
    assert_eq!(
        destroy_calls.load(Ordering::SeqCst),
        0,
        "busy refusal must not call destroy"
    );

    // Notifications and fresh lookups keep working after the busy refusal.
    timeout(WAIT, notify.invalid_entry(1, "probe".into()))
        .await
        .expect("invalid_entry within timeout")
        .expect("invalid_entry succeeds after EBUSY");
    let meta = bounded_metadata(
        probe_path,
        WAIT,
        "fresh lookup after EBUSY and invalidation",
    )
    .await
    .expect("fresh lookup succeeds after EBUSY");
    assert!(meta.is_file());
    assert!(
        lookups.load(Ordering::SeqCst) > lookups_before,
        "invalidation must force a fresh lookup after EBUSY"
    );

    // Release the busy file off the async worker and retry on the same handle.
    busy_file.close(WAIT, "close busy probe file").await;
    timeout(WAIT, handle.unmount())
        .await
        .expect("retry unmount within timeout")
        .expect("retry unmount succeeds on the same handle");
    assert!(!is_mounted(&path));
    assert_eq!(
        destroy_calls.load(Ordering::SeqCst),
        1,
        "destroy must run exactly once"
    );

    // A further unmount on the detached handle is an idempotent no-op.
    timeout(WAIT, handle.unmount())
        .await
        .expect("idempotent unmount within timeout")
        .expect("idempotent unmount succeeds");
    assert_eq!(destroy_calls.load(Ordering::SeqCst), 1);
}

/// Whether a thread of this process sleeps in the notification's wait for the parent inode lock.
fn waiting_for_parent_lock() -> bool {
    std::fs::read_dir("/proc/self/task")
        .expect("read /proc/self/task")
        .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("wchan")).ok())
        .any(|wchan| wchan.contains("fuse_reverse_inval_entry") || wchan.contains("down_write"))
}

/// Aborts the connection through fusectl if the test panics, so a deadlocked `spawn_blocking`
/// notification worker still exits and cannot hang runtime shutdown.
struct AbortOnPanic(PathBuf);

impl Drop for AbortOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Some(dir) = fusectl_dir(&self.0)
        {
            let _ = std::fs::write(dir.join("abort"), "1");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn drop_finishes_when_lookup_blocks_and_invalid_entry_runs_on_same_dir() {
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let canonical_path = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    let _ = installed_drop_teardown_tracker();
    let lookup_gate = Arc::new(Notify::new());
    let fs = ProbeFs {
        lookup_gate: Some(lookup_gate.clone()),
        ..Default::default()
    };
    let ready = fs.ready.clone();
    let lookup_entered = fs.lookup_entered.clone();
    let destroyed = fs.destroyed.clone();
    let destroy_calls = fs.destroy_calls.clone();
    let notifier = fs.notifier.clone();

    let mut options = MountOptions::default();
    options
        .fs_name("infinidysk-fuse-notify-drain")
        .callback_grace(Duration::from_millis(100));
    let handle = Session::new(options)
        .mount_with_unprivileged(fs, &path)
        .await
        .expect("explicitly requested kernel test requires working FUSE");
    let _abort = AbortOnPanic(canonical_path.clone());
    timeout(WAIT, ready.notified()).await.expect("fs ready");
    let notify = notifier
        .lock()
        .expect("probe notifier mutex")
        .clone()
        .expect("ready stores notifier");

    // Start a lookup on `probe` that blocks without replying, holding the parent dir lock in the
    // kernel, then start `invalid_entry` on the same parent directory and wait until it blocks on
    // that lock.
    let probe_path = path.join("probe");
    let (lookup_done_tx, lookup_done_rx) = tokio::sync::oneshot::channel();
    let _ = std::thread::Builder::new()
        .name("fuse-probe-blocked-lookup".into())
        .spawn(move || {
            let _ = lookup_done_tx.send(std::fs::metadata(probe_path).map(|_| ()));
        })
        .expect("spawn blocked lookup thread");
    timeout(WAIT, lookup_entered.notified())
        .await
        .expect("lookup entered within timeout");

    let inval_task = tokio::spawn(notify.invalid_entry(1, "probe".into()));
    timeout(WAIT, async {
        while !waiting_for_parent_lock() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("invalid_entry reached kernel parent-lock wait");
    assert!(
        !inval_task.is_finished(),
        "invalid_entry must remain blocked on the parent dir lock before drop"
    );

    // Dropping the handle cancels lookup with EINTR after callback_grace, releasing the kernel
    // lock so invalid_entry drains, destroy runs, and Drop teardown finishes promptly.
    drop(handle);
    timeout(WAIT, destroyed.notified())
        .await
        .expect("destroy ran promptly after callback grace cancelled lookup");
    assert_eq!(destroy_calls.load(Ordering::SeqCst), 1);

    timeout(WAIT, wait_for_drop_teardown(&canonical_path))
        .await
        .expect("drop teardown finished within timeout");
    if is_mounted(&canonical_path) {
        let path_for_unmount = canonical_path.clone();
        tokio::task::spawn_blocking(move || external_unmount(&path_for_unmount))
            .await
            .expect("external cleanup unmount");
    }

    let inval_res = timeout(WAIT, inval_task)
        .await
        .expect("inval_task finished within timeout")
        .expect("inval_task did not panic");
    assert!(
        !matches!(&inval_res, Err(err) if err.raw_os_error() == Some(libc::ENODEV)),
        "invalid_entry should have entered the kernel before shutdown, got {inval_res:?}"
    );
    let _ = timeout(WAIT, lookup_done_rx)
        .await
        .expect("blocked lookup thread exited within timeout");
}

fn helper_available() -> bool {
    Path::new("/dev/fuse").exists() && which::which("fusermount3").is_ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn busy_unmount_drop_runs_destroy_drops_fs_and_disconnects_mount() {
    if !helper_available() {
        eprintln!("skipped: needs /dev/fuse and fusermount3");
        return;
    }
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let _ = installed_drop_teardown_tracker();
    let (dropped_tx, mut dropped_rx) = tokio::sync::oneshot::channel();
    let fs = ProbeFs {
        _dropped: Some(dropped_tx),
        ..Default::default()
    };
    let ready = fs.ready.clone();
    let destroy_calls = fs.destroy_calls.clone();

    let mut options = MountOptions::default();
    options.fs_name("infinidysk-fuse-busy-drop");
    let mut handle = Session::new(options)
        .mount_with_unprivileged(fs, &path)
        .await
        .expect("explicitly requested kernel test requires working FUSE");
    timeout(WAIT, ready.notified()).await.expect("fs ready");

    // Hold a directory descriptor open so unmount keeps hitting EBUSY.
    let busy_dir = bounded_open(path.clone(), WAIT, "open root dir to pin mount")
        .await
        .expect("open root dir");

    for _ in 0..3 {
        let err = timeout(WAIT, handle.unmount())
            .await
            .expect("busy unmount within timeout")
            .expect_err("busy mount must refuse unmount");
        assert_eq!(err.raw_os_error(), Some(libc::EBUSY), "{err}");
    }
    assert_eq!(destroy_calls.load(Ordering::SeqCst), 0);
    assert_matches!(
        dropped_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    );

    // Drop the handle while still busy: destroy runs once, FS drops, drop-time OS unmount fails
    // with EBUSY, `/dev/fuse` closes, and the mount stays attached returning ENOTCONN.
    drop(handle);
    let _ = timeout(WAIT, dropped_rx)
        .await
        .expect("filesystem drops promptly after handle drop");
    assert_eq!(destroy_calls.load(Ordering::SeqCst), 1);

    timeout(WAIT, wait_for_drop_teardown(&path))
        .await
        .expect("drop teardown finishes within timeout");
    assert!(is_mounted(&path), "busy mount must stay attached on drop");

    let err = bounded_metadata(
        path.join("probe"),
        WAIT,
        "access disconnected mount after busy drop",
    )
    .await
    .expect_err("disconnected mount must fail access");
    assert_eq!(err.raw_os_error(), Some(libc::ENOTCONN), "{err}");

    // Closing the busy descriptor does not detach the disconnected mount by itself.
    busy_dir.close(WAIT, "close busy dir descriptor").await;
    assert!(
        is_mounted(&path),
        "disconnected mount stays attached until externally unmounted"
    );

    let cleanup_path = path.clone();
    tokio::task::spawn_blocking(move || external_unmount(&cleanup_path))
        .await
        .expect("external cleanup unmount");
    assert!(!is_mounted(&path));
}

/// A mount that is not ours, on or below the FUSE mount. Detached on drop, also after a panic.
struct ForeignMount(PathBuf);

impl ForeignMount {
    /// Mounts a tmpfs named `source`, or binds the file `source` when `bind` is set.
    async fn new(source: &Path, target: &Path, bind: bool) -> Self {
        use nix::mount::{MsFlags, mount};

        let (source, path) = (source.to_owned(), target.to_owned());
        bounded_fs_call("foreign-mount", WAIT, "foreign mount", move || {
            let (fstype, flags) = if bind {
                (None, MsFlags::MS_BIND)
            } else {
                (Some("tmpfs"), MsFlags::empty())
            };
            mount(Some(&source), &path, fstype, flags, None::<&str>)
        })
        .await
        .expect("mount as root");
        Self(target.to_owned())
    }
}

impl Drop for ForeignMount {
    fn drop(&mut self) {
        use nix::mount::{MntFlags, umount2};

        let _ = umount2(&self.0, MntFlags::MNT_DETACH | MntFlags::UMOUNT_NOFOLLOW);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires root, Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn unmount_lazy_spares_mounts_on_and_below_ours() {
    if !nix::unistd::geteuid().is_root() {
        eprintln!("skipped: needs root");
        return;
    }
    let _guard = mount_test_guard().await;
    for direct in [true, false] {
        let (_directory, path) = temp_mount_dir();
        let probe = path.join("probe");
        let fs = ProbeFs {
            entry_ttl: Duration::from_secs(60),
            ..Default::default()
        };
        let ready = fs.ready.clone();
        let destroy_calls = fs.destroy_calls.clone();
        let mut options = MountOptions::default();
        options.fs_name("infinidysk-fuse-lazy");
        let session = Session::new(options);
        let mut handle = if direct {
            session.mount(fs, &path).await
        } else {
            session.mount_with_unprivileged(fs, &path).await
        }
        .expect("explicitly requested kernel test requires working FUSE");
        timeout(WAIT, ready.notified()).await.expect("fs ready");
        let open_file = bounded_open(probe.clone(), WAIT, "open probe")
            .await
            .expect("open probe file");

        let name = Path::new("infinidysk-on-top");
        let on_top = ForeignMount::new(name, &path, false).await;
        let err = timeout(WAIT, handle.unmount_lazy())
            .await
            .expect("lazy unmount within timeout")
            .expect_err("the topmost mount is not ours");
        assert_eq!(err.raw_os_error(), None, "direct {direct}: {err}");
        let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
        assert!(mountinfo.contains("infinidysk-on-top"), "direct {direct}");
        drop(on_top);

        let source = tempfile::NamedTempFile::new().unwrap();
        let below = ForeignMount::new(source.path(), &probe, true).await;
        let err = timeout(WAIT, handle.unmount_lazy())
            .await
            .expect("lazy unmount within timeout")
            .expect_err("a lazy detach would take the mount below along");
        assert_eq!(
            err.raw_os_error(),
            Some(libc::EBUSY),
            "direct {direct}: {err}"
        );
        assert!(is_mounted(&probe), "direct {direct}");
        drop(below);

        assert!(is_mounted(&path));
        assert_eq!(destroy_calls.load(Ordering::SeqCst), 0);
        timeout(WAIT, handle.unmount_lazy())
            .await
            .expect("lazy unmount within timeout")
            .expect("only a file is still open");
        assert!(!is_mounted(&path), "direct {direct}");
        assert_eq!(destroy_calls.load(Ordering::SeqCst), 1);
        open_file.close(WAIT, "close probe").await;
    }
}

fn can_setup_shared_peer_namespace() -> bool {
    if !nix::unistd::geteuid().is_root() || !helper_available() || which::which("mount").is_err() {
        return false;
    }
    std::process::Command::new("unshare")
        .args(["--mount", "--propagation", "unchanged", "true"])
        .status()
        .is_ok_and(|status| status.success())
}

struct SharedParentMount {
    _tempdir: MountedTempDir,
    parent: PathBuf,
    mnt: PathBuf,
}

impl SharedParentMount {
    fn new() -> Self {
        let (tempdir, parent) = temp_mount_dir();
        let bind = std::process::Command::new("mount")
            .args([OsStr::new("--bind"), parent.as_os_str(), parent.as_os_str()])
            .status()
            .expect("mount --bind shared parent");
        assert!(bind.success(), "mount --bind failed: {bind}");
        // Arm cleanup as soon as the bind succeeds, including on later setup failures.
        let shared_parent = Self {
            _tempdir: tempdir,
            mnt: parent.join("mnt"),
            parent,
        };
        let shared = std::process::Command::new("mount")
            .arg("--make-shared")
            .arg(&shared_parent.parent)
            .status()
            .expect("mount --make-shared");
        assert!(shared.success(), "mount --make-shared failed: {shared}");
        std::fs::create_dir(&shared_parent.mnt).expect("create mount point inside shared parent");
        shared_parent
    }
}

impl Drop for SharedParentMount {
    fn drop(&mut self) {
        use nix::mount::{MntFlags, umount2};

        for target in [&self.mnt, &self.parent] {
            let _ = umount2(target, MntFlags::UMOUNT_NOFOLLOW | MntFlags::MNT_DETACH);
        }
    }
}

struct PeerNamespaceDirHolder {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout: std::process::ChildStdout,
}

impl PeerNamespaceDirHolder {
    async fn spawn(mnt: &Path) -> Self {
        use std::os::fd::AsFd;
        use std::process::{Command, Stdio};

        use nix::fcntl::{FcntlArg, OFlag, fcntl};

        let script = r#"
set -e
MNT="$1"
echo "STARTED"
read _
exec 9< "$MNT"
echo "OPENED"
while read cmd; do
    case "$cmd" in
        CLOSE_FD)
            exec 9<&-
            echo "CLOSED_FD"
            ;;
        EXIT)
            echo "EXITED"
            break
            ;;
    esac
done
"#;
        let mut child = Command::new("unshare")
            .args([
                OsStr::new("--mount"),
                OsStr::new("--propagation"),
                OsStr::new("unchanged"),
                OsStr::new("sh"),
                OsStr::new("-c"),
                OsStr::new(script),
                OsStr::new("peer"),
                mnt.as_os_str(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn peer namespace helper");
        let stdin = child.stdin.take().expect("peer stdin");
        let stdout = child.stdout.take().expect("peer stdout");
        let flags = OFlag::from_bits_truncate(
            fcntl(stdout.as_fd(), FcntlArg::F_GETFL).expect("get peer stdout flags"),
        );
        fcntl(stdout.as_fd(), FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))
            .expect("set peer stdout nonblocking");

        let mut holder = Self {
            child,
            stdin,
            stdout,
        };
        assert_eq!(
            holder.read_line_bounded("waiting for STARTED").await,
            "STARTED"
        );
        holder
    }

    async fn read_line_bounded(&mut self, what: &str) -> String {
        use std::io::Read;

        let deadline = tokio::time::Instant::now() + WAIT;
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match self.stdout.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => {
                    if byte[0] == b'\n' {
                        break;
                    }
                    buf.push(byte[0]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "peer namespace helper timed out {what} within {WAIT:?}"
                    );
                    sleep(Duration::from_millis(5)).await;
                }
                Err(err) => panic!("read peer stdout while {what}: {err}"),
            }
        }
        String::from_utf8(buf)
            .expect("peer stdout UTF-8")
            .trim()
            .to_owned()
    }

    async fn send_and_read(&mut self, cmd: &str) -> String {
        use std::io::Write;

        writeln!(self.stdin, "{cmd}").expect("write peer command");
        self.stdin.flush().expect("flush peer stdin");
        self.read_line_bounded(&format!("handling {cmd}")).await
    }

    async fn open_dir(&mut self) {
        assert_eq!(self.send_and_read("OPEN").await, "OPENED");
    }

    fn is_mounted(&self, path: &Path) -> bool {
        // `unshare` without --fork execs the shell in the same process.
        let mountinfo = std::fs::read(format!("/proc/{}/mountinfo", self.child.id()))
            .expect("read peer mountinfo");
        mountinfo_contains(&mountinfo, path)
    }

    async fn close_dir(&mut self) {
        assert_eq!(self.send_and_read("CLOSE_FD").await, "CLOSED_FD");
    }

    async fn exit(mut self) {
        assert_eq!(self.send_and_read("EXIT").await, "EXITED");
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if tokio::time::Instant::now() < deadline => {
                    sleep(Duration::from_millis(5)).await;
                }
                Ok(None) => {
                    let _ = self.child.kill();
                    panic!("peer namespace helper did not exit within {WAIT:?}");
                }
                Err(err) => panic!("wait for peer namespace helper: {err}"),
            }
        }
    }
}

impl Drop for PeerNamespaceDirHolder {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        let _ = self.child.kill();
        // Bound reaping so a child still waiting in the kernel on a FUSE request cannot block
        // unwinding before the handle teardown closes `/dev/fuse`.
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires root, unshare, Linux /dev/fuse, and fusermount3; run explicitly with --ignored"]
async fn shared_peer_namespace_busy_unmount_repro_and_control() {
    let _guard = mount_test_guard().await;
    if !can_setup_shared_peer_namespace() {
        eprintln!("skipped: needs root, /dev/fuse, fusermount3, mount and a mount namespace");
        return;
    }
    let _ = installed_drop_teardown_tracker();

    // 1. Control: observe EBUSY while peer holds the directory descriptor, close it, then retry
    // on the same handle -> clean unmount detaches both namespaces, runs destroy once, drops FS.
    {
        let shared = SharedParentMount::new();
        let mut peer = PeerNamespaceDirHolder::spawn(&shared.mnt).await;
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let fs = ProbeFs {
            _dropped: Some(dropped_tx),
            ..Default::default()
        };
        let ready = fs.ready.clone();
        let destroy_calls = fs.destroy_calls.clone();

        let mut options = MountOptions::default();
        options.fs_name("infinidysk-fuse-shared-control");
        let mut handle = Session::new(options)
            .mount_with_unprivileged(fs, &shared.mnt)
            .await
            .expect("mount shared control");
        timeout(WAIT, ready.notified())
            .await
            .expect("control ready");

        peer.open_dir().await;
        assert!(is_mounted(&shared.mnt));
        assert!(peer.is_mounted(&shared.mnt));

        let err = timeout(WAIT, handle.unmount())
            .await
            .expect("control busy unmount within timeout")
            .expect_err("peer descriptor must cause EBUSY");
        assert_eq!(err.raw_os_error(), Some(libc::EBUSY), "{err}");
        assert_eq!(destroy_calls.load(Ordering::SeqCst), 0);

        peer.close_dir().await;

        timeout(WAIT, handle.unmount())
            .await
            .expect("control retry unmount within timeout")
            .expect("control unmount succeeds after peer closes descriptor");
        assert_eq!(destroy_calls.load(Ordering::SeqCst), 1);
        let _ = timeout(WAIT, dropped_rx)
            .await
            .expect("control filesystem dropped");
        assert!(!is_mounted(&shared.mnt));
        assert!(
            !peer.is_mounted(&shared.mnt),
            "shared unmount must propagate into peer mount namespace"
        );
        peer.exit().await;
    }

    // 2. Persistent EBUSY: peer namespace keeps the directory descriptor open across retries ->
    // drop runs destroy once, drops FS, and leaves the shared mount attached and ENOTCONN.
    {
        let shared = SharedParentMount::new();
        let mut peer = PeerNamespaceDirHolder::spawn(&shared.mnt).await;
        let (dropped_tx, mut dropped_rx) = tokio::sync::oneshot::channel();
        let fs = ProbeFs {
            _dropped: Some(dropped_tx),
            ..Default::default()
        };
        let ready = fs.ready.clone();
        let destroy_calls = fs.destroy_calls.clone();

        let mut options = MountOptions::default();
        options.fs_name("infinidysk-fuse-shared-busy");
        let mut handle = Session::new(options)
            .mount_with_unprivileged(fs, &shared.mnt)
            .await
            .expect("mount shared busy");
        timeout(WAIT, ready.notified()).await.expect("busy ready");

        peer.open_dir().await;
        assert!(is_mounted(&shared.mnt));
        assert!(peer.is_mounted(&shared.mnt));

        for _ in 0..2 {
            let err = timeout(WAIT, handle.unmount())
                .await
                .expect("busy unmount retry finishes within timeout")
                .expect_err("persistent peer reader must keep returning EBUSY");
            assert_eq!(err.raw_os_error(), Some(libc::EBUSY), "{err}");
        }
        assert_eq!(destroy_calls.load(Ordering::SeqCst), 0);
        assert_matches!(
            dropped_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );

        drop(handle);
        let _ = timeout(WAIT, dropped_rx)
            .await
            .expect("filesystem drops promptly after handle drop");
        assert_eq!(destroy_calls.load(Ordering::SeqCst), 1);

        timeout(WAIT, wait_for_drop_teardown(&shared.mnt))
            .await
            .expect("drop teardown finishes within timeout");
        assert!(is_mounted(&shared.mnt));
        assert!(peer.is_mounted(&shared.mnt));

        let err = bounded_metadata(
            shared.mnt.clone(),
            WAIT,
            "access disconnected shared mount after busy drop",
        )
        .await
        .expect_err("disconnected shared mount must fail access");
        assert_eq!(err.raw_os_error(), Some(libc::ENOTCONN), "{err}");

        peer.close_dir().await;
        assert!(is_mounted(&shared.mnt));
        assert!(peer.is_mounted(&shared.mnt));
        peer.exit().await;

        let cleanup_path = shared.mnt.clone();
        tokio::task::spawn_blocking(move || external_unmount(&cleanup_path))
            .await
            .expect("external cleanup unmount");
        assert!(!is_mounted(&shared.mnt));
    }
}
