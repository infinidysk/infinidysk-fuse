use std::ffi::OsString;
use std::fmt::{Debug, Formatter};
use std::future::Future;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::IoSlice;
use std::io::Result as IoResult;
use std::num::{NonZeroU16, NonZeroU32, NonZeroU64};
use std::ops::ControlFlow;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use std::os::unix::io::AsRawFd;
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::path::Path;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SendError;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;

#[cfg(all(not(feature = "tokio-runtime"), feature = "async-io-runtime"))]
use async_fs::read_dir;
#[cfg(all(not(feature = "tokio-runtime"), feature = "async-io-runtime"))]
use async_global_executor::{self as task, Task as JoinHandle};
use futures_util::future::{self, Either, FutureExt};
use futures_util::stream::StreamExt;
#[cfg(target_os = "linux")]
use nix::mount;
#[cfg(all(not(feature = "async-io-runtime"), feature = "tokio-runtime"))]
use tokio::task::JoinHandle;
#[cfg(all(not(feature = "async-io-runtime"), feature = "tokio-runtime"))]
use tokio::{fs::read_dir, task};
use tracing::{Instrument, Span, debug, debug_span, error, instrument, warn};
use zerocopy::{FromBytes, IntoBytes};

use crate::MountOptions;
#[cfg(all(target_os = "linux", feature = "unprivileged"))]
use crate::find_fusermount3;
#[cfg(target_os = "macos")]
use crate::find_macfuse_mount;
use crate::helper::*;
use crate::notify::Notify;
use crate::raw::abi::*;
use crate::raw::connection::BlockingReads;
#[cfg(any(feature = "async-io-runtime", feature = "tokio-runtime"))]
use crate::raw::connection::FuseConnection;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos"
))]
use crate::raw::connection::Slot;
#[cfg(all(target_os = "linux", feature = "unprivileged"))]
use crate::raw::connection::mount_with_helper;
#[cfg(target_os = "linux")]
use crate::raw::connection::reject_requests;
use crate::raw::filesystem::Filesystem;
#[cfg(target_os = "linux")]
use crate::raw::mount_ownership::snapshot_linux_pre_mount;
#[cfg(target_os = "freebsd")]
use crate::raw::mount_ownership::{FreeBsdProbeKqueue, snapshot_freebsd_fsids};
use crate::raw::mount_ownership::{
    MountTarget, OsMount, UnmountConnection, UnmountOutcome, canonicalize_mount_path,
};
#[cfg(target_os = "macos")]
use crate::raw::mount_ownership::{capture_macos_after_helper, snapshot_macos_fsids};
use crate::raw::reply::ReplyXAttr;
use crate::raw::request::Request;
use crate::{Errno, Inode, SetAttr};

/// What `FUSE_INIT` agreed for a mount, from [`MountHandle::connection_info`].
///
/// The flags and limits are the values in our reply. The kernel can apply other limits, and this
/// crate does not read those back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectionInfo {
    /// Major number of the agreed protocol version, which is the lower of the kernel's version and
    /// ours. The reply itself always carries our version.
    pub proto_major: u32,

    /// Minor number of the agreed protocol version.
    pub proto_minor: u32,

    /// The INIT flags in the reply, as in [`raw::flags`](crate::raw::flags).
    ///
    /// [`MountOptions::force_readdir_plus`] sends `FUSE_DO_READDIRPLUS` even if the kernel did not
    /// offer it.
    pub flags: u32,

    /// Largest write in bytes. Linux applies at least 4096.
    pub max_write: u32,

    /// Largest read-ahead in bytes, which repeats the value that the kernel offered. Later changes
    /// to `read_ahead_kb` do not show here.
    pub max_readahead: u32,

    /// Largest request in pages, or `None` if the kernel did not offer `FUSE_MAX_PAGES`.
    ///
    /// Linux lowers this to its own limit, which is 256 by default. Since Linux 6.13 the limit is
    /// `/proc/sys/fs/fuse/max_pages_limit`.
    pub max_pages: Option<u16>,

    /// Linux: the id of the FUSE connection, as in `/sys/fs/fuse/connections/<id>`. The device of
    /// the mount is `0:<id>`, as in `/sys/class/bdi/0:<id>`. Linux can give the id to another mount
    /// after this one is gone.
    ///
    /// `None` on other platforms, or if the crate could not identify its mount.
    pub connection_id: Option<u32>,
}

/// Handle to a mounted FUSE filesystem.
///
/// Awaiting the handle resolves after the session stops, `destroy` runs (if `init` succeeded),
/// and automatic unmount cleanup completes.
///
/// Call [`MountHandle::unmount`] to unmount explicitly while dispatch and notifications stay live.
/// If the OS refuses the unmount (for example with `EBUSY`), dispatch keeps serving and you can
/// retry [`MountHandle::unmount`] on the same handle. On success the mount has detached,
/// readers have exited, and the session has released its filesystem reference. The session
/// calls `destroy` only if `init` succeeded.
///
/// On Linux, `MountHandle::unmount_lazy` detaches the mount even while files on it are open.
///
/// On Linux, close the files that your program has open on the mount before the session ends.
/// Otherwise a child process that your program starts at that moment can hang in `exec`: the kernel
/// flushes the child's copies of those files, and the child's copy of the FUSE device keeps the
/// connection open.
///
/// Dropping the handle signals the session owner to stop dispatch and attempt a non-lazy
/// best-effort unmount without blocking the dropping thread. It never falls back to a lazy detach
/// (`MNT_DETACH` / `fusermount3 -z`). Keep the runtime alive for teardown. The owner stops
/// dispatch and releases the filesystem **before** starting a new drop-time unmount attempt.
/// The filesystem can therefore drop while the mount is still attached.
///
/// If a cancelled [`MountHandle::unmount`] already started an OS attempt, the owner gives it
/// up to two seconds after observing the drop before requesting dispatch shutdown. The attempt
/// can still run after this deadline. A successful attempt prevents a second unmount.
///
/// On Linux, persistent `EBUSY` on drop leaves the mount attached. Once the last `/dev/fuse`
/// descriptor closes, accesses fail with `ENOTCONN` until something else detaches the mount.
/// To avoid that, call `unmount_lazy` before you drop the handle.
///
/// On Linux, only the first normal unmount after a failed session tries again on `EBUSY`, for about
/// 250 ms. The processes that the failure woke can keep the mount busy for a moment.
///
/// Use [`MountHandle::unmount`] to observe cleanup completion or errors, or [`MountHandle::stop`] if
/// the session must end even when the unmount is refused.
#[must_use = "dropping a MountHandle starts unmounting the filesystem"]
#[derive(Debug)]
pub struct MountHandle {
    control: Arc<OwnerControl>,
    /// Weak handle to the device connection. Upgraded synchronously in `Drop` so an immediate
    /// runtime drop cannot close `/dev/fuse` before the ownership probe runs.
    connection: Weak<FuseConnection>,
    connection_info: Arc<OnceLock<ConnectionInfo>>,
}

impl MountHandle {
    /// What `FUSE_INIT` agreed, or `None` if the kernel has not taken our reply.
    ///
    /// This can still be `None` right after `mount` returns. The value is set before
    /// [`Filesystem::ready`] runs, and so before the filesystem answers its first request. If it
    /// is still `None` then, the kernel gave up the connection during INIT.
    ///
    /// The value stays after the session ended, so it does not show that the session still runs.
    #[must_use]
    pub fn connection_info(&self) -> Option<ConnectionInfo> {
        self.connection_info.get().copied()
    }

    /// Attempts to unmount the filesystem while dispatch and notifications stay live.
    ///
    /// If the OS refuses the unmount (for example with `EBUSY`) or mount ownership cannot be
    /// verified while the session is still running, this returns the error without stopping
    /// dispatch or calling `destroy`. You can keep serving and retry `unmount` on the same handle.
    ///
    /// Cancelling the returned future does not abandon or duplicate an OS unmount attempt that has
    /// already started. Calling `unmount` again joins the in-flight attempt, returns the committed
    /// result if it already detached, or starts a fresh attempt if a prior attempt was refused.
    /// If a cancelled `unmount_lazy` is still pending, this joins it, so open files do not refuse
    /// it.
    ///
    /// A session error is returned even when cleanup succeeds.
    pub async fn unmount(&mut self) -> IoResult<()> {
        self.request_unmount(false).await
    }

    /// Detaches the filesystem from its path even while files on it are open (`MNT_DETACH`, or
    /// `fusermount3 -u -z` for a mount made through it).
    ///
    /// Use this when [`unmount`](Self::unmount) keeps failing with `EBUSY` and you must stop. On
    /// success this mount is gone from the path, and the session has ended as after `unmount`:
    /// `destroy` has run if `init` succeeded, and the filesystem is released. Nobody serves the
    /// files that are still open. New requests on them fail, usually with `ENOTCONN`, and data that
    /// the kernel has not written back yet is lost.
    ///
    /// This verifies the mount ownership like `unmount`, and can be cancelled, joined and retried
    /// like it. A cancelled call can therefore still detach the mount later. If you drop the handle
    /// before the attempt starts, the unmount on drop is not lazy.
    ///
    /// If this process itself has files open on a mount made through `fusermount3`, starting the
    /// helper can flush them. As for `unmount`, the call then waits for your `flush` handler.
    ///
    /// # Errors
    ///
    /// If the session is still running, it keeps serving after these errors:
    ///
    /// - `EBUSY` if another mount is below this one, for example a bind mount in a subdirectory.
    ///   A lazy detach would take it along. Open files do not cause `EBUSY`.
    /// - An error without an OS code if the ownership cannot be verified, for example because
    ///   another mount covers this one. As for `unmount`, a session that has already failed needs
    ///   the unique mount IDs of Linux 6.8 or later for this check.
    /// - Any other error of the system call or of `fusermount3`.
    ///
    /// A session error is returned even when the mount was detached.
    ///
    /// # Other mounts
    ///
    /// Linux cannot check and detach in one step. A mount that another process adds on or below
    /// this one at the same moment is detached too. As with every unmount on Linux, the detach also
    /// reaches the places that receive mount events from here: other mount namespaces, for example
    /// with `rshared` or `rslave` volumes, and bind mounts of a shared parent directory. It can
    /// detach what is mounted at the same place there, and open files do not prevent that either.
    #[cfg(target_os = "linux")]
    pub async fn unmount_lazy(&mut self) -> IoResult<()> {
        self.request_unmount(true).await
    }

    /// Stops the session and waits until `destroy` has finished, also if the OS refuses the
    /// unmount.
    ///
    /// This does what dropping the handle does, and also waits for the end and returns the result.
    /// The session stops serving, callbacks that still run get the time of
    /// [`MountOptions::callback_grace`], `destroy` runs if `init` succeeded, and the filesystem is
    /// released. Then, if the mount is not gone already, the session tries a normal unmount. `Ok`
    /// means that the mount is gone.
    ///
    /// Call [`unmount`](Self::unmount) first, and use this when it keeps failing and you must stop.
    /// A refused `unmount` keeps serving, but this does not: requests on files that are still open
    /// fail, and data that the kernel has not written back yet is lost. This never detaches lazily.
    /// On Linux, call `unmount_lazy` before it if the mount must be gone.
    ///
    /// If you cancel this, for example with a timeout, the teardown goes on as after a drop.
    /// `destroy` and the unmount have no time limit of their own. If an attempt of `unmount` or
    /// `unmount_lazy` is already running, this waits for it too. That attempt can detach the mount
    /// before `destroy` has finished, and then no other attempt follows.
    ///
    /// # Errors
    ///
    /// The session has stopped after these errors too:
    ///
    /// - A session error that was not reported yet. It does not tell if the mount is gone.
    /// - The reason why the mount can still be attached, for example `EBUSY`, or that its ownership
    ///   cannot be verified any more.
    /// - A blocking read did not return after the mount was detached.
    ///
    /// Only if the runtime of the session shuts down first, `destroy` may not have finished. The
    /// error has no OS code then.
    pub async fn stop(self) -> IoResult<()> {
        let control = self.control.clone();
        drop(self);

        loop {
            {
                let mut state = control.lock_state();
                if state.owner_finished {
                    return take_detached_outcome(&mut state);
                }
                if state.owner_abandoned {
                    // `take_abandoned_outcome` could return the `EBUSY` of a cancelled `unmount`,
                    // which would look like a session that has stopped.
                    return Err(IoError::other(
                        "the runtime stopped before the fuse session ended",
                    ));
                }
            }
            control.wake_handle.notified().await;
        }
    }

    async fn request_unmount(&mut self, lazy: bool) -> IoResult<()> {
        let target_gen = {
            let mut state = self.control.lock_state();
            if state.detached {
                return take_detached_outcome(&mut state);
            }
            if state.owner_abandoned {
                return take_abandoned_outcome(&mut state);
            }
            let pending = state.requested_generation > state.completed_generation;
            if pending && (!lazy || state.lazy_generation == state.requested_generation) {
                // Join the pending or in-flight attempt instead of duplicating it. A lazy request
                // does not join a normal attempt, whose `EBUSY` is no answer to it.
                let generation = state.requested_generation;
                state.explicit_requested_generation =
                    state.explicit_requested_generation.max(generation);
                generation
            } else {
                state.unreported_explicit_error = None;
                state.unreported_cleanup_error = None;
                state.requested_generation += 1;
                let generation = state.requested_generation;
                state.explicit_requested_generation = generation;
                if lazy {
                    state.lazy_generation = generation;
                }
                generation
            }
        };
        self.control.wake_owner.notify();

        loop {
            {
                let mut state = self.control.lock_state();
                if state.detached {
                    return take_detached_outcome(&mut state);
                }
                if state.completed_generation >= target_gen {
                    if let Some(err) = state.unreported_session_error.take() {
                        if state
                            .unreported_explicit_error
                            .as_ref()
                            .is_some_and(|(generation, _)| *generation >= target_gen)
                        {
                            state.unreported_explicit_error = None;
                        }
                        if state
                            .unreported_cleanup_error
                            .as_ref()
                            .is_some_and(|(generation, _)| *generation >= target_gen)
                        {
                            state.unreported_cleanup_error = None;
                        }
                        return Err(err);
                    }
                    if let Some((generation, err)) = state.unreported_explicit_error.take() {
                        if generation >= target_gen {
                            return Err(err);
                        }
                        state.unreported_explicit_error = Some((generation, err));
                    }
                    if let Some((generation, err)) = state.unreported_cleanup_error.take() {
                        if generation >= target_gen {
                            return Err(err);
                        }
                        // Preserve an older error if one was somehow left behind.
                        state.unreported_cleanup_error = Some((generation, err));
                    }
                    // `!state.detached` here means neither our attempt nor any subsequent
                    // automatic attempt detached the mount; never report success.
                    return Err(IoError::other("unmount did not detach the filesystem"));
                }
                if state.owner_abandoned {
                    return take_abandoned_outcome(&mut state);
                }
            }
            self.control.wake_handle.notified().await;
        }
    }

    #[cfg(test)]
    pub(crate) async fn wait_completed_generation(&self, target: u64) {
        loop {
            if self.control.lock_state().completed_generation >= target {
                return;
            }
            self.control.wake_handle.notified().await;
        }
    }
}

impl Drop for MountHandle {
    fn drop(&mut self) {
        {
            let mut state = self.control.lock_state();
            state.dropped = true;
            // Upgrade synchronously before returning from `Drop` so an immediate `drop(runtime)`
            // cannot drop the last `Arc<FuseConnection>` before the ownership probe runs. On Linux,
            // the connection of a failed session belongs to the unmount attempt, which closes it.
            let failed_on_linux = cfg!(target_os = "linux") && state.session_failed;
            if state.drop_live_connection.is_none() && !failed_on_linux {
                state.drop_live_connection = self.connection.upgrade();
            }
            state.poll_waker = None;
        }
        self.control.wake_owner.notify();
    }
}

/// Tracks in-flight kernel notifications so committed shutdown rejects new submissions from
/// retained [`Notify`] clones and waits for active notification workers to finish before `destroy`.
#[derive(Debug, Default)]
struct NotificationGate {
    state: Mutex<NotificationGateState>,
    drained: async_notify::Notify,
    #[cfg(test)]
    drain_entered: async_notify::Notify,
}

#[derive(Debug, Default)]
struct NotificationGateState {
    closed: bool,
    in_flight: usize,
}

impl NotificationGate {
    fn lock_state(&self) -> MutexGuard<'_, NotificationGateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn enter(self: &Arc<Self>) -> Option<NotificationGuard> {
        let mut state = self.lock_state();
        if state.closed {
            return None;
        }
        state.in_flight += 1;
        Some(NotificationGuard(self.clone()))
    }

    fn close(&self) {
        self.lock_state().closed = true;
    }

    fn idle(&self) -> bool {
        self.lock_state().in_flight == 0
    }

    async fn drain(&self) {
        loop {
            if self.idle() {
                return;
            }
            self.drained.notified().await;
        }
    }

    async fn drain_within(&self, limit: Duration) -> IoResult<()> {
        if self.idle() {
            return Ok(());
        }
        #[cfg(test)]
        self.drain_entered.notify();
        let drained = pin!(self.drain());
        let expired = pin!(notification_drain_deadline(limit));
        match future::select(drained, expired).await {
            Either::Left(_) => Ok(()),
            Either::Right((deadline, _)) => {
                deadline?;
                if self.idle() {
                    return Ok(());
                }
                Err(IoError::other(
                    "an in-flight fuse notification did not finish before destroy",
                ))
            }
        }
    }
}

/// Completes after `limit` on a standalone thread, cancelling the sleep immediately if dropped
/// before `limit` expires so long deadlines do not accumulate sleeping threads.
async fn cancellable_thread_deadline(name: &'static str, limit: Duration) -> IoResult<()> {
    let expired = Arc::new(async_notify::Notify::new());
    let notify = expired.clone();
    let (cancel_tx, cancel_rx) = std::sync::mpsc::channel::<()>();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            if matches!(
                cancel_rx.recv_timeout(limit),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                notify.notify();
            }
        })?;
    expired.notified().await;
    drop(cancel_tx);
    Ok(())
}

/// Completes after `limit` on a standalone thread so notification drain cannot hang shutdown.
async fn notification_drain_deadline(limit: Duration) -> IoResult<()> {
    cancellable_thread_deadline("fuse-notify-drain", limit).await
}

#[derive(Debug)]
struct NotificationGuard(Arc<NotificationGate>);

impl Drop for NotificationGuard {
    fn drop(&mut self) {
        let notify = {
            let mut state = self.0.lock_state();
            state.in_flight -= 1;
            state.closed && state.in_flight == 0
        };
        if notify {
            self.0.drained.notify();
        }
    }
}

/// A sender for sending response to kernel, it will send response immediately when call send method, and end the session when send failed.
#[derive(Debug)]
pub(crate) struct ResponseSender {
    /// Set when a write failed in a way that ends the session.
    failed: AtomicBool,
    /// connection to write response
    connection: Arc<FuseConnection>,
    /// Rejects new notifications and drains in-flight notification workers before `destroy`.
    notifications: Arc<NotificationGate>,
    /// Runs notification writes, which may be polled outside the runtime.
    #[cfg(all(
        target_os = "linux",
        not(feature = "async-io-runtime"),
        feature = "tokio-runtime"
    ))]
    runtime: tokio::runtime::Handle,
}

impl ResponseSender {
    fn fail(&self) {
        self.failed.store(true, Ordering::SeqCst);
        self.connection.shut_down();
    }

    /// send response with only header, no data
    pub(crate) async fn send1(&self, header: &fuse_out_header) {
        self.send(header.unique, &[IoSlice::new(header.as_bytes())])
            .await;
    }

    /// send response with header and data
    pub(crate) async fn send2(&self, header: &fuse_out_header, data: &[u8]) {
        self.send(
            header.unique,
            &[IoSlice::new(header.as_bytes()), IoSlice::new(data)],
        )
        .await;
    }

    /// send response with header and two parts of data.
    pub(crate) async fn send3(&self, header: &fuse_out_header, d1: &[u8], d2: &[u8]) {
        self.send(
            header.unique,
            &[
                IoSlice::new(header.as_bytes()),
                IoSlice::new(d1),
                IoSlice::new(d2),
            ],
        )
        .await;
    }

