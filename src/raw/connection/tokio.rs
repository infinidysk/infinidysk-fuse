#[cfg(target_os = "macos")]
use std::env;
#[cfg(all(target_os = "linux", feature = "unprivileged"))]
use std::ffi::OsString;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::fs::File;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use std::fs::OpenOptions;
use std::io;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::Write;
use std::io::{IoSlice, IoSliceMut};
use std::ops::DerefMut;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "freebsd",
))]
use std::os::fd::OwnedFd;
use std::os::fd::{AsFd, BorrowedFd};
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "freebsd",
))]
use std::os::fd::{AsRawFd, RawFd};
#[cfg(target_os = "freebsd")]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos",
))]
use std::path::Path;
use std::pin::pin;
use std::sync::Arc;

use async_notify::Notify;
use futures_util::lock::Mutex;
use futures_util::{FutureExt, select};
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "freebsd",
))]
use nix::fcntl::{FcntlArg, OFlag};
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos",
))]
use nix::sys::socket::SockType;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "freebsd",
))]
use nix::sys::uio;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "freebsd",
))]
use tokio::io::Interest;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "freebsd",
))]
use tokio::io::unix::AsyncFd;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos"
))]
use tokio::process::Command;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos"
))]
use tokio::task;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos",
    target_os = "freebsd",
))]
use tracing::debug;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "freebsd"
))]
use tracing::warn;

#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos"
))]
use super::handoff;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "freebsd",
))]
use super::rescue::DriverRescue;
use super::{BlockingReads, CompleteIoResult};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{Reader, shut_down_error};
#[cfg(target_os = "macos")]
use super::{Slot, combine_macos_handoff_error};
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos"
))]
use crate::MountOptions;
#[cfg(all(target_os = "linux", feature = "unprivileged"))]
use crate::find_fusermount3;

#[derive(Debug)]
pub struct FuseConnection {
    unmount_notify: Arc<Notify>,
    reads: Arc<BlockingReads>,
    mode: ConnectionMode,
}

impl FuseConnection {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn new(unmount_notify: Arc<Notify>) -> io::Result<Self> {
        #[cfg(target_os = "freebsd")]
        {
            let reads = Arc::default();
            let connection = NonBlockFuseConnection::new(&reads)?;

            Ok(Self {
                unmount_notify,
                reads,
                mode: ConnectionMode::NonBlock(connection),
            })
        }

        #[cfg(target_os = "linux")]
        {
            let connection = BlockFuseConnection::new()?;

            Ok(Self {
                unmount_notify,
                reads: Arc::default(),
                mode: ConnectionMode::Block(connection),
            })
        }
    }

    #[cfg(all(target_os = "linux", feature = "unprivileged"))]
    pub async fn new_with_unprivileged(
        mount_options: MountOptions,
        mount_path: impl AsRef<Path>,
        unmount_notify: Arc<Notify>,
    ) -> io::Result<Self> {
        let reads = Arc::default();
        let connection =
            NonBlockFuseConnection::new_with_unprivileged(mount_options, mount_path, &reads)
                .await?;

        Ok(Self {
            unmount_notify,
            reads,
            mode: ConnectionMode::NonBlock(connection),
        })
    }

    #[cfg(target_os = "macos")]
    pub async fn new_with_unprivileged(
        mount_options: MountOptions,
        mount_path: impl AsRef<Path>,
        unmount_notify: Arc<Notify>,
    ) -> io::Result<Self> {
        let connection =
            BlockFuseConnection::new_with_unprivileged(mount_options, mount_path).await?;

        Ok(Self {
            unmount_notify,
            reads: Arc::default(),
            mode: ConnectionMode::Block(connection),
        })
    }

    #[cfg(test)]
    pub(crate) fn memory() -> (Self, super::KernelSide) {
        let (connection, kernel) = super::memory::MemoryConnection::new();

        (
            Self {
                unmount_notify: Arc::new(Notify::new()),
                reads: Arc::default(),
                mode: ConnectionMode::Memory(connection),
            },
            kernel,
        )
    }

    #[cfg(test)]
    pub(crate) fn unmount_notify(&self) -> Arc<Notify> {
        self.unmount_notify.clone()
    }

    /// The current or next `read_vectored` returns `None`, which ends dispatch.
    pub(crate) fn shut_down(&self) {
        self.reads.close();
        self.unmount_notify.notify();
    }

    /// The blocking reads of this connection, which can outlive their `read_vectored` futures.
    pub(crate) fn blocking_reads(&self) -> Arc<BlockingReads> {
        self.reads.clone()
    }

