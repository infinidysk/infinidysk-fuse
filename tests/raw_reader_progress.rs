//! Opt-in Linux baseline for helper-mount reader progress when runtime workers stall.
//!
//! Run with `--ignored --nocapture` to print the worker-stall table for `tokio-runtime` or
//! `async-io-runtime`.
#![cfg(all(
    target_os = "linux",
    feature = "unprivileged",
    any(
        all(feature = "tokio-runtime", not(feature = "async-io-runtime")),
        all(feature = "async-io-runtime", not(feature = "tokio-runtime")),
    )
))]

use std::ffi::OsStr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use infinidysk_fuse::{FileType, MountOptions, Result, raw::prelude::*};

const READY_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const IDLE_SETTLE: Duration = Duration::from_millis(150);

/// Minimal filesystem with zero attribute TTL and no blocking-pool or timer usage,
/// so probes always cross `/dev/fuse` and no callback creates hidden remote wakes.
struct ProbeFs {
    ready_tx: Mutex<Option<mpsc::Sender<()>>>,
    lookups: AtomicU64,
}

impl ProbeFs {
    fn new() -> (Arc<Self>, mpsc::Receiver<()>) {
        let (tx, rx) = mpsc::channel();
        let fs = Arc::new(Self {
            ready_tx: Mutex::new(Some(tx)),
            lookups: AtomicU64::new(0),
        });
        (fs, rx)
    }

    fn lookup_count(&self) -> u64 {
        self.lookups.load(Ordering::SeqCst)
    }
}

struct SharedProbeFs(Arc<ProbeFs>);

impl Filesystem for SharedProbeFs {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        Ok(ReplyInit::new(
            NonZeroU32::new(65536).expect("65536 is non-zero"),
        ))
    }

    async fn ready(&self, _: Notify) {
        if let Some(tx) = self.0.ready_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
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

    async fn lookup(&self, _: Request, _: u64, _: &OsStr) -> Result<ReplyEntry> {
        self.0.lookups.fetch_add(1, Ordering::SeqCst);
        // ENOENT without a ReplyEntry is not cached, so each fresh probe name hits FUSE.
        Err(libc::ENOENT.into())
    }

    async fn getattr(&self, _: Request, ino: u64, _: Option<u64>, _: u32) -> Result<ReplyAttr> {
        if ino != 1 {
            return Err(libc::ENOENT.into());
        }
        Ok(ReplyAttr {
            ttl: Duration::ZERO,
            attr: FileAttr {
                ino,
                size: 0,
                blocks: 0,
                atime: UNIX_EPOCH.into(),
                mtime: UNIX_EPOCH.into(),
                ctime: UNIX_EPOCH.into(),
                kind: FileType::Directory,
                perm: 0o755,
                nlink: 2,
                uid: nix::unistd::geteuid().as_raw(),
                gid: nix::unistd::getegid().as_raw(),
                rdev: 0,
                blksize: 4096,
            },
        })
    }
}

#[derive(Debug)]
enum ProbeOutcome {
    Completed(Duration),
    SlowCompleted(Duration),
    Inconclusive {
        reason: &'static str,
        forced_unmount: bool,
    },
    Stalled {
        cleared_by_poke: bool,
        recovery: &'static str,
    },
    Unrecovered,
}

struct RowResult {
    runtime: &'static str,
    workers: usize,
    shape: &'static str,
    outcome: ProbeOutcome,
    lookups_delta: u64,
}

fn format_outcome(outcome: &ProbeOutcome) -> String {
    match outcome {
        ProbeOutcome::Completed(elapsed) => {
            format!("completed ({:.2} ms)", elapsed.as_secs_f64() * 1000.0)
        }
        ProbeOutcome::SlowCompleted(elapsed) => {
            format!("SLOW ({:.2} ms)", elapsed.as_secs_f64() * 1000.0)
        }
        ProbeOutcome::Inconclusive { reason, .. } => format!("INCONCLUSIVE ({reason})"),
        ProbeOutcome::Stalled {
            cleared_by_poke,
            recovery,
        } => format!(
            "STALLED (>{} ms; cleared_by_poke={cleared_by_poke}; recovery={recovery})",
            PROBE_TIMEOUT.as_millis()
        ),
        ProbeOutcome::Unrecovered => {
            "UNRECOVERED (probe did not return after force_unmount)".into()
        }
    }
}