    /// Send the reply to request `unique` from borrowed buffers in a single write.
    async fn send(&self, unique: u64, bufs: &[IoSlice<'_>]) {
        let Err(err) = self.connection.write_vectored(bufs).await else {
            return;
        };

        match err.raw_os_error() {
            Some(libc::ENOENT) => {
                debug!(%err, unique, "no pending request for this reply, it may have been interrupted");
            }

            #[cfg(target_os = "linux")]
            Some(libc::EINVAL) => self.recover_rejected_reply(unique, &err).await,

            _ => {
                error!(%err, unique, "reply write failed");
                self.fail();
            }
        }
    }

    /// Send the reply to a `FUSE_INTERRUPT`. FreeBSD 15 can reject it with `EINVAL` and stay
    /// connected: `fuse_interrupt_callback` accepts only `ENOSYS` and `EAGAIN`, and
    /// `fuse_device_write` only `EAGAIN` once the interrupted request is complete.
    #[cfg(target_os = "freebsd")]
    async fn send_interrupt_reply(&self, header: &fuse_out_header) {
        let bufs = [IoSlice::new(header.as_bytes())];
        let Err(err) = self.connection.write_vectored(&bufs).await else {
            return;
        };

        let unique = header.unique;
        if err.raw_os_error() == Some(libc::EINVAL) {
            debug!(%err, unique, "kernel rejected an interrupt reply, the session continues");
        } else {
            error!(%err, unique, "reply write failed");
            self.fail();
        }
    }

    /// Linux v6.12 fuse_dev_do_write can reject a reply with EINVAL before matching its request.
    /// One header-only EIO completes the request if it is still pending.
    #[cfg(target_os = "linux")]
    async fn recover_rejected_reply(&self, unique: u64, err: &IoError) {
        let header = fuse_out_header {
            len: FUSE_OUT_HEADER_SIZE as u32,
            error: -libc::EIO,
            unique,
        };

        match self
            .connection
            .write_vectored(&[IoSlice::new(header.as_bytes())])
            .await
        {
            Ok(_) => warn!(%err, unique, "kernel rejected a reply, the request got EIO instead"),

            Err(fallback) if fallback.raw_os_error() == Some(libc::ENOENT) => {
                warn!(%err, unique, "kernel rejected a reply after completing its request");
            }

            Err(fallback) => {
                error!(%err, %fallback, unique, "kernel rejected a reply and its EIO fallback");
                self.fail();
            }
        }
    }

    /// send error response
    #[inline]
    async fn send_err(&self, request: &Request, err: Errno) {
        let out_header = fuse_out_header {
            len: FUSE_OUT_HEADER_SIZE as u32,
            error: err.reply_code(),
            unique: request.unique,
        };
        self.send1(&out_header).await
    }

    /// Send a notification in a single write. An error the kernel scopes to this notification
    /// is returned without ending the session; any other error also signals teardown.
    pub(crate) async fn send_notification(self: Arc<Self>, bufs: &[IoSlice<'_>]) -> IoResult<()> {
        let Some(guard) = self.notifications.enter() else {
            return Err(IoError::from_raw_os_error(libc::ENODEV));
        };

        #[cfg(target_os = "linux")]
        let (result, sender) = {
            let sender = Arc::downgrade(&self);
            let write = self.write_notification(bufs, guard);
            // The caller can stop polling and keep this future. It must not keep the device open.
            drop(self);
            (write.await, sender.upgrade())
        };
        #[cfg(not(target_os = "linux"))]
        let (result, sender) = {
            let res = self.connection.write_vectored(bufs).await;
            drop(guard);
            (res, Some(self))
        };

        let err = match result {
            Ok(written) if written == bufs.iter().map(|buf| buf.len()).sum::<usize>() => {
                return Ok(());
            }
            Ok(_) => IoError::new(ErrorKind::WriteZero, "incomplete notification write"),
            Err(err) => err,
        };

        if err.raw_os_error() == Some(libc::ENOENT) {
            // Normal: the kernel already dropped the inode or the name. The caller gets the error.
            debug!(%err, "kernel does not cache the target of a notification");
        } else if notification_rejected_locally(&err) {
            warn!(%err, "kernel rejected a notification, the session continues");
        } else {
            error!(%err, "notification write failed");
            if let Some(sender) = sender {
                sender.fail();
            }
        }
        Err(err)
    }

    /// Linux v6.12 fuse_reverse_inval_entry waits for a parent inode lock that a pending lookup holds
    /// until its reply is written, so the write must not block an executor worker. This call
    /// queues the write, even when nobody polls the returned future.
    #[cfg(target_os = "linux")]
    fn write_notification(
        &self,
        bufs: &[IoSlice<'_>],
        guard: NotificationGuard,
    ) -> impl Future<Output = IoResult<usize>> + Send + use<> {
        let mut message = Vec::with_capacity(bufs.iter().map(|buf| buf.len()).sum());
        for buf in bufs {
            message.extend_from_slice(buf);
        }
        let connection = self.connection.clone();
        let write = move || {
            let _guard = guard;
            connection.write_vectored_blocking(&[IoSlice::new(&message)])
        };

        #[cfg(all(not(feature = "async-io-runtime"), feature = "tokio-runtime"))]
        {
            let write = self.runtime.spawn_blocking(write);
            async move {
                write.await.unwrap_or_else(|err| {
                    Err(IoError::other(format!(
                        "notification write task failed: {err}"
                    )))
                })
            }
        }

        #[cfg(all(not(feature = "tokio-runtime"), feature = "async-io-runtime"))]
        task::spawn_blocking(write)
    }
}

/// Whether a failed notification write left the connection usable.
fn notification_rejected_locally(err: &IoError) -> bool {
    // Linux v6.12 fuse_notify and fuse_reverse_inval_*: these fail only the notification.
    #[cfg(target_os = "linux")]
    const LOCAL: &[libc::c_int] = &[
        libc::ENOENT,
        libc::EINVAL,
        libc::ENAMETOOLONG,
        libc::ENOMEM,
        libc::ENOTDIR,
        libc::ENOTEMPTY,
        libc::EBUSY,
    ];
    // FreeBSD 15 fuse_device_write: unimplemented notification codes do not kill the session.
    #[cfg(target_os = "freebsd")]
    const LOCAL: &[libc::c_int] = &[libc::ENOENT, libc::ENOSYS];
    // ponytail: macFUSE notification errors are not verified; only ENOENT keeps the session, as before.
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    const LOCAL: &[libc::c_int] = &[libc::ENOENT];

    err.raw_os_error()
        .is_some_and(|errno| LOCAL.contains(&errno))
}

/// Sends a header-only reply to a kernel `FUSE_DESTROY` request without failing the session if
/// the kernel already ended its wait (for example after `daemon_timeout` or a forced unmount).
async fn reply_destroy(connection: &FuseConnection, unique: NonZeroU64, error: i32) {
    let unique = unique.get();
    let header = fuse_out_header {
        len: FUSE_OUT_HEADER_SIZE as u32,
        error,
        unique,
    };
    match connection
        .write_vectored(&[IoSlice::new(header.as_bytes())])
        .await
    {
        Ok(FUSE_OUT_HEADER_SIZE) => {
            debug!(unique, error, "replied to FUSE_DESTROY");
        }
        Ok(written) => {
            warn!(
                written,
                expected = FUSE_OUT_HEADER_SIZE,
                unique,
                "incomplete reply to FUSE_DESTROY"
            );
        }
        Err(err) => {
            debug!(%err, unique, "failed to reply to FUSE_DESTROY");
        }
    }
}

/// Default time shutdown waits for request handlers before cancelling them.
const CALLBACK_GRACE: Duration = Duration::from_secs(10);

/// How long committed shutdown waits after callback grace for in-flight notifications to finish.
const NOTIFICATION_DRAIN: Duration = Duration::from_secs(10);

/// Spawned handlers are kept until this many are tracked, then finished ones are dropped.
const REAP_AT: usize = 64;

/// The unique ID of a request that expects a reply, and whether it got one.
type ReplyState = Option<(u64, Arc<AtomicBool>)>;

fn unanswered(reply_state: &ReplyState) -> Option<u64> {
    reply_state
        .as_ref()
        .and_then(|(unique, done)| (!done.load(Ordering::SeqCst)).then_some(*unique))
}

/// The thread that answers requests once the session stopped serving them.
///
/// It is not a task, because it has to outlive a dropped runtime. It ends within one tick after the
/// session released it and nothing needs answers any more, or at once when the connection ends. It
/// never blocks in the kernel, so it cannot hold up process exit.
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct Rejecter {
    released: Arc<AtomicBool>,
    exited: Arc<async_notify::Notify>,
}

/// Whether a kernel call of the library can still wait for a request, without the session. The
/// notification write in flight, and an unmount helper that still has its copy, also keep the
/// device open, so the kernel does not end that request by itself.
#[cfg(target_os = "linux")]
fn needs_answers(connection: &FuseConnection, notifications: &NotificationGate) -> bool {
    !notifications.idle()
        || connection
            .blocking_reads()
            .unmounting
            .load(Ordering::SeqCst)
}

#[cfg(target_os = "linux")]
impl Rejecter {
    fn spawn(
        connection: Arc<FuseConnection>,
        notifications: Arc<NotificationGate>,
    ) -> Option<Self> {
        // The in-memory test connection has no descriptor.
        connection.as_fd_opt()?;

        let released = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(async_notify::Notify::new());
        let rejecter = Self {
            released: released.clone(),
            exited: exited.clone(),
        };
        let spawned = std::thread::Builder::new()
            .name("fuse-reject".into())
            .spawn(move || {
                if let Some(fd) = connection.as_fd_opt() {
                    reject_requests(fd, || {
                        released.load(Ordering::SeqCst)
                            && !needs_answers(&connection, &notifications)
                    });
                }
                // Whoever waits for the exit expects the device to be released.
                drop(connection);
                exited.notify();
            });
        match spawned {
            Ok(_) => Some(rejecter),
            Err(err) => {
                warn!(%err, "no thread to answer late requests, they wait until the device closes");
                None
            }
        }
    }

    /// Lets the thread end as soon as nothing needs answers.
    fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
    }
}

/// The request handlers a session spawned, so shutdown can settle them before `destroy`.
#[derive(Debug)]
struct RequestTasks {
    running: Vec<(JoinHandle<()>, ReplyState)>,
    /// Reap when `running` reaches this length; doubling keeps reaping amortized O(1) per spawn.
    reap_at: usize,
    shared: Arc<RequestTasksShared>,
    #[cfg(target_os = "linux")]
    notifications: Arc<NotificationGate>,
    #[cfg(target_os = "linux")]
    rejecter: Option<Rejecter>,
}

#[derive(Debug)]
struct RequestTasksShared {
    connection: Arc<FuseConnection>,
    /// A handler panic fails only its request, see [`MountOptions::keep_serving_on_handler_panic`].
    keep_serving: bool,
    /// A handler panicked, and that is a session error.
    panicked: AtomicBool,
}

impl RequestTasksShared {
    async fn reply_eintr(&self, unique: u64) {
        let _ = self
            .connection
            .write_vectored(&[IoSlice::new(eintr_reply(unique).as_bytes())])
            .await;
    }
}

/// Runs when the session ends, and also when a stopping runtime drops the session future.
#[cfg(target_os = "linux")]
impl Drop for RequestTasks {
    fn drop(&mut self) {
        self.notifications.close();
        // The kernel does not end these while anything else keeps the device open: a notification
        // in flight, the teardown, or an unmount helper that still has its copy.
        for unique in self
            .running
            .iter()
            .filter_map(|(_, state)| unanswered(state))
        {
            let _ = self
                .shared
                .connection
                .write_vectored_blocking(&[IoSlice::new(eintr_reply(unique).as_bytes())]);
        }
        if needs_answers(&self.shared.connection, &self.notifications) {
            self.start_rejecting();
        }
        if let Some(rejecter) = &self.rejecter {
            rejecter.release();
        }
    }
}

fn eintr_reply(unique: u64) -> fuse_out_header {
    fuse_out_header {
        len: FUSE_OUT_HEADER_SIZE as u32,
        error: -libc::EINTR,
        unique,
    }
}

impl RequestTasks {
    fn new(
        connection: Arc<FuseConnection>,
        notifications: Arc<NotificationGate>,
        keep_serving: bool,
    ) -> Self {
        #[cfg(not(target_os = "linux"))]
        let _ = notifications;
        Self {
            running: Vec::new(),
            reap_at: REAP_AT,
            shared: Arc::new(RequestTasksShared {
                connection,
                keep_serving,
                panicked: AtomicBool::new(false),
            }),
            #[cfg(target_os = "linux")]
            notifications,
            #[cfg(target_os = "linux")]
            rejecter: None,
        }
    }

    /// Answers further requests with an error from now on. The session must not read any more.
    #[cfg(target_os = "linux")]
    fn start_rejecting(&mut self) {
        if self.rejecter.is_none() {
            self.rejecter =
                Rejecter::spawn(self.shared.connection.clone(), self.notifications.clone());
        }
    }

    /// Releases the device, unless a notification or an unmount attempt is still in flight. The
    /// rejecting thread then goes on until that one returns.
    #[cfg(target_os = "linux")]
    async fn stop_rejecting(&mut self) {
        // Not in `self` any more. A released thread can end at any moment, so `drop` starts a new one
        // if an unmount attempt has begun by then. Two of them do not disturb each other.
        if let Some(rejecter) = self.rejecter.take() {
            rejecter.release();
            if !needs_answers(&self.shared.connection, &self.notifications) {
                rejecter.exited.notified().await;
            }
        }
    }

    /// Drops finished handlers. A runtime that stops can cancel a handler before it drops the
    /// session, so a finished handler without a reply stays.
    fn reap(&mut self) {
        self.running
            .retain(|(task, state)| !task.is_finished() || unanswered(state).is_some());
    }

    fn panicked(&self) -> bool {
        self.shared.panicked.load(Ordering::SeqCst)
    }

    /// A panic ends the session, unless `keep_serving` is set. If `reply_unique` is `Some`, sends a
    /// header-only `EIO` reply so the kernel releases any locks held by the abandoned request.
    fn spawn<F>(&mut self, reply_unique: Option<u64>, span: Span, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if self.running.len() >= self.reap_at {
            self.reap();
            self.reap_at = (self.running.len() * 2).max(REAP_AT);
        }

        let shared = self.shared.clone();
        let reply_state = reply_unique.map(|unique| (unique, Arc::new(AtomicBool::new(false))));
        let task_reply_state = reply_state.clone();
        let fut = async move {
            let outcome = AssertUnwindSafe(fut).catch_unwind().await;
            if outcome.is_ok() {
                if let Some((_, ref done)) = task_reply_state {
                    done.store(true, Ordering::SeqCst);
                }
            } else {
                if shared.keep_serving {
                    error!(unique = reply_unique, "request handler panicked");
                } else {
                    error!("request handler panicked, ending the session");
                    shared.panicked.store(true, Ordering::SeqCst);
                }
                if let Some((unique, ref done)) = task_reply_state {
                    let header = fuse_out_header {
                        len: FUSE_OUT_HEADER_SIZE as u32,
                        error: -libc::EIO,
                        unique,
                    };
                    let _ = shared
                        .connection
                        .write_vectored(&[IoSlice::new(header.as_bytes())])
                        .await;
                    done.store(true, Ordering::SeqCst);
                }
                if !shared.keep_serving {
                    shared.connection.shut_down();
                }
            }
        }
        .instrument(span);

        self.running.push((task::spawn(fut), reply_state));
    }

    /// Joins the handlers. Replies `EINTR` to a request whose handler was cancelled before it
    /// replied, so the kernel releases its locks. An entry stays in `running` until then, so
    /// dropping this future loses no request.
    async fn join_all(&mut self) {
        while let Some((task, state)) = self.running.last_mut() {
            // The handler catches its own panic, so the join has nothing to report. A joined entry
            // is still here when a caller dropped this future during the reply below.
            if !task.is_finished() {
                let _ = task.await;
            }
            if let Some(unique) = unanswered(state) {
                self.shared.reply_eintr(unique).await;
            }
            self.running.pop();
        }
    }

    /// Awaits cancellation, so a cancelled handler no longer runs when this returns.
    #[cfg(all(not(feature = "async-io-runtime"), feature = "tokio-runtime"))]
    async fn cancel_all(&mut self) {
        for (task, _) in &self.running {
            task.abort();
        }
        self.join_all().await;
    }

    /// Awaits cancellation, so a cancelled handler no longer runs when this returns.
    #[cfg(all(not(feature = "tokio-runtime"), feature = "async-io-runtime"))]
    async fn cancel_all(&mut self) {
        while let Some((task, state)) = self.running.pop() {
            let _ = task.cancel().await;
            if let Some(unique) = unanswered(&state) {
                self.shared.reply_eintr(unique).await;
            }
        }
    }

    /// Waits up to `grace` for the handlers, then cancels the rest. Returns whether a handler
    /// panic is a session error.
    async fn settle(&mut self, grace: Duration) -> bool {
        self.settle_with_deadline(grace, grace_expired(grace)).await
    }

    async fn settle_with_deadline(
        &mut self,
        grace: Duration,
        deadline: impl Future<Output = ()>,
    ) -> bool {
        self.reap();
        if self.running.is_empty() {
            return self.panicked();
        }

        if grace.is_zero() {
            warn!(
                remaining = self.running.len(),
                "request handlers cancelled immediately because callback grace is zero"
            );
            self.cancel_all().await;
            return self.panicked();
        }

        let drained = {
            let join_all = pin!(self.join_all());
            let expired = pin!(deadline);
            matches!(future::select(join_all, expired).await, Either::Left(_))
        };

        if !drained {
            warn!(
                remaining = self.running.len(),
                "request handlers outlived the shutdown grace period, cancelling them"
            );
            self.cancel_all().await;
        }

        self.panicked()
    }
}

/// Completes after `grace`, or immediately if the timer thread cannot start so shutdown still
/// cancels remaining callbacks instead of waiting without a deadline.
async fn grace_expired(grace: Duration) {
    grace_expired_from(cancellable_thread_deadline("fuse-shutdown-grace", grace)).await;
}

async fn grace_expired_from(deadline: impl Future<Output = IoResult<()>>) {
    if let Err(err) = deadline.await {
        warn!(
            %err,
            "no shutdown timer, cancelling remaining callbacks immediately"
        );
    }
}

#[derive(Debug)]
struct SessionExit {
    result: IoResult<()>,
    /// True when the kernel sent `FUSE_DESTROY`, proving irreversible kernel-initiated unmount
    /// (past `vflush`) on platforms like FreeBSD and macOS.
    kernel_destroyed: bool,
    /// The connection of a failed session on Linux without unique mount IDs (before 6.8). While it
    /// is open, the ownership check can trust the device and the reusable mount ID.
    connection: Option<Arc<FuseConnection>>,
}

#[cfg(all(not(feature = "tokio-runtime"), feature = "async-io-runtime"))]
fn session_result(result: SessionExit) -> SessionExit {
    result
}

#[cfg(all(not(feature = "async-io-runtime"), feature = "tokio-runtime"))]
fn session_result(result: Result<SessionExit, task::JoinError>) -> SessionExit {
    result.unwrap_or_else(|err| SessionExit {
        result: Err(IoError::other(format!("fuse session task failed: {err}"))),
        kernel_destroyed: false,
        connection: None,
    })
}

/// How long teardown waits, after the unmount, for blocking reads to return.
const READER_EXIT: Duration = Duration::from_secs(10);

/// How long `Drop` gives an already-running explicit unmount attempt to return before stopping
/// dispatch anyway. Keeps `/dev/fuse` live for fast `EBUSY` follow-up ownership probes while
/// bounding `destroy` and final filesystem drop behind a blocked unmount thread.
const IN_FLIGHT_DROP_GRACE: Duration = Duration::from_secs(2);

/// How long macOS teardown waits for the eager mount-identity capture task to finish.
#[cfg(target_os = "macos")]
const MACOS_CAPTURE_WAIT: Duration = Duration::from_secs(5);

/// Shared coordination state between [`MountHandle`] and its [`SessionOwner`].
#[derive(Debug, Default)]
struct OwnerControl {
    state: Mutex<ControlState>,
    wake_owner: async_notify::Notify,
    wake_handle: async_notify::Notify,
}

impl OwnerControl {
    fn lock_state(&self) -> MutexGuard<'_, ControlState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug, Default)]
struct ControlState {
    requested_generation: u64,
    /// Highest generation requested explicitly by [`MountHandle::unmount`].
    explicit_requested_generation: u64,
    /// Generation of the last `MountHandle::unmount_lazy` request. Only its attempt is lazy.
    lazy_generation: u64,
    completed_generation: u64,
    committed: bool,
    detached: bool,
    session_failed: bool,
    cleanup_failed: bool,
    unreported_session_error: Option<IoError>,
    /// Refusal from a live explicit `MountHandle::unmount()` kept separate from automatic cleanup
    /// status so a subsequent clean disconnect cannot overwrite it before the caller observes it.
    unreported_explicit_error: Option<(u64, IoError)>,
    unreported_cleanup_error: Option<(u64, IoError)>,
    polled_to_completion: bool,
    poll_waker: Option<Waker>,
    dropped: bool,
    drop_live_connection: Option<Arc<FuseConnection>>,
    owner_abandoned: bool,
    /// The owner has ended normally, so the session has stopped and no unmount follows.
    owner_finished: bool,
    in_flight_result: Option<(MountTarget, UnmountOutcome)>,
}

impl ControlState {
    /// Whether the session failed and no refused unmount was reported since then. `committed` is
    /// set with that report, so only the first attempt after the failure sees true.
    fn first_unmount_after_failure(&self) -> bool {
        self.session_failed && !self.committed
    }
}

/// The result once the mount is detached, or once the owner has finished.
fn take_detached_outcome(state: &mut ControlState) -> IoResult<()> {
    state.unreported_explicit_error = None;
    if let Some(err) = state.unreported_session_error.take() {
        state.unreported_cleanup_error = None;
        return Err(err);
    }
    if let Some((_, err)) = state.unreported_cleanup_error.take() {
        return Err(err);
    }
    Ok(())
}

fn take_abandoned_outcome(state: &mut ControlState) -> IoResult<()> {
    if let Some(err) = state.unreported_session_error.take() {
        state.unreported_explicit_error = None;
        state.unreported_cleanup_error = None;
        return Err(err);
    }
    if let Some((_, err)) = state.unreported_explicit_error.take() {
        return Err(err);
    }
    if let Some((_, err)) = state.unreported_cleanup_error.take() {
        return Err(err);
    }
    Err(IoError::other(
        "fuse session owner stopped before unmount completed",
    ))
}

/// The connection for an unmount attempt after the session ended. The device of a failed session
/// closes right after the ownership check on Linux: nobody serves it, and before the reply to
/// `FUSE_INIT` the kernel even holds other requests back until it closes. `retry_busy` has no effect
/// if the session did not fail.
fn connection_after_session(
    session_failed: bool,
    retry_busy: bool,
    connection: Option<Arc<FuseConnection>>,
    weak: &Weak<FuseConnection>,
) -> UnmountConnection {
    if cfg!(target_os = "linux") && session_failed {
        UnmountConnection::Live {
            probe: connection,
            weak: weak.clone(),
            retry_busy,
        }
    } else {
        UnmountConnection::Owned(connection)
    }
}

fn run_try_unmount_catching_panic(
    mount_target: MountTarget,
    conn: UnmountConnection,
    lazy: bool,
) -> (MountTarget, UnmountOutcome) {
    let unmount = AssertUnwindSafe(|| mount_target.try_unmount(conn, lazy));
    let outcome = std::panic::catch_unwind(unmount)
        .unwrap_or_else(|_| UnmountOutcome::Refused(IoError::other("fuse unmount panicked")));
    (mount_target, outcome)
}

fn finish_or_deliver_unmount(
    control: Arc<OwnerControl>,
    unmount_done: Arc<async_notify::Notify>,
    reads: Arc<BlockingReads>,
    connection: Weak<FuseConnection>,
    mount_target: MountTarget,
    outcome: UnmountOutcome,
    started_on_drop: bool,
) {
    let abandoned = {
        let mut state = control.lock_state();
        if state.owner_abandoned {
            let live_conn = if !started_on_drop && state.dropped {
                state
                    .drop_live_connection
                    .take()
                    .or_else(|| connection.upgrade())
            } else {
                None
            };
            Some((
                mount_target,
                outcome,
                started_on_drop,
                state.dropped,
                state.session_failed,
                live_conn,
            ))
        } else {
            state.in_flight_result = Some((mount_target, outcome));
            None
        }
    };

    if let Some((mount_target, outcome, started_on_drop, dropped, session_failed, live_conn)) =
        abandoned
    {
        // If an explicit attempt was refused while Drop is pending, run one fallback Drop attempt
        // (re-verifying ownership) instead of dropping the mount target with the mount attached.
        if !started_on_drop
            && dropped
            && !matches!(
                outcome,
                UnmountOutcome::Unmounted | UnmountOutcome::ConfirmedExternalUnmount
            )
        {
            reads.unmounting.store(true, Ordering::SeqCst);
            #[cfg(target_os = "macos")]
            block_on(mount_target.wait_for_capture(MACOS_CAPTURE_WAIT));
            let (mount_target, drop_outcome) = run_try_unmount_catching_panic(
                mount_target,
                connection_after_session(session_failed, false, live_conn, &connection),
                false,
            );
            finish_abandoned_outcome(mount_target, drop_outcome, &reads, true, session_failed);
            return;
        }
        drop(live_conn);
        finish_abandoned_outcome(
            mount_target,
            outcome,
            &reads,
            started_on_drop || dropped,
            session_failed,
        );
    } else {
        unmount_done.notify();
    }
}

fn finish_abandoned_outcome(
    mount_target: MountTarget,
    outcome: UnmountOutcome,
    reads: &BlockingReads,
    on_drop: bool,
    session_failed: bool,
) {
    reads.unmounting.store(false, Ordering::SeqCst);
    let ok = match outcome {
        UnmountOutcome::Unmounted | UnmountOutcome::ConfirmedExternalUnmount => {
            match block_on(reads_exited(reads)) {
                Ok(()) => !session_failed,
                Err(err) => {
                    warn!(%err, "waiting for blocking reads during fallback teardown failed");
                    false
                }
            }
        }
        UnmountOutcome::UnknownOwnership {
            err,
            unverifiable_dead_conn,
        } if on_drop && unverifiable_dead_conn => {
            if session_failed {
                warn!(
                    %err,
                    "session failed; leaving mount attached on drop because ownership cannot be verified after device disconnect"
                );
                false
            } else {
                debug!(
                    %err,
                    "skipping unmount on drop after device disconnect without non-recyclable mount ID"
                );
                true
            }
        }
        UnmountOutcome::Refused(err) | UnmountOutcome::UnknownOwnership { err, .. } => {
            if on_drop {
                warn!(%err, "unmount on drop failed");
            } else {
                warn!(%err, "fallback unmount after runtime shutdown failed");
            }
            false
        }
    };
    if let Some(path) = mount_target.path() {
        debug!(
            path = %path.display(),
            on_drop,
            ok,
            "mount teardown finished"
        );
    }
}

struct UnmountAttemptPayload {
    mount_target: MountTarget,
    conn: UnmountConnection,
    connection: Weak<FuseConnection>,
    control: Arc<OwnerControl>,
    unmount_done: Arc<async_notify::Notify>,
    reads: Arc<BlockingReads>,
    on_drop: bool,
    lazy: bool,
}

/// Runs one OS unmount attempt on a dedicated OS thread so blocking unmount syscalls never hold
/// runtime workers or blocking-pool threads. Returns `(mount_target, conn, err)` if no thread
/// starts.
fn spawn_unmount_attempt(
    payload: UnmountAttemptPayload,
) -> Result<(), (MountTarget, UnmountConnection, IoError)> {
    let (handoff, received) = std::sync::mpsc::sync_channel::<UnmountAttemptPayload>(1);
    let spawned = std::thread::Builder::new()
        .name("fuse-unmount".into())
        .spawn(move || {
            let Ok(payload) = received.recv() else {
                return;
            };
            let (mount_target, outcome) =
                run_try_unmount_catching_panic(payload.mount_target, payload.conn, payload.lazy);
            payload.reads.unmounting.store(false, Ordering::SeqCst);
            finish_or_deliver_unmount(
                payload.control,
                payload.unmount_done,
                payload.reads,
                payload.connection,
                mount_target,
                outcome,
                payload.on_drop,
            );
        });
    if let Err(err) = spawned {
        warn!(%err, "failed to spawn unmount thread");
        return Err((payload.mount_target, payload.conn, err));
    }
    handoff.send(payload).map_err(|SendError(payload)| {
        (
            payload.mount_target,
            payload.conn,
            IoError::other("unmount thread exited before starting"),
        )
    })
}

struct FallbackTeardown {
    mount_target: MountTarget,
    conn: UnmountConnection,
    reads: Arc<BlockingReads>,
    on_drop: bool,
    session_failed: bool,
}

fn spawn_drop_teardown(payload: FallbackTeardown) {
    let (handoff, received) = std::sync::mpsc::sync_channel::<FallbackTeardown>(1);
    let spawned = std::thread::Builder::new()
        .name("fuse-teardown".into())
        .spawn(move || {
            let Ok(payload) = received.recv() else {
                return;
            };
            payload.reads.unmounting.store(true, Ordering::SeqCst);
            let FallbackTeardown {
                mount_target,
                conn,
                reads,
                on_drop,
                session_failed,
            } = payload;
            #[cfg(target_os = "macos")]
            block_on(mount_target.wait_for_capture(MACOS_CAPTURE_WAIT));
            let (mount_target, outcome) = run_try_unmount_catching_panic(mount_target, conn, false);
            finish_abandoned_outcome(mount_target, outcome, &reads, on_drop, session_failed);
        });
    match spawned {
        Ok(_) => {
            if let Err(SendError(_)) = handoff.send(payload) {
                warn!("fallback teardown thread exited before receiving mount target");
            }
        }
        Err(err) => {
            warn!(%err, "failed to spawn fallback teardown thread on runtime shutdown");
        }
    }
}

fn spawn_abandoned_outcome_finish(
    mount_target: MountTarget,
    outcome: UnmountOutcome,
    reads: Arc<BlockingReads>,
    on_drop: bool,
    session_failed: bool,
) {
    if !matches!(
        outcome,
        UnmountOutcome::Unmounted | UnmountOutcome::ConfirmedExternalUnmount
    ) || reads.idle()
    {
        finish_abandoned_outcome(mount_target, outcome, &reads, on_drop, session_failed);
        return;
    }

    let (handoff, received) = std::sync::mpsc::sync_channel::<(MountTarget, UnmountOutcome)>(1);
    let spawned = std::thread::Builder::new()
        .name("fuse-teardown".into())
        .spawn(move || {
            let Ok((mount_target, outcome)) = received.recv() else {
                return;
            };
            finish_abandoned_outcome(mount_target, outcome, &reads, on_drop, session_failed);
        });
    match spawned {
        Ok(_) => {
            let _ = handoff.send((mount_target, outcome));
        }
        Err(err) => {
            warn!(%err, "failed to spawn reader-wait teardown thread on runtime shutdown");
        }
    }
}

/// Unwind-safe rollback guard for a new Linux mount. On error, panic or cancel before `disarm`,
/// verifies ownership in the calling thread's mount namespace, closes `/dev/fuse`, and detaches
/// only if the newly created mount is still ours.
#[cfg(target_os = "linux")]
struct MountRollback {
    state: Option<(OsMount, Arc<std::os::fd::OwnedFd>)>,
}

#[cfg(target_os = "linux")]
impl MountRollback {
    fn new(os_mount: OsMount, fuse_fd: Arc<std::os::fd::OwnedFd>) -> Self {
        Self {
            state: Some((os_mount, fuse_fd)),
        }
    }

    fn disarm(mut self) -> OsMount {
        self.state
            .take()
            .expect("rollback guard is constructed with Some and disarm consumes self")
            .0
    }
}

#[cfg(target_os = "linux")]
impl Drop for MountRollback {
    fn drop(&mut self) {
        if let Some((os_mount, fuse_fd)) = self.state.take() {
            os_mount.rollback_failed_mount(fuse_fd);
        }
    }
}

/// Runs `mount` on its own thread and returns its result. If this future is dropped first, that
/// thread drops the result, even if the runtime is gone.
#[cfg(all(target_os = "linux", feature = "unprivileged"))]
async fn on_mount_thread<T: Send + 'static>(
    mount: impl FnOnce() -> IoResult<T> + Send + 'static,
) -> IoResult<T> {
    let slot = Arc::new(Slot::default());
    let filled = slot.clone();
    // Never sends. The receiver wakes up when this future is done or dropped.
    let (_waiting, ended) = std::sync::mpsc::channel::<()>();

    std::thread::Builder::new()
        .name("fuse-mount".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(AssertUnwindSafe(mount))
                .unwrap_or_else(|_| Err(IoError::other("the mount thread panicked")));
            filled.put(result);
            let _ = ended.recv();
            drop(filled.try_take());
        })?;

    slot.take().await
}

/// Drives `fut` on the calling thread, without a runtime.
pub(crate) fn block_on<F: Future>(fut: F) -> F::Output {
    struct Unpark(std::thread::Thread);

    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut fut = pin!(fut);
    loop {
        if let Poll::Ready(output) = fut.as_mut().poll(&mut cx) {
            return output;
        }
        std::thread::park();
    }
}

/// Completes after `limit`, or fails at once when the timer thread cannot start.
async fn reader_deadline(limit: Duration) -> IoResult<()> {
    let expired = Arc::new(async_notify::Notify::new());
    let notify = expired.clone();
    std::thread::Builder::new()
        .name("fuse-reader-deadline".into())
        .spawn(move || {
            std::thread::sleep(limit);
            notify.notify();
        })?;
    expired.notified().await;
    Ok(())
}

/// Waits up to [`READER_EXIT`] until no blocking read runs.
async fn reads_exited(reads: &BlockingReads) -> IoResult<()> {
    reads_exited_within(reads, READER_EXIT).await
}

/// Waits up to `limit` until no blocking read runs.
async fn reads_exited_within(reads: &BlockingReads, limit: Duration) -> IoResult<()> {
    if reads.idle() {
        return Ok(());
    }

    let exited = pin!(reads.exited());
    let expired = pin!(reader_deadline(limit));
    match future::select(exited, expired).await {
        Either::Left(_) => Ok(()),
        Either::Right((deadline, _)) => {
            deadline?;
            Err(IoError::other(
                "a blocking fuse read did not return after unmount",
            ))
        }
    }
}

/// Completes after `grace`, or immediately if the timer thread cannot start so a dropped handle
/// does not wait forever behind a stuck unmount attempt.
async fn in_flight_drop_deadline(grace: Duration) {
    if grace.is_zero() {
        return;
    }
    if let Err(err) = cancellable_thread_deadline("fuse-drop-grace", grace).await {
        warn!(%err, "no drop grace timer, stopping dispatch immediately");
    }
}

enum InFlightDropWait {
    DispatchExited(SessionExit),
    UnmountDone,
    GraceExpired,
}

/// Owns session lifecycle and serializes OS unmount attempts while dispatch stays live.
#[derive(Debug)]
struct SessionOwner {
    control: Arc<OwnerControl>,
    dispatch: Option<JoinHandle<SessionExit>>,
    connection: Weak<FuseConnection>,
    destroy_notify: Arc<async_notify::Notify>,
    reads: Arc<BlockingReads>,
    reader_exit_timeout: Duration,
    in_flight_drop_grace: Duration,
    mount_target: Option<MountTarget>,
    unmount_done: Arc<async_notify::Notify>,
    in_flight_gen: Option<u64>,
    in_flight_on_drop: bool,
    in_flight_automatic: bool,
    os_detached: bool,
    kernel_destroyed: bool,
    session_outcome: Option<IoResult<()>>,
    /// See [`SessionExit::connection`]. Nobody serves it, so only the unmount attempt that starts
    /// next may hold it.
    failed_connection: Option<Arc<FuseConnection>>,
    armed: bool,
}

impl SessionOwner {
    async fn run(mut self) {
        loop {
            self.poll_dispatch_if_ready().await;

            if let Some((mount_target, outcome)) = self.take_in_flight_result() {
                self.mount_target = Some(mount_target);
                let generation = self.in_flight_gen.take().unwrap_or(0);
                let on_drop = self.in_flight_on_drop;
                let automatic = self.in_flight_automatic;
                self.in_flight_on_drop = false;
                self.in_flight_automatic = false;

                if self
                    .handle_unmount_outcome(generation, on_drop, automatic, outcome)
                    .await
                {
                    self.armed = false;
                    return;
                }
                continue;
            }

            if self.os_detached {
                // The OS mount already detached, but a blocking read outlived `reader_exit_timeout`.
                // Never repeat the OS unmount syscall on retry; only re-wait for blocking reads.
                let retry = {
                    let mut state = self.control.lock_state();
                    if state.dropped {
                        let generation = if state.requested_generation > state.completed_generation
                        {
                            state.requested_generation
                        } else {
                            state.requested_generation += 1;
                            state.requested_generation
                        };
                        Some((generation, true))
                    } else if state.requested_generation > state.completed_generation {
                        Some((state.requested_generation, false))
                    } else {
                        None
                    }
                };
                if let Some((generation, on_drop)) = retry {
                    if self.finish_detached(generation, on_drop).await {
                        self.armed = false;
                        return;
                    }
                    continue;
                }
            } else if self.in_flight_gen.is_none() {
                let start = {
                    let mut state = self.control.lock_state();
                    if state.dropped {
                        let generation = if state.requested_generation > state.completed_generation
                        {
                            state.requested_generation
                        } else {
                            state.requested_generation += 1;
                            state.requested_generation
                        };
                        let drop_conn = state.drop_live_connection.take();
                        Some((generation, true, false, drop_conn))
                    } else if state.requested_generation > state.completed_generation {
                        Some((state.requested_generation, false, false, None))
                    } else if self.dispatch.is_none() && !state.committed {
                        state.requested_generation += 1;
                        Some((state.requested_generation, false, true, None))
                    } else {
                        None
                    }
                };

                if let Some((generation, on_drop, automatic, drop_conn)) = start {
                    if let Some((mount_target, outcome)) = self
                        .start_unmount_attempt(generation, on_drop, automatic, drop_conn)
                        .await
                    {
                        self.mount_target = Some(mount_target);
                        self.in_flight_gen = None;
                        self.in_flight_on_drop = false;
                        self.in_flight_automatic = false;
                        if self
                            .handle_unmount_outcome(generation, on_drop, automatic, outcome)
                            .await
                        {
                            self.armed = false;
                            return;
                        }
                    }
                    continue;
                }
            } else {
                // An unmount attempt is already in flight. Release any drop-captured strong
                // handle so it cannot delay `/dev/fuse` close while dispatch finishes; the worker
                // already carries its own `Live::probe` handle across the ownership probe.
                let dropped = {
                    let mut state = self.control.lock_state();
                    if state.dropped {
                        let _ = state.drop_live_connection.take();
                    }
                    state.dropped
                };
                if dropped && self.dispatch.is_some() {
                    self.wait_in_flight_on_drop().await;
                    continue;
                }
            }

            self.wait_for_event().await;
        }
    }