    /// Returns the underlying device descriptor, or `None` for the in-memory test connection.
    pub(crate) fn as_fd_opt(&self) -> Option<BorrowedFd<'_>> {
        match &self.mode {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ConnectionMode::Block(connection) => Some(connection.file.as_fd()),

            #[cfg(any(
                all(target_os = "linux", feature = "unprivileged"),
                target_os = "freebsd"
            ))]
            ConnectionMode::NonBlock(connection) => Some(connection.fd.as_fd()),

            #[cfg(test)]
            ConnectionMode::Memory(_) => None,
        }
    }

    /// Completion slot for the macOS `mount_macfuse` helper process.
    #[cfg(target_os = "macos")]
    pub(crate) fn macos_helper_done(&self) -> Arc<Slot<io::Result<()>>> {
        match &self.mode {
            ConnectionMode::Block(connection) => connection.helper_done.clone(),
            #[cfg(test)]
            ConnectionMode::Memory(_) => Arc::default(),
        }
    }

    pub async fn read_vectored<T: DerefMut<Target = [u8]> + Send + 'static>(
        &self,
        header_buf: Vec<u8>,
        data_buf: T,
    ) -> Option<CompleteIoResult<(Vec<u8>, T), usize>> {
        let mut unmount_fut = pin!(self.unmount_notify.notified().fuse());
        let mut read_fut = pin!(self.inner_read_vectored(header_buf, data_buf).fuse());

        select! {
            _ = unmount_fut => None,
            res = read_fut => Some(res)
        }
    }

    async fn inner_read_vectored<T: DerefMut<Target = [u8]> + Send + 'static>(
        &self,
        header_buf: Vec<u8>,
        data_buf: T,
    ) -> CompleteIoResult<(Vec<u8>, T), usize> {
        match &self.mode {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ConnectionMode::Block(connection) => {
                connection
                    .read_vectored(&self.reads, header_buf, data_buf)
                    .await
            }
            #[cfg(any(
                all(target_os = "linux", feature = "unprivileged"),
                target_os = "freebsd",
            ))]
            ConnectionMode::NonBlock(connection) => {
                connection.read_vectored(header_buf, data_buf).await
            }
            #[cfg(test)]
            ConnectionMode::Memory(connection) => {
                connection.read_vectored(header_buf, data_buf).await
            }
        }
    }

    pub async fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        match &self.mode {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ConnectionMode::Block(connection) => connection.write_vectored(bufs).await,
            #[cfg(any(
                all(target_os = "linux", feature = "unprivileged"),
                target_os = "freebsd",
            ))]
            ConnectionMode::NonBlock(connection) => connection.write_vectored(bufs).await,
            #[cfg(all(test, target_os = "linux"))]
            ConnectionMode::Memory(connection) => connection.write_vectored(bufs),
            #[cfg(all(test, not(target_os = "linux")))]
            ConnectionMode::Memory(connection) => connection.write_vectored_async(bufs).await,
        }
    }

    /// Writes one whole message from the calling thread, which the write may block.
    #[cfg(target_os = "linux")]
    pub(crate) fn write_vectored_blocking(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        match &self.mode {
            ConnectionMode::Block(connection) => (&*connection.file).write_vectored(bufs),
            #[cfg(feature = "unprivileged")]
            ConnectionMode::NonBlock(connection) => {
                uio::writev(&connection.fd, bufs).map_err(Into::into)
            }
            #[cfg(test)]
            ConnectionMode::Memory(connection) => connection.write_vectored(bufs),
        }
    }
}

#[derive(Debug)]
enum ConnectionMode {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Block(BlockFuseConnection),
    #[cfg(any(
        all(target_os = "linux", feature = "unprivileged"),
        target_os = "freebsd",
    ))]
    NonBlock(NonBlockFuseConnection),
    #[cfg(test)]
    Memory(super::memory::MemoryConnection),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug)]