fn print_table(rows: &[RowResult]) {
    eprintln!("\n| Runtime | Workers | Stall shape | Lookups | Outcome |");
    eprintln!("|---------|---------|-------------|---------|---------|");
    for row in rows {
        eprintln!(
            "| {} | {} | {} | {} | {} |",
            row.runtime,
            row.workers,
            row.shape,
            row.lookups_delta,
            format_outcome(&row.outcome),
        );
    }
    eprintln!();
}

/// Decodes Linux `show_mountinfo` `\ooo` octal escapes (space `\040`, tab `\011`, etc.).
fn unescape_mountinfo_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let val =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Returns the FUSE device minor number for `mount_path` from `/proc/self/mountinfo`.
/// Does not stat `mount_path`, so it stays non-blocking on a stalled mount.
fn fuse_connection_minor(mount_path: &Path) -> Option<String> {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let target_str = mount_path.to_str()?;
    let device = mountinfo.lines().find_map(|line| {
        let fields = line.split(' ').collect::<Vec<_>>();
        let mounted = unescape_mountinfo_path(fields.get(4)?);
        (mounted == target_str).then(|| fields[2].to_owned())
    })?;
    device.split(':').nth(1).map(str::to_owned)
}

/// Reads the kernel FUSE waiting-request count if fusectl is accessible to this user.
fn connection_waiting(mount_path: &Path) -> Option<u64> {
    let minor = fuse_connection_minor(mount_path)?;
    std::fs::read_to_string(format!("/sys/fs/fuse/connections/{minor}/waiting"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Confirms a FUSE request is actually pending for this mount/probe before counting a stall.
/// Checks fusectl `waiting` first, then `/proc/self/task/<tid>/wchan`.
fn probe_pending_in_fuse(mount_path: &Path, probe_tid: i32) -> bool {
    if let Some(waiting) = connection_waiting(mount_path) {
        return waiting > 0;
    }
    let Ok(wchan) = std::fs::read_to_string(format!("/proc/self/task/{probe_tid}/wchan")) else {
        return false;
    };
    wchan.contains("request_wait_answer") || wchan.contains("fuse_")
}

fn current_tid() -> libc::pid_t {
    // SAFETY: `SYS_gettid` takes no arguments, has no preconditions, and always returns the
    // calling thread's kernel TID on Linux.
    unsafe { libc::syscall(libc::SYS_gettid) as libc::pid_t }
}

/// Aborts the FUSE connection while it is still listed in `/proc/self/mountinfo`, then lazily
/// detaches the mount without requiring root.
fn force_unmount(mount_path: &Path) {
    abort_connection(mount_path);
    let _ = Command::new("fusermount3")
        .args([
            OsStr::new("-u"),
            OsStr::new("-z"),
            OsStr::new("--"),
            mount_path.as_os_str(),
        ])
        .status();
}

fn abort_connection(mount_path: &Path) {
    let Some(minor) = fuse_connection_minor(mount_path) else {
        return;
    };
    let _ = std::fs::write(format!("/sys/fs/fuse/connections/{minor}/abort"), "1");
}

struct CleanupGuard(PathBuf);

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            force_unmount(&self.0);
        }
    }
}

struct ProbeChannels {
    started_rx: mpsc::Receiver<(Instant, i32)>,
    done_rx: mpsc::Receiver<(Instant, std::io::Result<std::fs::Metadata>)>,
}

/// Bounds cleanup for an inconclusive probe: releases blockers, waits for completion, and
/// falls back to `force_unmount` if needed. Returns `Unrecovered` if no completion arrives.
fn finish_inconclusive(
    mount_path: &Path,
    probe: &ProbeChannels,
    release_blockers: impl FnOnce(),
    reason: &'static str,
) -> ProbeOutcome {
    release_blockers();
    if probe.done_rx.recv_timeout(RECOVERY_TIMEOUT).is_ok() {
        return ProbeOutcome::Inconclusive {
            reason,
            forced_unmount: false,
        };
    }
    force_unmount(mount_path);
    if probe.done_rx.recv_timeout(RECOVERY_TIMEOUT).is_ok() {
        ProbeOutcome::Inconclusive {
            reason,
            forced_unmount: true,
        }
    } else {
        ProbeOutcome::Unrecovered
    }
}