    /// Gives an in-flight explicit unmount attempt a short grace window after `MountHandle::drop`
    /// so fast refusals (`EBUSY`) keep `/dev/fuse` open for the follow-up drop ownership probe,
    /// while a blocked unmount thread cannot delay `destroy` or final filesystem drop forever.
    async fn wait_in_flight_on_drop(&mut self) {
        if self.control.lock_state().in_flight_result.is_some() {
            return;
        }
        let outcome = {
            let Some(dispatch) = self.dispatch.as_mut() else {
                return;
            };
            let control = &self.control;
            let unmount_done = &self.unmount_done;
            let done = pin!(async {
                while control.lock_state().in_flight_result.is_none() {
                    unmount_done.notified().await;
                }
            });
            let deadline = pin!(in_flight_drop_deadline(self.in_flight_drop_grace));
            let wait = pin!(future::select(done, deadline));
            match future::select(dispatch, wait).await {
                Either::Left((res, _)) => InFlightDropWait::DispatchExited(session_result(res)),
                Either::Right((Either::Left(_), _)) => InFlightDropWait::UnmountDone,
                Either::Right((Either::Right(_), _)) => InFlightDropWait::GraceExpired,
            }
        };

        match outcome {
            InFlightDropWait::DispatchExited(res) => {
                self.dispatch = None;
                self.record_dispatch_result(res);
            }
            InFlightDropWait::UnmountDone => {}
            InFlightDropWait::GraceExpired => {
                if self.control.lock_state().in_flight_result.is_some() {
                    return;
                }
                warn!("in-flight unmount did not finish after handle drop; stopping dispatch");
                self.stop_dispatch().await;
            }
        }
    }

    fn take_in_flight_result(&self) -> Option<(MountTarget, UnmountOutcome)> {
        self.control.lock_state().in_flight_result.take()
    }

    fn record_dispatch_result(&mut self, exit: SessionExit) {
        if exit.result.is_err() {
            self.control.lock_state().session_failed = true;
        }
        if exit.kernel_destroyed {
            self.kernel_destroyed = true;
        }
        // An attempt in flight has the mount target and its own handle. It could wait for a request
        // that only closing the device ends.
        self.failed_connection = exit.connection.filter(|_| self.mount_target.is_some());
        self.session_outcome = Some(exit.result);
    }

    /// Polls `dispatch` once with the owner's real task waker so an already-finished session is
    /// observed immediately before deciding whether a refusal happened on a live session.
    async fn poll_dispatch_if_ready(&mut self) {
        let finished = future::poll_fn(|cx| {
            let Some(dispatch) = self.dispatch.as_mut() else {
                return Poll::Ready(None);
            };
            match Pin::new(dispatch).poll(cx) {
                Poll::Ready(res) => Poll::Ready(Some(session_result(res))),
                Poll::Pending => Poll::Ready(None),
            }
        })
        .await;

        if let Some(res) = finished {
            self.dispatch = None;
            self.record_dispatch_result(res);
        }
    }

    async fn wait_for_event(&mut self) {
        let finished = {
            let wake = pin!(self.control.wake_owner.notified());
            match (self.dispatch.as_mut(), self.in_flight_gen.is_some()) {
                (Some(dispatch), true) => {
                    let done = pin!(self.unmount_done.notified());
                    let control_wake = pin!(future::select(wake, done));
                    match future::select(dispatch, control_wake).await {
                        Either::Left((res, _)) => Some(session_result(res)),
                        Either::Right(_) => None,
                    }
                }
                (Some(dispatch), false) => match future::select(dispatch, wake).await {
                    Either::Left((res, _)) => Some(session_result(res)),
                    Either::Right(_) => None,
                },
                (None, true) => {
                    let done = pin!(self.unmount_done.notified());
                    let _ = future::select(wake, done).await;
                    None
                }
                (None, false) => {
                    wake.await;
                    None
                }
            }
        };

        if let Some(res) = finished {
            self.dispatch = None;
            self.record_dispatch_result(res);
        }
    }

    async fn start_unmount_attempt(
        &mut self,
        generation: u64,
        on_drop: bool,
        automatic: bool,
        drop_conn: Option<Arc<FuseConnection>>,
    ) -> Option<(MountTarget, UnmountOutcome)> {
        #[cfg(target_os = "macos")]
        if let Some(target) = self.mount_target.as_ref() {
            target.wait_for_capture(MACOS_CAPTURE_WAIT).await;
        }

        let failed_conn = self.failed_connection.take();
        let conn = if on_drop {
            // Retain the connection across `stop_dispatch()` so the ownership probe still sees
            // the live device, while `destroy` runs before the OS unmount (releasing any mount
            // references held by the filesystem).
            let live_conn = failed_conn
                .or(drop_conn)
                .or_else(|| self.connection.upgrade());
            self.stop_dispatch().await;
            let (session_failed, retry_busy) = {
                let state = self.control.lock_state();
                (state.session_failed, state.first_unmount_after_failure())
            };
            connection_after_session(session_failed, retry_busy, live_conn, &self.connection)
        } else {
            UnmountConnection::Live {
                probe: failed_conn.or_else(|| self.connection.upgrade()),
                weak: self.connection.clone(),
                retry_busy: self.control.lock_state().first_unmount_after_failure(),
            }
        };
        let mount_target = self.mount_target.take()?;
        // A drop can take over the generation of a lazy request that has not started. It stays
        // a normal unmount.
        let lazy = !on_drop && self.control.lock_state().lazy_generation == generation;
        self.in_flight_gen = Some(generation);
        self.in_flight_on_drop = on_drop;
        self.in_flight_automatic = automatic;
        self.reads.unmounting.store(true, Ordering::SeqCst);

        match spawn_unmount_attempt(UnmountAttemptPayload {
            mount_target,
            conn,
            connection: self.connection.clone(),
            control: self.control.clone(),
            unmount_done: self.unmount_done.clone(),
            reads: self.reads.clone(),
            on_drop,
            lazy,
        }) {
            Ok(()) => None,
            Err((mount_target, conn, spawn_err)) => {
                self.reads.unmounting.store(false, Ordering::SeqCst);
                // Never run a live unmount syscall inline on the executor thread: on a
                // current-thread runtime, FreeBSD and macOS `unmount(2)` can wait for
                // `FUSE_DESTROY`, which dispatch cannot process while the thread is blocked.
                if !on_drop {
                    self.poll_dispatch_if_ready().await;
                    if self.dispatch.is_some() {
                        drop(conn);
                        return Some((mount_target, UnmountOutcome::Refused(spawn_err)));
                    }
                } else {
                    self.stop_dispatch().await;
                }
                // ponytail: with no thread to spare after dispatch stopped, run unmount inline.
                Some(run_try_unmount_catching_panic(mount_target, conn, lazy))
            }
        }
    }

