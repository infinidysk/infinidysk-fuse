//! Opt-in Linux checks that a failed session still unmounts.
#![cfg(all(
    target_os = "linux",
    feature = "tokio-runtime",
    not(feature = "async-io-runtime"),
    feature = "unprivileged"
))]
use std::collections::HashSet;
use std::ffi::{CString, OsStr};
use std::fmt::Debug;
use std::num::NonZeroU32;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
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
    *INSTALLED.get_or_init(|| {
        let leaked: &'static DropTeardownTracker = Box::leak(Box::new(DropTeardownTracker {
            next_id: AtomicU64::new(1),
            completed: Mutex::new(HashSet::new()),
            notify: Notify::new(),
        }));
        tracing::subscriber::set_global_default(leaked)
            .expect("raw_unmount installs the global drop teardown tracker once");
        leaked
    })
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

/// Escapes a path the way Linux `fs/seq_file.c` (`seq_path` / `mangle_path`) formats mountpoint
/// fields in `/proc/self/mountinfo`.
fn escape_mountinfo_path(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for &b in bytes {
        match b {
            b' ' => out.extend_from_slice(b"\\040"),
            b'\t' => out.extend_from_slice(b"\\011"),
            b'\n' => out.extend_from_slice(b"\\012"),
            b'\\' => out.extend_from_slice(b"\\134"),
            other => out.push(other),
        }
    }
    out
}

fn try_is_mounted(canonical_path: &Path) -> std::io::Result<bool> {
    let mountinfo = std::fs::read("/proc/self/mountinfo")?;
    let expected = escape_mountinfo_path(canonical_path.as_os_str().as_bytes());
    Ok(mountinfo
        .split(|&b| b == b'\n')
        .any(|line| line.split(|&b| b == b' ').nth(4) == Some(expected.as_slice())))
}

