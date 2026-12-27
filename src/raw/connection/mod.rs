use std::io;
#[cfg(target_os = "macos")]
use std::panic::AssertUnwindSafe;
#[cfg(target_os = "macos")]
use std::pin::pin;
#[cfg(any(
    target_os = "macos",
    all(
        any(target_os = "linux", target_os = "freebsd"),
        feature = "tokio-runtime"
    ),
    test
))]
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(target_os = "macos")]
use std::sync::mpsc;
use std::sync::{Mutex, MutexGuard, PoisonError};
#[cfg(target_os = "macos")]
use std::time::Duration;

#[cfg(target_os = "macos")]
use futures_util::future::{self, Either};
#[cfg(target_os = "macos")]
use tracing::warn;

#[cfg(all(not(feature = "tokio-runtime"), feature = "async-io-runtime"))]
pub use async_io::FuseConnection;
#[cfg(all(not(feature = "async-io-runtime"), feature = "tokio-runtime"))]
pub use tokio::FuseConnection;

#[cfg(test)]
pub(crate) use memory::KernelSide;
#[cfg(target_os = "linux")]
pub(crate) use reject::{reject_during, reject_requests};

#[cfg(feature = "async-io-runtime")]
mod async_io;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos"
))]
mod handoff;
#[cfg(test)]
mod memory;
#[cfg(target_os = "linux")]
mod reject;
#[cfg(all(
    feature = "tokio-runtime",
    any(target_os = "linux", target_os = "freebsd")
))]
mod rescue;
#[cfg(feature = "tokio-runtime")]
mod tokio;

pub(crate) type CompleteIoResult<T, U> = (T, io::Result<U>);

/// Blocking reads that may still run. A read counts from before it is queued until its
/// closure is dropped, so a dropped read future cannot hide it.
#[derive(Debug, Default)]
pub(crate) struct BlockingReads {
    state: Mutex<ReadsState>,
    exited: async_notify::Notify,
    /// True while an OS unmount attempt runs. It lives here because the connection and the
    /// attempt share this value also when the runtime, and with it the session, is gone.
    pub(crate) unmounting: AtomicBool,
}

#[derive(Default)]
struct ReadsState {
    running: usize,
    closed: bool,
    on_close: Option<Box<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for ReadsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadsState")
            .field("running", &self.running)
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

impl BlockingReads {
    fn state(&self) -> MutexGuard<'_, ReadsState> {
        // The state stays consistent across a panic: every update is a single field write.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers a read, or returns `None` once closed so no read starts after shutdown.
    #[cfg(any(
        target_os = "macos",
        all(
            any(target_os = "linux", target_os = "freebsd"),
            feature = "tokio-runtime"
        )
    ))]
    fn start(self: &Arc<Self>) -> Option<ReadGuard> {
        let mut state = self.state();
        if state.closed {
            return None;
        }
        state.running += 1;
        Some(ReadGuard(self.clone()))
    }

    /// Registers a callback to run when [`Self::close`] is called, or runs it immediately if
    /// already closed.
    #[cfg(all(
        feature = "tokio-runtime",
        any(target_os = "linux", target_os = "freebsd")
    ))]
    fn on_close(&self, hook: impl Fn() + Send + Sync + 'static) {
        let already_closed = {
            let mut state = self.state();
            if state.closed {
                true
            } else {
                state.on_close = Some(Box::new(hook));
                return;
            }
        };
        if already_closed {
            hook();
        }
    }

    pub(crate) fn close(&self) {
        let hook = {
            let mut state = self.state();
            state.closed = true;
            state.on_close.take()
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(crate) fn idle(&self) -> bool {
        self.state().running == 0
    }

    /// Completes once no read runs. Call [`Self::close`] first: only a closed tracker signals.
    /// Only one caller may wait at a time.
    pub(crate) async fn exited(&self) {
        while !self.idle() {
            self.exited.notified().await;
        }
    }

    /// Registers a synthetic blocking read in unit tests, regardless of platform.
    #[cfg(test)]
    pub(crate) fn enter_test_read(self: &Arc<Self>) -> TestReadGuard {
        self.state().running += 1;
        TestReadGuard(self.clone())
    }
}

#[cfg(test)]
#[derive(Debug)]
pub(crate) struct TestReadGuard(Arc<BlockingReads>);

#[cfg(test)]
impl Drop for TestReadGuard {
    fn drop(&mut self) {
        let exited = {
            let mut state = self.0.state();
            state.running -= 1;
            state.closed && state.running == 0
        };
        if exited {
            self.0.exited.notify();
        }
    }
}

/// Owned by a blocking read closure; dropping it ends the read's registration.
#[cfg(any(
    target_os = "macos",
    all(
        any(target_os = "linux", target_os = "freebsd"),
        feature = "tokio-runtime"
    )
))]
#[derive(Debug)]
struct ReadGuard(Arc<BlockingReads>);