    async fn stop_dispatch(&mut self) {
        self.reads.close();
        self.destroy_notify.notify();
        if let Some(dispatch) = self.dispatch.take() {
            let exit = session_result(dispatch.await);
            // The callers that still need the connection hold their own handle.
            self.record_dispatch_result(SessionExit {
                connection: None,
                ..exit
            });
        }
    }

    /// Completes committed shutdown once the OS mount is detached (or confirmed externally torn
    /// down via `FUSE_DESTROY`). Marks `state.detached = true` only after blocking reads exit;
    /// if the reader deadline expires on an explicit/automatic pass, keeps the owner alive with
    /// `os_detached = true` so retries re-check reads without repeating the OS unmount syscall.
    async fn finish_detached(&mut self, generation: u64, started_on_drop: bool) -> bool {
        self.os_detached = true;
        self.stop_dispatch().await;
        let reads_res = reads_exited_within(&self.reads, self.reader_exit_timeout).await;
        let session_err = self.session_outcome.take().and_then(Result::err);

        let (waker, on_drop, ok, done) = {
            let mut state = self.control.lock_state();
            let on_drop = started_on_drop || state.dropped;
            state.committed = true;
            state.completed_generation = state.completed_generation.max(generation);
            let _ = state.drop_live_connection.take();

            let session_err = session_err.or_else(|| {
                if on_drop {
                    state.unreported_session_error.take()
                } else {
                    None
                }
            });
            if let Some(err) = session_err {
                state.session_failed = true;
                if on_drop {
                    warn!(%err, "unmount on drop failed");
                }
                state.unreported_session_error = Some(err);
            }

            let reads_ok = match reads_res {
                Ok(()) => {
                    state.detached = true;
                    state.unreported_explicit_error = None;
                    state.unreported_cleanup_error = None;
                    state.cleanup_failed = false;
                    true
                }
                Err(reads_err) => {
                    if on_drop {
                        warn!(%reads_err, "unmount on drop failed");
                        state.unreported_cleanup_error = Some((generation, reads_err));
                    } else if state.unreported_session_error.is_some() {
                        error!(
                            %reads_err,
                            "waiting for blocking reads after a session error failed"
                        );
                    } else {
                        state.unreported_cleanup_error = Some((generation, reads_err));
                        state.cleanup_failed = true;
                    }
                    false
                }
            };

            let ok = !state.session_failed && reads_ok;
            let done = reads_ok || on_drop;
            state.owner_finished = done;
            (state.poll_waker.take(), on_drop, ok, done)
        };

        if let Some(waker) = waker {
            waker.wake();
        }
        self.control.wake_handle.notify();
        if done && let Some(path) = self.mount_target.as_ref().and_then(MountTarget::path) {
            debug!(
                path = %path.display(),
                on_drop,
                ok,
                "mount teardown finished"
            );
        }
        done
    }

    /// Processes one OS unmount outcome. Returns `true` when the owner has finished and should exit.
    async fn handle_unmount_outcome(
        &mut self,
        generation: u64,
        started_on_drop: bool,
        automatic: bool,
        outcome: UnmountOutcome,
    ) -> bool {
        match outcome {
            UnmountOutcome::Unmounted | UnmountOutcome::ConfirmedExternalUnmount => {
                let on_drop = started_on_drop || self.control.lock_state().dropped;
                self.finish_detached(generation, on_drop).await
            }
            UnmountOutcome::Refused(err) => {
                self.handle_refusal(generation, started_on_drop, automatic, err, false, false)
                    .await
            }
            UnmountOutcome::UnknownOwnership {
                err,
                unverifiable_dead_conn,
            } => {
                self.handle_refusal(
                    generation,
                    started_on_drop,
                    automatic,
                    err,
                    true,
                    unverifiable_dead_conn,
                )
                .await
            }
        }
    }

    async fn handle_refusal(
        &mut self,
        generation: u64,
        on_drop: bool,
        automatic: bool,
        err: IoError,
        unknown_ownership: bool,
        unverifiable_dead_conn: bool,
    ) -> bool {
        if on_drop {
            self.stop_dispatch().await;
            let (session_err, session_failed) = {
                let mut state = self.control.lock_state();
                let session_err = self
                    .session_outcome
                    .take()
                    .and_then(Result::err)
                    .or_else(|| state.unreported_session_error.take());
                let session_failed = session_err.is_some() || state.session_failed;
                (session_err, session_failed)
            };

            if unknown_ownership && !session_failed && self.kernel_destroyed {
                debug!(
                    %err,
                    "confirmed external unmount via FUSE_DESTROY on drop"
                );
                return self.finish_detached(generation, true).await;
            }

            let ok = if unverifiable_dead_conn {
                if session_failed {
                    warn!(
                        %err,
                        "session failed; leaving mount attached on drop because ownership cannot be verified after device disconnect"
                    );
                    false
                } else {
                    debug!(
                        %err,
                        "skipping unmount on drop after device disconnect without non-recyclable mount ID"
                    );
                    true
                }
            } else {
                if let Some(ref session_err) = session_err {
                    error!(%err, "unmount after a session error failed");
                    warn!(err = %session_err, "unmount on drop failed");
                } else {
                    warn!(%err, "unmount on drop failed");
                }
                false
            };

            let waker = {
                let mut state = self.control.lock_state();
                state.committed = true;
                state.completed_generation = state.completed_generation.max(generation);
                let _ = state.drop_live_connection.take();
                // For `MountHandle::stop`. It gets the refusal even if `ok`, because a mount that
                // cannot be verified can still be attached.
                state.unreported_session_error = session_err;
                state.unreported_cleanup_error = Some((generation, err));
                state.owner_finished = true;
                state.poll_waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
            self.control.wake_handle.notify();
            if let Some(path) = self.mount_target.as_ref().and_then(MountTarget::path) {
                debug!(
                    path = %path.display(),
                    on_drop = true,
                    ok,
                    "mount teardown finished"
                );
            }
            return true;
        }

        self.poll_dispatch_if_ready().await;
        if self.dispatch.is_some() && self.connection.upgrade().is_none() {
            // `Session::inner_mount` has already dropped the last `Arc<FuseConnection>` and is
            // completing its `JoinHandle`; await its result so a refusal right as the session
            // fails still reports the session error instead of treating a dead session as live.
            // Linux without unique mount IDs does not get here: the failed session returns its
            // connection. The refusal counts as live, and the owner sees the failure next.
            if let Some(dispatch) = self.dispatch.take() {
                let res = session_result(dispatch.await);
                self.record_dispatch_result(res);
            }
        }

        if self.dispatch.is_some() {
            // Session is still live: report the refusal without stopping dispatch or calling destroy.
            {
                let mut state = self.control.lock_state();
                state.completed_generation = state.completed_generation.max(generation);
                state.unreported_explicit_error = Some((generation, err));
            }
            self.control.wake_handle.notify();
            return false;
        }

        // The session failed during this attempt, and no other attempt follows by itself.
        self.failed_connection = None;

        // Dispatch already exited. Distinguish three cases when ownership could not be verified:
        // 1. Kernel sent `FUSE_DESTROY` and the session ended cleanly (FreeBSD/macOS external
        //    unmount past `vflush`, including FreeBSD mounts whose FSID was redacted):
        //    confirm teardown without issuing another unmount.
        // 2. Clean external disconnect without `FUSE_DESTROY` (Linux < 6.8) during automatic
        //    cleanup for `handle.await`, and the mount table does not show our mount any more:
        //    do not issue another unmount, keep `detached = false` so explicit
        //    `handle.unmount()` still fails closed, and let `handle.await` succeed once
        //    blocking reads exit.
        // 3. Any failed session or explicit `handle.unmount()` without `FUSE_DESTROY`: report
        //    the session/cleanup error without detaching anything.
        let session_failed = self.session_outcome.as_ref().is_some_and(Result::is_err)
            || self.control.lock_state().session_failed;
        if unknown_ownership && !session_failed && self.kernel_destroyed {
            debug!(%err, "confirmed external unmount via FUSE_DESTROY");
            return self.finish_detached(generation, false).await;
        }
        if unverifiable_dead_conn && !session_failed && automatic {
            self.reads.close();
            let reads_res = reads_exited_within(&self.reads, self.reader_exit_timeout).await;
            debug!(
                %err,
                "skipping automatic unmount after clean disconnect without non-recyclable mount ID"
            );
            let waker = {
                let mut state = self.control.lock_state();
                state.committed = true;
                state.completed_generation = state.completed_generation.max(generation);
                if state.explicit_requested_generation >= generation {
                    // An explicit `unmount()` joined this automatic attempt (during the probe
                    // or while waiting for reads). Keep its fail-closed ownership error separate
                    // from automatic cleanup so cancelling `unmount()` and awaiting the handle
                    // still reflects the automatic reader-exit outcome.
                    state.unreported_explicit_error = Some((generation, err));
                }
                if let Err(reads_err) = reads_res {
                    state.unreported_cleanup_error = Some((generation, reads_err));
                    state.cleanup_failed = true;
                } else {
                    state.unreported_cleanup_error = None;
                    state.cleanup_failed = false;
                }
                state.poll_waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
            self.control.wake_handle.notify();
            return false;
        }

        // Dispatch already exited, so commit shutdown while keeping the owner alive for retries.
        let session_err = self.session_outcome.take().and_then(Result::err);
        let waker = {
            let mut state = self.control.lock_state();
            state.committed = true;
            state.completed_generation = state.completed_generation.max(generation);
            if let Some(s_err) = session_err {
                state.session_failed = true;
                state.unreported_session_error = Some(s_err);
            }
            if state.unreported_session_error.is_some() {
                error!(%err, "unmount after a session error failed");
            } else {
                state.unreported_cleanup_error = Some((generation, err));
                state.cleanup_failed = true;
            }
            state.poll_waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        self.control.wake_handle.notify();
        false
    }
}

impl Drop for SessionOwner {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;

        // A failed session can have ended without this owner seeing it. Its finished task still
        // holds the connection then.
        if let Some(exit) = self
            .dispatch
            .as_mut()
            .and_then(FutureExt::now_or_never)
            .map(session_result)
            && exit.connection.is_some()
        {
            self.record_dispatch_result(exit);
        }

        let (
            live_connection,
            on_drop,
            session_failed,
            retry_busy,
            already_detached,
            completed_in_flight,
            waker,
        ) = {
            let mut state = self.control.lock_state();
            state.owner_abandoned = true;
            let retry_busy = state.first_unmount_after_failure();
            state.committed = true;
            let session_err = self.session_outcome.take().and_then(Result::err);
            if let Some(err) = session_err {
                state.session_failed = true;
                if state.unreported_session_error.is_none() {
                    state.unreported_session_error = Some(err);
                }
            }
            let live_connection = state
                .drop_live_connection
                .take()
                .or_else(|| self.connection.upgrade());
            let on_drop = state.dropped;
            let session_failed = state.session_failed;
            let already_detached = self.os_detached || state.detached;
            let completed_in_flight = state.in_flight_result.take();
            if !state.detached
                && state.unreported_session_error.is_none()
                && state.unreported_cleanup_error.is_none()
            {
                state.cleanup_failed = true;
                state.unreported_cleanup_error = Some((
                    state.requested_generation,
                    IoError::other("fuse session owner stopped before unmount completed"),
                ));
            }
            let waker = state.poll_waker.take();
            (
                live_connection,
                on_drop,
                session_failed,
                retry_busy,
                already_detached,
                completed_in_flight,
                waker,
            )
        };

        if let Some(waker) = waker {
            waker.wake();
        }
        self.control.wake_handle.notify();

        self.reads.close();
        self.destroy_notify.notify();
        // `live_connection` replaces it. A second handle would keep the device open.
        self.failed_connection = None;

        if already_detached {
            drop(live_connection);
            if let Some(mount_target) = self.mount_target.take() {
                spawn_abandoned_outcome_finish(
                    mount_target,
                    UnmountOutcome::Unmounted,
                    self.reads.clone(),
                    on_drop,
                    session_failed,
                );
            }
            return;
        }

        if let Some(mount_target) = self.mount_target.take() {
            spawn_drop_teardown(FallbackTeardown {
                mount_target,
                conn: connection_after_session(
                    session_failed,
                    retry_busy,
                    live_connection,
                    &self.connection,
                ),
                reads: self.reads.clone(),
                on_drop,
                session_failed,
            });
            return;
        }

        if let Some((mount_target, outcome)) = completed_in_flight {
            if !self.in_flight_on_drop
                && on_drop
                && !matches!(
                    outcome,
                    UnmountOutcome::Unmounted | UnmountOutcome::ConfirmedExternalUnmount
                )
            {
                // An explicit attempt was refused before the owner stopped with Drop pending:
                // run one fallback Drop attempt with the retained connection for ownership check.
                spawn_drop_teardown(FallbackTeardown {
                    mount_target,
                    conn: connection_after_session(
                        session_failed,
                        false,
                        live_connection,
                        &self.connection,
                    ),
                    reads: self.reads.clone(),
                    on_drop: true,
                    session_failed,
                });
                return;
            }
            drop(live_connection);
            spawn_abandoned_outcome_finish(
                mount_target,
                outcome,
                self.reads.clone(),
                on_drop,
                session_failed,
            );
            return;
        }

        // An OS unmount thread already took `mount_target` and has not published its result yet.
        // Release `live_connection` so `/dev/fuse` can close immediately if `unmount(2)` is waiting
        // for `FUSE_DESTROY`.
        drop(live_connection);
    }
}

impl Future for MountHandle {
    type Output = IoResult<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.control.lock_state();
        if state.polled_to_completion {
            return Poll::Ready(Err(IoError::other(
                "the session result was already returned",
            )));
        }
        // `detached` also ends a lazy request that still waited when a normal attempt succeeded.
        if state.owner_abandoned
            || state.detached
            || (state.committed && state.completed_generation >= state.requested_generation)
        {
            state.polled_to_completion = true;
            if let Some(err) = state.unreported_session_error.take() {
                return Poll::Ready(Err(err));
            }
            if let Some((_, err)) = state.unreported_cleanup_error.take() {
                return Poll::Ready(Err(err));
            }
            if state.session_failed || state.cleanup_failed {
                return Poll::Ready(Err(IoError::other(
                    "the session result was already returned",
                )));
            }
            return Poll::Ready(Ok(()));
        }
        state.poll_waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

#[cfg(any(feature = "async-io-runtime", feature = "tokio-runtime"))]
/// fuse filesystem session, inode based.
pub struct Session<FS> {
    fuse_connection: Option<Arc<FuseConnection>>,
    filesystem: Option<Arc<FS>>,
    response_sender: Option<Arc<ResponseSender>>,
    tasks: Option<RequestTasks>,
    /// Shared with the [`MountHandle`].
    connection_info: Arc<OnceLock<ConnectionInfo>>,
    /// For [`ConnectionInfo::connection_id`].
    connection_id: Option<u32>,
    callback_grace: Duration,
    notification_drain_timeout: Duration,
    #[cfg(test)]
    notifications_gate: Arc<NotificationGate>,
    #[cfg(test)]
    panic_in_serve: bool,
    /// Set once `Filesystem::init` succeeded, so a later failure still runs `destroy`.
    fs_initialized: bool,
    /// Set when the kernel delivered `FUSE_DESTROY`, proving irreversible kernel-initiated unmount.
    kernel_destroyed: bool,
    /// Protocol minor version from the kernel's `FUSE_INIT`, `0` before that.
    kernel_minor: u32,
    mount_options: MountOptions,
}

enum ReadResult {
    Destroy,
    Request {
        in_header: IoResult<fuse_in_header>,
        header_buffer: Vec<u8>,
        data_buffer: Vec<u8>,
    },
}

impl Debug for ReadResult {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadResult::Destroy => f.debug_struct("ReadResult::Destroy").finish(),
            ReadResult::Request { in_header, .. } => f
                .debug_struct("ReadResult::Request")
                .field("in_header", in_header)
                .finish_non_exhaustive(),
        }
    }
}

#[cfg(any(feature = "async-io-runtime", feature = "tokio-runtime"))]
impl<FS> Session<FS> {
    /// new a fuse filesystem session.
    pub fn new(mount_options: MountOptions) -> Self {
        let callback_grace = mount_options.callback_grace.unwrap_or(CALLBACK_GRACE);
        Self {
            fuse_connection: None,
            filesystem: None,
            response_sender: None,
            tasks: None,
            connection_info: Arc::default(),
            connection_id: None,
            callback_grace,
            notification_drain_timeout: NOTIFICATION_DRAIN,
            #[cfg(test)]
            notifications_gate: Arc::new(NotificationGate::default()),
            #[cfg(test)]
            panic_in_serve: false,
            fs_initialized: false,
            kernel_destroyed: false,
            kernel_minor: 0,
            mount_options,
        }
    }
}

#[cfg(any(feature = "async-io-runtime", feature = "tokio-runtime"))]
impl<FS: Filesystem + Send + Sync + 'static> Session<FS> {
    /// get a [`notify`].
    ///
    /// [`notify`]: Notify
    fn get_notify(&self) -> Notify {
        Notify::new(Arc::downgrade(self.response_sender()), self.kernel_minor)
    }

    async fn mount_empty_check(&self, mount_path: &Path) -> IoResult<()> {
        #[cfg(all(not(feature = "async-io-runtime"), feature = "tokio-runtime"))]
        if !self.mount_options.nonempty
            && matches!(read_dir(mount_path).await?.next_entry().await, Ok(Some(_)))
        {
            return Err(IoError::new(
                ErrorKind::AlreadyExists,
                "mount point is not empty",
            ));
        }

        #[cfg(all(not(feature = "tokio-runtime"), feature = "async-io-runtime"))]
        if !self.mount_options.nonempty && read_dir(mount_path).await?.next().await.is_some() {
            return Err(IoError::new(
                ErrorKind::AlreadyExists,
                "mount point is not empty",
            ));
        }

        Ok(())
    }

    /// mount the filesystem without root permission. This function will block
    /// until the filesystem is unmounted.
    ///
    /// # Errors
    ///
    /// See [`mount`](Self::mount).
    // On FreeBSD, no special interface is required to mount unprivileged.
    // Without root, it needs vfs.usermount=1 and a mount point that the user
    // owns, and does not work in a jail. The README lists the releases on
    // which unmount works.
    #[cfg(all(target_os = "freebsd", feature = "unprivileged"))]
    pub async fn mount_with_unprivileged<P: AsRef<Path>>(
        self,
        fs: FS,
        mount_path: P,
    ) -> IoResult<MountHandle> {
        self.mount(fs, mount_path).await
    }

    #[cfg(target_os = "macos")]
    pub async fn mount_with_unprivileged<P: AsRef<Path>>(
        mut self,
        fs: FS,
        mount_path: P,
    ) -> IoResult<MountHandle> {
        let mount_path = mount_path.as_ref();

        self.mount_empty_check(mount_path).await?;
        let canonical_path = canonicalize_mount_path(mount_path)?;
        let before_fsids = snapshot_macos_fsids(&canonical_path);

        let notify = Arc::new(async_notify::Notify::new());
        let fuse_connection = FuseConnection::new_with_unprivileged(
            &find_macfuse_mount()?,
            self.mount_options.clone(),
            &canonical_path,
            notify.clone(),
        )
        .await?;

        let reads = fuse_connection.blocking_reads();
        let helper_done = fuse_connection.macos_helper_done();
        let connection = Arc::new(fuse_connection);
        let connection_weak: Weak<FuseConnection> = Arc::downgrade(&connection);
        self.fuse_connection.replace(connection);

        // Capture FSID eagerly when `mount_macfuse` exits instead of deferring the pathname diff
        // to teardown, when a replacement mount could already occupy the path.
        let captured = Arc::new(Slot::default());
        let captured_slot = captured.clone();
        let capture_path = canonical_path.clone();
        let capture_connection = connection_weak.clone();
        spawn_task(async move {
            let helper_result = helper_done.take().await;
            let identity = capture_macos_after_helper(
                &capture_path,
                before_fsids,
                helper_result,
                &capture_connection,
            );
            captured_slot.put(identity);
        });

        self.filesystem.replace(Arc::new(fs));

        debug!(path = %canonical_path.display(), "mount success");

        Ok(self.start_handle(
            MountTarget::Os(Box::new(OsMount::new_macos(canonical_path, captured))),
            connection_weak,
            notify,
            reads,
        ))
    }