fn classify_reply(
    started_at: Instant,
    completed_at: Instant,
    res: std::io::Result<std::fs::Metadata>,
    release_blockers: impl FnOnce(),
) -> ProbeOutcome {
    let err = res.expect_err("probe name does not exist");
    assert_eq!(err.raw_os_error(), Some(libc::ENOENT), "{err}");
    release_blockers();
    let elapsed = completed_at.saturating_duration_since(started_at);
    if elapsed < PROBE_TIMEOUT {
        ProbeOutcome::Completed(elapsed)
    } else {
        ProbeOutcome::SlowCompleted(elapsed)
    }
}

/// Observes a single FUSE `metadata` round trip from outside the runtime under test.
///
/// Startup is bounded separately from `PROBE_TIMEOUT`, the stall deadline uses the probe's
/// recorded start time, and queued results are classified by when the call completed.
/// A timeout counts as `Stalled` only when a pending FUSE request is confirmed via fusectl
/// `waiting` or `/proc/self/task/<tid>/wchan`. Recovery order is: poke -> release blockers
/// -> force unmount.
fn observe_probe(
    mount_path: &Path,
    probe: &ProbeChannels,
    poke: impl FnOnce(),
    release_blockers: impl FnOnce(),
) -> ProbeOutcome {
    let Ok((started_at, probe_tid)) = probe.started_rx.recv_timeout(READY_TIMEOUT) else {
        return finish_inconclusive(
            mount_path,
            probe,
            release_blockers,
            "probe did not start within startup bound",
        );
    };

    let deadline = started_at + PROBE_TIMEOUT;
    let remaining = deadline.saturating_duration_since(Instant::now());

    match probe.done_rx.recv_timeout(remaining) {
        Ok((completed_at, res)) => classify_reply(started_at, completed_at, res, release_blockers),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            if let Ok((completed_at, res)) = probe.done_rx.try_recv() {
                return classify_reply(started_at, completed_at, res, release_blockers);
            }

            if !probe_pending_in_fuse(mount_path, probe_tid) {
                if let Ok((completed_at, res)) = probe.done_rx.try_recv() {
                    return classify_reply(started_at, completed_at, res, release_blockers);
                }
                return finish_inconclusive(
                    mount_path,
                    probe,
                    release_blockers,
                    "could not confirm pending FUSE request at stall deadline",
                );
            }

            let poked_at = Instant::now();
            poke();
            if let Ok((completed_at, res)) = probe.done_rx.recv_timeout(RECOVERY_TIMEOUT) {
                let err = res.expect_err("probe name does not exist");
                assert_eq!(err.raw_os_error(), Some(libc::ENOENT), "{err}");
                release_blockers();
                if completed_at < poked_at {
                    return ProbeOutcome::SlowCompleted(
                        completed_at.saturating_duration_since(started_at),
                    );
                }
                return ProbeOutcome::Stalled {
                    cleared_by_poke: true,
                    recovery: "poke",
                };
            }

            release_blockers();
            if let Ok((_, res)) = probe.done_rx.recv_timeout(RECOVERY_TIMEOUT) {
                let err = res.expect_err("probe name does not exist");
                assert_eq!(err.raw_os_error(), Some(libc::ENOENT), "{err}");
                return ProbeOutcome::Stalled {
                    cleared_by_poke: false,
                    recovery: "release_blockers",
                };
            }

            force_unmount(mount_path);
            if probe.done_rx.recv_timeout(RECOVERY_TIMEOUT).is_ok() {
                ProbeOutcome::Stalled {
                    cleared_by_poke: false,
                    recovery: "force_unmount",
                }
            } else {
                ProbeOutcome::Unrecovered
            }
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            release_blockers();
            panic!("probe thread disconnected before replying");
        }
    }
}

fn spawn_external_probe(probe_path: PathBuf) -> (thread::JoinHandle<()>, ProbeChannels) {
    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let _ = started_tx.send((Instant::now(), current_tid()));
        let res = std::fs::metadata(&probe_path);
        let _ = done_tx.send((Instant::now(), res));
    });
    (
        handle,
        ProbeChannels {
            started_rx,
            done_rx,
        },
    )
}

/// Every outcome except `Unrecovered` received a completion message from `done_rx`.
fn probe_completed(outcome: &ProbeOutcome) -> bool {
    !matches!(outcome, ProbeOutcome::Unrecovered)
}