#[cfg(any(
    target_os = "macos",
    all(
        any(target_os = "linux", target_os = "freebsd"),
        feature = "tokio-runtime"
    )
))]
impl Drop for ReadGuard {
    fn drop(&mut self) {
        let exited = {
            let mut state = self.0.state();
            state.running -= 1;
            state.closed && state.running == 0
        };
        // Notifications accumulate, so signal only the one transition a waiter needs.
        if exited {
            self.0.exited.notify();
        }
    }
}

/// A value one thread hands to one async waiter.
#[cfg(target_os = "macos")]
#[derive(Debug)]
pub(crate) struct Slot<T> {
    value: Mutex<Option<T>>,
    filled: async_notify::Notify,
}

#[cfg(target_os = "macos")]
impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self {
            value: Mutex::new(None),
            filled: async_notify::Notify::new(),
        }
    }
}

#[cfg(target_os = "macos")]
impl<T> Slot<T> {
    pub(crate) fn put(&self, value: T) {
        *self.value.lock().unwrap_or_else(PoisonError::into_inner) = Some(value);
        self.filled.notify();
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn try_take(&self) -> Option<T> {
        self.value
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    pub(crate) async fn take(&self) -> T {
        loop {
            if let Some(value) = self
                .value
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
            {
                return value;
            }
            self.filled.notified().await;
        }
    }
}

/// How long macOS descriptor-handoff error handling waits for `mount_macfuse` to exit.
#[cfg(target_os = "macos")]
const MACOS_HELPER_EXIT_WAIT: Duration = Duration::from_secs(2);

/// Awaits a value from `slot` up to `limit` without depending on a runtime timer.
///
/// The deadline thread wakes and exits as soon as `slot` resolves or the future is dropped.
#[cfg(target_os = "macos")]
pub(crate) async fn wait_slot_timeout<T>(slot: &Slot<T>, limit: Duration) -> Option<T> {
    if let Some(value) = slot.try_take() {
        return Some(value);
    }

    let expired = Arc::new(async_notify::Notify::new());
    let notify = expired.clone();
    let (cancel_tx, cancel_rx) = mpsc::sync_channel::<()>(0);
    let Ok(_) = std::thread::Builder::new()
        .name("fuse-slot-deadline".into())
        .spawn(move || {
            if matches!(
                cancel_rx.recv_timeout(limit),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                notify.notify();
            }
        })
    else {
        return slot.try_take();
    };

    let take = pin!(slot.take());
    let deadline = pin!(expired.notified());
    let value = match future::select(take, deadline).await {
        Either::Left((value, _)) => Some(value),
        Either::Right(_) => slot.try_take(),
    };
    drop(cancel_tx);
    value
}

/// Preserves `mount_macfuse`'s exit status or wait error alongside a failed descriptor handoff.
#[cfg(target_os = "macos")]
async fn combine_macos_handoff_error(
    recv_err: io::Error,
    helper_done: &Slot<io::Result<()>>,
) -> io::Error {
    combine_macos_handoff_error_with(recv_err, helper_done, MACOS_HELPER_EXIT_WAIT).await
}

#[cfg(target_os = "macos")]
async fn combine_macos_handoff_error_with(
    recv_err: io::Error,
    helper_done: &Slot<io::Result<()>>,
    wait: Duration,
) -> io::Error {
    match wait_slot_timeout(helper_done, wait).await {
        Some(Err(helper_err)) => {
            if recv_err.raw_os_error().is_some() {
                warn!(
                    %recv_err,
                    %helper_err,
                    "mount_macfuse failed during descriptor handoff"
                );
                return recv_err;
            }
            if helper_err.raw_os_error().is_some() {
                warn!(
                    %recv_err,
                    %helper_err,
                    "mount_macfuse wait failed after descriptor handoff error"
                );
                return helper_err;
            }
            let kind = if helper_err.kind() != io::ErrorKind::Other {
                helper_err.kind()
            } else {
                recv_err.kind()
            };
            io::Error::new(kind, format!("{recv_err} ({helper_err})"))
        }
        Some(Ok(())) | None => recv_err,
    }
}

#[cfg(target_os = "macos")]
type Job = Box<dyn FnOnce() + Send>;

/// The thread that runs a blocking connection's device reads. A blocked read then never holds
/// a runtime blocking-pool thread that `destroy` or other callbacks need.
#[cfg(target_os = "macos")]
#[derive(Debug)]
struct Reader {
    jobs: mpsc::Sender<Job>,
}

#[cfg(target_os = "macos")]
impl Reader {
    /// The thread exits once the connection drops this sender and the last job returns.
    fn new() -> io::Result<Self> {
        let (jobs, queue) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("fuse-reader".into())
            .spawn(move || {
                for job in queue {
                    job();
                }
            })?;
        Ok(Self { jobs })
    }

    /// Runs `job` on the reader thread. Dropping the future neither stops nor drops the job.
    async fn run<R: Send + 'static>(&self, job: impl FnOnce() -> R + Send + 'static) -> R {
        let slot = Arc::new(Slot::default());
        let filled = slot.clone();
        self.jobs
            .send(Box::new(move || {
                filled.put(std::panic::catch_unwind(AssertUnwindSafe(job)));
            }))
            .expect("the reader thread drains its queue until this sender drops, and jobs catch their panics");

        match slot.take().await {
            Ok(output) => output,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }
}

/// Error a blocking read or rescue registration returns once its connection is shut down.
#[cfg(any(
    target_os = "macos",
    all(
        any(target_os = "linux", target_os = "freebsd"),
        feature = "tokio-runtime"
    )
))]
fn shut_down_error() -> io::Error {
    io::Error::from_raw_os_error(libc::ENODEV)
}