    /// mount the filesystem without root permission.
    ///
    /// Dropping this future starts a best-effort unmount in the background, if the process keeps
    /// running. Nothing reports the result. Until it is done, another mount at the same path can
    /// fail or stay behind. To use the path again, let this call finish and unmount the handle.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidInput`](ErrorKind::InvalidInput) when [`MountOptions::allow_root`] is
    /// enabled or [`MountOptions::custom_options`] includes the `auto_unmount` option, which are not
    /// supported.
    ///
    /// # Panics
    ///
    /// With `tokio-runtime`, panics before creating a mount if called outside a Tokio runtime or
    /// on a Tokio runtime built without its I/O driver enabled (`enable_io` / `enable_all`).
    #[cfg(all(target_os = "linux", feature = "unprivileged"))]
    pub async fn mount_with_unprivileged<P: AsRef<Path>>(
        mut self,
        fs: FS,
        mount_path: P,
    ) -> IoResult<MountHandle> {
        self.mount_options.check_allow_root()?;
        self.mount_options.check_helper_options()?;
        let mount_path = mount_path.as_ref();

        self.mount_empty_check(mount_path).await?;
        let canonical_path = canonicalize_mount_path(mount_path)?;
        FuseConnection::ensure_io_driver()?;
        let pre_mount = snapshot_linux_pre_mount(&canonical_path)?;
        let helper = find_fusermount3()?;
        let notify = Arc::new(async_notify::Notify::new());

        let options = self.mount_options.build_with_unprivileged();

        debug!("mount options {:?}", options);

        #[cfg(all(not(feature = "async-io-runtime"), feature = "tokio-runtime"))]
        let runtime = tokio::runtime::Handle::current();
        let (path, unmount_notify) = (canonical_path.clone(), notify.clone());
        let (fuse_connection, rollback) = on_mount_thread(move || {
            // The connection registers with the runtime of the thread that creates it.
            #[cfg(all(not(feature = "async-io-runtime"), feature = "tokio-runtime"))]
            let _runtime = runtime.enter();

            let fuse_fd = Arc::new(mount_with_helper(&helper, &options, &path)?);
            let os_mount = OsMount::capture_linux(path, pre_mount, fuse_fd.as_fd(), true);
            let rollback = MountRollback::new(os_mount, fuse_fd.clone());
            let fuse_connection = FuseConnection::from_mounted_fd(fuse_fd, unmount_notify)?;
            // The connection drops first, so the rollback closes the last copy of the device.
            Ok((fuse_connection, rollback))
        })
        .await?;

        let mount_target = MountTarget::Os(Box::new(rollback.disarm()));
        let reads = fuse_connection.blocking_reads();
        let connection = Arc::new(fuse_connection);
        let connection_weak = Arc::downgrade(&connection);
        self.fuse_connection.replace(connection);

        self.filesystem.replace(Arc::new(fs));

        debug!(path = %canonical_path.display(), "mount success");

        Ok(self.start_handle(mount_target, connection_weak, notify, reads))
    }

    /// Mount the filesystem with root permission.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidInput`](ErrorKind::InvalidInput) when [`MountOptions::allow_root`] is
    /// enabled, which is not supported.
    ///
    /// # Panics
    ///
    /// With `tokio-runtime`, panics before creating a mount if called outside a Tokio runtime or
    /// on a Tokio runtime built without its I/O driver enabled (`enable_io` / `enable_all`).
    #[cfg(target_os = "linux")]
    pub async fn mount<P: AsRef<Path>>(mut self, fs: FS, mount_path: P) -> IoResult<MountHandle> {
        self.mount_options.check_allow_root()?;
        let mount_path = mount_path.as_ref();

        self.mount_empty_check(mount_path).await?;
        let canonical_path = canonicalize_mount_path(mount_path)?;
        let fuse_fd = Arc::new(FuseConnection::open_dev_fuse()?);
        // Keep the device open during both checks. Otherwise the preflight can use a
        // descriptor that the device takes away from mountinfo capture or the rescue watcher.
        FuseConnection::ensure_io_driver()?;
        let pre_mount = snapshot_linux_pre_mount(&canonical_path)?;
        let notify = Arc::new(async_notify::Notify::new());

        let fd = fuse_fd.as_raw_fd();

        let options = self.mount_options.build(fd);

        let fs_name = if let Some(fs_name) = self.mount_options.fs_name.as_ref() {
            Some(fs_name.as_str())
        } else {
            Some("fuse")
        };

        debug!("mount options {:?}", options);

        if let Err(err) = mount::mount(
            fs_name,
            &canonical_path,
            Some(self.mount_options.fs_type().as_str()),
            self.mount_options.flags(),
            Some(options.as_os_str()),
        ) {
            error!(path = %canonical_path.display(), %err, "mount failed");

            return Err(err.into());
        }

        let os_mount =
            OsMount::capture_linux(canonical_path.clone(), pre_mount, fuse_fd.as_fd(), false);
        let rollback = MountRollback::new(os_mount, fuse_fd.clone());
        let fuse_connection = FuseConnection::from_mounted_fd(fuse_fd, notify.clone())?;
        let mount_target = MountTarget::Os(Box::new(rollback.disarm()));
        let reads = fuse_connection.blocking_reads();
        let connection = Arc::new(fuse_connection);
        let connection_weak = Arc::downgrade(&connection);
        self.fuse_connection.replace(connection);

        self.filesystem.replace(Arc::new(fs));

        debug!(path = %canonical_path.display(), "mount success");

        Ok(self.start_handle(mount_target, connection_weak, notify, reads))
    }

    /// mount the filesystem
    ///
    /// # Errors
    ///
    /// Returns [`InvalidInput`](ErrorKind::InvalidInput) when [`MountOptions::allow_root`] is enabled,
    /// or when [`MountOptions::custom_options`] includes `max_read=0`.
    #[cfg(target_os = "freebsd")]
    pub async fn mount<P: AsRef<Path>>(mut self, fs: FS, mount_path: P) -> IoResult<MountHandle> {
        self.mount_options.check_options()?;
        let mount_path = mount_path.as_ref();

        self.mount_empty_check(mount_path).await?;
        let canonical_path = canonicalize_mount_path(mount_path)?;
        let before_fsids = snapshot_freebsd_fsids(&canonical_path);

        let notify = Arc::new(async_notify::Notify::new());
        let fuse_connection = FuseConnection::new(notify.clone())?;
        // Reserve the ownership-probe kqueue before `nmount(2)` so `RLIMIT_KQUEUES` exhaustion
        // fails before creating an OS mount that teardown could not verify.
        let probe_kq = FreeBsdProbeKqueue::new()?;

        let fd = fuse_connection.as_fd().as_raw_fd();

        {
            let mut nmount = self.mount_options.build();
            nmount
                .str_opt_owned(c"fspath", &canonical_path)
                .str_opt_owned(c"fd", format!("{fd}").as_str());
            debug!("mount options {:?}", &nmount);

            if let Err(err) = nmount.nmount(self.mount_options.flags()) {
                error!(path = %canonical_path.display(), %err, "mount failed");

                return Err(std::io::Error::from(err));
            }
        }

        let mount_target = MountTarget::Os(Box::new(OsMount::capture_freebsd(
            canonical_path.clone(),
            before_fsids,
            fuse_connection.as_fd(),
            probe_kq,
        )));
        let reads = fuse_connection.blocking_reads();
        let connection = Arc::new(fuse_connection);
        let connection_weak = Arc::downgrade(&connection);
        self.fuse_connection.replace(connection);

        self.filesystem.replace(Arc::new(fs));

        debug!(path = %canonical_path.display(), "mount success");

        Ok(self.start_handle(mount_target, connection_weak, notify, reads))
    }

    #[cfg(target_os = "macos")]
    pub async fn mount<P: AsRef<Path>>(self, fs: FS, mount_path: P) -> IoResult<MountHandle> {
        self.mount_with_unprivileged(fs, mount_path).await
    }

    /// Spawns the session and its [`SessionOwner`] on the active runtime and returns a
    /// [`MountHandle`] connected to the owner.
    fn start_handle(
        self,
        mount_target: MountTarget,
        connection: Weak<FuseConnection>,
        destroy_notify: Arc<async_notify::Notify>,
        reads: Arc<BlockingReads>,
    ) -> MountHandle {
        self.start_handle_with_reader_timeout(
            mount_target,
            connection,
            destroy_notify,
            reads,
            READER_EXIT,
        )
    }

    fn start_handle_with_reader_timeout(
        self,
        mount_target: MountTarget,
        connection: Weak<FuseConnection>,
        destroy_notify: Arc<async_notify::Notify>,
        reads: Arc<BlockingReads>,
        reader_exit_timeout: Duration,
    ) -> MountHandle {
        self.start_handle_with_timeouts(
            mount_target,
            connection,
            destroy_notify,
            reads,
            reader_exit_timeout,
            IN_FLIGHT_DROP_GRACE,
        )
    }

    fn start_handle_with_timeouts(
        mut self,
        mount_target: MountTarget,
        connection: Weak<FuseConnection>,
        destroy_notify: Arc<async_notify::Notify>,
        reads: Arc<BlockingReads>,
        reader_exit_timeout: Duration,
        in_flight_drop_grace: Duration,
    ) -> MountHandle {
        self.connection_id = mount_target.connection_id();
        let connection_info = self.connection_info.clone();
        let dispatch = self.start(mount_target.needs_live_connection());
        let control = Arc::new(OwnerControl::default());
        let owner = SessionOwner {
            control: control.clone(),
            dispatch: Some(dispatch),
            connection: connection.clone(),
            destroy_notify,
            reads,
            reader_exit_timeout,
            in_flight_drop_grace,
            mount_target: Some(mount_target),
            unmount_done: Arc::new(async_notify::Notify::new()),
            in_flight_gen: None,
            in_flight_on_drop: false,
            in_flight_automatic: false,
            os_detached: false,
            kernel_destroyed: false,
            session_outcome: None,
            failed_connection: None,
            armed: true,
        };

        #[cfg(all(not(feature = "async-io-runtime"), feature = "tokio-runtime"))]
        drop(tokio::runtime::Handle::current().spawn(owner.run()));

        #[cfg(all(not(feature = "tokio-runtime"), feature = "async-io-runtime"))]
        task::spawn(owner.run()).detach();

        MountHandle {
            control,
            connection,
            connection_info,
        }
    }

    /// Spawns the session. A panic in it becomes the session error. The device of a
    /// failed session closes at once and ends the pending requests, unless the unmount needs it.
    fn start(mut self, unmount_needs_connection: bool) -> JoinHandle<SessionExit> {
        // Outside the caught future, so a panic does not close it.
        let connection = self.fuse_connection.clone();
        let connection = connection.filter(|_| unmount_needs_connection);
        let session = AssertUnwindSafe(async move {
            let result = self.run_session().await;
            (result, self.kernel_destroyed)
        })
        .catch_unwind()
        .map(|result| {
            let (result, kernel_destroyed) = result.unwrap_or_else(|_| {
                error!("fuse session panicked");
                (Err(IoError::other("fuse session panicked")), false)
            });
            SessionExit {
                connection: connection.filter(|_| result.is_err()),
                result,
                kernel_destroyed,
            }
        });

        #[cfg(all(not(feature = "tokio-runtime"), feature = "async-io-runtime"))]
        return task::spawn(session);

        #[cfg(all(not(feature = "async-io-runtime"), feature = "tokio-runtime"))]
        tokio::runtime::Handle::current().spawn(session)
    }

    /// get response sender, it should be called after mount, otherwise it will panic
    fn response_sender(&self) -> &Arc<ResponseSender> {
        self.response_sender
            .as_ref()
            .expect("response_sender should be Some()")
    }

    #[cfg(test)]
    async fn inner_mount(mut self) -> IoResult<()> {
        self.run_session().await
    }