struct BlockFuseConnection {
    /// Shared with each read worker, so the descriptor stays open until the worker exits.
    file: Arc<File>,
    reader: Reader,
    read: Mutex<()>,
    // Linux v6.12 fuse_dev_write handles concurrent whole-message writes independently.
    #[cfg(not(target_os = "linux"))]
    write: Mutex<()>,
    /// Completion status of `mount_macfuse` (which exits once FUSE_INIT finishes).
    #[cfg(target_os = "macos")]
    helper_done: Arc<Slot<io::Result<()>>>,
    /// Each read worker waits on this twice before its syscall.
    #[cfg(test)]
    gate: Option<Arc<std::sync::Barrier>>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl BlockFuseConnection {
    #[cfg(target_os = "linux")]
    pub fn new() -> io::Result<Self> {
        const DEV_FUSE: &str = "/dev/fuse";

        let file = OpenOptions::new().write(true).read(true).open(DEV_FUSE)?;

        Self::from_file(file)
    }

    fn from_file(file: File) -> io::Result<Self> {
        Ok(Self {
            file: Arc::new(file),
            reader: Reader::new()?,
            read: Mutex::new(()),
            #[cfg(not(target_os = "linux"))]
            write: Mutex::new(()),
            #[cfg(target_os = "macos")]
            helper_done: Arc::default(),
            #[cfg(test)]
            gate: None,
        })
    }

    #[cfg(target_os = "macos")]
    async fn new_with_unprivileged(
        mount_options: MountOptions,
        mount_path: impl AsRef<Path>,
    ) -> io::Result<Self> {
        use crate::find_macfuse_mount;

        let (helper_end, our_end) = handoff::comm_pair(SockType::Stream)?;

        let binary_path = find_macfuse_mount()?;

        let options = mount_options.build();

        debug!("mount options {:?}", options);

        let exec_path = env::current_exe()?;

        let mount_path = mount_path.as_ref().as_os_str().to_os_string();
        let mut command = std::process::Command::new(binary_path);
        command
            .env("_FUSE_CALL_BY_LIB", "1")
            .env("_FUSE_COMMVERS", "2")
            .env("_FUSE_DAEMON_PATH", exec_path)
            .args(vec![options, mount_path]);
        let mut child = handoff::spawn_helper(command, helper_end, |command| {
            Command::from(command).spawn()
        })?;
        let helper_done = Arc::new(Slot::default());
        let helper_slot = helper_done.clone();
        // mount_macfuse blocks until fuse init is done, so we can not join it in the current function
        tokio::spawn(async move {
            debug!("mount_thread start");
            let outcome = match child.wait().await {
                Ok(status) if status.success() => Ok(()),
                Ok(status) => Err(io::Error::other(format!(
                    "mount_macfuse exited with {status}"
                ))),
                Err(err) => Err(err),
            };
            helper_slot.put(outcome);
        });

        // wait for macfuse mount
        let fd = match task::spawn_blocking(move || {
            debug!("wait_thread start");
            handoff::recv_fd(our_end)
        })
        .await
        .map_err(io::Error::other)?
        {
            Ok(fd) => fd,
            Err(recv_err) => {
                return Err(combine_macos_handoff_error(recv_err, &helper_done).await);
            }
        };

        let mut connection = Self::from_file(File::from(fd))?;
        connection.helper_done = helper_done;
        Ok(connection)
    }

    async fn read_vectored<T: DerefMut<Target = [u8]> + Send + 'static>(
        &self,
        reads: &Arc<BlockingReads>,
        mut header_buf: Vec<u8>,
        mut data_buf: T,
    ) -> CompleteIoResult<(Vec<u8>, T), usize> {
        use std::io::Read;

        let _guard = self.read.lock().await;
        let Some(read) = reads.start() else {
            return ((header_buf, data_buf), Err(shut_down_error()));
        };
        let file = self.file.clone();
        #[cfg(test)]
        let gate = self.gate.clone();

        let ((header_buf, data_buf), res) = self
            .reader
            .run(move || {
                #[cfg(test)]
                if let Some(gate) = gate {
                    gate.wait();
                    gate.wait();
                }

                let res = (&*file).read_vectored(&mut [
                    IoSliceMut::new(&mut header_buf),
                    IoSliceMut::new(&mut data_buf),
                ]);
                drop(file);
                drop(read);

                ((header_buf, data_buf), res)
            })
            .await;

        ((header_buf, data_buf), res)
    }

    async fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        #[cfg(not(target_os = "linux"))]
        let _guard = self.write.lock().await;
        (&*self.file).write_vectored(bufs)
    }
}

/// Shared ownership of the `/dev/fuse` descriptor between `AsyncFd` and `DriverRescue`.
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "freebsd",
))]
#[derive(Debug)]
struct SharedFd(Arc<OwnedFd>);