/// Whether recovery may have already detached the mount via `force_unmount`.
fn may_be_detached(outcome: &ProbeOutcome) -> bool {
    matches!(
        outcome,
        ProbeOutcome::Unrecovered
            | ProbeOutcome::Inconclusive {
                forced_unmount: true,
                ..
            }
            | ProbeOutcome::Stalled {
                recovery: "force_unmount",
                ..
            }
    )
}

fn finish_probe(handle: thread::JoinHandle<()>, outcome: &ProbeOutcome) {
    if probe_completed(outcome) {
        handle.join().unwrap();
    }
}

#[cfg(all(feature = "tokio-runtime", not(feature = "async-io-runtime")))]
mod tokio_matrix {
    use super::*;
    use tokio::runtime::{Builder, Runtime};

    struct MountedTokio {
        // Drop `_cleanup` before `_dir` so a panic detaches the mount before deleting the directory.
        _cleanup: CleanupGuard,
        _dir: tempfile::TempDir,
        root: PathBuf,
        fs: Arc<ProbeFs>,
        handle: infinidysk_fuse::raw::MountHandle,
        runtime: Runtime,
    }

    impl MountedTokio {
        fn new(workers: usize, name: &str) -> Self {
            let runtime = Builder::new_multi_thread()
                .worker_threads(workers)
                .enable_all()
                .build()
                .expect("build tokio runtime");
            let dir = tempfile::tempdir().expect("tempdir");
            // Canonicalize before mounting so `/proc/self/mountinfo` matches without stating a stalled mount.
            let root = std::fs::canonicalize(dir.path()).expect("canonicalize tempdir");
            let cleanup = CleanupGuard(root.clone());
            let (fs, ready_rx) = ProbeFs::new();

            let mut options = MountOptions::default();
            options.fs_name(format!("infinidysk-progress-{name}"));
            let handle = runtime
                .block_on(
                    Session::new(options).mount_with_unprivileged(SharedProbeFs(fs.clone()), &root),
                )
                .expect("explicitly requested kernel test requires working FUSE");

            ready_rx
                .recv_timeout(READY_TIMEOUT)
                .expect("filesystem ready within timeout");

            // Warm up with one external probe to confirm the mount serves before stalling.
            let warm_path = root.join("warmup-0");
            let (warm_thread, warm_probe) = spawn_external_probe(warm_path);
            let (_, warm_res) = warm_probe
                .done_rx
                .recv_timeout(READY_TIMEOUT)
                .expect("warmup probe completes");
            warm_thread.join().unwrap();
            assert_eq!(
                warm_res.expect_err("warmup misses").raw_os_error(),
                Some(libc::ENOENT)
            );

            Self {
                _cleanup: cleanup,
                _dir: dir,
                root,
                fs,
                handle,
                runtime,
            }
        }

        fn unmount(self, outcome: &ProbeOutcome) {
            // Bind `_dir` before `_cleanup` so local drop order still detaches before deleting.
            let Self {
                _dir,
                _cleanup,
                root,
                handle,
                runtime,
                ..
            } = self;
            let detached = may_be_detached(outcome);
            let (done_tx, done_rx) = mpsc::channel();
            let rt_handle = runtime.handle().clone();
            let join = thread::spawn(move || {
                let res = rt_handle.block_on(handle.unmount());
                let _ = done_tx.send(res);
            });
            match done_rx.recv_timeout(READY_TIMEOUT) {
                Ok(Ok(())) => {
                    join.join().unwrap();
                    runtime.shutdown_timeout(READY_TIMEOUT);
                }
                Ok(Err(err)) => {
                    force_unmount(&root);
                    join.join().unwrap();
                    runtime.shutdown_timeout(READY_TIMEOUT);
                    if !detached {
                        panic!("unmount failed: {err}");
                    }
                }
                Err(_) => {
                    force_unmount(&root);
                    runtime.shutdown_timeout(READY_TIMEOUT);
                    if !detached {
                        panic!("unmount timed out");
                    }
                }
            }
        }
    }

    fn run_control(workers: usize) -> RowResult {
        let m = MountedTokio::new(workers, "control");
        let before = m.fs.lookup_count();
        let (probe_thread, probe) = spawn_external_probe(m.root.join("probe-control-1"));
        let outcome = observe_probe(&m.root, &probe, || {}, || {});
        finish_probe(probe_thread, &outcome);
        let delta = m.fs.lookup_count() - before;
        m.unmount(&outcome);
        RowResult {
            runtime: "tokio",
            workers,
            shape: "0 / M (control)",
            outcome,
            lookups_delta: delta,
        }
    }