    async fn run_session(&mut self) -> IoResult<()> {
        let connection = self
            .fuse_connection
            .clone()
            .expect("mount stores the connection before spawning the session");

        let sender = Arc::new(ResponseSender {
            failed: AtomicBool::new(false),
            connection: connection.clone(),
            #[cfg(test)]
            notifications: self.notifications_gate.clone(),
            #[cfg(not(test))]
            notifications: Arc::new(NotificationGate::default()),
            #[cfg(all(
                target_os = "linux",
                not(feature = "async-io-runtime"),
                feature = "tokio-runtime"
            ))]
            runtime: tokio::runtime::Handle::current(),
        });
        self.response_sender.replace(sender.clone());
        self.tasks.replace(RequestTasks::new(
            connection.clone(),
            sender.notifications.clone(),
            self.mount_options.keep_serving_on_handler_panic,
        ));

        let result = self.dispatch().await;
        #[cfg(target_os = "linux")]
        self.request_tasks().stop_rejecting().await;
        connection.shut_down();

        if sender.failed.load(Ordering::SeqCst) {
            return Err(IoError::other("send response failed"));
        }

        result
    }

    fn request_tasks(&mut self) -> &mut RequestTasks {
        self.tasks
            .as_mut()
            .expect("run_session creates the request tasks before dispatch")
    }

    /// Refuses new notifications. Linux also answers requests with an error from now on, because a
    /// notification in flight can wait for one of them.
    fn stop_serving(&mut self) {
        self.response_sender().notifications.close();
        #[cfg(target_os = "linux")]
        self.request_tasks().start_rejecting();
    }

    fn spawn<F>(&mut self, span: Span, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.request_tasks().spawn(None, span, fut);
    }

    fn spawn_reply<F>(&mut self, unique: u64, span: Span, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.request_tasks().spawn(Some(unique), span, fut);
    }

    #[instrument(level = "debug", skip(self, fs, fuse_connection), ret, err)]
    async fn init_filesystem(
        &mut self,
        fs: &FS,
        fuse_connection: &FuseConnection,
    ) -> IoResult<Option<NonZeroU32>> {
        let header_buffer = vec![0; FUSE_IN_HEADER_SIZE];
        let data_buffer = vec![0; FUSE_MIN_READ_BUFFER_SIZE];

        let (data_buffer, in_header) = match self
            .read_fuse_request(fuse_connection, header_buffer, data_buffer)
            .await
        {
            ReadResult::Destroy => {
                debug!("session stopped before FUSE_INIT");
                return Ok(None);
            }

            ReadResult::Request {
                in_header,
                data_buffer,
                ..
            } => {
                let in_header = in_header?;
                (data_buffer, in_header)
            }
        };

        let request = Request::from(&in_header);

        let opcode = match fuse_opcode::try_from(in_header.opcode) {
            Err(err) => {
                debug!("receive unknown opcode {}", err.0);

                self.response_sender()
                    .send_err(&request, libc::ENOSYS.into())
                    .await;

                return Err(IoError::other(format!("receive unknown opcode {}", err.0)));
            }

            Ok(opcode) => opcode,
        };

        debug!("receive opcode {}", opcode);

        if opcode != fuse_opcode::FUSE_INIT {
            error!(?opcode, "received unexpected opcode");

            return Err(IoError::other(format!("unexpected opcode {opcode:?}")));
        }

        let data_size = in_header.len as usize - FUSE_IN_HEADER_SIZE;
        let data_ref = &data_buffer[..data_size];

        let Some(max_write) = self
            .handle_init(request, data_ref, fuse_connection, fs)
            .await?
        else {
            return Ok(None);
        };
        let notify = self.get_notify();
        // An implementation can panic before it returns its future.
        let ready = AssertUnwindSafe(async { fs.ready(notify).await }).catch_unwind();
        let (result, max_write) = match self.run_startup_call(fuse_connection, ready).await {
            ControlFlow::Continue(result) => (result, Some(max_write)),
            ControlFlow::Break(result) => (result.unwrap_or(Ok(())), None),
        };
        if result.is_err() {
            error!("filesystem ready panicked");
            return Err(IoError::other("filesystem ready panicked"));
        }
        Ok(max_write)
    }

    /// Runs `init` or `ready`. If the session has to stop meanwhile, the call gets
    /// `callback_grace` to finish.
    ///
    /// `Break` means that the session has to stop. It holds the output if the call still finished,
    /// and `None` if it was cancelled. The stop signal is consumed then, so the session must not
    /// read from the device any more.
    async fn run_startup_call<T>(
        &mut self,
        fuse_connection: &FuseConnection,
        call: impl Future<Output = T>,
    ) -> ControlFlow<Option<T>, T> {
        let stop = fuse_connection.unmount_notify();
        let mut call = pin!(call);
        let mut output = None;

        // The stop signal is polled first, so with a zero grace the call never resumes after it.
        let stopped = pin!(stop.notified());
        if let Either::Right((done, stopped)) = future::select(stopped, call.as_mut()).await {
            // The stop can have come while the call blocked its thread.
            if stopped.now_or_never().is_none() {
                return ControlFlow::Continue(done);
            }
            output = Some(done);
        }

        self.stop_serving();
        let grace = self.callback_grace;
        if output.is_none() && !grace.is_zero() {
            let expired = pin!(grace_expired(grace));
            if let Either::Left((done, _)) = future::select(call, expired).await {
                output = Some(done);
            }
        }
        if output.is_none() {
            warn!(
                ?grace,
                "init or ready outlived the shutdown grace period, cancelling it"
            );
        }
        ControlFlow::Break(output)
    }

    #[instrument(
        level = "debug",
        skip(self, fuse_connection, header_buffer, data_buffer),
        ret
    )]
    async fn read_fuse_request(
        &mut self,
        fuse_connection: &FuseConnection,
        mut header_buffer: Vec<u8>,
        mut data_buffer: Vec<u8>,
    ) -> ReadResult {
        let n = loop {
            let res = match fuse_connection
                .read_vectored(header_buffer, data_buffer)
                .await
            {
                None => return ReadResult::Destroy,

                Some(((header_buf, data_buf), res)) => {
                    header_buffer = header_buf;
                    data_buffer = data_buf;

                    res
                }
            };

            match res {
                Ok(n) => break n,

                // libfuse 3.16.2 retries these too; ENOENT is a request interrupted before it was read.
                Err(err)
                    if matches!(
                        err.raw_os_error(),
                        Some(libc::EINTR | libc::EAGAIN | libc::ENOENT)
                    ) =>
                {
                    debug!(%err, "retrying /dev/fuse read");
                }

                // Linux v6.12 fuse_dev_do_read returns ECONNABORTED for a request dequeued as the
                // connection was aborted, which every unmount does.
                Err(err)
                    if matches!(err.raw_os_error(), Some(libc::ENODEV | libc::ECONNABORTED)) =>
                {
                    debug!(%err, "fuse connection closed");

                    return ReadResult::Destroy;
                }

                Err(err) => {
                    error!(%err, "read from /dev/fuse failed");

                    return ReadResult::Request {
                        in_header: Err(err),
                        header_buffer,
                        data_buffer,
                    };
                }
            }
        };

        debug!(n, "read fuse request done");

        if n < FUSE_IN_HEADER_SIZE {
            error!(
                n,
                FUSE_IN_HEADER_SIZE, "read_vectored n is less then FUSE_IN_HEADER_SIZE"
            );

            return ReadResult::Request {
                in_header: Err(IoError::new(
                    ErrorKind::InvalidData,
                    "read_vectored n is less then FUSE_IN_HEADER_SIZE",
                )),
                header_buffer,
                data_buffer,
            };
        }

        let in_header = match fuse_in_header::read_from_bytes(&header_buffer) {
            Err(err) => {
                error!("deserialize fuse_in_header failed {}", err);

                return ReadResult::Request {
                    in_header: Err(IoError::other("deserialize fuse_in_header failed")),
                    header_buffer,
                    data_buffer,
                };
            }

            Ok(in_header) => in_header,
        };

        // Dispatch slices the payload by `len`, so it must be exactly what was read.
        if in_header.len as usize != n {
            error!(
                n,
                len = in_header.len,
                unique = in_header.unique,
                "fuse_in_header len does not match the bytes read"
            );

            return ReadResult::Request {
                in_header: Err(IoError::new(
                    ErrorKind::InvalidData,
                    "fuse_in_header len does not match the bytes read",
                )),
                header_buffer,
                data_buffer,
            };
        }

        ReadResult::Request {
            in_header: Ok(in_header),
            header_buffer,
            data_buffer,
        }
    }

    async fn dispatch(&mut self) -> IoResult<()> {
        let fuse_connection = self.fuse_connection.take().unwrap();
        let fs = self.filesystem.take().expect("filesystem not init");

        let init_result = AssertUnwindSafe(self.init_filesystem(&fs, &fuse_connection))
            .catch_unwind()
            .await;

        let max_write = match init_result {
            Ok(Ok(Some(max_write))) => max_write.get() as usize,
            Ok(Ok(None)) => {
                self.response_sender().notifications.close();
                let drained = self
                    .response_sender()
                    .notifications
                    .drain_within(self.notification_drain_timeout)
                    .await;
                if let Err(drain_err) = &drained {
                    warn!(%drain_err, "notification drain timed out after a stop during startup");
                }
                if self.fs_initialized {
                    fs.destroy(Request::default()).await;
                    debug!("fuse destroyed");
                }
                return drained;
            }
            Ok(Err(err)) => {
                self.stop_serving();
                if let Err(drain_err) = self
                    .response_sender()
                    .notifications
                    .drain_within(self.notification_drain_timeout)
                    .await
                {
                    warn!(%drain_err, "notification drain timed out after init failure");
                }
                if self.fs_initialized {
                    fs.destroy(Request::default()).await;
                    debug!("fuse destroyed");
                }
                return Err(err);
            }
            Err(_) => {
                error!("fuse session panicked");
                self.stop_serving();
                if let Err(drain_err) = self
                    .response_sender()
                    .notifications
                    .drain_within(self.notification_drain_timeout)
                    .await
                {
                    warn!(%drain_err, "notification drain timed out after init panic");
                }
                if self.fs_initialized {
                    fs.destroy(Request::default()).await;
                    debug!("fuse destroyed");
                }
                return Err(IoError::other("fuse session panicked"));
            }
        };
        let buffer_size = (max_write + FUSE_WRITE_IN_SIZE).max(FUSE_MIN_READ_BUFFER_SIZE);

        let header_buffer = vec![0; FUSE_IN_HEADER_SIZE];
        let data_buffer = vec![0; buffer_size];

        let (destroy_request, mut result) = match AssertUnwindSafe(self.serve(
            &fuse_connection,
            fs.clone(),
            header_buffer,
            data_buffer,
        ))
        .catch_unwind()
        .await
        {
            Ok(outcome) => outcome,
            Err(_) => {
                error!("fuse session panicked");
                (
                    Request::default(),
                    Err(IoError::other("fuse session panicked")),
                )
            }
        };

        // Stop accepting new submissions from retained `Notify` clones, then settle request
        // handlers while in-flight notifications keep making progress, then bound any remaining
        // notification wait before calling `destroy`.
        self.stop_serving();

        let grace = self.callback_grace;
        if self.request_tasks().settle(grace).await && result.is_ok() {
            result = Err(IoError::other("request handler panicked"));
        }

        if let Err(drain_err) = self
            .response_sender()
            .notifications
            .drain_within(self.notification_drain_timeout)
            .await
        {
            warn!(%drain_err, "notification drain timed out before destroy");
            if result.is_ok() {
                result = Err(drain_err);
            }
        }

        let destroy_panicked = AssertUnwindSafe(async { fs.destroy(destroy_request).await })
            .catch_unwind()
            .await
            .is_err();
        if destroy_panicked {
            error!("filesystem destroy panicked");
            result = Err(IoError::other("fuse session panicked"));
        } else {
            debug!("fuse destroyed");
        }

        if let Some(unique) = self
            .kernel_destroyed
            .then(|| NonZeroU64::new(destroy_request.unique))
            .flatten()
        {
            let error = if destroy_panicked { -libc::EIO } else { 0 };
            reply_destroy(&fuse_connection, unique, error).await;
        }

        result
    }

    /// Reads and dispatches requests until the session should end. Returns the request to
    /// pass to `destroy` and the session result.
    async fn serve(
        &mut self,
        fuse_connection: &FuseConnection,
        fs: Arc<FS>,
        mut header_buffer: Vec<u8>,
        mut data_buffer: Vec<u8>,
    ) -> (Request, IoResult<()>) {
        #[cfg(test)]
        if self.panic_in_serve {
            panic!("simulated dispatch panic after init");
        }

        loop {
            let in_header = match self
                .read_fuse_request(fuse_connection, header_buffer, data_buffer)
                .await
            {
                ReadResult::Destroy => return (Request::default(), Ok(())),

                ReadResult::Request {
                    in_header,
                    header_buffer: header_buf,
                    data_buffer: data_buf,
                } => {
                    header_buffer = header_buf;
                    data_buffer = data_buf;

                    match in_header {
                        Err(err) => return (Request::default(), Err(err)),

                        Ok(in_header) => in_header,
                    }
                }
            };

            let request = Request::from(&in_header);

            let opcode = match fuse_opcode::try_from(in_header.opcode) {
                Err(err) => {
                    debug!("receive unknown opcode {}", err.0);

                    self.response_sender()
                        .send_err(&request, libc::ENOSYS.into())
                        .await;

                    continue;
                }

                Ok(opcode) => opcode,
            };

            debug!("receive opcode {}", opcode);

            let data_size = in_header.len as usize - FUSE_IN_HEADER_SIZE;
            let data_ref = &data_buffer[..data_size];

            match opcode {
                fuse_opcode::FUSE_INIT => {
                    warn!("duplicated fuse init request");

                    match self
                        .handle_init(request, data_ref, fuse_connection, &fs)
                        .await
                    {
                        Ok(Some(_)) => {}
                        Ok(None) => return (Request::default(), Ok(())),
                        Err(err) => return (Request::default(), Err(err)),
                    }
                }

                fuse_opcode::FUSE_DESTROY => {
                    debug!("receive fuse destroy");
                    self.kernel_destroyed = true;

                    return (request, Ok(()));
                }

                fuse_opcode::FUSE_LOOKUP => {
                    self.handle_lookup(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_FORGET => {
                    self.handle_forget(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_GETATTR => {
                    self.handle_getattr(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_SETATTR => {
                    self.handle_setattr(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_READLINK => {
                    self.handle_readlink(request, in_header, &fs).await;
                }

                fuse_opcode::FUSE_SYMLINK => {
                    self.handle_symlink(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_MKNOD => {
                    self.handle_mknod(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_MKDIR => {
                    self.handle_mkdir(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_UNLINK => {
                    self.handle_unlink(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_RMDIR => {
                    self.handle_rmdir(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_RENAME => {
                    self.handle_rename(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_LINK => {
                    self.handle_link(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_OPEN => {
                    self.handle_open(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_READ => {
                    self.handle_read(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_WRITE => {
                    self.handle_write(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_STATFS => {
                    self.handle_statfs(request, in_header, &fs).await;
                }

                fuse_opcode::FUSE_RELEASE => {
                    self.handle_release(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_FSYNC => {
                    self.handle_fsync(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_SETXATTR => {
                    self.handle_setxattr(request, in_header, data_ref, &fs)
                        .await;
                }

                fuse_opcode::FUSE_GETXATTR => {
                    self.handle_getxattr(request, in_header, data_ref, &fs)
                        .await;
                }

                fuse_opcode::FUSE_LISTXATTR => {
                    self.handle_listxattr(request, in_header, data_ref, &fs)
                        .await;
                }

                fuse_opcode::FUSE_REMOVEXATTR => {
                    self.handle_removexattr(request, in_header, data_ref, &fs)
                        .await;
                }

                fuse_opcode::FUSE_FLUSH => {
                    self.handle_flush(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_OPENDIR => {
                    self.handle_opendir(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_READDIR => {
                    self.handle_readdir(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_RELEASEDIR => {
                    self.handle_releasedir(request, in_header, data_ref, &fs)
                        .await;
                }

                fuse_opcode::FUSE_FSYNCDIR => {
                    self.handle_fsyncdir(request, in_header, data_ref, &fs)
                        .await;
                }

                #[cfg(feature = "file-lock")]
                fuse_opcode::FUSE_GETLK => {
                    self.handle_getlk(request, in_header, data_ref, &fs).await;
                }

                #[cfg(feature = "file-lock")]
                fuse_opcode::FUSE_SETLK | fuse_opcode::FUSE_SETLKW => {
                    self.handle_setlk(
                        request,
                        in_header,
                        data_ref,
                        opcode == fuse_opcode::FUSE_SETLKW,
                        &fs,
                    )
                    .await;
                }

                fuse_opcode::FUSE_ACCESS => {
                    self.handle_access(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_CREATE => {
                    self.handle_create(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_INTERRUPT => {
                    self.handle_interrupt(request, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_BMAP => {
                    self.handle_bmap(request, in_header, data_ref, &fs).await;
                }

                /*fuse_opcode::FUSE_IOCTL => {
                    let mut resp_sender = self.response_sender().clone();

                    let ioctl_in = match fuse_ioctl_in::read_from_prefix(data) {
                        Err(err) => {
                            error!("deserialize fuse_ioctl_in failed {}", err);

                             self.response_sender2.send_err(&request, libc::EINVAL.into()).await;

                            continue;
                        }

                        Ok(ioctl_in) => ioctl_in,
                    };

                    let ioctl_data = (&data[FUSE_IOCTL_IN_SIZE..]).to_vec();

                    let fs = fs.clone();
                }*/
                fuse_opcode::FUSE_POLL => {
                    self.handle_poll(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_NOTIFY_REPLY => {
                    self.handle_notify_reply(request, in_header, data_ref, &fs)
                        .await;
                }

                fuse_opcode::FUSE_BATCH_FORGET => {
                    self.handle_batch_forget(request, in_header, data_ref, &fs)
                        .await;
                }

                fuse_opcode::FUSE_FALLOCATE => {
                    self.handle_fallocate(request, in_header, data_ref, &fs)
                        .await;
                }

                fuse_opcode::FUSE_READDIRPLUS => {
                    self.handle_readdirplus(request, in_header, data_ref, &fs)
                        .await;
                }

                fuse_opcode::FUSE_RENAME2 => {
                    self.handle_rename2(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_LSEEK => {
                    self.handle_lseek(request, in_header, data_ref, &fs).await;
                }

                fuse_opcode::FUSE_COPY_FILE_RANGE => {
                    self.handle_copy_file_range(request, in_header, data_ref, &fs)
                        .await;
                }

                // Not supported, but macFUSE ends the whole mount when a request gets no reply.
                #[cfg(target_os = "macos")]
                fuse_opcode::FUSE_SETVOLNAME
                | fuse_opcode::FUSE_GETXTIMES
                | fuse_opcode::FUSE_EXCHANGE => {
                    self.response_sender()
                        .send_err(&request, libc::ENOSYS.into())
                        .await;
                } // fuse_opcode::CUSE_INIT => {}
            }
        }
    }

    /// Returns the largest write, or `None` if the session has to stop.
    #[instrument(level = "debug", skip(self, data, fuse_connection, fs))]
    async fn handle_init(
        &mut self,
        request: Request,
        data: &[u8],
        fuse_connection: &FuseConnection,
        fs: &FS,
    ) -> IoResult<Option<NonZeroU32>> {
        let init_in = match fuse_init_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_init_in failed {}, request unique {}",
                    err, request.unique
                );

                let init_out_header = fuse_out_header {
                    len: FUSE_OUT_HEADER_SIZE as u32,
                    error: -libc::EINVAL,
                    unique: request.unique,
                };

                if let Err(err) = fuse_connection
                    .write_vectored(&[IoSlice::new(init_out_header.as_bytes())])
                    .await
                {
                    error!("write error init out data to /dev/fuse failed {}", err);
                }

                return Err(IoError::from_raw_os_error(libc::EINVAL));
            }

            Ok((init_in, _)) => init_in,
        };

        debug!("fuse_init {:?}", init_in);
        self.kernel_minor = init_in.minor;

        let mut reply_flags = 0;

        // TODO: most of these FUSE_* flags should be controllable by the consuming crate.
        if init_in.flags & FUSE_ASYNC_READ > 0 {
            debug!("enable FUSE_ASYNC_READ");

            reply_flags |= FUSE_ASYNC_READ;
        }

        #[cfg(feature = "file-lock")]
        if init_in.flags & FUSE_POSIX_LOCKS > 0 && !self.mount_options.local_posix_locks {
            debug!("enable FUSE_POSIX_LOCKS");

            reply_flags |= FUSE_POSIX_LOCKS;
        }

        if init_in.flags & FUSE_FILE_OPS > 0 {
            debug!("enable FUSE_FILE_OPS");

            reply_flags |= FUSE_FILE_OPS;
        }

        if init_in.flags & FUSE_ATOMIC_O_TRUNC > 0 && self.mount_options.atomic_o_trunc {
            debug!("enable FUSE_ATOMIC_O_TRUNC");

            reply_flags |= FUSE_ATOMIC_O_TRUNC;
        }

        if init_in.flags & FUSE_EXPORT_SUPPORT > 0 && self.mount_options.export_support {
            debug!("enable FUSE_EXPORT_SUPPORT");

            reply_flags |= FUSE_EXPORT_SUPPORT;
        }

        if init_in.flags & FUSE_BIG_WRITES > 0 {
            debug!("enable FUSE_BIG_WRITES");

            reply_flags |= FUSE_BIG_WRITES;
        }

        if init_in.flags & FUSE_DONT_MASK > 0 && self.mount_options.dont_mask {
            debug!("enable FUSE_DONT_MASK");

            reply_flags |= FUSE_DONT_MASK;
        }

        #[cfg(not(target_os = "macos"))]
        if init_in.flags & FUSE_SPLICE_WRITE > 0 {
            debug!("enable FUSE_SPLICE_WRITE");

            reply_flags |= FUSE_SPLICE_WRITE;
        }

        #[cfg(not(target_os = "macos"))]
        if init_in.flags & FUSE_SPLICE_MOVE > 0 {
            debug!("enable FUSE_SPLICE_MOVE");

            reply_flags |= FUSE_SPLICE_MOVE;
        }

        #[cfg(not(target_os = "macos"))]
        if init_in.flags & FUSE_SPLICE_READ > 0 {
            debug!("enable FUSE_SPLICE_READ");

            reply_flags |= FUSE_SPLICE_READ;
        }

        // posix lock used, maybe we don't need bsd lock
        /*if init_in.flags&FUSE_FLOCK_LOCKS>0 {
            reply_flags |= FUSE_FLOCK_LOCKS;
        }*/

        /*if init_in.flags & FUSE_HAS_IOCTL_DIR > 0 {
            debug!("enable FUSE_HAS_IOCTL_DIR");

            reply_flags |= FUSE_HAS_IOCTL_DIR;
        }*/

        if init_in.flags & FUSE_AUTO_INVAL_DATA > 0 {
            debug!("enable FUSE_AUTO_INVAL_DATA");

            reply_flags |= FUSE_AUTO_INVAL_DATA;
        }

        // With both flags in the reply, the kernel uses only the automatic mode.
        #[cfg(target_os = "linux")]
        if init_in.flags & FUSE_EXPLICIT_INVAL_DATA > 0 && self.mount_options.explicit_inval_data {
            debug!("enable FUSE_EXPLICIT_INVAL_DATA instead of FUSE_AUTO_INVAL_DATA");

            reply_flags &= !FUSE_AUTO_INVAL_DATA;
            reply_flags |= FUSE_EXPLICIT_INVAL_DATA;
        }

        if (init_in.flags & FUSE_DO_READDIRPLUS > 0 && !self.mount_options.disable_readdir_plus)
            || self.mount_options.force_readdir_plus
        {
            debug!("enable FUSE_DO_READDIRPLUS");

            reply_flags |= FUSE_DO_READDIRPLUS;
        }

        if init_in.flags & FUSE_READDIRPLUS_AUTO > 0
            && !self.mount_options.disable_readdir_plus
            && !self.mount_options.force_readdir_plus
        {
            debug!("enable FUSE_READDIRPLUS_AUTO");

            reply_flags |= FUSE_READDIRPLUS_AUTO;
        }

        if init_in.flags & FUSE_ASYNC_DIO > 0 {
            debug!("enable FUSE_ASYNC_DIO");

            reply_flags |= FUSE_ASYNC_DIO;
        }

        if init_in.flags & FUSE_WRITEBACK_CACHE > 0 && self.mount_options.write_back {
            debug!("enable FUSE_WRITEBACK_CACHE");

            reply_flags |= FUSE_WRITEBACK_CACHE;
        }

        if init_in.flags & FUSE_NO_OPEN_SUPPORT > 0 && self.mount_options.no_open_support {
            debug!("enable FUSE_NO_OPEN_SUPPORT");

            reply_flags |= FUSE_NO_OPEN_SUPPORT;
        }

        if init_in.flags & FUSE_PARALLEL_DIROPS > 0 {
            debug!("enable FUSE_PARALLEL_DIROPS");

            reply_flags |= FUSE_PARALLEL_DIROPS;
        }

        if init_in.flags & FUSE_HANDLE_KILLPRIV > 0 && self.mount_options.handle_killpriv {
            debug!("enable FUSE_HANDLE_KILLPRIV");

            reply_flags |= FUSE_HANDLE_KILLPRIV;
        }

        if init_in.flags & FUSE_POSIX_ACL > 0 && self.mount_options.posix_acl {
            debug!("enable FUSE_POSIX_ACL");

            reply_flags |= FUSE_POSIX_ACL;
        }

        // macFUSE uses bits 22 to 24, which are the next three flags, for other features.
        #[cfg(not(target_os = "macos"))]
        if init_in.flags & FUSE_MAX_PAGES > 0 {
            debug!("enable FUSE_MAX_PAGES");

            reply_flags |= FUSE_MAX_PAGES;
        }

        #[cfg(not(target_os = "macos"))]
        if init_in.flags & FUSE_CACHE_SYMLINKS > 0 && self.mount_options.cache_symlinks {
            debug!("enable FUSE_CACHE_SYMLINKS");

            reply_flags |= FUSE_CACHE_SYMLINKS;
        }

        #[cfg(not(target_os = "macos"))]
        if init_in.flags & FUSE_NO_OPENDIR_SUPPORT > 0 && self.mount_options.no_open_dir_support {
            debug!("enable FUSE_NO_OPENDIR_SUPPORT");

            reply_flags |= FUSE_NO_OPENDIR_SUPPORT;
        }

        #[cfg(target_os = "macos")]
        if init_in.flags & FUSE_ALLOCATE > 0 {
            debug!("enable FUSE_ALLOCATE");

            reply_flags |= FUSE_ALLOCATE;
        }

        #[cfg(target_os = "macos")]
        if init_in.flags & FUSE_EXCHANGE_DATA > 0 {
            debug!("enable FUSE_EXCHANGE_DATA");

            reply_flags |= FUSE_EXCHANGE_DATA;
        }

        #[cfg(target_os = "macos")]
        if init_in.flags & FUSE_CASE_INSENSITIVE > 0 && self.mount_options.case_insensitive {
            debug!("enable FUSE_CASE_INSENSITIVE");

            reply_flags |= FUSE_CASE_INSENSITIVE;
        }

        #[cfg(target_os = "macos")]
        if init_in.flags & FUSE_VOL_RENAME > 0 {
            debug!("enable FUSE_VOL_RENAME");

            reply_flags |= FUSE_VOL_RENAME;
        }

        #[cfg(target_os = "macos")]
        if init_in.flags & FUSE_XTIMES > 0 {
            debug!("enable FUSE_XTIMES");

            reply_flags |= FUSE_XTIMES;
        }

        // TODO: pass init_in to init, so the file system will know which flags are in use.
        // An implementation can panic before it returns its future, or when the future is dropped.
        let init = self.run_startup_call(fuse_connection, async { fs.init(request).await });
        let result = match AssertUnwindSafe(init).catch_unwind().await {
            Ok(ControlFlow::Continue(result)) => result,
            ended => {
                debug!("init panicked or the session stopped during init");
                // Linux holds other requests back until INIT has a reply, and they keep the mount
                // busy. An error lets them fail (`process_init_reply`, v6.18). FreeBSD takes an
                // error as a disconnect (`fuse_internal_init_callback`, 15.0), and the unmount
                // could not verify its mount then. Closing the device ends the wait there.
                #[cfg(target_os = "linux")]
                self.request_tasks()
                    .shared
                    .reply_eintr(request.unique)
                    .await;

                return match ended {
                    Ok(ControlFlow::Break(Some(Ok(_)))) => {
                        self.fs_initialized = true;
                        Ok(None)
                    }
                    Ok(ControlFlow::Break(Some(Err(err)))) => Err(err.into()),
                    Ok(_) => Ok(None),
                    Err(panic) => resume_unwind(panic),
                };
            }
        };
        let reply = match result {
            Err(err) => {
                let init_out_header = fuse_out_header {
                    len: FUSE_OUT_HEADER_SIZE as u32,
                    error: err.reply_code(),
                    unique: request.unique,
                };

                if let Err(err) = fuse_connection
                    .write_vectored(&[IoSlice::new(init_out_header.as_bytes())])
                    .await
                {
                    error!("write error init out data to /dev/fuse failed {}", err);
                }

                return Err(err.into());
            }

            Ok(reply) => reply,
        };
        self.fs_initialized = true;

        let (max_background, congestion_threshold) =
            resolve_background_limits(reply.max_background, reply.congestion_threshold);

        let init_out = fuse_init_out {
            major: FUSE_KERNEL_VERSION,
            minor: FUSE_KERNEL_MINOR_VERSION,
            max_readahead: init_in.max_readahead,
            flags: reply_flags,
            max_background,
            congestion_threshold,
            max_write: reply.max_write.get(),
            time_gran: DEFAULT_TIME_GRAN,
            max_pages: DEFAULT_MAX_PAGES,
            map_alignment: DEFAULT_MAP_ALIGNMENT,
            unused: [0; 8],
        };

        let init_out_size = init_out_size(init_in.major, init_in.minor);
        debug!(
            kernel_major = init_in.major,
            kernel_minor = init_in.minor,
            init_out_size,
            ?init_out,
            "fuse init out"
        );

        let frame_len = FUSE_OUT_HEADER_SIZE + init_out_size;
        let out_header = fuse_out_header {
            len: frame_len as u32,
            error: 0,
            unique: request.unique,
        };

        let written = fuse_connection
            .write_vectored(&[
                IoSlice::new(out_header.as_bytes()),
                IoSlice::new(&init_out.as_bytes()[..init_out_size]),
            ])
            .await
            .inspect_err(|err| error!("write init out data to /dev/fuse failed {}", err))?;

        // After the write, because the kernel must have taken the values, and before `ready`, where
        // a filesystem can tell the owner of the handle to read them. FreeBSD takes only the header
        // if it already gave up the session.
        if written == frame_len {
            let (proto_major, proto_minor) =
                (init_in.major, init_in.minor).min((init_out.major, init_out.minor));
            // A repeated INIT keeps the first value.
            let _ = self.connection_info.set(ConnectionInfo {
                proto_major,
                proto_minor,
                flags: init_out.flags,
                max_write: init_out.max_write,
                max_readahead: init_out.max_readahead,
                max_pages: (init_out.flags & FUSE_MAX_PAGES > 0).then_some(init_out.max_pages),
                connection_id: self.connection_id,
            });
        }

        debug!("fuse init done");

        Ok(Some(reply.max_write))
    }

    async fn handle_lookup(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let name = match get_first_null_position(data) {
            None => {
                error!("lookup body has no null, request unique {}", request.unique);

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => OsString::from_vec(data[..index].to_vec()),
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_lookup",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "lookup unique {} name {:?} in parent {}",
                request.unique, name, in_header.nodeid
            );

            match fs.lookup(request, in_header.nodeid, &name).await {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                }
                Ok(entry) => {
                    let entry_out: fuse_entry_out = entry.into();

                    debug!("lookup response {:?}", entry_out);

                    let out_header = fuse_out_header {
                        len: (FUSE_OUT_HEADER_SIZE + FUSE_ENTRY_OUT_SIZE) as u32,
                        error: 0,
                        unique: request.unique,
                    };

                    resp_sender.send2(&out_header, entry_out.as_bytes()).await;
                }
            };
        });
    }

    /// if Ok(true), quit the dispatch
    async fn handle_forget(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let forget_in = match fuse_forget_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_forget_in failed {}, request unique {}",
                    err, request.unique
                );

                // no need to reply
                return;
            }

            Ok((forget_in, _)) => forget_in,
        };

        let fs = fs.clone();

        let span = debug_span!(
            "fuse_forget",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn(span, async move {
            debug!(
                "forget unique {} inode {} nlookup {}",
                request.unique, in_header.nodeid, forget_in.nlookup
            );

            fs.forget(request, in_header.nodeid, forget_in.nlookup)
                .await
        });
    }

    async fn handle_getattr(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let getattr_in = match fuse_getattr_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_forget_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((getattr_in, _)) => getattr_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_getattr",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "getattr unique {} inode {}",
                request.unique, in_header.nodeid
            );

            let fh = if getattr_in.getattr_flags & FUSE_GETATTR_FH > 0 {
                Some(getattr_in.fh)
            } else {
                None
            };

            match fs
                .getattr(request, in_header.nodeid, fh, getattr_in.getattr_flags)
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                }
                Ok(attr) => {
                    let attr_out = fuse_attr_out {
                        attr_valid: attr.ttl.as_secs(),
                        attr_valid_nsec: attr.ttl.subsec_nanos(),
                        dummy: getattr_in.dummy,
                        attr: attr.attr.into(),
                    };

                    let out_header = fuse_out_header {
                        len: (FUSE_OUT_HEADER_SIZE + FUSE_ATTR_OUT_SIZE) as u32,
                        error: 0,
                        unique: request.unique,
                    };

                    resp_sender.send2(&out_header, attr_out.as_bytes()).await;
                }
            };
        });
    }

    async fn handle_setattr(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let setattr_in = match fuse_setattr_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_setattr_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((setattr_in, _)) => setattr_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_setattr",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            let set_attr = SetAttr::from(&setattr_in);

            let fh = if setattr_in.valid & FATTR_FH > 0 {
                Some(setattr_in.fh)
            } else {
                None
            };

            debug!(
                "setattr unique {} inode {} set_attr {:?}",
                request.unique, in_header.nodeid, set_attr
            );

            match fs.setattr(request, in_header.nodeid, fh, set_attr).await {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                }
                Ok(attr) => {
                    let attr_out: fuse_attr_out = attr.into();

                    let out_header = fuse_out_header {
                        len: (FUSE_OUT_HEADER_SIZE + FUSE_ATTR_OUT_SIZE) as u32,
                        error: 0,
                        unique: request.unique,
                    };

                    resp_sender.send2(&out_header, attr_out.as_bytes()).await;
                }
            };
        });
    }

    async fn handle_readlink(&mut self, request: Request, in_header: fuse_in_header, fs: &Arc<FS>) {
        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_readlink",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "readlink unique {} inode {}",
                request.unique, in_header.nodeid
            );

            match fs.readlink(request, in_header.nodeid).await {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                }
                Ok(data) => {
                    let out_header = fuse_out_header {
                        len: (FUSE_OUT_HEADER_SIZE + data.data.len()) as u32,
                        error: 0,
                        unique: request.unique,
                    };

                    resp_sender.send2(&out_header, &data.data).await;
                }
            };
        });
    }

    async fn handle_symlink(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        mut data: &[u8],
        fs: &Arc<FS>,
    ) {
        let (name, first_null_index) = match get_first_null_position(data) {
            None => {
                error!("symlink has no null, request unique {}", request.unique);

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => (OsString::from_vec(data[..index].to_vec()), index),
        };

        data = &data[first_null_index + 1..];

        let link_name = match get_first_null_position(data) {
            None => {
                error!(
                    "symlink has no second null, request unique {}",
                    request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => OsString::from_vec(data[..index].to_vec()),
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_symlink",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "symlink unique {} parent {} name {:?} link {:?}",
                request.unique, in_header.nodeid, name, link_name
            );

            match fs
                .symlink(request, in_header.nodeid, &name, &link_name)
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                }

                Ok(entry) => {
                    let entry_out: fuse_entry_out = entry.into();

                    let out_header = fuse_out_header {
                        len: (FUSE_OUT_HEADER_SIZE + FUSE_ENTRY_OUT_SIZE) as u32,
                        error: 0,
                        unique: request.unique,
                    };

                    resp_sender.send2(&out_header, entry_out.as_bytes()).await;
                }
            };
        });
    }

    async fn handle_mknod(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let (mknod_in, data) = match fuse_mknod_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_mknod_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok(r) => r,
        };

        let name = match get_first_null_position(data) {
            None => {
                error!(
                    "fuse_mknod_in body doesn't have null, request unique {}",
                    request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => OsString::from_vec(data[..index].to_vec()),
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_mknod",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "mknod unique {} parent {} name {:?} {:?}",
                request.unique, in_header.nodeid, name, mknod_in
            );

            match fs
                .mknod(
                    request,
                    in_header.nodeid,
                    &name,
                    mknod_in.mode,
                    mknod_in.rdev,
                    mknod_in.umask,
                )
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                }

                Ok(entry) => {
                    let entry_out: fuse_entry_out = entry.into();

                    let out_header = fuse_out_header {
                        len: (FUSE_OUT_HEADER_SIZE + FUSE_ENTRY_OUT_SIZE) as u32,
                        error: 0,
                        unique: request.unique,
                    };

                    resp_sender.send2(&out_header, entry_out.as_bytes()).await;
                }
            }
        });
    }

    async fn handle_mkdir(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let (mkdir_in, data) = match fuse_mkdir_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_mkdir_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok(r) => r,
        };

        let name = match get_first_null_position(data) {
            None => {
                error!(
                    "deserialize fuse_mkdir_in doesn't have null unique {}",
                    request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => OsString::from_vec(data[..index].to_vec()),
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_mkdir",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "mkdir unique {} parent {} name {:?} {:?}",
                request.unique, in_header.nodeid, name, mkdir_in
            );

            match fs
                .mkdir(
                    request,
                    in_header.nodeid,
                    &name,
                    mkdir_in.mode,
                    mkdir_in.umask,
                )
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                }

                Ok(entry) => {
                    let entry_out: fuse_entry_out = entry.into();

                    let out_header = fuse_out_header {
                        len: (FUSE_OUT_HEADER_SIZE + FUSE_ENTRY_OUT_SIZE) as u32,
                        error: 0,
                        unique: request.unique,
                    };

                    resp_sender.send2(&out_header, entry_out.as_bytes()).await;
                }
            }
        });
    }

    async fn handle_unlink(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let name = match get_first_null_position(data) {
            None => {
                error!(
                    "unlink body doesn't have null, request unique {}",
                    request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => OsString::from_vec(data[..index].to_vec()),
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_unlink",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "unlink unique {} parent {} name {:?}",
                request.unique, in_header.nodeid, name
            );

            let resp_value = if let Err(err) = fs.unlink(request, in_header.nodeid, &name).await {
                err.reply_code()
            } else {
                0
            };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp_value,
                unique: request.unique,
            };

            let _ = resp_sender.send1(&out_header).await;
        });
    }

    async fn handle_rmdir(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let name = match get_first_null_position(data) {
            None => {
                error!(
                    "rmdir body doesn't have null, request unique {}",
                    request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => OsString::from_vec(data[..index].to_vec()),
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_rmdir",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "rmdir unique {} parent {} name {:?}",
                request.unique, in_header.nodeid, name
            );

            let resp_value = if let Err(err) = fs.rmdir(request, in_header.nodeid, &name).await {
                err.reply_code()
            } else {
                0
            };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp_value,
                unique: request.unique,
            };

            let _ = resp_sender.send1(&out_header).await;
        });
    }

    async fn handle_rename(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let (rename_in, data) = match fuse_rename_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_rename_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok(r) => r,
        };

        let (name, first_null_index) = match get_first_null_position(data) {
            None => {
                error!(
                    "fuse_rename_in body doesn't have null, request unique {}",
                    request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => (OsString::from_vec(data[..index].to_vec()), index),
        };

        let data = &data[first_null_index + 1..];

        let new_name = match get_first_null_position(data) {
            None => {
                error!(
                    "fuse_rename_in body doesn't have null, request unique {}",
                    request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => OsString::from_vec(data[..index].to_vec()),
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_rename",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid,
            newdir = rename_in.newdir,
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "rename unique {} parent {} name {:?} new parent {} new name {:?}",
                request.unique, in_header.nodeid, name, rename_in.newdir, new_name
            );

            let resp_value = if let Err(err) = fs
                .rename(
                    request,
                    in_header.nodeid,
                    &name,
                    rename_in.newdir,
                    &new_name,
                )
                .await
            {
                err.reply_code()
            } else {
                0
            };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp_value,
                unique: request.unique,
            };

            let _ = resp_sender.send1(&out_header).await;
        });
    }

    async fn handle_link(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let (link_in, data) = match fuse_link_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_link_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((link_in, data)) => (link_in, data),
        };

        let name = match get_first_null_position(data) {
            None => {
                error!(
                    "fuse_link_in body doesn't have null, request unique {}",
                    request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => OsString::from_vec(data[..index].to_vec()),
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_link",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid,
            oldnodeid = link_in.oldnodeid,
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "link unique {} inode {} new parent {} new name {:?}",
                request.unique, link_in.oldnodeid, in_header.nodeid, name
            );

            match fs
                .link(request, link_in.oldnodeid, in_header.nodeid, &name)
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                }

                Ok(entry) => {
                    let entry_out: fuse_entry_out = entry.into();

                    let out_header = fuse_out_header {
                        len: (FUSE_OUT_HEADER_SIZE + FUSE_ENTRY_OUT_SIZE) as u32,
                        error: 0,
                        unique: request.unique,
                    };

                    resp_sender.send2(&out_header, entry_out.as_bytes()).await;
                }
            }
        });
    }

    async fn handle_open(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let open_in = match fuse_open_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_open_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((open_in, _)) => open_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_open",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "open unique {} inode {} flags {}",
                request.unique, in_header.nodeid, open_in.flags
            );

            let opened = match fs.open(request, in_header.nodeid, open_in.flags).await {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(opened) => opened,
            };

            let open_out: fuse_open_out = opened.into();

            let out_header = fuse_out_header {
                len: (FUSE_OUT_HEADER_SIZE + FUSE_OPEN_OUT_SIZE) as u32,
                error: 0,
                unique: request.unique,
            };

            resp_sender.send2(&out_header, open_out.as_bytes()).await;
        });
    }

    async fn handle_read(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let read_in = match fuse_read_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_read_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((read_in, _)) => read_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_read",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "read unique {} inode {} {:?}",
                request.unique, in_header.nodeid, read_in
            );

            let mut reply_data = match fs
                .read(
                    request,
                    in_header.nodeid,
                    read_in.fh,
                    read_in.offset,
                    read_in.size,
                )
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(reply_data) => reply_data.data,
            };

            if reply_data.len() > read_in.size as _ {
                reply_data.truncate(read_in.size as _);
            }

            let out_header = fuse_out_header {
                len: (FUSE_OUT_HEADER_SIZE + reply_data.len()) as u32,
                error: 0,
                unique: request.unique,
            };

            resp_sender.send2(&out_header, &reply_data).await;
        });
    }

    async fn handle_write(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let (write_in, data) = match fuse_write_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_write_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok(r) => r,
        };

        if write_in.size as usize != data.len() {
            error!(
                unique = request.unique,
                expected = write_in.size,
                actual = data.len(),
                "fuse_write_in body len is invalid"
            );

            self.response_sender()
                .send_err(&request, libc::EINVAL.into())
                .await;

            return;
        }

        let data = data.to_vec();

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_write",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "write unique {} inode {} {:?}",
                request.unique, in_header.nodeid, write_in
            );

            let reply_write = match fs
                .write(
                    request,
                    in_header.nodeid,
                    write_in.fh,
                    write_in.offset,
                    &data,
                    write_in.write_flags,
                    write_in.flags,
                )
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(reply_write) => reply_write,
            };

            let write_out: fuse_write_out = reply_write.into();

            let out_header = fuse_out_header {
                len: (FUSE_OUT_HEADER_SIZE + FUSE_WRITE_OUT_SIZE) as u32,
                error: 0,
                unique: request.unique,
            };

            resp_sender.send2(&out_header, write_out.as_bytes()).await;
        });
    }

    async fn handle_statfs(&mut self, request: Request, in_header: fuse_in_header, fs: &Arc<FS>) {
        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_statfs",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "statfs unique {} inode {}",
                request.unique, in_header.nodeid
            );

            let fs_stat = match fs.statfs(request, in_header.nodeid).await {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(fs_stat) => fs_stat,
            };

            let statfs_out: fuse_statfs_out = fs_stat.into();

            let out_header = fuse_out_header {
                len: (FUSE_OUT_HEADER_SIZE + FUSE_STATFS_OUT_SIZE) as u32,
                error: 0,
                unique: request.unique,
            };

            let _ = resp_sender.send2(&out_header, statfs_out.as_bytes()).await;
        });
    }

    async fn handle_release(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let release_in = match fuse_release_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_release_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((release_in, _)) => release_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_release",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            let flush = release_in.release_flags & FUSE_RELEASE_FLUSH > 0;

            debug!(
                "release unique {} inode {} fh {} flags {} lock_owner {} flush {}",
                request.unique,
                in_header.nodeid,
                release_in.fh,
                release_in.flags,
                release_in.lock_owner,
                flush
            );

            let resp_value = if let Err(err) = fs
                .release(
                    request,
                    in_header.nodeid,
                    release_in.fh,
                    release_in.flags,
                    release_in.lock_owner,
                    flush,
                )
                .await
            {
                err.reply_code()
            } else {
                0
            };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp_value,
                unique: request.unique,
            };

            let _ = resp_sender.send1(&out_header).await;
        });
    }

    async fn handle_fsync(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let fsync_in = match fuse_fsync_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_fsync_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((fsync_in, _)) => fsync_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_fsync",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            let data_sync = fsync_in.fsync_flags & 1 > 0;

            debug!(
                "fsync unique {} inode {} fh {} data_sync {}",
                request.unique, in_header.nodeid, fsync_in.fh, data_sync
            );

            let resp_value = if let Err(err) = fs
                .fsync(request, in_header.nodeid, fsync_in.fh, data_sync)
                .await
            {
                err.reply_code()
            } else {
                0
            };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp_value,
                unique: request.unique,
            };

            let _ = resp_sender.send1(&out_header).await;
        });
    }

    async fn handle_setxattr(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let (setxattr_in, data) = match fuse_setxattr_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_setxattr_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok(r) => r,
        };

        let (name, first_null_index) = match get_first_null_position(data) {
            None => {
                error!(
                    "fuse_setxattr_in body has no null, request unique {}",
                    request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => (OsString::from_vec(data[..index].to_vec()), index),
        };

        let data = &data[first_null_index + 1..];

        // setxattr "size" field specifies size of only "Value" part of data
        if setxattr_in.size as usize != data.len() {
            error!(
                "fuse_setxattr_in value field data length is not right, request unique {} setxattr_in.size={} data.len={}",
                request.unique,
                setxattr_in.size,
                data.len()
            );

            self.response_sender()
                .send_err(&request, libc::EINVAL.into())
                .await;

            return;
        }

        let data = data.to_vec();

        #[cfg(target_os = "macos")]
        let position = setxattr_in.position;
        #[cfg(not(target_os = "macos"))]
        let position = 0;

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_setxattr",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "setxattr unique {} inode {}",
                request.unique, in_header.nodeid
            );

            let resp_value = if let Err(err) = fs
                .setxattr(
                    request,
                    in_header.nodeid,
                    &name,
                    &data,
                    setxattr_in.flags,
                    position,
                )
                .await
            {
                err.reply_code()
            } else {
                0
            };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp_value,
                unique: request.unique,
            };

            let _ = resp_sender.send1(&out_header).await;
        });
    }

    async fn handle_getxattr(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let (getxattr_in, data) = match fuse_getxattr_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_getxattr_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok(r) => r,
        };

        let name = match get_first_null_position(data) {
            None => {
                error!("fuse_getxattr_in body has no null {}", request.unique);

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => OsString::from_vec(data[..index].to_vec()),
        };

        #[cfg(target_os = "macos")]
        let position = getxattr_in.position;
        #[cfg(not(target_os = "macos"))]
        let position = 0;

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_getxattr",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "getxattr unique {} inode {}",
                request.unique, in_header.nodeid
            );

            let xattr = match fs
                .getxattr(request, in_header.nodeid, &name, getxattr_in.size, position)
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(xattr) => xattr,
            };

            if !xattr_reply_fits(getxattr_in.size, &xattr) {
                error!(
                    unique = request.unique,
                    size = getxattr_in.size,
                    data_len = ?xattr_data_len(&xattr),
                    "getxattr reply does not fit the requested size, replying EIO"
                );

                resp_sender.send_err(&request, libc::EIO.into()).await;
                return;
            }

            match xattr {
                ReplyXAttr::Size(size) => {
                    let getxattr_out = fuse_getxattr_out { size, _padding: 0 };

                    let out_header = fuse_out_header {
                        len: (FUSE_OUT_HEADER_SIZE + FUSE_GETXATTR_OUT_SIZE) as u32,
                        error: 0,
                        unique: request.unique,
                    };

                    resp_sender
                        .send2(&out_header, getxattr_out.as_bytes())
                        .await;
                }

                ReplyXAttr::Data(xattr_data) => {
                    let out_header = fuse_out_header {
                        len: (FUSE_OUT_HEADER_SIZE + xattr_data.len()) as u32,
                        error: 0,
                        unique: request.unique,
                    };
                    resp_sender.send2(&out_header, &xattr_data).await;
                }
            };
        });
    }

    async fn handle_listxattr(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let listxattr_in = match fuse_getxattr_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_getxattr_in in listxattr failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((listxattr_in, _)) => listxattr_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_listxattr",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "listxattr unique {} inode {} size {}",
                request.unique, in_header.nodeid, listxattr_in.size
            );

            let xattr = match fs
                .listxattr(request, in_header.nodeid, listxattr_in.size)
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(xattr) => xattr,
            };

            if !xattr_reply_fits(listxattr_in.size, &xattr) {
                error!(
                    unique = request.unique,
                    size = listxattr_in.size,
                    data_len = ?xattr_data_len(&xattr),
                    "listxattr reply does not fit the requested size, replying EIO"
                );

                resp_sender.send_err(&request, libc::EIO.into()).await;
                return;
            }

            match xattr {
                ReplyXAttr::Size(size) => {
                    let getxattr_out = fuse_getxattr_out { size, _padding: 0 };

                    let out_header = fuse_out_header {
                        len: (FUSE_OUT_HEADER_SIZE + FUSE_GETXATTR_OUT_SIZE) as u32,
                        error: 0,
                        unique: request.unique,
                    };

                    resp_sender
                        .send2(&out_header, getxattr_out.as_bytes())
                        .await;
                }

                ReplyXAttr::Data(xattr_data) => {
                    let out_header = fuse_out_header {
                        len: (FUSE_OUT_HEADER_SIZE + xattr_data.len()) as u32,
                        error: 0,
                        unique: request.unique,
                    };

                    resp_sender.send2(&out_header, &xattr_data).await;
                }
            };
        });
    }

    async fn handle_removexattr(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let name = match get_first_null_position(data) {
            None => {
                error!(
                    "fuse removexattr body has no null, request unique {}",
                    request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => OsString::from_vec(data[..index].to_vec()),
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_removexattr",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "removexattr unique {} inode {}",
                request.unique, in_header.nodeid
            );

            let resp_value =
                if let Err(err) = fs.removexattr(request, in_header.nodeid, &name).await {
                    err.reply_code()
                } else {
                    0
                };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp_value,
                unique: request.unique,
            };

            let _ = resp_sender.send1(&out_header).await;
        });
    }

    async fn handle_flush(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let flush_in = match fuse_flush_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_flush_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((flush_in, _)) => flush_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_flush",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "flush unique {} inode {} fh {} lock_owner {}",
                request.unique, in_header.nodeid, flush_in.fh, flush_in.lock_owner
            );

            let resp_value = if let Err(err) = fs
                .flush(request, in_header.nodeid, flush_in.fh, flush_in.lock_owner)
                .await
            {
                err.reply_code()
            } else {
                0
            };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp_value,
                unique: request.unique,
            };

            resp_sender.send1(&out_header).await;
        });
    }

    async fn handle_opendir(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let open_in = match fuse_open_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_open_in in opendir failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((open_in, _)) => open_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_opendir",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "opendir unique {} inode {} flags {}",
                request.unique, in_header.nodeid, open_in.flags
            );

            let reply_open = match fs.opendir(request, in_header.nodeid, open_in.flags).await {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(reply_open) => reply_open,
            };

            let open_out: fuse_open_out = reply_open.into();

            let out_header = fuse_out_header {
                len: (FUSE_OUT_HEADER_SIZE + FUSE_OPEN_OUT_SIZE) as u32,
                error: 0,
                unique: request.unique,
            };

            let _ = resp_sender.send2(&out_header, open_out.as_bytes()).await;
        });
    }

    async fn handle_readdir(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        if self.mount_options.force_readdir_plus {
            self.response_sender()
                .send_err(&request, libc::ENOSYS.into())
                .await;

            return;
        }

        let read_in = match fuse_read_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_read_in in readdir failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;
                return;
            }

            Ok((read_in, _)) => read_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_readdir",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "readdir unique {} inode {} fh {} offset {}",
                request.unique, in_header.nodeid, read_in.fh, read_in.offset
            );

            let reply_readdir = match fs
                .readdir(request, in_header.nodeid, read_in.fh, read_in.offset)
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(reply_readdir) => reply_readdir,
            };

            let max_size = read_in.size as usize;

            let mut entry_data = Vec::with_capacity(max_size);

            let entries = reply_readdir.entries;
            let mut entries = pin!(entries);

            while let Some(entry) = entries.next().await {
                let entry = match entry {
                    Err(err) => {
                        resp_sender.send_err(&request, err).await;
                        return;
                    }

                    Ok(entry) => entry,
                };

                let name = &entry.name;

                let dir_entry_size = FUSE_DIRENT_SIZE + name.len();

                let padding_size = get_padding_size(dir_entry_size);

                // the padding is sent too, so it must fit as well
                if !dir_entry_fits(entry_data.len(), dir_entry_size, max_size) {
                    break;
                }

                let dir_entry = fuse_dirent {
                    ino: entry.inode,
                    off: entry.offset,
                    namelen: name.len() as u32,
                    // learn from fuse-rs and golang bazil.org fuse DirentType
                    r#type: mode_from_kind_and_perm(entry.kind, 0) >> 12,
                };

                dir_entry.write_to_io(&mut entry_data).unwrap();

                entry_data.extend_from_slice(name.as_bytes());

                // padding
                entry_data.resize(entry_data.len() + padding_size, 0);
            }

            let out_header = fuse_out_header {
                len: (FUSE_OUT_HEADER_SIZE + entry_data.len()) as u32,
                error: 0,
                unique: request.unique,
            };

            let _ = resp_sender.send2(&out_header, &entry_data).await;
        });
    }

    async fn handle_releasedir(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let release_in = match fuse_release_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_release_in in releasedir failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((release_in, _)) => release_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_releasedir",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "releasedir unique {} inode {} fh {} flags {}",
                request.unique, in_header.nodeid, release_in.fh, release_in.flags
            );

            let resp_value = if let Err(err) = fs
                .releasedir(request, in_header.nodeid, release_in.fh, release_in.flags)
                .await
            {
                err.reply_code()
            } else {
                0
            };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp_value,
                unique: request.unique,
            };

            let _ = resp_sender.send1(&out_header).await;
        });
    }

    async fn handle_fsyncdir(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let fsync_in = match fuse_fsync_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_fsync_in in fsyncdir failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((fsync_in, _)) => fsync_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_fsyncdir",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            let data_sync = fsync_in.fsync_flags & 1 > 0;

            debug!(
                "fsyncdir unique {} inode {} fh {} data_sync {}",
                request.unique, in_header.nodeid, fsync_in.fh, data_sync
            );

            let resp_value = if let Err(err) = fs
                .fsyncdir(request, in_header.nodeid, fsync_in.fh, data_sync)
                .await
            {
                err.reply_code()
            } else {
                0
            };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp_value,
                unique: request.unique,
            };

            resp_sender.send1(&out_header).await;
        });
    }

    #[cfg(feature = "file-lock")]
    async fn handle_getlk(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let getlk_in = match fuse_lk_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_lk_in in getlk failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((getlk_in, _)) => getlk_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_getlk",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "getlk unique {} inode {} {:?}",
                request.unique, in_header.nodeid, getlk_in
            );

            let reply_lock = match fs
                .getlk(
                    request,
                    in_header.nodeid,
                    getlk_in.fh,
                    getlk_in.owner,
                    getlk_in.lk.start,
                    getlk_in.lk.end,
                    getlk_in.lk.r#type,
                    getlk_in.lk.pid,
                )
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(reply_lock) => reply_lock,
            };

            let getlk_out: fuse_lk_out = reply_lock.into();

            let out_header = fuse_out_header {
                len: (FUSE_OUT_HEADER_SIZE + FUSE_LK_OUT_SIZE) as u32,
                error: 0,
                unique: request.unique,
            };

            resp_sender.send2(&out_header, getlk_out.as_bytes()).await;
        });
    }

    #[cfg(feature = "file-lock")]
    async fn handle_setlk(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        block: bool,
        fs: &Arc<FS>,
    ) {
        let setlk_in = match fuse_lk_in::read_from_prefix(data) {
            Err(err) => {
                let opcode = if block {
                    fuse_opcode::FUSE_SETLKW
                } else {
                    fuse_opcode::FUSE_SETLK
                };

                error!(
                    "deserialize fuse_lk_in in {:?} failed {}, request unique {}",
                    opcode, err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((setlk_in, _)) => setlk_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_setlk",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid,
            block,
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "setlk unique {} inode {} block {} {:?}",
                request.unique, in_header.nodeid, block, setlk_in
            );

            let resp = if let Err(err) = fs
                .setlk(
                    request,
                    in_header.nodeid,
                    setlk_in.fh,
                    setlk_in.owner,
                    setlk_in.lk.start,
                    setlk_in.lk.end,
                    setlk_in.lk.r#type,
                    setlk_in.lk.pid,
                    block,
                )
                .await
            {
                err.reply_code()
            } else {
                0
            };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp,
                unique: request.unique,
            };

            let _ = resp_sender.send1(&out_header).await;
        });
    }

    async fn handle_access(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let access_in = match fuse_access_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_access_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((access_in, _)) => access_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_access",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "access unique {} inode {} mask {}",
                request.unique, in_header.nodeid, access_in.mask
            );

            let resp_value =
                if let Err(err) = fs.access(request, in_header.nodeid, access_in.mask).await {
                    err.reply_code()
                } else {
                    0
                };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp_value,
                unique: request.unique,
            };

            debug!("access response {}", resp_value);

            let _ = resp_sender.send1(&out_header).await;
        });
    }

    async fn handle_create(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let (create_in, data) = match fuse_create_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_create_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok(r) => r,
        };

        let name = match get_first_null_position(data) {
            None => {
                error!(
                    "fuse_create_in body has no null, request unique {}",
                    request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => OsString::from_vec(data[..index].to_vec()),
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_create",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "create unique {} parent {} name {:?} mode {} flags {}",
                request.unique, in_header.nodeid, name, create_in.mode, create_in.flags
            );

            let created = match fs
                .create(
                    request,
                    in_header.nodeid,
                    &name,
                    create_in.mode,
                    create_in.flags,
                    create_in.umask,
                )
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(created) => created,
            };

            let (entry_out, open_out): (fuse_entry_out, fuse_open_out) = created.into();

            let out_header = fuse_out_header {
                len: (FUSE_OUT_HEADER_SIZE + FUSE_ENTRY_OUT_SIZE + FUSE_OPEN_OUT_SIZE) as u32,
                error: 0,
                unique: request.unique,
            };

            let _ = resp_sender
                .send3(&out_header, entry_out.as_bytes(), open_out.as_bytes())
                .await;
        });
    }

    async fn handle_interrupt(&mut self, request: Request, data: &[u8], fs: &Arc<FS>) {
        let interrupt_in = match fuse_interrupt_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_interrupt_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((interrupt_in, _)) => interrupt_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_interrupt",
            unique = request.unique,
            pid = request.pid,
            interrupt_unique = interrupt_in.unique,
        );
        self.spawn(span, async move {
            debug!(
                "interrupt_in unique {} interrupt unique {}",
                request.unique, interrupt_in.unique
            );

            let resp_value = match fs.interrupt(request, interrupt_in.unique).await {
                // FreeBSD 15 fuse_interrupt_callback rejects a success reply. Replies are optional.
                #[cfg(target_os = "freebsd")]
                Ok(()) => return,
                #[cfg(not(target_os = "freebsd"))]
                Ok(()) => 0,
                Err(err) => err.reply_code(),
            };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp_value,
                unique: request.unique,
            };

            #[cfg(target_os = "freebsd")]
            resp_sender.send_interrupt_reply(&out_header).await;
            #[cfg(not(target_os = "freebsd"))]
            resp_sender.send1(&out_header).await;
        });
    }

    async fn handle_bmap(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let bmap_in = match fuse_bmap_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_bmap_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((bmap_in, _)) => bmap_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_bmap",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "bmap unique {} inode {} block size {} idx {}",
                request.unique, in_header.nodeid, bmap_in.blocksize, bmap_in.block
            );

            let reply_bmap = match fs
                .bmap(request, in_header.nodeid, bmap_in.blocksize, bmap_in.block)
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(reply_bmap) => reply_bmap,
            };

            let bmap_out: fuse_bmap_out = reply_bmap.into();

            let out_header = fuse_out_header {
                len: (FUSE_OUT_HEADER_SIZE + FUSE_BMAP_OUT_SIZE) as u32,
                error: 0,
                unique: request.unique,
            };

            let _ = resp_sender.send2(&out_header, bmap_out.as_bytes()).await;
        });
    }

    async fn handle_poll(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let poll_in = match fuse_poll_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_poll_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((poll_in, _)) => poll_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let notify = self.get_notify();

        let span = debug_span!(
            "fuse_poll",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "poll unique {} inode {} {:?}",
                request.unique, in_header.nodeid, poll_in
            );

            let kh = if poll_in.flags & FUSE_POLL_SCHEDULE_NOTIFY > 0 {
                Some(poll_in.kh)
            } else {
                None
            };

            let reply_poll = match fs
                .poll(
                    request,
                    in_header.nodeid,
                    poll_in.fh,
                    kh,
                    poll_in.flags,
                    poll_in.events,
                    &notify,
                )
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(reply_poll) => reply_poll,
            };

            let poll_out: fuse_poll_out = reply_poll.into();

            let out_header = fuse_out_header {
                len: (FUSE_OUT_HEADER_SIZE + FUSE_POLL_OUT_SIZE) as u32,
                error: 0,
                unique: request.unique,
            };

            let _ = resp_sender.send2(&out_header, poll_out.as_bytes()).await;
        });
    }

    async fn handle_notify_reply(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let (notify_retrieve_in, data) = match fuse_notify_retrieve_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_notify_retrieve_in failed {}, request unique {}",
                    err, request.unique
                );

                // no need to reply
                return;
            }

            Ok(r) => r,
        };

        if data.len() < notify_retrieve_in.size as usize {
            error!(
                "fuse_notify_retrieve unique {} data size is not right",
                request.unique
            );

            // no need to reply
            return;
        }

        let data = data[..notify_retrieve_in.size as usize].to_vec();

        let fs = fs.clone();

        let span = debug_span!(
            "fuse_notify_reply",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn(span, async move {
            if let Err(err) = fs
                .notify_reply(
                    request,
                    in_header.nodeid,
                    notify_retrieve_in.offset,
                    data.into(),
                )
                .await
            {
                // The kernel ended this request when the session read it. The `retrieve` caller
                // chose its number, so a reply could fail an unrelated request.
                warn!(
                    %err,
                    unique = request.unique,
                    nodeid = in_header.nodeid,
                    "notify_reply failed"
                );
            }
        });
    }

    async fn handle_batch_forget(
        &mut self,
        request: Request,
        _in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let (batch_forget_in, data) = match fuse_batch_forget_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_batch_forget_in failed {}, request unique {}",
                    err, request.unique
                );

                // no need to reply
                return;
            }

            Ok(r) => r,
        };

        let Some(inodes) = parse_batch_forget_entries(batch_forget_in.count, data) else {
            error!(
                "fuse_forget_one count != fuse_batch_forget_in.count, request unique {}",
                request.unique
            );

            return;
        };

        let fs = fs.clone();

        let span = debug_span!(
            "fuse_batch_forget",
            unique = request.unique,
            pid = request.pid,
            count = inodes.len(),
        );
        self.spawn(span, async move {
            debug!("batch_forget unique {} inodes {:?}", request.unique, inodes);

            fs.batch_forget(request, &inodes).await
        });
    }

    async fn handle_fallocate(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let fallocate_in: fuse_fallocate_in = match fuse_fallocate_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_fallocate_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((fallocate_in, _)) => fallocate_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_fallocate",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "fallocate unique {} inode {} {:?}",
                request.unique, in_header.nodeid, fallocate_in
            );

            let resp_value = if let Err(err) = fs
                .fallocate(
                    request,
                    in_header.nodeid,
                    fallocate_in.fh,
                    fallocate_in.offset,
                    fallocate_in.length,
                    fallocate_in.mode,
                )
                .await
            {
                err.reply_code()
            } else {
                0
            };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp_value,
                unique: request.unique,
            };

            resp_sender.send1(&out_header).await;
        });
    }

    async fn handle_readdirplus(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let readdirplus_in: fuse_read_in = match fuse_read_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_read_in in readdirplus failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((readdirplus_in, _)) => readdirplus_in,
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_readdirplus",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "readdirplus unique {} parent {} {:?}",
                request.unique, in_header.nodeid, readdirplus_in
            );

            let directory_plus = match fs
                .readdirplus(
                    request,
                    in_header.nodeid,
                    readdirplus_in.fh,
                    readdirplus_in.offset,
                    readdirplus_in.lock_owner,
                )
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(directory_plus) => directory_plus,
            };

            let max_size = readdirplus_in.size as usize;

            let mut entry_data = Vec::with_capacity(max_size);

            let entries = directory_plus.entries;
            let mut entries = pin!(entries);

            // `ReplyDirectoryPlus::on_unsent` relies on this loop: it polls again only after it packed
            // the entry before, and nothing waits between the last poll and the write.
            while let Some(entry) = entries.next().await {
                let entry = match entry {
                    Err(err) => {
                        resp_sender.send_err(&request, err).await;
                        return;
                    }

                    Ok(entry) => entry,
                };

                let name = &entry.name;

                let dir_entry_size = FUSE_DIRENTPLUS_SIZE + name.len();

                let padding_size = get_padding_size(dir_entry_size);

                // the padding is sent too, so it must fit as well
                if !dir_entry_fits(entry_data.len(), dir_entry_size, max_size) {
                    break;
                }

                let attr = entry.attr;

                let dir_entry = fuse_direntplus {
                    entry_out: fuse_entry_out {
                        nodeid: attr.ino,
                        generation: entry.generation,
                        entry_valid: entry.entry_ttl.as_secs(),
                        attr_valid: entry.attr_ttl.as_secs(),
                        entry_valid_nsec: entry.entry_ttl.subsec_nanos(),
                        attr_valid_nsec: entry.attr_ttl.subsec_nanos(),
                        attr: attr.into(),
                    },
                    dirent: fuse_dirent {
                        ino: entry.inode,
                        off: entry.offset,
                        namelen: name.len() as u32,
                        // learn from fuse-rs and golang bazil.org fuse DirentType
                        r#type: mode_from_kind_and_perm(entry.kind, 0) >> 12,
                    },
                };

                dir_entry.write_to_io(&mut entry_data).unwrap();

                entry_data.extend_from_slice(name.as_bytes());

                // padding
                entry_data.resize(entry_data.len() + padding_size, 0);
            }

            let out_header = fuse_out_header {
                len: (FUSE_OUT_HEADER_SIZE + entry_data.len()) as u32,
                error: 0,
                unique: request.unique,
            };

            resp_sender.send2(&out_header, &entry_data).await;
        });
    }

    async fn handle_rename2(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let (rename2_in, data) = match fuse_rename2_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_rename2_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok(r) => r,
        };

        let (old_name, index) = match get_first_null_position(data) {
            None => {
                error!(
                    "fuse_rename2_in body doesn't have null, request unique {}",
                    request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => (OsString::from_vec(data[..index].to_vec()), index),
        };

        let data = &data[index + 1..];

        let new_name = match get_first_null_position(data) {
            None => {
                error!(
                    "fuse_rename2_in body doesn't have second null, request unique {}",
                    request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Some(index) => OsString::from_vec(data[..index].to_vec()),
        };

        let resp_sender = self.response_sender().clone();
        let fs = fs.clone();

        let span = debug_span!(
            "fuse_rename2",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid,
            newdir = rename2_in.newdir,
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "rename2 unique {} parent {} name {:?} new parent {} new name {:?} flags {}",
                request.unique,
                in_header.nodeid,
                old_name,
                rename2_in.newdir,
                new_name,
                rename2_in.flags
            );

            let resp_value = if let Err(err) = fs
                .rename2(
                    request,
                    in_header.nodeid,
                    &old_name,
                    rename2_in.newdir,
                    &new_name,
                    rename2_in.flags,
                )
                .await
            {
                err.reply_code()
            } else {
                0
            };

            let out_header = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: resp_value,
                unique: request.unique,
            };

            resp_sender.send1(&out_header).await;
        });
    }

    async fn handle_lseek(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let resp_sender = self.response_sender().clone();

        let lseek_in = match fuse_lseek_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_lseek_in failed {}, request unique {}",
                    err, request.unique
                );
                resp_sender.send_err(&request, libc::EINVAL.into()).await;
                return;
            }

            Ok((lseek_in, _)) => lseek_in,
        };

        let fs = fs.clone();

        let span = debug_span!(
            "fuse_lseek",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "lseek unique {} inode {} {:?}",
                request.unique, in_header.nodeid, lseek_in
            );

            let reply_lseek = match fs
                .lseek(
                    request,
                    in_header.nodeid,
                    lseek_in.fh,
                    lseek_in.offset,
                    lseek_in.whence,
                )
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(reply_lseek) => reply_lseek,
            };

            let lseek_out: fuse_lseek_out = reply_lseek.into();

            let out_header = fuse_out_header {
                len: (FUSE_OUT_HEADER_SIZE + FUSE_LSEEK_OUT_SIZE) as u32,
                error: 0,
                unique: request.unique,
            };
            resp_sender.send2(&out_header, lseek_out.as_bytes()).await;
        });
    }

    async fn handle_copy_file_range(
        &mut self,
        request: Request,
        in_header: fuse_in_header,
        data: &[u8],
        fs: &Arc<FS>,
    ) {
        let resp_sender = self.response_sender().clone();

        let copy_file_range_in = match fuse_copy_file_range_in::read_from_prefix(data) {
            Err(err) => {
                error!(
                    "deserialize fuse_copy_file_range_in failed {}, request unique {}",
                    err, request.unique
                );

                self.response_sender()
                    .send_err(&request, libc::EINVAL.into())
                    .await;

                return;
            }

            Ok((copy_file_range_in, _)) => copy_file_range_in,
        };

        let fs = fs.clone();
        // The reply carries the copied count in a u32.
        let length = copy_file_range_in.len.min(u64::from(u32::MAX));

        let span = debug_span!(
            "fuse_copy_file_range",
            unique = request.unique,
            pid = request.pid,
            nodeid = in_header.nodeid
        );
        self.spawn_reply(request.unique, span, async move {
            debug!(
                "reply_copy_file_range unique {} inode {} {:?}",
                request.unique, in_header.nodeid, copy_file_range_in
            );

            let reply_copy_file_range = match fs
                .copy_file_range(
                    request,
                    in_header.nodeid,
                    copy_file_range_in.fh_in,
                    copy_file_range_in.off_in,
                    copy_file_range_in.nodeid_out,
                    copy_file_range_in.fh_out,
                    copy_file_range_in.off_out,
                    length,
                    copy_file_range_in.flags,
                )
                .await
            {
                Err(err) => {
                    resp_sender.send_err(&request, err).await;
                    return;
                }

                Ok(reply_copy_file_range) => reply_copy_file_range,
            };

            if reply_copy_file_range.copied > length {
                error!(
                    copied = reply_copy_file_range.copied,
                    length,
                    unique = request.unique,
                    "copy_file_range reported more bytes than requested"
                );

                resp_sender.send_err(&request, libc::EIO.into()).await;
                return;
            }

            let write_out: fuse_write_out = reply_copy_file_range.into();

            let out_header = fuse_out_header {
                len: (FUSE_OUT_HEADER_SIZE + FUSE_WRITE_OUT_SIZE) as u32,
                error: 0,
                unique: request.unique,
            };

            resp_sender.send2(&out_header, write_out.as_bytes()).await;
        });
    }
}