#[cfg(all(
    test,
    any(
        target_os = "macos",
        all(
            any(target_os = "linux", target_os = "freebsd"),
            feature = "tokio-runtime"
        )
    )
))]
pub(crate) mod test_util {
    use std::fs::File;
    use std::future::Future;
    #[cfg(target_os = "macos")]
    use std::io::{ErrorKind, Read};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::pin::pin;
    use std::sync::Arc;
    use std::time::Duration;

    use futures_util::future::{self, Either};

    /// A connected socket pair: one end as the connection's `File`, and its peer.
    pub(crate) fn pair() -> (File, UnixStream) {
        let (ours, peer) = UnixStream::pair().expect("socketpair");
        (File::from(OwnedFd::from(ours)), peer)
    }

    /// The bytes waiting on `file`, read without blocking.
    #[cfg(target_os = "macos")]
    pub(crate) fn unread(file: File) -> Vec<u8> {
        let stream = UnixStream::from(OwnedFd::from(file));
        stream.set_nonblocking(true).expect("set nonblocking");
        let mut buf = vec![0; 64];
        match (&stream).read(&mut buf) {
            Ok(n) => {
                buf.truncate(n);
                buf
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => Vec::new(),
            Err(err) => panic!("read unread bytes: {err}"),
        }
    }

    /// The output of `fut`, or `None` after `limit`. The timer is a thread, outside the runtime.
    pub(crate) async fn within<F: Future>(limit: Duration, fut: F) -> Option<F::Output> {
        let expired = Arc::new(async_notify::Notify::new());
        let notify = expired.clone();
        std::thread::spawn(move || {
            std::thread::sleep(limit);
            notify.notify();
        });

        match future::select(pin!(fut), pin!(expired.notified())).await {
            Either::Left((output, _)) => Some(output),
            Either::Right(_) => None,
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use std::io;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::{Slot, combine_macos_handoff_error_with, wait_slot_timeout};

    #[test]
    fn combine_macos_handoff_error_preserves_helper_status_and_bounds_wait() {
        // Immediate helper failure is attached without waiting.
        let slot = Slot::default();
        slot.put(Err(io::Error::other("mount_macfuse exited with status 1")));
        let combined = crate::raw::session::block_on(combine_macos_handoff_error_with(
            io::Error::other("mount helper sent no fuse fd"),
            &slot,
            Duration::from_secs(2),
        ));
        assert!(
            combined
                .to_string()
                .contains("mount helper sent no fuse fd")
        );
        assert!(
            combined
                .to_string()
                .contains("mount_macfuse exited with status 1")
        );

        // Delayed helper failure with non-Other ErrorKind preserves ErrorKind and both messages.
        let delayed = Arc::new(Slot::default());
        let writer = delayed.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            writer.put(Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "wait failed",
            )));
        });
        let combined = crate::raw::session::block_on(combine_macos_handoff_error_with(
            io::Error::other("mount helper sent no fuse fd"),
            &delayed,
            Duration::from_secs(2),
        ));
        handle.join().expect("writer thread");
        assert_eq!(combined.kind(), io::ErrorKind::PermissionDenied);
        assert!(
            combined
                .to_string()
                .contains("mount helper sent no fuse fd")
        );
        assert!(combined.to_string().contains("wait failed"));