#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "freebsd",
))]
impl AsRawFd for SharedFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "freebsd",
))]
impl AsFd for SharedFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "freebsd",
))]
#[derive(Debug)]
struct NonBlockFuseConnection {
    // Declared before `rescue` so `AsyncFd` deregisters before `DriverRescue::drop` joins
    // `fuse-rescue` and closes the last reference to `/dev/fuse`.
    fd: AsyncFd<SharedFd>,
    rescue: DriverRescue,
    read: Mutex<()>,
    #[cfg(target_os = "freebsd")]
    write: Mutex<()>,
}

#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "freebsd",
))]
impl NonBlockFuseConnection {
    #[cfg(target_os = "freebsd")]
    fn new(reads: &Arc<BlockingReads>) -> io::Result<Self> {
        const DEV_FUSE: &str = "/dev/fuse";

        match OpenOptions::new()
            .write(true)
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(DEV_FUSE)
        {
            Err(e) => {
                if e.kind() == io::ErrorKind::NotFound {
                    warn!("Cannot open {}.  Is the module loaded?", DEV_FUSE);
                }
                warn!("Cannot open {}.  err: {:?}", DEV_FUSE, e);
                Err(e)
            }
            Ok(file) => Self::from_fd(file.into(), reads),
        }
    }

    #[cfg(all(target_os = "linux", feature = "unprivileged"))]
    async fn new_with_unprivileged(
        mount_options: MountOptions,
        mount_path: impl AsRef<Path>,
        reads: &Arc<BlockingReads>,
    ) -> io::Result<Self> {
        let (helper_end, our_end) = handoff::comm_pair(SockType::SeqPacket)?;

        let binary_path = find_fusermount3()?;

        let options = mount_options.build_with_unprivileged();

        debug!("mount options {:?}", options);

        let mount_path = mount_path.as_ref().as_os_str().to_os_string();

        let mut command = std::process::Command::new(&binary_path);
        command.args([OsString::from("-o"), options, mount_path.clone()]);
        // Our copy of the helper end closes once spawned, so the receive below ends when the
        // helper exits without sending.
        let mut child = handoff::spawn_helper(command, helper_end, |command| {
            Command::from(command).spawn()
        })?;

        if !child.wait().await?.success() {
            return Err(io::Error::other("fusermount run failed"));
        }

        let fd = {
            let binary_path = binary_path.clone();
            let mount_path = mount_path.clone();
            task::spawn_blocking(move || {
                handoff::recv_fd(our_end).inspect_err(|_| {
                    handoff::unmount_after_failed_handoff(&binary_path, &mount_path);
                })
            })
            .await
            .map_err(io::Error::other)??
        };

        Self::from_fd_or_unmount(fd, reads, move || {
            handoff::unmount_after_failed_handoff(&binary_path, &mount_path);
        })
        .await
    }

    #[cfg(all(target_os = "linux", feature = "unprivileged"))]
    async fn from_fd_or_unmount(
        fd: OwnedFd,
        reads: &Arc<BlockingReads>,
        unmount: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        match Self::from_fd(fd, reads) {
            Ok(connection) => Ok(connection),
            Err(err) => {
                // `fd` was moved into `from_fd` and dropped on error, so the device is closed
                // before unmounting the helper's mount.
                if let Err(join_err) = task::spawn_blocking(unmount).await {
                    warn!(%join_err, "unmount task after failed connection setup failed");
                }
                Err(err)
            }
        }
    }

    fn from_fd(fd: OwnedFd, reads: &Arc<BlockingReads>) -> io::Result<Self> {
        Self::set_fd_non_blocking(fd.as_fd())?;
        let shared = Arc::new(fd);
        let async_fd = Self::register(SharedFd(shared.clone()))?;
        let rescue = DriverRescue::new(shared, tokio::runtime::Handle::current(), reads)?;

        Ok(Self {
            fd: async_fd,
            rescue,
            read: Mutex::new(()),
            #[cfg(target_os = "freebsd")]
            write: Mutex::new(()),
        })
    }

    fn register(fd: SharedFd) -> io::Result<AsyncFd<SharedFd>> {
        // SAFETY: `AsyncFd` owns a `SharedFd` holding an `Arc<OwnedFd>`, so the descriptor stays
        // open and refers to the same file description until the `AsyncFd` drops it.
        // `SharedFd::as_raw_fd` always returns that same descriptor.
        Ok(unsafe { AsyncFd::register(fd) }?)
    }

