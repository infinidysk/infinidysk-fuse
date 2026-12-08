//! Fallback driver-stall rescue watcher for Linux helper mounts under Tokio.
//!
//! `NonBlockFuseConnection` keeps its hot read path on Tokio's `AsyncFd`, so streaming reads
//! run inline on the worker with no cross-thread handoff. If a Tokio worker holding the I/O
//! driver blocks inline while sibling workers stay parked on futexes, `/dev/fuse` readiness
//! stops reaching `AsyncFd`.
//!
//! This watcher runs a dedicated `"fuse-rescue"` thread that arms `/dev/fuse` with
//! `EPOLLONESHOT` only when idle. When `/dev/fuse` becomes readable and `progress` does not
//! advance within [`GRACE_MS`], the watcher spawns one bounded no-op task on the Tokio runtime
//! handle to unpark an idle worker, which picks up the unlocked I/O driver and drains `/dev/fuse`.
//! While streaming is active, `/dev/fuse` stays disarmed and the watcher sleeps on its shutdown
//! `eventfd`.

use std::fmt;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
use nix::sys::eventfd::{EfdFlags, EventFd};
use tokio::runtime::Handle;

use super::{BlockingReads, shut_down_error};

const TOKEN_SHUTDOWN: u64 = 1;
const TOKEN_FUSE: u64 = 2;

/// Wait this long after `/dev/fuse` becomes readable before treating Tokio's driver as stalled.
const GRACE_MS: u16 = 2;
/// Poll interval on the shutdown fd while reads are actively progressing (streaming).
const ACTIVE_SLEEP_MS: u16 = 50;
/// Cap on retry backoff when every Tokio worker is blocked.
const MAX_BACKOFF_MS: u16 = 200;

const FUSE_EVENTS: EpollFlags = EpollFlags::EPOLLIN
    .union(EpollFlags::EPOLLERR)
    .union(EpollFlags::EPOLLHUP)
    .union(EpollFlags::EPOLLONESHOT);

#[repr(align(64))]
struct AlignedProgress(AtomicU64);

struct RescueShared {
    shutdown_fd: EventFd,
    closed: AtomicBool,
    progress: AlignedProgress,
}

impl fmt::Debug for RescueShared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RescueShared")
            .field("progress", &self.progress.0.load(Ordering::Relaxed))
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl RescueShared {
    fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            // Non-blocking eventfd write never blocks; EAGAIN only means a wake is already queued.
            let _ = self.shutdown_fd.write(1);
        }
    }
}

/// Watches one non-blocking Linux `/dev/fuse` descriptor for Tokio I/O-driver stalls.
pub(super) struct DriverRescue {
    shared: Arc<RescueShared>,
}

impl fmt::Debug for DriverRescue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriverRescue")
            .field("shared", &self.shared)
            .finish()
    }
}

impl DriverRescue {
    pub(super) fn new(
        fd: Arc<OwnedFd>,
        runtime: Handle,
        reads: &Arc<BlockingReads>,
    ) -> io::Result<Self> {
        let Some(read_guard) = reads.start() else {
            return Err(shut_down_error());
        };

        let epoll = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC).map_err(io::Error::from)?;
        let shutdown_fd = EventFd::from_flags(EfdFlags::EFD_CLOEXEC | EfdFlags::EFD_NONBLOCK)
            .map_err(io::Error::from)?;

        epoll
            .add(
                &shutdown_fd,
                EpollEvent::new(EpollFlags::EPOLLIN, TOKEN_SHUTDOWN),
            )
            .map_err(io::Error::from)?;
        epoll
            .add(&*fd, EpollEvent::new(FUSE_EVENTS, TOKEN_FUSE))
            .map_err(io::Error::from)?;

        let shared = Arc::new(RescueShared {
            shutdown_fd,
            closed: AtomicBool::new(false),
            progress: AlignedProgress(AtomicU64::new(0)),
        });

        let thread_shared = shared.clone();
        std::thread::Builder::new()
            .name("fuse-rescue".into())
            .spawn(move || {
                run_loop(epoll, fd, runtime, thread_shared);
                drop(read_guard);
            })?;

        let close_shared = shared.clone();
        reads.on_close(move || close_shared.close());