    fn run_driver_holder_self_mount(workers: usize) -> RowResult {
        let m = MountedTokio::new(workers, "self-mount");
        let before = m.fs.lookup_count();
        let probe_path = m.root.join("probe-self-mount-1");
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();

        // Single timer-woken task so the driver-holding worker runs it locally without
        // waking sibling parked workers.
        m.runtime.spawn(async move {
            tokio::time::sleep(IDLE_SETTLE).await;
            let _ = started_tx.send((Instant::now(), current_tid()));
            let res = std::fs::metadata(&probe_path);
            let _ = done_tx.send((Instant::now(), res));
        });

        let probe = ProbeChannels {
            started_rx,
            done_rx,
        };
        let handle = m.runtime.handle().clone();
        let outcome = observe_probe(
            &m.root,
            &probe,
            move || {
                handle.spawn(async {});
            },
            || {},
        );
        let delta = m.fs.lookup_count() - before;
        m.unmount(&outcome);
        RowResult {
            runtime: "tokio",
            workers,
            shape: "1 / M driver-holder self-mount",
            outcome,
            lookups_delta: delta,
        }
    }

    fn run_driver_holder_external(workers: usize) -> RowResult {
        let m = MountedTokio::new(workers, "driver-ext");
        let before = m.fs.lookup_count();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        m.runtime.spawn(async move {
            tokio::time::sleep(IDLE_SETTLE).await;
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });

        entered_rx
            .recv_timeout(READY_TIMEOUT)
            .expect("driver-holding worker entered blocking recv");

        let (probe_thread, probe) = spawn_external_probe(m.root.join("probe-driver-ext-1"));
        let handle = m.runtime.handle().clone();
        let outcome = observe_probe(
            &m.root,
            &probe,
            move || {
                handle.spawn(async {});
            },
            move || drop(release_tx),
        );
        finish_probe(probe_thread, &outcome);
        let delta = m.fs.lookup_count() - before;
        m.unmount(&outcome);
        RowResult {
            runtime: "tokio",
            workers,
            shape: "1 / M driver-holder non-FUSE + external stat",
            outcome,
            lookups_delta: delta,
        }
    }

    fn run_non_driver_worker(workers: usize) -> RowResult {
        let m = MountedTokio::new(workers, "non-driver");
        let before = m.fs.lookup_count();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        m.runtime.spawn(async move {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });
        entered_rx
            .recv_timeout(READY_TIMEOUT)
            .expect("blocker entered");

        // Force a free sibling worker to run and park, claiming the unlocked I/O driver.
        let (sibling_tx, sibling_rx) = mpsc::channel();
        m.runtime.spawn(async move {
            let _ = sibling_tx.send(());
        });
        sibling_rx
            .recv_timeout(READY_TIMEOUT)
            .expect("sibling worker ran");
        thread::sleep(Duration::from_millis(50));

        let (probe_thread, probe) = spawn_external_probe(m.root.join("probe-nondriver-1"));
        let outcome = observe_probe(&m.root, &probe, || {}, move || drop(release_tx));
        finish_probe(probe_thread, &outcome);
        let delta = m.fs.lookup_count() - before;
        m.unmount(&outcome);
        RowResult {
            runtime: "tokio",
            workers,
            shape: "1 / M non-driver worker + external stat",
            outcome,
            lookups_delta: delta,
        }
    }

