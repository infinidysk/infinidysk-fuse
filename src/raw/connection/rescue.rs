//! Fallback driver-stall rescue watcher for Linux helper mounts and FreeBSD mounts under Tokio.
//!
//! `NonBlockFuseConnection` keeps its hot read path on Tokio's `AsyncFd`, so streaming reads
//! run inline on the worker with no cross-thread handoff. If a Tokio worker holding the I/O
//! driver blocks inline while sibling workers stay parked, `/dev/fuse` readiness stops reaching
//! `AsyncFd`.
//!
//! This watcher runs a dedicated `"fuse-rescue"` thread that arms `/dev/fuse` in one-shot mode
//! only when idle (`EPOLLONESHOT` + `eventfd` on Linux; `kqueue` `EV_ONESHOT` + `EVFILT_USER`
//! on FreeBSD). When `/dev/fuse` becomes readable and `progress` does not advance within
//! [`GRACE_MS`], the watcher spawns one bounded no-op task on the Tokio runtime handle to unpark
//! an idle worker, which picks up the unlocked I/O driver and drains `/dev/fuse`. While streaming
//! is active, `/dev/fuse` stays disarmed and the watcher sleeps on its shutdown signal.

use std::fmt;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use tokio::runtime::Handle;

use self::backend::{Poller, ShutdownSignal};
use super::{BlockingReads, shut_down_error};

/// Wait this long after `/dev/fuse` becomes readable before treating Tokio's driver as stalled.
const GRACE_MS: u16 = 2;
/// Poll interval on the shutdown signal while reads are actively progressing (streaming).
const ACTIVE_SLEEP_MS: u16 = 50;
/// Cap on retry backoff when every Tokio worker is blocked.
const MAX_BACKOFF_MS: u16 = 200;

enum IdleEvent {
    Shutdown,
    FuseReady,
    Spurious,
    Error,
}

#[repr(align(64))]
struct AlignedProgress(AtomicU64);

struct RescueShared {
    shutdown: ShutdownSignal,
    closed: AtomicBool,
    progress: AlignedProgress,
    #[cfg(test)]
    wakes: AtomicU64,
    #[cfg(test)]
    active_polls: AtomicU64,
    #[cfg(test)]
    rearms: AtomicU64,
    #[cfg(test)]
    hold_after_wake: AtomicBool,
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
            self.shutdown.signal();
        }
    }
}

/// Watches one non-blocking `/dev/fuse` descriptor on Linux helper mounts or FreeBSD mounts for
/// Tokio I/O-driver stalls.
pub(super) struct DriverRescue {
    shared: Arc<RescueShared>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for DriverRescue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriverRescue")
            .field("shared", &self.shared)
            .field("thread", &self.thread)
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

        let (poller, shutdown) = Poller::new(&fd)?;

        let shared = Arc::new(RescueShared {
            shutdown,
            closed: AtomicBool::new(false),
            progress: AlignedProgress(AtomicU64::new(0)),
            #[cfg(test)]
            wakes: AtomicU64::new(0),
            #[cfg(test)]
            active_polls: AtomicU64::new(0),
            #[cfg(test)]
            rearms: AtomicU64::new(0),
            #[cfg(test)]
            hold_after_wake: AtomicBool::new(false),
        });

        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("fuse-rescue".into())
            .spawn(move || {
                run_loop(poller, fd, runtime, thread_shared);
                drop(read_guard);
            })?;