/// Decode `count` `fuse_forget_one` wire records directly into `(Inode, u64)` pairs.
/// Returns `None` when `data` does not hold `count` whole records.
fn parse_batch_forget_entries(count: u32, data: &[u8]) -> Option<Vec<(Inode, u64)>> {
    let count = usize::try_from(count).ok()?;
    let (chunks, _) = data.as_chunks::<FUSE_FORGET_ONE_SIZE>();
    if chunks.len() != count {
        return None;
    }

    let mut inodes = Vec::with_capacity(count);
    for chunk in chunks {
        let forget_one = fuse_forget_one::read_from_bytes(chunk).ok()?;
        inodes.push((forget_one.nodeid, forget_one.nlookup));
    }

    Some(inodes)
}

/// Bytes of `fuse_init_out` to send to a kernel speaking ABI `kernel_major`.`kernel_minor`.
///
/// Kernels speaking ABI 7.5–7.22 (Linux < 3.15, macFUSE 7.19) know only the 24-byte
/// `FUSE_COMPAT_22_INIT_OUT_SIZE` layout; Linux < 3.15 rejects longer INIT replies with `EINVAL`.
/// Kernels before ABI 7.6 sent an 8-byte `fuse_init_in` that `handle_init` cannot parse, and the
/// rest of the crate assumes ABI >= 7.12 layouts, so `FUSE_COMPAT_INIT_OUT_SIZE` (ABI < 7.5) is
/// intentionally omitted.
fn init_out_size(kernel_major: u32, kernel_minor: u32) -> usize {
    if kernel_major == FUSE_KERNEL_VERSION && kernel_minor < 23 {
        FUSE_COMPAT_22_INIT_OUT_SIZE
    } else {
        FUSE_INIT_OUT_SIZE
    }
}