    fn run_n_minus_1_driver_last(workers: usize) -> RowResult {
        assert!(workers >= 3, "N-1 distinct from 1/M requires M >= 3");
        let m = MountedTokio::new(workers, "n-minus-1");
        let before = m.fs.lookup_count();
        let pre_count = workers - 2;
        let (pre_entered_tx, pre_entered_rx) = mpsc::channel();
        let mut releases = Vec::with_capacity(workers - 1);

        // Block M - 2 workers first, leaving 2 workers free.
        for _ in 0..pre_count {
            let tx = pre_entered_tx.clone();
            let (rel_tx, rel_rx) = mpsc::channel::<()>();
            releases.push(rel_tx);
            m.runtime.spawn(async move {
                let _ = tx.send(());
                let _ = rel_rx.recv();
            });
        }
        for _ in 0..pre_count {
            pre_entered_rx
                .recv_timeout(READY_TIMEOUT)
                .expect("pre-blocker entered");
        }

        // Now block the driver-holding worker LAST via a single timer so the final free
        // worker stays parked on a futex and no remote wake arrives afterward.
        let (driver_entered_tx, driver_entered_rx) = mpsc::channel();
        let (driver_rel_tx, driver_rel_rx) = mpsc::channel::<()>();
        releases.push(driver_rel_tx);
        m.runtime.spawn(async move {
            tokio::time::sleep(IDLE_SETTLE).await;
            let _ = driver_entered_tx.send(());
            let _ = driver_rel_rx.recv();
        });
        driver_entered_rx
            .recv_timeout(READY_TIMEOUT)
            .expect("driver-holding worker blocked last");

        let (probe_thread, probe) = spawn_external_probe(m.root.join("probe-nminus1-1"));
        let handle = m.runtime.handle().clone();
        let outcome = observe_probe(
            &m.root,
            &probe,
            move || {
                handle.spawn(async {});
            },
            move || drop(releases),
        );
        finish_probe(probe_thread, &outcome);
        let delta = m.fs.lookup_count() - before;
        m.unmount(&outcome);
        RowResult {
            runtime: "tokio",
            workers,
            shape: "(M - 1) / M driver-holder last + external stat",
            outcome,
            lookups_delta: delta,
        }
    }

    fn run_all_blocked(workers: usize) -> RowResult {
        let m = MountedTokio::new(workers, "all-blocked");
        let before = m.fs.lookup_count();
        let (entered_tx, entered_rx) = mpsc::channel();
        let mut releases = Vec::with_capacity(workers);

        for _ in 0..workers {
            let tx = entered_tx.clone();
            let (rel_tx, rel_rx) = mpsc::channel::<()>();
            releases.push(rel_tx);
            m.runtime.spawn(async move {
                let _ = tx.send(());
                let _ = rel_rx.recv();
            });
        }
        for _ in 0..workers {
            entered_rx
                .recv_timeout(READY_TIMEOUT)
                .expect("worker blocked");
        }

        let (probe_thread, probe) = spawn_external_probe(m.root.join("probe-all-1"));
        let handle = m.runtime.handle().clone();
        let outcome = observe_probe(
            &m.root,
            &probe,
            move || {
                handle.spawn(async {});
            },
            move || drop(releases),
        );
        finish_probe(probe_thread, &outcome);
        let delta = m.fs.lookup_count() - before;
        m.unmount(&outcome);
        RowResult {
            runtime: "tokio",
            workers,
            shape: "M / M all workers blocked + external stat",
            outcome,
            lookups_delta: delta,
        }
    }

    #[test]
    #[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored --nocapture"]
    fn tokio_helper_mount_stall_matrix() {
        let mut rows = Vec::new();

        for workers in [2, 4] {
            rows.push(run_control(workers));
            rows.push(run_driver_holder_self_mount(workers));
            rows.push(run_driver_holder_external(workers));
            rows.push(run_non_driver_worker(workers));
            if workers >= 3 {
                rows.push(run_n_minus_1_driver_last(workers));
            }
            rows.push(run_all_blocked(workers));
        }

        print_table(&rows);

        for row in &rows {
            match row.shape {
                "0 / M (control)" | "1 / M non-driver worker + external stat" => {
                    assert!(
                        matches!(row.outcome, ProbeOutcome::Completed(_)),
                        "expected completion for {} (M={}), got {:?}",
                        row.shape,
                        row.workers,
                        row.outcome
                    );
                }
                "1 / M driver-holder self-mount"
                | "1 / M driver-holder non-FUSE + external stat"
                | "(M - 1) / M driver-holder last + external stat" => {
                    assert!(
                        matches!(
                            row.outcome,
                            ProbeOutcome::Stalled {
                                cleared_by_poke: true,
                                recovery: "poke",
                            }
                        ),
                        "expected AsyncFd driver stall cleared by poke for {} (M={}), got {:?}",
                        row.shape,
                        row.workers,
                        row.outcome
                    );
                }
                "M / M all workers blocked + external stat" => {
                    assert!(
                        matches!(
                            row.outcome,
                            ProbeOutcome::Stalled {
                                cleared_by_poke: false,
                                recovery: "release_blockers",
                            }
                        ),
                        "expected full stall recovered by releasing blockers (M={}), got {:?}",
                        row.workers,
                        row.outcome
                    );
                }
                other => panic!("unexpected row shape: {other}"),
            }
            assert!(
                row.lookups_delta >= 1,
                "row {:?} ({}) did not reach FUSE lookup",
                row.shape,
                row.workers
            );
        }
    }
}