        // Raw OS receive error is preserved even when the helper also exits nonzero.
        let recv_os_slot = Slot::default();
        recv_os_slot.put(Err(io::Error::other("mount_macfuse exited with status 1")));
        let preserved_recv = crate::raw::session::block_on(combine_macos_handoff_error_with(
            io::Error::from_raw_os_error(libc::ECONNRESET),
            &recv_os_slot,
            Duration::from_secs(2),
        ));
        assert_eq!(preserved_recv.raw_os_error(), Some(libc::ECONNRESET));

        // Raw OS helper wait error is preserved when recv_fd returned a generic error.
        let helper_os_slot = Slot::default();
        helper_os_slot.put(Err(io::Error::from_raw_os_error(libc::ECHILD)));
        let preserved_helper = crate::raw::session::block_on(combine_macos_handoff_error_with(
            io::Error::other("mount helper sent no fuse fd"),
            &helper_os_slot,
            Duration::from_secs(2),
        ));
        assert_eq!(preserved_helper.raw_os_error(), Some(libc::ECHILD));

        // Helper Ok(()) keeps the original handoff error unchanged.
        let ok_slot = Slot::default();
        ok_slot.put(Ok(()));
        let original = crate::raw::session::block_on(combine_macos_handoff_error_with(
            io::Error::from_raw_os_error(libc::ECONNRESET),
            &ok_slot,
            Duration::from_secs(2),
        ));
        assert_eq!(original.raw_os_error(), Some(libc::ECONNRESET));

