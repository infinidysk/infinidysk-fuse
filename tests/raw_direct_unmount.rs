//! Opt-in Linux teardown checks for direct `Session::mount` on both runtimes.
#![cfg(target_os = "linux")]
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(feature = "tokio-runtime")]
use infinidysk_fuse::raw::MountHandle;
use infinidysk_fuse::{FileType, Inode, MountOptions, Result, Timestamp, raw::prelude::*};
use nix::mount::{MntFlags, umount2};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

mod common;
use common::is_mounted;

const WAIT: Duration = Duration::from_secs(10);

/// Serializes tests in this binary so process-wide `/proc/self/fd` counts and mount teardown
/// watchdogs do not interfere across concurrent tests.
static SERIAL: Mutex<()> = Mutex::new(());

fn serialize() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Accepts INIT and nothing else. `destroy` needs the blocking pool, and waits for `hold` if set.
#[cfg(feature = "tokio-runtime")]
#[derive(Default)]
struct Idle {
    hold: Option<Arc<Notify>>,
}

#[cfg(feature = "tokio-runtime")]
impl Filesystem for Idle {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        Ok(ReplyInit::new(
            NonZeroU32::new(16 * 1024).expect("16 KiB is non-zero"),
        ))
    }

    async fn destroy(&self, _: Request) {
        if let Some(hold) = &self.hold {
            hold.notified().await;
        }
        tokio::task::spawn_blocking(|| ()).await.unwrap();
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

/// A direct mount needs root and the FUSE device.
fn can_mount() -> bool {
    nix::unistd::geteuid().is_root() && Path::new("/dev/fuse").exists()
}

/// One blocking thread, so anything that holds it during teardown starves `destroy`.
fn one_blocking_thread() -> Runtime {
    Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

/// Runs `f`, and aborts the process if it does not return within [`WAIT`]. The watchdog is a
/// thread outside the runtime under test, so a stalled runtime cannot stall it.
fn watchdog<T>(what: &'static str, f: impl FnOnce() -> T) -> T {
    let (done, finished) = mpsc::channel::<()>();
    let dog = thread::spawn(move || {
        if finished.recv_timeout(WAIT) == Err(mpsc::RecvTimeoutError::Timeout) {
            // Not eprintln: the test harness captures it, and the abort would discard it.
            let message = format!("{what} did not finish within {WAIT:?}\n");
            let _ = std::io::Write::write_all(&mut std::io::stderr(), message.as_bytes());
            std::process::abort();
        }
    });
    let output = f();
    drop(done);
    dog.join().unwrap();
    output
}

/// Mounts `fs` and returns once a lookup round trip shows dispatch runs.
#[cfg(feature = "tokio-runtime")]
async fn mount_idle(fs: Idle, path: &Path) -> MountHandle {
    let mut options = MountOptions::default();
    options.fs_name("infinidysk-fuse-direct-unmount-test");
    let handle = Session::new(options)
        .mount(fs, path)
        .await
        .expect("explicitly requested kernel test requires working FUSE");
    // A plain thread, so the lookup does not depend on the runtime under test.
    let missing = path.join("missing");
    thread::spawn(move || std::fs::metadata(missing))
        .join()
        .unwrap()
        .expect_err("Idle has no lookup");
    assert!(is_mounted(path));
    handle
}

#[cfg(feature = "tokio-runtime")]
#[test]
#[ignore = "requires root and Linux /dev/fuse; run explicitly with --ignored"]
fn unmount_returns_and_the_runtime_drops_with_one_blocking_thread() {
    let _serial = serialize();
    if !can_mount() {
        eprintln!("skipped: needs root and /dev/fuse");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let runtime = one_blocking_thread();

    watchdog("mount and unmount", || {
        runtime.block_on(async {
            let mut handle = mount_idle(Idle::default(), directory.path()).await;
            handle.unmount().await.expect("unmount");
        })
    });
    assert!(!is_mounted(directory.path()));
    watchdog("runtime drop", || drop(runtime));
}

#[cfg(feature = "tokio-runtime")]
#[test]
#[ignore = "requires root and Linux /dev/fuse; run explicitly with --ignored"]
fn dropping_the_handle_unmounts_and_the_runtime_drops_with_one_blocking_thread() {
    let _serial = serialize();
    if !can_mount() {
        eprintln!("skipped: needs root and /dev/fuse");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let runtime = one_blocking_thread();

    watchdog("mount and drop the handle", || {
        runtime.block_on(async {
            drop(mount_idle(Idle::default(), directory.path()).await);
            timeout(WAIT, async {
                while is_mounted(directory.path()) {
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("dropping the handle unmounts within the timeout");
        })
    });
    watchdog("runtime drop", || drop(runtime));
}

/// Waits on a plain thread until `path` is no longer mounted.
#[cfg(feature = "tokio-runtime")]
fn wait_unmounted(path: &Path) {
    while is_mounted(path) {
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(feature = "tokio-runtime")]
#[test]
#[ignore = "requires root and Linux /dev/fuse; run explicitly with --ignored"]
fn dropping_the_handle_and_then_the_runtime_still_unmounts() {
    let _serial = serialize();
    if !can_mount() {
        eprintln!("skipped: needs root and /dev/fuse");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let runtime = one_blocking_thread();

    let handle = watchdog("mount", || {
        runtime.block_on(mount_idle(Idle::default(), directory.path()))
    });
    watchdog("drop the handle and the runtime", || {
        drop(handle);
        drop(runtime);
    });
    watchdog("unmount after the runtime dropped", || {
        wait_unmounted(directory.path())
    });
}

#[cfg(feature = "tokio-runtime")]
#[test]
#[ignore = "requires root and Linux /dev/fuse; run explicitly with --ignored"]
fn cancelled_unmount_still_unmounts() {
    let _serial = serialize();
    if !can_mount() {
        eprintln!("skipped: needs root and /dev/fuse");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let runtime = one_blocking_thread();
    let hold = Arc::new(Notify::new());

    let fs = Idle {
        hold: Some(hold.clone()),
    };
    let mut handle = watchdog("mount", || {
        runtime.block_on(mount_idle(fs, directory.path()))
    });
    watchdog("cancel the unmount, then release destroy", || {
        runtime.block_on(async {
            timeout(Duration::from_millis(200), handle.unmount())
                .await
                .expect_err("destroy is held, so the unmount cannot finish yet");
            hold.notify_one();
        })
    });
    watchdog("unmount after cancel", || wait_unmounted(directory.path()));
    watchdog("owner publishes shutdown after cancel", || {
        runtime.block_on(async {
            timeout(Duration::from_secs(5), &mut handle)
                .await
                .expect("handle resolves after cancelled unmount finishes")
                .expect("cancelled unmount completes cleanly");
        })
    });
    drop(handle);
    watchdog("runtime drop", || drop(runtime));
}

fn open_dev_fuse_fd_count() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .expect("read /proc/self/fd")
        .flatten()
        .filter(|entry| {
            std::fs::read_link(entry.path()).is_ok_and(|target| target == Path::new("/dev/fuse"))
        })
        .count()
}

/// The count to compare against later. Waits for the descriptors of earlier tests to close,
/// because a mount can disappear before the detached owner closes its device.
fn baseline_dev_fuse_fd_count() -> usize {
    let deadline = Instant::now() + WAIT;
    loop {
        let count = open_dev_fuse_fd_count();
        if count == 0 || Instant::now() >= deadline {
            return count;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(feature = "tokio-runtime")]
#[test]
#[ignore = "requires root and Linux /dev/fuse; run explicitly with --ignored"]
fn disabled_io_driver_panics_without_leaving_a_mount() {
    let _serial = serialize();
    if !can_mount() {
        eprintln!("skipped: needs root and /dev/fuse");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().canonicalize().unwrap();
    let runtime = Builder::new_current_thread().build().unwrap();
    let before = baseline_dev_fuse_fd_count();
    let result = std::panic::catch_unwind(|| {
        runtime.block_on(Session::new(MountOptions::default()).mount(Idle::default(), &path))
    });
    assert!(result.is_err(), "mount requires the Tokio I/O driver");
    assert!(!is_mounted(&path));
    assert_eq!(open_dev_fuse_fd_count(), before);
}

struct BusyDirectFs {
    ready: Arc<Notify>,
    destroy_calls: Arc<AtomicUsize>,
    _dropped: tokio::sync::oneshot::Sender<()>,
}

impl Filesystem for BusyDirectFs {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        Ok(ReplyInit::new(
            NonZeroU32::new(16 * 1024).expect("16 KiB is non-zero"),
        ))
    }

    async fn ready(&self, _: infinidysk_fuse::notify::Notify) {
        self.ready.notify_one();
    }

    async fn destroy(&self, _: Request) {
        self.destroy_calls.fetch_add(1, Ordering::SeqCst);
    }

    async fn getattr(&self, _: Request, inode: Inode, _: Option<u64>, _: u32) -> Result<ReplyAttr> {
        if inode != 1 {
            return Err(libc::ENOENT.into());
        }
        let time = Timestamp::new(0, 0);
        Ok(ReplyAttr {
            ttl: Duration::ZERO,
            attr: FileAttr {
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
            },
        })
    }

    async fn opendir(&self, _: Request, inode: Inode, _: u32) -> Result<ReplyOpen> {
        if inode == 1 {
            Ok(ReplyOpen { fh: 1, flags: 0 })
        } else {
            Err(libc::ENOENT.into())
        }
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

#[test]
#[ignore = "requires root and Linux /dev/fuse; run explicitly with --ignored"]
fn dropping_handle_while_busy_closes_device_and_disconnects_mount() {
    let _serial = serialize();
    if !can_mount() {
        eprintln!("skipped: needs root and /dev/fuse");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let canonical = std::fs::canonicalize(directory.path()).unwrap();
    let runtime = one_blocking_thread();
    let base_fuse_fds = baseline_dev_fuse_fd_count();

    watchdog("direct busy drop closes /dev/fuse", || {
        runtime.block_on(async {
            let ready = Arc::new(Notify::new());
            let destroy_calls = Arc::new(AtomicUsize::new(0));
            let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
            let fs = BusyDirectFs {
                ready: ready.clone(),
                destroy_calls: destroy_calls.clone(),
                _dropped: dropped_tx,
            };

            let mut options = MountOptions::default();
            options.fs_name("infinidysk-fuse-direct-busy");
            let mut handle = Session::new(options)
                .mount(fs, &canonical)
                .await
                .expect("direct mount");
            timeout(WAIT, ready.notified()).await.expect("direct ready");
            assert_eq!(open_dev_fuse_fd_count(), base_fuse_fds + 1);

            let open_path = canonical.clone();
            let busy_dir = thread::spawn(move || std::fs::File::open(open_path))
                .join()
                .expect("open thread")
                .expect("open root dir");

            let err = timeout(WAIT, handle.unmount())
                .await
                .expect("busy unmount within timeout")
                .expect_err("busy direct mount must refuse unmount");
            assert_eq!(err.raw_os_error(), Some(libc::EBUSY), "{err}");
            assert_eq!(destroy_calls.load(Ordering::SeqCst), 0);

            drop(handle);
            let _ = timeout(WAIT, dropped_rx)
                .await
                .expect("direct filesystem drops promptly");
            assert_eq!(destroy_calls.load(Ordering::SeqCst), 1);

            // With NonBlockFuseConnection, `/dev/fuse` closes immediately after drop-time EBUSY
            // without waiting for a VFS access or process exit.
            timeout(WAIT, async {
                while open_dev_fuse_fd_count() > base_fuse_fds {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("/dev/fuse closes promptly after busy direct drop");
            assert!(is_mounted(&canonical));

            let stat_path = canonical.clone();
            let err = thread::spawn(move || std::fs::metadata(stat_path))
                .join()
                .expect("stat thread")
                .expect_err("disconnected mount must fail access");
            assert_eq!(err.raw_os_error(), Some(libc::ENOTCONN), "{err}");

            drop(busy_dir);
            umount2(&canonical, MntFlags::UMOUNT_NOFOLLOW).expect("clean up disconnected mount");
            assert!(!is_mounted(&canonical));
        });
    });
    watchdog("runtime drop", || drop(runtime));
}