    fn set_fd_non_blocking(fd: BorrowedFd) -> io::Result<()> {
        let flags = nix::fcntl::fcntl(fd, FcntlArg::F_GETFL).map_err(io::Error::from)?;
        let current = OFlag::from_bits_truncate(flags);
        if current.contains(OFlag::O_NONBLOCK) {
            // Skip F_SETFL when O_NONBLOCK is already set: on FreeBSD kernels before 3c152a3de42a,
            // F_SETFL unconditionally invokes FIONBIO/FIOASYNC, which `/dev/fuse` (no `d_ioctl`)
            // rejects with ENODEV.
            return Ok(());
        }
        debug!("set fd {:?} to non-blocking", current);
        let flags = current | OFlag::O_NONBLOCK;

        debug!("set fd {:?} to non-blocking", flags);
        nix::fcntl::fcntl(fd, FcntlArg::F_SETFL(flags)).map_err(io::Error::from)?;

        Ok(())
    }

    async fn read_vectored<T: DerefMut<Target = [u8]> + Send>(
        &self,
        mut header_buf: Vec<u8>,
        mut data_buf: T,
    ) -> CompleteIoResult<(Vec<u8>, T), usize> {
        let _guard = self.read.lock().await;

        loop {
            let mut read_guard = match self.fd.ready(Interest::READABLE | Interest::ERROR).await {
                Err(err) => return ((header_buf, data_buf), Err(err)),
                Ok(read_guard) => read_guard,
            };

            if let Ok(result) = read_guard.try_io(|fd| {
                uio::readv(
                    fd,
                    &mut [
                        IoSliceMut::new(&mut header_buf),
                        IoSliceMut::new(&mut data_buf),
                    ],
                )
                .map_err(io::Error::from)
            }) {
                self.rescue.mark_progress();
                return ((header_buf, data_buf), result);
            } else {
                continue;
            }
        }
    }

    async fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        #[cfg(target_os = "freebsd")]
        let _guard = self.write.lock().await;
        uio::writev(&self.fd, bufs).map_err(Into::into)
    }
}

impl AsFd for FuseConnection {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match &self.mode {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ConnectionMode::Block(connection) => connection.file.as_fd(),

            #[cfg(any(
                all(target_os = "linux", feature = "unprivileged"),
                target_os = "freebsd",
            ))]
            ConnectionMode::NonBlock(connection) => connection.fd.as_fd(),

            #[cfg(test)]
            ConnectionMode::Memory(_) => unreachable!("only mount code asks for the device fd"),
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::pin::pin;
    use std::sync::{Arc, Barrier, mpsc};
    use std::time::Duration;

    use futures_util::FutureExt;

    use super::BlockFuseConnection;
    use crate::raw::connection::BlockingReads;
    use crate::raw::connection::test_util::{pair, unread, within};

    const LIMIT: Duration = Duration::from_secs(5);

    fn runtime(max_blocking_threads: usize) -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(max_blocking_threads)
            .build()
            .expect("build runtime")
    }

    /// Polls a read once, waits until its worker has entered, then drops the future, so only
    /// the worker is left.
    fn start_and_cancel(connection: &BlockFuseConnection, reads: &Arc<BlockingReads>) {
        let mut read = pin!(connection.read_vectored(reads, vec![0; 16], vec![0; 16]));
        assert!(read.as_mut().now_or_never().is_none());
        let gate = connection
            .gate
            .as_ref()
            .expect("these tests gate every read");
        gate.wait();
    }

    fn gated(file: std::fs::File) -> (BlockFuseConnection, Arc<Barrier>) {
        let gate = Arc::new(Barrier::new(2));
        let mut connection = BlockFuseConnection::from_file(file).expect("reader thread");
        connection.gate = Some(gate.clone());
        (connection, gate)
    }

    #[test]
    fn started_read_keeps_its_descriptor_after_cancel_and_drop() {
        runtime(4).block_on(async {
            let (ours, mut peer) = pair();
            let (connection, gate) = gated(ours);
            let original = connection.file.as_raw_fd();
            let reads = Arc::new(BlockingReads::default());

            start_and_cancel(&connection, &reads);
            drop(connection);

            let (reused, mut reused_peer) = pair();
            assert_ne!(reused.as_raw_fd(), original);
            assert_ne!(reused_peer.as_raw_fd(), original);
            peer.write_all(b"original").expect("write original");
            reused_peer.write_all(b"reused").expect("write reused");
            gate.wait();

            reads.close();
            assert!(within(LIMIT, reads.exited()).await.is_some());
            assert_eq!(unread(reused), b"reused");
        });
    }

    #[test]
    fn read_does_not_need_the_blocking_pool() {
        runtime(1).block_on(async {
            // Dropping `release`, also while unwinding, frees the only blocking thread.
            let (release, held) = mpsc::channel::<()>();
            let occupant = tokio::task::spawn_blocking(move || {
                let _ = held.recv();
            });

            let (ours, mut peer) = pair();
            let connection = BlockFuseConnection::from_file(ours).expect("reader thread");
            let reads = Arc::new(BlockingReads::default());
            peer.write_all(b"request").expect("write request");

            let read = connection.read_vectored(&reads, vec![0; 16], vec![0; 16]);
            let (_, res) = within(LIMIT, read)
                .await
                .expect("the read does not wait for the blocking pool");
            assert_eq!(res.expect("read"), b"request".len());

            drop(release);
            occupant.await.expect("occupant");
        });
    }

    #[test]
    fn in_flight_read_ends_only_when_released_and_closed_reads_do_not_start() {
        runtime(4).block_on(async {
            let (ours, peer) = pair();
            let (connection, gate) = gated(ours);
            let reads = Arc::new(BlockingReads::default());

            start_and_cancel(&connection, &reads);
            gate.wait();
            reads.close();
            let waited = within(Duration::from_millis(200), reads.exited()).await;
            assert!(waited.is_none(), "nothing released the read");

            let (_, res) = connection
                .read_vectored(&reads, vec![0; 16], vec![0; 16])
                .await;
            assert_eq!(res.expect_err("closed").raw_os_error(), Some(libc::ENODEV));

            // Closing the peer stands in for the unmount that releases the read.
            drop(peer);
            assert!(within(LIMIT, reads.exited()).await.is_some());
        });
    }
}