#[cfg(all(feature = "async-io-runtime", not(feature = "tokio-runtime")))]
mod async_io_matrix {
    use super::*;
    use async_global_executor::GlobalExecutorConfig;

    const WORKERS: usize = 2;

    struct MountedAsyncIo {
        // Drop `_cleanup` before `_dir` so a panic detaches the mount before deleting the directory.
        _cleanup: CleanupGuard,
        _dir: tempfile::TempDir,
        root: PathBuf,
        fs: Arc<ProbeFs>,
        handle: infinidysk_fuse::raw::MountHandle,
    }

    impl MountedAsyncIo {
        fn new(name: &str) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            // Canonicalize before mounting so `/proc/self/mountinfo` matches without stating a stalled mount.
            let root = std::fs::canonicalize(dir.path()).expect("canonicalize tempdir");
            let cleanup = CleanupGuard(root.clone());
            let (fs, ready_rx) = ProbeFs::new();

            let mut options = MountOptions::default();
            options.fs_name(format!("infinidysk-progress-aio-{name}"));
            let handle = async_global_executor::block_on(
                Session::new(options).mount_with_unprivileged(SharedProbeFs(fs.clone()), &root),
            )
            .expect("explicitly requested kernel test requires working FUSE");

            ready_rx
                .recv_timeout(READY_TIMEOUT)
                .expect("filesystem ready within timeout");

            let warm_path = root.join("warmup-0");
            let (warm_thread, warm_probe) = spawn_external_probe(warm_path);
            let (_, warm_res) = warm_probe
                .done_rx
                .recv_timeout(READY_TIMEOUT)
                .expect("warmup probe completes");
            warm_thread.join().unwrap();
            assert_eq!(
                warm_res.expect_err("warmup misses").raw_os_error(),
                Some(libc::ENOENT)
            );

            Self {
                _cleanup: cleanup,
                _dir: dir,
                root,
                fs,
                handle,
            }
        }