        // Unfilled slot times out within the bound and keeps the original handoff error.
        let pending = Slot::default();
        let started = Instant::now();
        let timed_out = crate::raw::session::block_on(combine_macos_handoff_error_with(
            io::Error::other("mount helper sent no fuse fd"),
            &pending,
            Duration::from_millis(40),
        ));
        assert!(started.elapsed() >= Duration::from_millis(30));
        assert_eq!(timed_out.to_string(), "mount helper sent no fuse fd");
    }

    #[test]
    fn wait_slot_timeout_returns_promptly_when_filled() {
        let slot = Arc::new(Slot::default());
        let writer = slot.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            writer.put(42u32);
        });
        let started = Instant::now();
        let value = crate::raw::session::block_on(wait_slot_timeout(&slot, Duration::from_secs(5)));
        handle.join().expect("writer thread");
        assert_eq!(value, Some(42));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

#[cfg(all(test, target_os = "linux", feature = "unprivileged"))]
mod linux_helper_tests {
    use std::process::Command;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::FuseConnection;
    use super::handoff::tests::serialize;
    use crate::MountOptions;

    /// The error of a mount through a fake `fusermount3` with this shell script as its body.
    async fn mount_error(script: &str) -> String {
        const LIMIT: Duration = Duration::from_secs(5);

        let dir = tempfile::tempdir().expect("temporary directory");
        let helper = dir.path().join("fusermount3");
        // A child writes the file. A descriptor of this process could leak into a child of
        // another test, and the exec would then fail with ETXTBSY.
        let written = Command::new("sh")
            .args([
                "-c",
                r#"printf '#!/bin/sh\n%s\n' "$1" > "$0" && chmod +x "$0""#,
            ])
            .arg(&helper)
            .arg(script)
            .status()
            .expect("run sh");
        assert!(written.success());

        let started = Instant::now();
        let mount = FuseConnection::new_with_unprivileged(
            &helper,
            MountOptions::default(),
            dir.path(),
            Arc::new(async_notify::Notify::new()),
        );
        let error = tokio::time::timeout(LIMIT, mount)
            .await
            .expect("the mount call does not wait for the pipe")
            .expect_err("the helper refused");
        // The timeout does not see a read that blocks the thread.
        assert!(started.elapsed() < LIMIT, "the read waited for the pipe");
        error.to_string()
    }

    #[test]
    fn refused_mount_reports_what_the_helper_printed() {
        // The children must not hold copies of another test's descriptors.
        let _serial = serialize();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build runtime")
            .block_on(refused_mounts());
    }