#[cfg(all(
    test,
    any(
        all(target_os = "linux", feature = "unprivileged"),
        target_os = "freebsd"
    )
))]
mod nonblock_tests {
    use std::future::Future;
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::pin::pin;
    use std::sync::{Arc, Mutex as StdMutex, mpsc};
    use std::time::{Duration, Instant};

    use super::NonBlockFuseConnection;
    use crate::raw::connection::BlockingReads;
    use crate::raw::connection::test_util::{pair, within};

    const LIMIT: Duration = Duration::from_secs(5);

    fn wait_until(limit: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + limit;
        while !cond() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    #[derive(Default)]
    struct ParkState {
        parked: usize,
        armed: bool,
        saw_all_parked: bool,
    }

    #[derive(Default)]
    struct ParkTracker {
        state: StdMutex<ParkState>,
    }

    impl ParkTracker {
        fn arm(&self) {
            let mut state = self.state.lock().expect("park lock");
            state.armed = true;
            state.saw_all_parked = state.parked == 2;
        }

        fn on_park(&self) {
            let mut state = self.state.lock().expect("park lock");
            state.parked += 1;
            if state.armed && state.parked == 2 {
                state.saw_all_parked = true;
            }
        }

        fn on_unpark(&self) {
            let mut state = self.state.lock().expect("park lock");
            state.parked -= 1;
        }

        fn snapshot(&self) -> (usize, bool) {
            let state = self.state.lock().expect("park lock");
            (state.parked, state.saw_all_parked)
        }
    }

    fn tracked_runtime(tracker: &Arc<ParkTracker>) -> tokio::runtime::Runtime {
        let park_tracker = tracker.clone();
        let unpark_tracker = tracker.clone();

        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .on_thread_park(move || park_tracker.on_park())
            .on_thread_unpark(move || unpark_tracker.on_unpark())
            .build()
            .expect("build runtime")
    }

    #[test]
    fn nonblock_read_progresses_when_driver_holder_blocks() {
        let tracker = Arc::new(ParkTracker::default());
        let runtime = tracked_runtime(&tracker);

        let (ours, mut peer) = pair();
        let reads = Arc::new(BlockingReads::default());
        let (read_done_tx, read_done_rx) = mpsc::channel();
        let (reader_pending_tx, reader_pending_rx) = mpsc::channel();
        let (blocker_entered_tx, blocker_entered_rx) = mpsc::channel();
        let (blocker_release_tx, blocker_release_rx) = mpsc::channel::<()>();

        let reader_pending = Arc::new(tokio::sync::Notify::new());
        let reader_pending_wait = reader_pending.clone();
        let arm_tracker = tracker.clone();

        let connection = {
            let _guard = runtime.enter();
            NonBlockFuseConnection::from_fd(OwnedFd::from(ours), &reads).expect("register socket")
        };

        runtime.spawn(async move {
            let mut read = pin!(connection.read_vectored(vec![0; 16], vec![0; 16]));
            let mut pending_tx = Some(reader_pending_tx);
            let (_, res) = std::future::poll_fn(|cx| {
                let poll = read.as_mut().poll(cx);
                if poll.is_pending()
                    && let Some(tx) = pending_tx.take()
                {
                    let _ = tx.send(());
                    reader_pending.notify_one();
                }
                poll
            })
            .await;
            let _ = read_done_tx.send(res);
        });

        runtime.spawn(async move {
            reader_pending_wait.notified().await;
            // Latch `saw_all_parked` once both workers park idle while the timer is pending,
            // proving this timer wakes the driver-holding worker while the sibling stays parked.
            arm_tracker.arm();
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = blocker_entered_tx.send(());
            let _ = blocker_release_rx.recv();
        });

        reader_pending_rx
            .recv_timeout(LIMIT)
            .expect("reader polled AsyncFd and registered as pending");
        blocker_entered_rx
            .recv_timeout(LIMIT)
            .expect("driver-holding worker entered the blocking task");

        let (parked, saw_all_parked) = tracker.snapshot();
        assert!(
            saw_all_parked,
            "both workers must park idle before the timer wakes the driver holder"
        );
        assert_eq!(
            parked, 1,
            "the second worker must stay parked while the driver holder blocks"
        );

        peer.write_all(b"request").expect("write request");

        // DriverRescue unparks the idle second worker without any external poke.
        let bytes = read_done_rx
            .recv_timeout(LIMIT)
            .expect("read completes while one worker stays free")
            .expect("read succeeds");
        assert_eq!(bytes, b"request".len());

        drop(blocker_release_tx);
        reads.close();
        runtime.block_on(async {
            assert!(within(LIMIT, reads.exited()).await.is_some());
        });
    }

    #[test]
    fn nonblock_rescue_exits_on_reads_close_while_connection_is_held() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime");

        rt.block_on(async {
            let (ours, _peer) = pair();
            let reads = Arc::new(BlockingReads::default());
            let _connection =
                NonBlockFuseConnection::from_fd(OwnedFd::from(ours), &reads).expect("register");

            assert!(!reads.idle(), "rescue thread holds a read guard");
            reads.close();
            assert!(
                within(LIMIT, reads.exited()).await.is_some(),
                "closing reads must stop the rescue thread even while the connection stays alive"
            );
        });
    }