        let close_shared = Arc::downgrade(&shared);
        reads.on_close(move || {
            if let Some(shared) = close_shared.upgrade() {
                shared.close();
            }
        });

        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Records that `NonBlockFuseConnection::read_vectored` made progress on the hot path.
    #[inline]
    pub(super) fn mark_progress(&self) {
        self.shared.progress.0.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(super) fn wakes(&self) -> u64 {
        self.shared.wakes.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn active_polls(&self) -> u64 {
        self.shared.active_polls.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn rearms(&self) -> u64 {
        self.shared.rearms.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn set_hold_after_wake(&self, hold: bool) {
        self.shared.hold_after_wake.store(hold, Ordering::Release);
    }

    #[cfg(test)]
    pub(super) fn shared_probe(&self) -> SharedProbe {
        SharedProbe(Arc::downgrade(&self.shared))
    }
}

#[cfg(test)]
pub(super) struct SharedProbe(Weak<RescueShared>);

#[cfg(test)]
impl SharedProbe {
    pub(super) fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }
}

impl Drop for DriverRescue {
    fn drop(&mut self) {
        self.shared.close();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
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

fn run_loop(poller: Poller, fd: Arc<OwnedFd>, runtime: Handle, shared: Arc<RescueShared>) {
    let poke_pending = Arc::new(AtomicBool::new(false));

    'outer: loop {
        if shared.closed.load(Ordering::Acquire) {
            break;
        }

        // Wait indefinitely while idle until `/dev/fuse` becomes readable or shutdown fires.
        match poller.wait_idle() {
            IdleEvent::Shutdown | IdleEvent::Error => break 'outer,
            IdleEvent::Spurious => continue,
            IdleEvent::FuseReady => {}
        }
        if shared.closed.load(Ordering::Acquire) {
            break;
        }

        // Detach `/dev/fuse` while active so kernel wakeups do not contend with our poller on
        // every request during streaming.
        poller.disarm(&fd);

        // Give Tokio's own `AsyncFd` a short grace window to drain it before intervening.
        let mut last_progress = shared.progress.0.load(Ordering::Acquire);
        #[cfg(test)]
        {
            shared.wakes.fetch_add(1, Ordering::Release);
            while shared.hold_after_wake.load(Ordering::Acquire)
                && !shared.closed.load(Ordering::Acquire)
            {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        if poller.wait_shutdown(&shared.closed, GRACE_MS) {
            break 'outer;
        }

        let mut backoff_ms = GRACE_MS;
        loop {
            let now_progress = shared.progress.0.load(Ordering::Acquire);
            if now_progress != last_progress {
                // Tokio is actively draining `/dev/fuse`. Stay detached while streaming so this
                // thread adds zero kernel waitqueue overhead on the hot path.
                #[cfg(test)]
                shared.active_polls.fetch_add(1, Ordering::Release);
                last_progress = now_progress;
                backoff_ms = GRACE_MS;
                if poller.wait_shutdown(&shared.closed, ACTIVE_SLEEP_MS) {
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

            if poller.wait_shutdown(&shared.closed, backoff_ms) {
                break 'outer;
            }
            backoff_ms = backoff_ms.saturating_mul(5).min(MAX_BACKOFF_MS);
        }

        // Re-attach `/dev/fuse` for the next idle-to-active transition.
        if shared.closed.load(Ordering::Acquire) {
            break;
        }
        if poller.arm_fuse(&fd).is_err() {
            break;
        }
        #[cfg(test)]
        shared.rearms.fetch_add(1, Ordering::Release);
    }

    poller.disarm(&fd);
    drop(poller);
    drop(fd);
}

#[cfg(target_os = "linux")]
mod backend {
    use std::io;
    use std::os::fd::OwnedFd;
    use std::sync::atomic::{AtomicBool, Ordering};

    use nix::errno::Errno;
    use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
    use nix::sys::eventfd::{EfdFlags, EventFd};

    use super::IdleEvent;

    const TOKEN_SHUTDOWN: u64 = 1;
    const TOKEN_FUSE: u64 = 2;

    const FUSE_EVENTS: EpollFlags = EpollFlags::EPOLLIN
        .union(EpollFlags::EPOLLERR)
        .union(EpollFlags::EPOLLHUP)
        .union(EpollFlags::EPOLLONESHOT);

    pub(super) struct ShutdownSignal(EventFd);

    impl ShutdownSignal {
        pub(super) fn signal(&self) {
            // Non-blocking eventfd write never blocks; EAGAIN only means a wake is already queued.
            let _ = self.0.write(1);
        }
    }

    pub(super) struct Poller {
        epoll: Epoll,
    }

    impl Poller {
        pub(super) fn new(fd: &OwnedFd) -> io::Result<(Self, ShutdownSignal)> {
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
                .add(fd, EpollEvent::new(FUSE_EVENTS, TOKEN_FUSE))
                .map_err(io::Error::from)?;

            Ok((Self { epoll }, ShutdownSignal(shutdown_fd)))
        }

        pub(super) fn wait_idle(&self) -> IdleEvent {
            let mut events = [EpollEvent::empty(); 2];
            let n = match self.epoll.wait(&mut events, EpollTimeout::NONE) {
                Ok(n) => n,
                Err(Errno::EINTR) => return IdleEvent::Spurious,
                Err(_) => return IdleEvent::Error,
            };

            let mut fuse_ready = false;
            for event in &events[..n] {
                match event.data() {
                    TOKEN_SHUTDOWN => return IdleEvent::Shutdown,
                    TOKEN_FUSE => fuse_ready = true,
                    _ => {}
                }
            }

            if fuse_ready {
                IdleEvent::FuseReady
            } else {
                IdleEvent::Spurious
            }
        }

        pub(super) fn disarm(&self, fd: &OwnedFd) {
            let _ = self.epoll.delete(fd);
        }

        pub(super) fn arm_fuse(&self, fd: &OwnedFd) -> io::Result<()> {
            self.epoll
                .add(fd, EpollEvent::new(FUSE_EVENTS, TOKEN_FUSE))
                .map_err(io::Error::from)
        }

        /// Sleeps up to `timeout_ms` on `epoll` (with `/dev/fuse` disarmed), returning `true` if
        /// shutdown was signalled.
        pub(super) fn wait_shutdown(&self, closed: &AtomicBool, timeout_ms: u16) -> bool {
            let mut events = [EpollEvent::empty(); 2];
            loop {
                if closed.load(Ordering::Acquire) {
                    return true;
                }
                match self.epoll.wait(&mut events, EpollTimeout::from(timeout_ms)) {
                    Ok(0) => return closed.load(Ordering::Acquire),
                    Ok(n) => {
                        if events[..n].iter().any(|ev| ev.data() == TOKEN_SHUTDOWN)
                            || closed.load(Ordering::Acquire)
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
    }
}

#[cfg(target_os = "freebsd")]
mod backend {
    use std::io;
    #[cfg(test)]
    use std::os::fd::BorrowedFd;
    use std::os::fd::{AsFd, AsRawFd, OwnedFd};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use nix::errno::Errno;
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};

    use super::IdleEvent;

    const IDENT_SHUTDOWN: usize = 1;

    fn empty_kevent() -> KEvent {
        KEvent::new(
            0,
            EventFilter::EVFILT_READ,
            EvFlags::empty(),
            FilterFlag::empty(),
            0,
            0,
        )
    }

    fn kevent_apply(kq: &Kqueue, changes: &[KEvent]) -> io::Result<()> {
        loop {
            match kq.kevent(changes, &mut [], None) {
                Ok(_) => return Ok(()),
                Err(Errno::EINTR) => continue,
                Err(err) => return Err(io::Error::from(err)),
            }
        }
    }

    fn timeout_timespec(timeout_ms: u16) -> libc::timespec {
        libc::timespec {
            tv_sec: libc::time_t::from(timeout_ms / 1000),
            tv_nsec: libc::c_long::from(timeout_ms % 1000) * 1_000_000,
        }
    }

    pub(super) struct ShutdownSignal(Arc<Kqueue>);

    impl ShutdownSignal {
        pub(super) fn signal(&self) {
            let change = [KEvent::new(
                IDENT_SHUTDOWN,
                EventFilter::EVFILT_USER,
                EvFlags::empty(),
                FilterFlag::NOTE_TRIGGER,
                0,
                0,
            )];
            let _ = kevent_apply(&self.0, &change);
        }
    }

    pub(super) struct Poller {
        kq: Arc<Kqueue>,
        fuse_ident: usize,
    }

    impl Poller {
        pub(super) fn new(fd: &OwnedFd) -> io::Result<(Self, ShutdownSignal)> {
            let fuse_ident = usize::try_from(fd.as_raw_fd())
                .map_err(|_| io::Error::from_raw_os_error(libc::EBADF))?;
            let kq = Kqueue::new().map_err(io::Error::from)?;
            fcntl(kq.as_fd(), FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(io::Error::from)?;
            let kq = Arc::new(kq);

            // Omit `EV_CLEAR` on `EVFILT_USER` so shutdown stays level-triggered once fired.
            let changes = [
                KEvent::new(
                    IDENT_SHUTDOWN,
                    EventFilter::EVFILT_USER,
                    EvFlags::EV_ADD | EvFlags::EV_ENABLE,
                    FilterFlag::empty(),
                    0,
                    0,
                ),
                KEvent::new(
                    fuse_ident,
                    EventFilter::EVFILT_READ,
                    EvFlags::EV_ADD | EvFlags::EV_ONESHOT,
                    FilterFlag::empty(),
                    0,
                    0,
                ),
            ];
            kevent_apply(&kq, &changes)?;

            let shutdown = ShutdownSignal(kq.clone());
            Ok((Self { kq, fuse_ident }, shutdown))
        }

        pub(super) fn wait_idle(&self) -> IdleEvent {
            let mut events = [empty_kevent(); 2];
            let n = match self.kq.kevent(&[], &mut events, None) {
                Ok(n) => n,
                Err(Errno::EINTR) => return IdleEvent::Spurious,
                Err(_) => return IdleEvent::Error,
            };

            let mut fuse_ready = false;
            for event in &events[..n] {
                match (event.filter(), event.ident()) {
                    (Ok(EventFilter::EVFILT_USER), IDENT_SHUTDOWN) => return IdleEvent::Shutdown,
                    (Ok(EventFilter::EVFILT_READ), ident) if ident == self.fuse_ident => {
                        fuse_ready = true;
                    }
                    _ => {}
                }
            }

            if fuse_ready {
                IdleEvent::FuseReady
            } else {
                IdleEvent::Spurious
            }
        }

        pub(super) fn disarm(&self, _fd: &OwnedFd) {
            let change = [KEvent::new(
                self.fuse_ident,
                EventFilter::EVFILT_READ,
                EvFlags::EV_DELETE,
                FilterFlag::empty(),
                0,
                0,
            )];
            // `EV_ONESHOT` already detaches the knote on delivery, so `ENOENT` here is expected.
            let _ = kevent_apply(&self.kq, &change);
        }

        pub(super) fn arm_fuse(&self, _fd: &OwnedFd) -> io::Result<()> {
            let change = [KEvent::new(
                self.fuse_ident,
                EventFilter::EVFILT_READ,
                EvFlags::EV_ADD | EvFlags::EV_ONESHOT,
                FilterFlag::empty(),
                0,
                0,
            )];
            kevent_apply(&self.kq, &change)
        }

        /// Sleeps up to `timeout_ms` on `kqueue` (with `/dev/fuse` disarmed), returning `true` if
        /// shutdown was signalled.
        pub(super) fn wait_shutdown(&self, closed: &AtomicBool, timeout_ms: u16) -> bool {
            let mut events = [empty_kevent(); 2];
            let timeout = timeout_timespec(timeout_ms);
            loop {
                if closed.load(Ordering::Acquire) {
                    return true;
                }
                match self.kq.kevent(&[], &mut events, Some(timeout)) {
                    Ok(0) => return closed.load(Ordering::Acquire),
                    Ok(n) => {
                        if events[..n].iter().any(|ev| {
                            matches!(ev.filter(), Ok(EventFilter::EVFILT_USER))
                                && ev.ident() == IDENT_SHUTDOWN
                        }) || closed.load(Ordering::Acquire)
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

        #[cfg(test)]
        pub(super) fn kq_fd(&self) -> BorrowedFd<'_> {
            self.kq.as_fd()
        }
    }
}

#[cfg(all(test, target_os = "freebsd"))]
mod tests {
    use std::os::fd::OwnedFd;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use nix::fcntl::{FcntlArg, FdFlag, fcntl};

    use super::backend::Poller;
    use crate::raw::connection::test_util::pair;

    #[test]
    fn poller_sets_cloexec_on_kqueue_fd() {
        let (ours, _peer) = pair();
        let fd = OwnedFd::from(ours);
        let (poller, _shutdown) = Poller::new(&fd).expect("create kqueue poller");

        let flags = fcntl(poller.kq_fd(), FcntlArg::F_GETFD).expect("F_GETFD on kqueue");
        assert!(
            FdFlag::from_bits_truncate(flags).contains(FdFlag::FD_CLOEXEC),
            "kqueue descriptor must have FD_CLOEXEC set"
        );
    }

    #[test]
    fn wait_shutdown_returns_promptly_on_signal() {
        let (ours, _peer) = pair();
        let fd = OwnedFd::from(ours);
        let (poller, shutdown) = Poller::new(&fd).expect("create kqueue poller");
        poller.disarm(&fd);

        let closed = AtomicBool::new(false);
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            shutdown.signal();
        });

        let started = Instant::now();
        assert!(
            poller.wait_shutdown(&closed, 5_000),
            "wait_shutdown must return true once EVFILT_USER triggers"
        );
        trigger.join().expect("trigger thread");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "wait_shutdown must wake promptly instead of waiting for timeout"
        );
    }
}