    async fn refused_mounts() {
        const REASON: &str =
            "option allow_other only allowed if 'user_allow_other' is set in /etc/fuse.conf";
        let print = format!(r#"echo "$0: {REASON}" >&2"#);
        let expected = format!("fusermount3 failed (exit status: 1): {REASON}");

        let refused = mount_error(&format!("{print}; exit 1")).await;
        assert_eq!(refused, expected);

        // A child of the helper keeps the pipe open.
        let held = mount_error(&format!("{print}; sleep 10 <&- >&- & exit 1")).await;
        assert_eq!(held, expected);

        // More than a pipe holds. How much arrives depends on the kernel's pipe limit for the user.
        let flood = mount_error("head -c 200000 /dev/zero | tr '\\0' x >&2; exit 1").await;
        assert!(flood.starts_with("fusermount3 failed (exit status: 1): "));
        assert!(flood.ends_with("xxx"));
        assert!(flood.len() < 5000, "{}", flood.len());

        let locale = mount_error(r#"echo "$LC_ALL" >&2; exit 1"#).await;
        assert_eq!(locale, "fusermount3 failed (exit status: 1): C");

        assert_eq!(
            mount_error("exit 1").await,
            "fusermount3 failed (exit status: 1)"
        );
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_helper_tests {
    use std::fs::{self, File, Permissions};
    use std::io::{self, ErrorKind, IoSlice};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};

    use super::handoff::tests::serialize;
    use super::{FuseConnection, wait_slot_timeout};
    use crate::MountOptions;

    /// Mounts through a fake `mount_macfuse` in `dir` with this shell script as its body.
    async fn mount(dir: &Path, script: &str) -> io::Result<FuseConnection> {
        let helper = dir.join("mount_macfuse");
        fs::write(&helper, format!("#!/bin/sh\n{script}\n")).expect("write the helper");
        fs::set_permissions(&helper, Permissions::from_mode(0o755)).expect("make it executable");

        FuseConnection::new_with_unprivileged(
            &helper,
            MountOptions::default().read_only(true).clone(),
            dir,
            Arc::new(async_notify::Notify::new()),
        )
        .await
    }

    /// The outcome of a helper whose `mount(2)` returned `errno` once the mount call was over.
    async fn helper_done(errno: i32) -> io::Result<()> {
        let dir = tempfile::tempdir().expect("temporary directory");
        let status: String = errno
            .to_ne_bytes()
            .iter()
            .map(|byte| format!("\\{byte:03o}"))
            .collect();
        // `_FUSE_DAEMON_PATH` is this test binary. The shell sends the status, because Rust programs
        // ignore SIGPIPE.
        let script = format!(
            r#"[ "$_FUSE_COMMVERS" = 2 ] || exit 2
            [ "$#|$1|$2|$3" = "3|-o|ro|${{0%/*}}" ] || exit 5
            "$_FUSE_DAEMON_PATH" macos_helper_tests::send_descriptor --ignored >/dev/null || exit 3
            tries=0
            until [ -e "${{0%/*}}/serving" ]; do
                tries=$((tries + 1))
                [ $tries -lt 1000 ] || exit 4
                sleep 0.01
            done
            printf '{status}' >&$_FUSE_COMMFD
            [ {errno} = 0 ]"#
        );

        let connection = mount(dir.path(), &script)
            .await
            .expect("the helper sent a descriptor");
        // Only now can a session answer FUSE_INIT, which `mount(2)` waits for.
        File::create(dir.path().join("serving")).expect("let mount(2) return");

        wait_slot_timeout(&connection.macos_helper_done(), Duration::from_secs(30))
            .await
            .expect("the helper exits")
    }

    /// The part of the fake helper that a shell cannot do.
    #[test]
    #[ignore = "runs as a child of the fake mount_macfuse"]
    fn send_descriptor() {
        let Ok(sock) = std::env::var("_FUSE_COMMFD") else {
            return;
        };
        let device = File::open("/dev/null").expect("open /dev/null");
        sendmsg::<()>(
            sock.parse().expect("descriptor number"),
            &[IoSlice::new(b"\0")],
            &[ControlMessage::ScmRights(&[device.as_raw_fd()])],
            MsgFlags::empty(),
            None,
        )
        .expect("send the descriptor");
    }

    #[test]
    fn helper_can_report_the_mount_result_after_the_descriptor() {
        // The children must not hold copies of another test's descriptors.
        let _serial = serialize();
        let test = async {
            helper_done(0).await.expect("the mount succeeded");

            let busy = helper_done(libc::EBUSY)
                .await
                .expect_err("the mount failed");
            assert_eq!(
                busy.to_string(),
                "mount_macfuse failed to mount: Resource busy (os error 16)"
            );
            assert_eq!(busy.kind(), ErrorKind::ResourceBusy);
            assert_eq!(busy.raw_os_error(), None);

            let dir = tempfile::tempdir().expect("temporary directory");
            let refused = mount(dir.path(), "exit 1")
                .await
                .expect_err("the helper sent no descriptor");
            assert_eq!(
                refused.to_string(),
                "mount helper sent no fuse fd (mount_macfuse exited with exit status: 1)"
            );
        };

        #[cfg(feature = "tokio-runtime")]
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build runtime")
            .block_on(test);
        #[cfg(feature = "async-io-runtime")]
        async_global_executor::block_on(test);
    }
}
