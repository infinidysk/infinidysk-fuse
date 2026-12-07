//! Opt-in Linux checks that a failed session still unmounts.
#![cfg(all(
    target_os = "linux",
    feature = "tokio-runtime",
    not(feature = "async-io-runtime"),
    feature = "unprivileged"
))]
use std::ffi::OsStr;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use infinidysk_fuse::raw::MountHandle;
use infinidysk_fuse::{FileType, Inode, MountOptions, Result, Timestamp, raw::prelude::*};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

const WAIT: Duration = Duration::from_secs(10);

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

fn is_mounted(path: &Path) -> bool {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    let path = path.to_str().unwrap();
    mountinfo
        .lines()
        .any(|line| line.split(' ').nth(4) == Some(path))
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
    let directory = tempfile::tempdir().unwrap();
    let handle = mount_failing(directory.path()).await;

    let err = timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within the timeout")
        .expect_err("init failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
    assert!(!is_mounted(directory.path()));
}

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn dropping_the_handle_after_a_session_error_unmounts() {
    let directory = tempfile::tempdir().unwrap();
    let mut handle = mount_failing(directory.path()).await;

    let err = timeout(WAIT, &mut handle)
        .await
        .expect("session ends within the timeout")
        .expect_err("init failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
    assert!(is_mounted(directory.path()));

    drop(handle);
    timeout(WAIT, async {
        while is_mounted(directory.path()) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("dropping the handle unmounts within the timeout");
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

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn mount_identity_capture_does_not_block_before_init() {
    let directory = tempfile::tempdir().unwrap();
    let gate = Arc::new(Notify::new());
    let fs = ProbeFs {
        init_gate: Some(gate.clone()),
        ..Default::default()
    };
    let mut options = MountOptions::default();
    options.fs_name("infinidysk-fuse-pre-init-capture");

    // Mount (including identity capture) must return while `init` is still blocked on `gate`.
    let handle = timeout(
        WAIT,
        Session::new(options).mount_with_unprivileged(fs, directory.path()),
    )
    .await
    .expect("mount and identity capture must not deadlock before INIT")
    .expect("explicitly requested kernel test requires working FUSE");

    gate.notify_one();
    timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within timeout")
        .expect("unmount succeeds");
    assert!(!is_mounted(directory.path()));
}

#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn cleanup_of_externally_unmounted_a_does_not_detach_replacement_b() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_path_buf();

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

    // Finishing cleanup for A must confirm external unmount and leave B untouched.
    timeout(WAIT, handle_a.unmount())
        .await
        .expect("cleanup A within timeout")
        .expect("cleanup A succeeds without detaching B");

    assert!(is_mounted(&path), "replacement mount B was detached");
    let probe_path = path.join("probe");
    let meta = tokio::task::spawn_blocking(move || std::fs::metadata(probe_path))
        .await
        .unwrap()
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
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_path_buf();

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

    // Dropping failed A must confirm external unmount and leave replacement B intact.
    drop(handle_a);
    sleep(Duration::from_millis(200)).await;

    assert!(
        is_mounted(&path),
        "replacement mount B was detached on drop"
    );
    let probe_path = path.join("probe");
    let meta = tokio::task::spawn_blocking(move || std::fs::metadata(probe_path))
        .await
        .unwrap()
        .expect("B must still serve requests after A dropped");
    assert!(meta.is_file());
    assert!(lookups_b.load(Ordering::SeqCst) >= 1);

    timeout(WAIT, handle_b.unmount())
        .await
        .expect("unmount B within timeout")
        .expect("unmount B succeeds");
    assert!(!is_mounted(&path));
}