        fn unmount(self, outcome: &ProbeOutcome) {
            // Bind `_dir` before `_cleanup` so local drop order still detaches before deleting.
            let Self {
                _dir,
                _cleanup,
                root,
                handle,
                ..
            } = self;
            let detached = may_be_detached(outcome);
            let (done_tx, done_rx) = mpsc::channel();
            let join = thread::spawn(move || {
                let res = async_global_executor::block_on(handle.unmount());
                let _ = done_tx.send(res);
            });
            match done_rx.recv_timeout(READY_TIMEOUT) {
                Ok(Ok(())) => join.join().unwrap(),
                Ok(Err(err)) => {
                    force_unmount(&root);
                    join.join().unwrap();
                    if !detached {
                        panic!("unmount failed: {err}");
                    }
                }
                Err(_) => {
                    force_unmount(&root);
                    if !detached {
                        panic!("unmount timed out");
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored --nocapture"]
    fn async_io_helper_mount_stall_matrix() {
        async_global_executor::init_with_config(
            GlobalExecutorConfig::default()
                .with_min_threads(WORKERS)
                .with_max_threads(WORKERS),
        );

        let mut rows = Vec::new();

        // 0 / 2 control
        {
            let m = MountedAsyncIo::new("control");
            let before = m.fs.lookup_count();
            let (probe_thread, probe) = spawn_external_probe(m.root.join("probe-aio-control-1"));
            let outcome = observe_probe(&m.root, &probe, || {}, || {});
            finish_probe(probe_thread, &outcome);
            let delta = m.fs.lookup_count() - before;
            m.unmount(&outcome);
            rows.push(RowResult {
                runtime: "async-io",
                workers: WORKERS,
                shape: "0 / M (control)",
                outcome,
                lookups_delta: delta,
            });
        }

        // 1 / 2 timer-woken self-mount
        {
            let m = MountedAsyncIo::new("self-mount");
            let before = m.fs.lookup_count();
            let probe_path = m.root.join("probe-aio-self-1");
            let (started_tx, started_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();

            async_global_executor::spawn(async move {
                async_io::Timer::after(IDLE_SETTLE).await;
                let _ = started_tx.send((Instant::now(), current_tid()));
                let res = std::fs::metadata(&probe_path);
                let _ = done_tx.send((Instant::now(), res));
            })
            .detach();

            let probe = ProbeChannels {
                started_rx,
                done_rx,
            };
            let outcome = observe_probe(
                &m.root,
                &probe,
                || {
                    async_global_executor::spawn(async {}).detach();
                },
                || {},
            );
            let delta = m.fs.lookup_count() - before;
            m.unmount(&outcome);
            rows.push(RowResult {
                runtime: "async-io",
                workers: WORKERS,
                shape: "1 / M timer-woken self-mount",
                outcome,
                lookups_delta: delta,
            });
        }

        // 1 / 2 timer-woken non-FUSE + external stat
        {
            let m = MountedAsyncIo::new("driver-ext");
            let before = m.fs.lookup_count();
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel::<()>();

            async_global_executor::spawn(async move {
                async_io::Timer::after(IDLE_SETTLE).await;
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            })
            .detach();

            entered_rx
                .recv_timeout(READY_TIMEOUT)
                .expect("worker entered blocking recv");
            let (probe_thread, probe) = spawn_external_probe(m.root.join("probe-aio-ext-1"));
            let outcome = observe_probe(
                &m.root,
                &probe,
                || {
                    async_global_executor::spawn(async {}).detach();
                },
                move || drop(release_tx),
            );
            finish_probe(probe_thread, &outcome);
            let delta = m.fs.lookup_count() - before;
            m.unmount(&outcome);
            rows.push(RowResult {
                runtime: "async-io",
                workers: WORKERS,
                shape: "1 / M timer-woken non-FUSE + external stat",
                outcome,
                lookups_delta: delta,
            });
        }

        // 2 / 2 all workers blocked
        {
            let m = MountedAsyncIo::new("all-blocked");
            let before = m.fs.lookup_count();
            let (entered_tx, entered_rx) = mpsc::channel();
            let mut releases = Vec::with_capacity(WORKERS);

            for _ in 0..WORKERS {
                let tx = entered_tx.clone();
                let (rel_tx, rel_rx) = mpsc::channel::<()>();
                releases.push(rel_tx);
                async_global_executor::spawn(async move {
                    let _ = tx.send(());
                    let _ = rel_rx.recv();
                })
                .detach();
            }
            for _ in 0..WORKERS {
                entered_rx
                    .recv_timeout(READY_TIMEOUT)
                    .expect("worker blocked");
            }

            let (probe_thread, probe) = spawn_external_probe(m.root.join("probe-aio-all-1"));
            let outcome = observe_probe(
                &m.root,
                &probe,
                || {
                    async_global_executor::spawn(async {}).detach();
                },
                move || drop(releases),
            );
            finish_probe(probe_thread, &outcome);
            let delta = m.fs.lookup_count() - before;
            m.unmount(&outcome);
            rows.push(RowResult {
                runtime: "async-io",
                workers: WORKERS,
                shape: "M / M all workers blocked + external stat",
                outcome,
                lookups_delta: delta,
            });
        }

        print_table(&rows);

        assert!(
            matches!(rows[0].outcome, ProbeOutcome::Completed(_)),
            "expected control row to complete, got {:?}",
            rows[0].outcome
        );
        assert!(
            matches!(rows[1].outcome, ProbeOutcome::Completed(_)),
            "expected self-mount row to complete, got {:?}",
            rows[1].outcome
        );
        assert!(
            matches!(rows[2].outcome, ProbeOutcome::Completed(_)),
            "expected non-FUSE row to complete, got {:?}",
            rows[2].outcome
        );
        assert!(
            matches!(
                rows[3].outcome,
                ProbeOutcome::Stalled {
                    cleared_by_poke: false,
                    recovery: "release_blockers",
                }
            ),
            "expected all-blocked row to recover by releasing blockers, got {:?}",
            rows[3].outcome
        );
        for row in &rows {
            assert!(
                row.lookups_delta >= 1,
                "row {:?} ({}) did not reach FUSE lookup",
                row.shape,
                row.workers
            );
        }
    }
}