/// Resolve `(max_background, congestion_threshold)` for `fuse_init_out`.
///
/// An unspecified `congestion_threshold` defaults to 75% of the effective `max_background`
/// (minimum `1`). An explicit threshold above `max_background` is clamped to `max_background`,
/// matching `libfuse` `fuse-3.17.1` (`lib/fuse_lowlevel.c`).
fn resolve_background_limits(
    max_background: Option<NonZeroU16>,
    congestion_threshold: Option<NonZeroU16>,
) -> (u16, u16) {
    let max_background = max_background.map_or(DEFAULT_MAX_BACKGROUND, NonZeroU16::get);
    let congestion_threshold = match congestion_threshold {
        None => default_congestion_threshold(max_background),
        Some(threshold) if threshold.get() > max_background => {
            warn!(
                requested = threshold.get(),
                max_background, "clamping congestion_threshold to max_background"
            );
            max_background
        }
        Some(threshold) => threshold.get(),
    };

    (max_background, congestion_threshold)
}

/// Whether a GETXATTR or LISTXATTR reply matches what the kernel asked for.
///
/// A zero `size` asks for the length only; a nonzero `size` asks for data that fits in it.
fn xattr_reply_fits(size: u32, reply: &ReplyXAttr) -> bool {
    match reply {
        ReplyXAttr::Size(_) => size == 0,
        ReplyXAttr::Data(data) => size != 0 && data.len() <= size as usize,
    }
}

/// `None` for a size-only reply.
fn xattr_data_len(reply: &ReplyXAttr) -> Option<usize> {
    match reply {
        ReplyXAttr::Size(_) => None,
        ReplyXAttr::Data(data) => Some(data.len()),
    }
}

/// Run `fut` in the background on the runtime of the session.
pub(crate) fn spawn_task<F>(fut: F)
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    spawn(debug_span!("fuse3_task"), fut)
}

#[inline]
fn spawn<F>(span: Span, fut: F)
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    #[cfg(all(not(feature = "async-io-runtime"), feature = "tokio-runtime"))]
    task::spawn(fut.instrument(span));

    #[cfg(all(not(feature = "tokio-runtime"), feature = "async-io-runtime"))]
    task::spawn(fut.instrument(span)).detach()
}

#[cfg(test)]
mod tests;