fn is_mounted(canonical_path: &Path) -> bool {
    try_is_mounted(canonical_path).expect("read /proc/self/mountinfo")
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

/// Pins `path` with an `O_PATH` descriptor so `fusermount3 -u` returns `EBUSY` without sending
/// any FUSE request (safe even while `FUSE_INIT` is gated).
fn open_mount_busy_fd(path: &Path) -> OwnedFd {
    let c_path = CString::new(path.as_os_str().as_bytes()).expect("mount path has no NUL");
    // SAFETY: `c_path` is NUL-terminated; `O_PATH` opens a mount reference without FUSE I/O.
    let raw_fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    assert!(
        raw_fd >= 0,
        "open O_PATH on {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    // SAFETY: `raw_fd` was just returned by `open` and is exclusively owned here.
    unsafe { OwnedFd::from_raw_fd(raw_fd) }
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
    let has_statmount = supports_unique_mount_id_and_statmount(&path);
    let mut handle = mount_failing(&path).await;

    let err = timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within the timeout")
        .expect_err("init failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
    if has_statmount {
        assert!(!is_mounted(&path));
    } else if is_mounted(&path) {
        // On Linux < 6.8, whether teardown raced before or after the session closed `/dev/fuse`
        // determines whether the mount detached or failed closed; clean up if still mounted.
        let path_for_unmount = path.clone();
        tokio::task::spawn_blocking(move || external_unmount(&path_for_unmount))
            .await
            .unwrap();
        assert!(!is_mounted(&path));
    }
}

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn awaiting_handle_after_session_error_detaches_automatically() {
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let has_statmount = supports_unique_mount_id_and_statmount(&path);
    let mut handle = mount_failing(&path).await;

    let err = timeout(WAIT, &mut handle)
        .await
        .expect("session ends within the timeout")
        .expect_err("init failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");

    if has_statmount {
        assert!(
            !is_mounted(&path),
            "automatic cleanup must detach dead mount before handle future resolves"
        );
        timeout(WAIT, handle.unmount())
            .await
            .expect("idempotent unmount within timeout")
            .expect("idempotent unmount succeeds");
    } else {
        assert!(is_mounted(&path));
        let err = timeout(WAIT, handle.unmount())
            .await
            .expect("unmount within timeout")
            .expect_err("unmount fails closed on Linux < 6.8 after fd closed");
        assert_eq!(err.kind(), std::io::ErrorKind::Other, "{err}");
        let path_for_unmount = path.clone();
        tokio::task::spawn_blocking(move || external_unmount(&path_for_unmount))
            .await
            .unwrap();
        assert!(!is_mounted(&path));
    }
}

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn unmount_after_polled_session_error_handles_closed_descriptor() {
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let has_statmount = supports_unique_mount_id_and_statmount(&path);
    let (mut handle, gate) = mount_failing_gated(&path).await;

    // Pin the mount so automatic cleanup hits EBUSY and leaves the failed mount attached while
    // the session exits and drops `/dev/fuse`.
    let busy_fd = open_mount_busy_fd(&path);
    gate.notify_one();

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
    if has_statmount {
        unmount_result.expect("unmount detaches failed mount on Linux >= 6.8");
        assert!(!is_mounted(&path));
    } else {
        let err = unmount_result.expect_err("unmount fails closed on Linux < 6.8 after fd closed");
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
    let has_statmount = supports_unique_mount_id_and_statmount(&canonical_path);
    let _ = installed_drop_teardown_tracker();
    let (mut handle, gate) = mount_failing_gated(&canonical_path).await;

    // Pin the mount across automatic cleanup so dropping the handle performs the final cleanup.
    let busy_fd = open_mount_busy_fd(&canonical_path);
    gate.notify_one();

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
    if has_statmount {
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
    }

    async fn destroy(&self, _: Request) {
        self.destroy_calls.fetch_add(1, Ordering::SeqCst);
        self.destroyed.notify_one();
    }

    async fn getattr(&self, _: Request, inode: Inode, _: Option<u64>, _: u32) -> Result<ReplyAttr> {
        let attr = match inode {
            1 => root_dir_attr(),
            2 => probe_file_attr(),
            _ => return Err(libc::ENOENT.into()),
        };
        Ok(ReplyAttr {
            ttl: self.entry_ttl,
            attr,
        })
    }

    async fn lookup(&self, _: Request, parent: Inode, name: &OsStr) -> Result<ReplyEntry> {
        if parent == 1 && name == "probe" {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            self.lookup_entered.notify_one();
            if let Some(gate) = &self.lookup_gate {
                gate.notified().await;
            }
            return Ok(ReplyEntry {
                ttl: self.entry_ttl,
                attr: probe_file_attr(),
                generation: 0,
            });
        }
        Err(libc::ENOENT.into())
    }

    async fn open(&self, _: Request, inode: Inode, _: u32) -> Result<ReplyOpen> {
        if inode == 2 {
            return Ok(ReplyOpen { fh: 1, flags: 0 });
        }
        Err(libc::ENOENT.into())
    }

    async fn release(&self, _: Request, _: Inode, _: u64, _: u32, _: u64, _: bool) -> Result<()> {
        Ok(())
    }

    async fn opendir(&self, _: Request, inode: Inode, _: u32) -> Result<ReplyOpen> {
        if inode == 1 {
            return Ok(ReplyOpen { fh: 2, flags: 0 });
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

#[cfg(any(
    target_arch = "x86_64",
    target_arch = "x86",
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "riscv64",
    target_arch = "riscv32"
))]
fn supports_unique_mount_id_and_statmount(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    const STATX_MNT_ID_UNIQUE: libc::c_uint = 0x0000_4000;
    const SYS_STATMOUNT: libc::c_long = 457;
    const MNT_ID_REQ_SIZE_VER0: u32 = 24;

    #[repr(C)]
    struct MntIdReq {
        size: u32,
        spare: u32,
        mnt_id: u64,
        param: u64,
    }

    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is NUL-terminated.
    let raw_fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if raw_fd < 0 {
        return false;
    }
    // SAFETY: `raw_fd` was just returned by `open`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    // SAFETY: `libc::statx` is a C POD struct where all zeros is valid.
    let mut stx: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is valid, `c""` is NUL-terminated, and `stx` is writable.
    let res = unsafe {
        libc::statx(
            fd.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH | libc::AT_STATX_DONT_SYNC,
            STATX_MNT_ID_UNIQUE,
            &mut stx,
        )
    };
    drop(fd);
    if res < 0 || (stx.stx_mask & STATX_MNT_ID_UNIQUE) == 0 {
        return false;
    }

    let req = MntIdReq {
        size: MNT_ID_REQ_SIZE_VER0,
        spare: 0,
        mnt_id: stx.stx_mnt_id,
        param: 0,
    };
    let mut buf = [0u64; 64];
    // SAFETY: `req` matches Linux v6.8 `struct mnt_id_req` and `buf` is writable.
    let res = unsafe {
        libc::syscall(
            SYS_STATMOUNT,
            &req as *const MntIdReq,
            buf.as_mut_ptr(),
            size_of_val(&buf),
            0 as libc::c_uint,
        )
    };
    res == 0
}

#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "x86",
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "riscv64",
    target_arch = "riscv32"
)))]
fn supports_unique_mount_id_and_statmount(_path: &Path) -> bool {
    false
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

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn cleanup_of_externally_unmounted_a_does_not_detach_replacement_b() {
    let _guard = mount_test_guard().await;
    let (_directory, path) = temp_mount_dir();
    let has_statmount = supports_unique_mount_id_and_statmount(&path);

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

    // Finishing cleanup for A must confirm external unmount on Linux >= 6.8 (or fail closed
    // without unique mount ID / statmount on older kernels) and always leave B untouched.
    let cleanup_a = timeout(WAIT, handle_a.unmount())
        .await
        .expect("cleanup A within timeout");
    if has_statmount {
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
    let busy_fd = open_mount_busy_fd(&path);
    gate_a.notify_one();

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
    let has_statmount = supports_unique_mount_id_and_statmount(&path);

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
    let busy_fd = open_mount_busy_fd(&path);
    gate.notify_one();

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
    if has_statmount {
        unmount_result.expect("unmount detaches dead mount on Linux >= 6.8");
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
        if std::thread::panicking() {
            let Ok(mountinfo) = std::fs::read("/proc/self/mountinfo") else {
                return;
            };
            let expected = escape_mountinfo_path(self.0.as_os_str().as_bytes());
            let Some(device) = mountinfo.split(|&b| b == b'\n').find_map(|line| {
                let mut fields = line.split(|&b| b == b' ');
                let device = fields.nth(2)?;
                let mount_point = fields.nth(1)?;
                (mount_point == expected.as_slice())
                    .then(|| String::from_utf8_lossy(device).into_owned())
            }) else {
                return;
            };
            if let Some(minor) = device.split(':').nth(1) {
                let _ = std::fs::write(format!("/sys/fs/fuse/connections/{minor}/abort"), "1");
            }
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn busy_unmount_drop_runs_destroy_drops_fs_and_disconnects_mount() {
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
    assert!(matches!(
        dropped_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));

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

fn can_setup_shared_peer_namespace() -> bool {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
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
        let shared = std::process::Command::new("mount")
            .args([OsStr::new("--make-shared"), parent.as_os_str()])
            .status()
            .expect("mount --make-shared");
        assert!(shared.success(), "mount --make-shared failed: {shared}");
        let mnt = parent.join("mnt");
        std::fs::create_dir(&mnt).expect("create mount point inside shared parent");
        Self {
            _tempdir: tempdir,
            parent,
            mnt,
        }
    }
}

impl Drop for SharedParentMount {
    fn drop(&mut self) {
        for target in [&self.mnt, &self.parent] {
            if let Ok(c_path) = CString::new(target.as_os_str().as_bytes()) {
                // SAFETY: `c_path` is a valid NUL-terminated path string.
                unsafe {
                    libc::umount2(c_path.as_ptr(), libc::UMOUNT_NOFOLLOW | libc::MNT_DETACH);
                }
            }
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
        IS_MOUNTED)
            if grep -F " $MNT " /proc/self/mountinfo >/dev/null 2>&1; then
                echo "MOUNTED"
            else
                echo "NOT_MOUNTED"
            fi
            ;;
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

    async fn is_mounted(&mut self) -> bool {
        self.send_and_read("IS_MOUNTED").await == "MOUNTED"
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
        eprintln!("skipped: needs root and unshare --mount --propagation unchanged");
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
        assert!(peer.is_mounted().await);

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
            !peer.is_mounted().await,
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
        assert!(peer.is_mounted().await);

        for _ in 0..2 {
            let err = timeout(WAIT, handle.unmount())
                .await
                .expect("busy unmount retry finishes within timeout")
                .expect_err("persistent peer reader must keep returning EBUSY");
            assert_eq!(err.raw_os_error(), Some(libc::EBUSY), "{err}");
        }
        assert_eq!(destroy_calls.load(Ordering::SeqCst), 0);
        assert!(matches!(
            dropped_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        drop(handle);
        let _ = timeout(WAIT, dropped_rx)
            .await
            .expect("filesystem drops promptly after handle drop");
        assert_eq!(destroy_calls.load(Ordering::SeqCst), 1);

        timeout(WAIT, wait_for_drop_teardown(&shared.mnt))
            .await
            .expect("drop teardown finishes within timeout");
        assert!(is_mounted(&shared.mnt));
        assert!(peer.is_mounted().await);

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
        assert!(peer.is_mounted().await);
        peer.exit().await;

        let cleanup_path = shared.mnt.clone();
        tokio::task::spawn_blocking(move || external_unmount(&cleanup_path))
            .await
            .expect("external cleanup unmount");
        assert!(!is_mounted(&shared.mnt));
    }
}
