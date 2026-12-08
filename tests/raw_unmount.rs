//! Opt-in Linux checks that a failed session still unmounts.
#![cfg(all(
    target_os = "linux",
    feature = "tokio-runtime",
    not(feature = "async-io-runtime"),
    feature = "unprivileged"
))]
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt::Debug;
use std::num::NonZeroU32;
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
struct FailingInit(Arc<Notify>);

impl Filesystem for FailingInit {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        self.0.notify_one();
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

/// Calls `std::fs::metadata(path)` on a standalone OS thread (outside Tokio's blocking pool)
/// with an async timeout, so a wedged mount neither starves the test runtime nor hangs runtime
/// shutdown on failure.
async fn bounded_metadata(
    path: PathBuf,
    wait: Duration,
    context: &str,
) -> std::io::Result<std::fs::Metadata> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("fuse-probe-metadata".into())
        .spawn(move || {
            let _ = tx.send(std::fs::metadata(path));
        })
        .expect("spawn metadata probe thread");
    timeout(wait, rx)
        .await
        .unwrap_or_else(|_| panic!("{context} timed out after {wait:?}"))
        .expect("metadata probe thread exited without sending")
}

/// Mounts [`FailingInit`] and returns once INIT reached it.
async fn mount_failing(path: &Path) -> MountHandle {
    let init_called = Arc::new(Notify::new());
    let mut options = MountOptions::default();
    options.fs_name("infinidysk-fuse-unmount-test");
    let handle = Session::new(options)
        .mount_with_unprivileged(FailingInit(init_called.clone()), path)
        .await
        .expect("explicitly requested kernel test requires working FUSE");
    timeout(WAIT, init_called.notified())
        .await
        .expect("INIT within the timeout");
    assert!(is_mounted(path));
    handle
}

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn unmount_after_a_session_error_unmounts() {
    let (_directory, path) = temp_mount_dir();
    let has_statmount = supports_unique_mount_id_and_statmount(&path);
    let handle = mount_failing(&path).await;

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
async fn unmount_after_polled_session_error_handles_closed_descriptor() {
    let (_directory, path) = temp_mount_dir();
    let has_statmount = supports_unique_mount_id_and_statmount(&path);
    let mut handle = mount_failing(&path).await;

    // Wait for the session task to exit and drop `/dev/fuse` before calling `unmount()`.
    let err = timeout(WAIT, &mut handle)
        .await
        .expect("session ends within the timeout")
        .expect_err("init failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
    assert!(is_mounted(&path));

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
    let (_directory, canonical_path) = temp_mount_dir();
    let has_statmount = supports_unique_mount_id_and_statmount(&canonical_path);
    let _ = installed_drop_teardown_tracker();
    let mut handle = mount_failing(&canonical_path).await;

    let err = timeout(WAIT, &mut handle)
        .await
        .expect("session ends within the timeout")
        .expect_err("init failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
    assert!(is_mounted(&canonical_path));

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
/// while counting lookups.
#[derive(Default)]
struct ProbeFs {
    init_gate: Option<Arc<Notify>>,
    ready: Arc<Notify>,
    lookups: Arc<AtomicUsize>,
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

    async fn ready(&self, _: infinidysk_fuse::notify::Notify) {
        self.ready.notify_one();
    }

    async fn destroy(&self, _: Request) {}

    async fn getattr(&self, _: Request, inode: Inode, _: Option<u64>, _: u32) -> Result<ReplyAttr> {
        let attr = match inode {
            1 => root_dir_attr(),
            2 => probe_file_attr(),
            _ => return Err(libc::ENOENT.into()),
        };
        Ok(ReplyAttr {
            ttl: Duration::from_secs(1),
            attr,
        })
    }

    async fn lookup(&self, _: Request, parent: Inode, name: &OsStr) -> Result<ReplyEntry> {
        if parent == 1 && name == "probe" {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            return Ok(ReplyEntry {
                ttl: Duration::from_secs(1),
                attr: probe_file_attr(),
                generation: 0,
            });
        }
        Err(libc::ENOENT.into())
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
    let status = std::process::Command::new("fusermount3")
        .args([OsStr::new("-u"), OsStr::new("--"), path.as_os_str()])
        .status()
        .expect("run fusermount3 -u");
    assert!(status.success(), "external fusermount3 -u failed: {status}");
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
struct PanickingInit(Arc<Notify>);

impl Filesystem for PanickingInit {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        self.0.notify_one();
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
    let handle = timeout(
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
    let (_directory, path) = temp_mount_dir();
    let has_statmount = supports_unique_mount_id_and_statmount(&path);

    let fs_a = ProbeFs::default();
    let ready_a = fs_a.ready.clone();
    let mut opts_a = MountOptions::default();
    opts_a.fs_name("infinidysk-fuse-mount-a");
    let handle_a = Session::new(opts_a)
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
    let handle_b = Session::new(opts_b)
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
    let (_directory, path) = temp_mount_dir();
    let _ = installed_drop_teardown_tracker();

    let mut handle_a = mount_failing(&path).await;
    let err = timeout(WAIT, &mut handle_a)
        .await
        .expect("session A ends within timeout")
        .expect_err("init failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");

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
    let handle_b = Session::new(opts_b)
        .mount_with_unprivileged(fs_b, &path)
        .await
        .expect("mount B");
    timeout(WAIT, ready_b.notified()).await.expect("B ready");

    // Wait for A's drop cleanup completion event (covers both dedicated-thread and runtime
    // fallback paths) before verifying replacement B.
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
    let (_directory, path) = temp_mount_dir();
    let has_statmount = supports_unique_mount_id_and_statmount(&path);

    let init_called = Arc::new(Notify::new());
    let mut options = MountOptions::default();
    options.fs_name("infinidysk-fuse-init-panic");
    let mut handle = Session::new(options)
        .mount_with_unprivileged(PanickingInit(init_called.clone()), &path)
        .await
        .expect("explicitly requested kernel test requires working FUSE");

    timeout(WAIT, init_called.notified())
        .await
        .expect("INIT within timeout");
    let err = timeout(WAIT, &mut handle)
        .await
        .expect("panicking session ends within timeout")
        .expect_err("panicking init returns a session error");
    assert_eq!(err.kind(), std::io::ErrorKind::Other, "{err}");
    assert!(is_mounted(&path));

    // Even while `handle` is still retained, the session has closed `/dev/fuse` so mount access
    // must fail promptly instead of hanging.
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