        Ok(Self { shared })
    }

    /// Records that `NonBlockFuseConnection::read_vectored` made progress on the hot path.
    #[inline]
    pub(super) fn mark_progress(&self) {
        self.shared.progress.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for DriverRescue {
    fn drop(&mut self) {
        self.shared.close();
    }
}

/// Sleeps up to `timeout_ms` on `epoll` (with `/dev/fuse` disarmed), returning `true` if shutdown
/// was signalled.
fn wait_shutdown(epoll: &Epoll, shared: &RescueShared, timeout_ms: u16) -> bool {
    let mut events = [EpollEvent::empty(); 2];
    loop {
        if shared.closed.load(Ordering::Acquire) {
            return true;
        }
        match epoll.wait(&mut events, EpollTimeout::from(timeout_ms)) {
            Ok(0) => return shared.closed.load(Ordering::Acquire),
            Ok(n) => {
                if events[..n].iter().any(|ev| ev.data() == TOKEN_SHUTDOWN)
                    || shared.closed.load(Ordering::Acquire)
                {
                    return true;
                }
                return false;
            }
            Err(Errno::EINTR) => continue,
            Err(_) => return true,
        }
    }
}

fn fd_is_ready(fd: &OwnedFd) -> bool {
    let mut pfd = [PollFd::new(fd.as_fd(), PollFlags::POLLIN)];
    loop {
        match poll(&mut pfd, PollTimeout::ZERO) {
            Ok(n) => return n > 0,
            Err(Errno::EINTR) => continue,
            Err(_) => return false,
        }
    }
}

fn run_loop(epoll: Epoll, fd: Arc<OwnedFd>, runtime: Handle, shared: Arc<RescueShared>) {
    let poke_pending = Arc::new(AtomicBool::new(false));
    let mut events = [EpollEvent::empty(); 2];

    'outer: loop {
        if shared.closed.load(Ordering::Acquire) {
            break;
        }

        // Wait indefinitely while idle until `/dev/fuse` becomes readable or shutdown fires.
        let n = match epoll.wait(&mut events, EpollTimeout::NONE) {
            Ok(n) => n,
            Err(Errno::EINTR) => continue,
            Err(_) => break,
        };

        let mut fuse_ready = false;
        for event in &events[..n] {
            match event.data() {
                TOKEN_SHUTDOWN => break 'outer,
                TOKEN_FUSE => fuse_ready = true,
                _ => {}
            }
        }
        if !fuse_ready || shared.closed.load(Ordering::Acquire) {
            continue;
        }

        // Detach `/dev/fuse` from `epoll` while active so kernel `fiq->waitq` wakeups do not
        // acquire our epoll spinlock on every request during streaming.
        let _ = epoll.delete(&*fd);

        // Give Tokio's own `AsyncFd` a short grace window to drain it before intervening.
        let mut last_progress = shared.progress.0.load(Ordering::Acquire);
        if wait_shutdown(&epoll, &shared, GRACE_MS) {
            break 'outer;
        }

        let mut backoff_ms = GRACE_MS;
        loop {
            let now_progress = shared.progress.0.load(Ordering::Acquire);
            if now_progress != last_progress {
                // Tokio is actively draining `/dev/fuse`. Stay detached while streaming so this
                // thread adds zero kernel waitqueue overhead on the hot path.
                last_progress = now_progress;
                backoff_ms = GRACE_MS;
                if wait_shutdown(&epoll, &shared, ACTIVE_SLEEP_MS) {
                    break 'outer;
                }
                continue;
            }

            if !fd_is_ready(&fd) {
                // Queue is empty again; re-attach `/dev/fuse` and go back to idle wait.
                break;
            }

            // `/dev/fuse` stayed readable without progress: unpark an idle Tokio worker at most
            // one rescue task at a time.
            if !poke_pending.swap(true, Ordering::AcqRel) {
                let pending = poke_pending.clone();
                runtime.spawn(async move {
                    pending.store(false, Ordering::Release);
                });
            }

            if wait_shutdown(&epoll, &shared, backoff_ms) {
                break 'outer;
            }
            backoff_ms = backoff_ms.saturating_mul(5).min(MAX_BACKOFF_MS);
        }

        // Re-attach `/dev/fuse` for the next idle-to-active transition.
        if shared.closed.load(Ordering::Acquire) {
            break;
        }
        if epoll
            .add(&*fd, EpollEvent::new(FUSE_EVENTS, TOKEN_FUSE))
            .is_err()
        {
            break;
        }
    }

    let _ = epoll.delete(&*fd);
    drop(epoll);
    drop(fd);
}