    #[test]
    fn nonblock_rescue_rearms_after_active_streaming_and_rescues_second_stall() {
        let tracker = Arc::new(ParkTracker::default());
        let runtime = tracked_runtime(&tracker);

        let (ours, mut peer) = pair();
        let reads = Arc::new(BlockingReads::default());
        let connection = Arc::new({
            let _guard = runtime.enter();
            NonBlockFuseConnection::from_fd(OwnedFd::from(ours), &reads).expect("register socket")
        });

        // Hold `fuse-rescue` after it samples baseline progress so the first read deterministically
        // completes before the watcher samples progress again.
        connection.rescue.set_hold_after_wake(true);
        peer.write_all(b"first").expect("write first request");
        assert!(
            wait_until(LIMIT, || connection.rescue.wakes() >= 1),
            "fuse-rescue must wake and sample baseline progress before the first read"
        );
        let first_bytes = runtime
            .block_on(async {
                let (_, res) = within(LIMIT, connection.read_vectored(vec![0; 16], vec![0; 16]))
                    .await
                    .expect("first read completes before timeout");
                res
            })
            .expect("first read succeeds");
        assert_eq!(first_bytes, b"first".len());
        connection.rescue.set_hold_after_wake(false);

        // Wait deterministically for `fuse-rescue` to sample progress, drain back to idle, and
        // re-arm the descriptor before stalling the driver holder a second time.
        assert!(
            wait_until(LIMIT, || connection.rescue.rearms() >= 1),
            "fuse-rescue must re-arm the descriptor after draining back to idle"
        );
        assert!(
            connection.rescue.active_polls() >= 1,
            "fuse-rescue must observe read progress and take the active-progress branch before re-arming"
        );

        let (read_done_tx, read_done_rx) = mpsc::channel();
        let (reader_pending_tx, reader_pending_rx) = mpsc::channel();
        let (blocker_entered_tx, blocker_entered_rx) = mpsc::channel();
        let (blocker_release_tx, blocker_release_rx) = mpsc::channel::<()>();

        let reader_pending = Arc::new(tokio::sync::Notify::new());
        let reader_pending_wait = reader_pending.clone();
        let arm_tracker = tracker.clone();
        let reader_conn = connection.clone();

        runtime.spawn(async move {
            let mut read = pin!(reader_conn.read_vectored(vec![0; 16], vec![0; 16]));
            let mut pending_tx = Some(reader_pending_tx);
            let (_, res) = std::future::poll_fn(|cx| {
                let poll = read.as_mut().poll(cx);
                if poll.is_pending()
                    && let Some(tx) = pending_tx.take()
                {
                    let _ = tx.send(());
                    reader_pending.notify_one();
                }
                poll
            })
            .await;
            let _ = read_done_tx.send(res);
        });

        runtime.spawn(async move {
            reader_pending_wait.notified().await;
            arm_tracker.arm();
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = blocker_entered_tx.send(());
            let _ = blocker_release_rx.recv();
        });

        reader_pending_rx
            .recv_timeout(LIMIT)
            .expect("second reader polled AsyncFd and registered as pending");
        blocker_entered_rx
            .recv_timeout(LIMIT)
            .expect("driver-holding worker entered the second blocking task");

        let (parked, saw_all_parked) = tracker.snapshot();
        assert!(
            saw_all_parked,
            "both workers must park idle before the timer wakes the driver holder"
        );
        assert_eq!(
            parked, 1,
            "the second worker must stay parked while the driver holder blocks"
        );

        peer.write_all(b"second").expect("write second request");

        let second_bytes = read_done_rx
            .recv_timeout(LIMIT)
            .expect("second read completes after rescue re-armed")
            .expect("second read succeeds");
        assert_eq!(second_bytes, b"second".len());

        drop(blocker_release_tx);
        reads.close();
        runtime.block_on(async {
            assert!(within(LIMIT, reads.exited()).await.is_some());
        });
    }

    #[test]
    fn nonblock_rescue_exits_on_connection_drop_without_reads_close() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime");

        rt.block_on(async {
            let (ours, _peer) = pair();
            let reads = Arc::new(BlockingReads::default());
            let connection =
                NonBlockFuseConnection::from_fd(OwnedFd::from(ours), &reads).expect("register");
            let shared_probe = connection.rescue.shared_probe();

            assert!(!reads.idle(), "rescue thread holds a read guard");
            assert!(shared_probe.is_alive(), "rescue shared state is live");
            drop(connection);
            assert!(
                reads.idle(),
                "dropping connection must join fuse-rescue and release its read guard"
            );
            assert!(
                !shared_probe.is_alive(),
                "retained BlockingReads must not keep RescueShared or its shutdown fd alive after drop"
            );
        });
    }

    #[cfg(all(target_os = "linux", feature = "unprivileged"))]
    #[test]
    fn nonblock_from_fd_or_unmount_cleans_up_on_error_only() {
        use std::io::Read;
        use std::sync::atomic::{AtomicBool, Ordering};

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime");

        rt.block_on(async {
            let (ours, _peer) = pair();
            let reads = Arc::new(BlockingReads::default());
            let unmounted = Arc::new(AtomicBool::new(false));
            let unmounted_flag = unmounted.clone();
            let connection = NonBlockFuseConnection::from_fd_or_unmount(
                OwnedFd::from(ours),
                &reads,
                move || {
                    unmounted_flag.store(true, Ordering::Release);
                },
            )
            .await
            .expect("from_fd succeeds on open reads");
            assert!(
                !unmounted.load(Ordering::Acquire),
                "successful setup must not unmount"
            );
            reads.close();
            drop(connection);
            assert!(within(LIMIT, reads.exited()).await.is_some());

            let (ours, mut peer) = pair();
            let closed_reads = Arc::new(BlockingReads::default());
            closed_reads.close();
            let saw_closed_before_unmount = Arc::new(AtomicBool::new(false));
            let saw_closed_flag = saw_closed_before_unmount.clone();
            let err = NonBlockFuseConnection::from_fd_or_unmount(
                OwnedFd::from(ours),
                &closed_reads,
                move || {
                    peer.set_nonblocking(true).expect("set nonblocking");
                    let mut buf = [0u8; 1];
                    let closed = matches!(peer.read(&mut buf), Ok(0));
                    saw_closed_flag.store(closed, Ordering::Release);
                },
            )
            .await
            .expect_err("from_fd fails on closed reads");
            assert_eq!(err.raw_os_error(), Some(libc::ENODEV));
            assert!(
                saw_closed_before_unmount.load(Ordering::Acquire),
                "device descriptor must be closed before unmount runs"
            );
        });
    }
}
