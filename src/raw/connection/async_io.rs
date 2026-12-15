#[cfg(target_os = "macos")]
use std::env;
#[cfg(target_os = "macos")]
use std::fs::File;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use std::fs::OpenOptions;
use std::io;
#[cfg(target_os = "macos")]
use std::io::Write;
use std::io::{IoSlice, IoSliceMut};
use std::ops::DerefMut;
use std::os::fd::AsFd;
use std::os::fd::BorrowedFd;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use std::os::fd::OwnedFd;
use std::pin::pin;
use std::sync::Arc;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos"
))]
use std::{ffi::OsString, path::Path};

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use async_io::Async;
use async_lock::Mutex;
use async_notify::Notify;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos"
))]
use async_process::Command;
use futures_util::{FutureExt, select};
#[cfg(target_os = "macos")]
use futures_util::{join, try_join};
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos"
))]
use nix::sys::socket::SockType;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use nix::sys::uio;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos"
))]
use tracing::debug;

#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos"
))]
use crate::MountOptions;
#[cfg(all(target_os = "linux", feature = "unprivileged"))]
use crate::find_fusermount3;
#[cfg(any(
    all(target_os = "linux", feature = "unprivileged"),
    target_os = "macos"
))]
use crate::raw::connection::handoff;
use crate::raw::connection::{BlockingReads, CompleteIoResult};
#[cfg(target_os = "macos")]
use crate::raw::connection::{Reader, shut_down_error};
#[cfg(target_os = "macos")]
use crate::raw::connection::{Slot, combine_macos_handoff_error};
#[derive(Debug)]
pub struct FuseConnection {
    unmount_notify: Arc<Notify>,
    reads: Arc<BlockingReads>,
    mode: ConnectionMode,
}

impl FuseConnection {
    #[cfg(target_os = "freebsd")]
    pub fn new(unmount_notify: Arc<Notify>) -> io::Result<Self> {
        let connection = NonBlockFuseConnection::new()?;

        Ok(Self {
            unmount_notify,
            reads: Arc::default(),
            mode: ConnectionMode::NonBlock(connection),
        })
    }

    /// `async-io` always runs its own background reactor, so no runtime-builder check is needed.
    #[cfg(target_os = "linux")]
    pub(crate) fn ensure_io_driver() -> io::Result<()> {
        Ok(())
    }

    /// Opens `/dev/fuse` with `O_CLOEXEC` for direct Linux `mount(2)`. Register the descriptor
    /// with [`Self::from_mounted_fd`] only after `mount(2)` attaches it to a FUSE superblock; an
    /// unmounted `/dev/fuse` descriptor reports `EPOLLERR`.
    #[cfg(target_os = "linux")]
    pub(crate) fn open_dev_fuse() -> io::Result<OwnedFd> {
        const DEV_FUSE: &str = "/dev/fuse";

        let file = OpenOptions::new().write(true).read(true).open(DEV_FUSE)?;
        Ok(file.into())
    }

    /// Wraps a Linux `/dev/fuse` descriptor that `mount(2)` already attached.
    #[cfg(target_os = "linux")]
    pub(crate) fn from_mounted_fd(
        fd: Arc<OwnedFd>,
        unmount_notify: Arc<Notify>,
    ) -> io::Result<Self> {
        let connection = NonBlockFuseConnection::from_shared_fd(fd)?;

        Ok(Self {
            unmount_notify,
            reads: Arc::default(),
            mode: ConnectionMode::NonBlock(connection),
        })
    }

    #[cfg(all(target_os = "linux", feature = "unprivileged"))]
    pub async fn new_with_unprivileged(
        mount_options: MountOptions,
        mount_path: impl AsRef<Path>,
        unmount_notify: Arc<Notify>,
    ) -> io::Result<Self> {
        let connection =
            NonBlockFuseConnection::new_with_unprivileged(mount_options, mount_path).await?;

        Ok(Self {
            unmount_notify,
            reads: Arc::default(),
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
            #[cfg(target_os = "macos")]
            ConnectionMode::Block(connection) => Some(connection.file.as_fd()),

            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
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
            #[cfg(target_os = "macos")]
            ConnectionMode::Block(connection) => {
                connection
                    .read_vectored(&self.reads, header_buf, data_buf)
                    .await
            }
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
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
            #[cfg(target_os = "macos")]
            ConnectionMode::Block(connection) => connection.write_vectored(bufs).await,
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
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
    #[cfg(target_os = "macos")]
    Block(BlockFuseConnection),
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    NonBlock(NonBlockFuseConnection),
    #[cfg(test)]
    Memory(super::memory::MemoryConnection),
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
struct BlockFuseConnection {
    /// Shared with each read worker, so the descriptor stays open until the worker exits.
    file: Arc<File>,
    reader: Reader,
    read: Mutex<()>,
    write: Mutex<()>,
    /// Completion status of `mount_macfuse` (which exits once FUSE_INIT finishes).
    helper_done: Arc<Slot<io::Result<()>>>,
    /// Each read worker waits on this twice before its syscall.
    #[cfg(test)]
    gate: Option<Arc<std::sync::Barrier>>,
}

#[cfg(target_os = "macos")]
impl BlockFuseConnection {
    fn from_file(file: File) -> io::Result<Self> {
        Ok(Self {
            file: Arc::new(file),
            reader: Reader::new()?,
            read: Mutex::new(()),
            write: Mutex::new(()),
            helper_done: Arc::default(),
            #[cfg(test)]
            gate: None,
        })
    }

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
        async_global_executor::spawn(async move {
            debug!("mount_thread start");
            let outcome = match child.status().await {
                Ok(status) if status.success() => Ok(()),
                Ok(status) => Err(io::Error::other(format!(
                    "mount_macfuse exited with {status}"
                ))),
                Err(err) => Err(err),
            };
            helper_slot.put(outcome);
        })
        .detach();

        let fd = match async_global_executor::spawn_blocking(move || {
            debug!("wait_thread start");
            handoff::recv_fd(our_end)
        })
        .await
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
        let _guard = self.write.lock().await;
        (&*self.file).write_vectored(bufs)
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[derive(Debug)]
struct NonBlockFuseConnection {
    fd: Async<Arc<OwnedFd>>,
    read: Mutex<()>,
    #[cfg(target_os = "freebsd")]
    write: Mutex<()>,
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
impl NonBlockFuseConnection {
    #[cfg(target_os = "freebsd")]
    fn new() -> io::Result<Self> {
        const DEV_FUSE: &str = "/dev/fuse";

        let file = OpenOptions::new().write(true).read(true).open(DEV_FUSE)?;

        Ok(Self {
            fd: Async::new(Arc::new(file.into()))?,
            read: Mutex::new(()),
            write: Mutex::new(()),
        })
    }

    #[cfg(all(target_os = "linux", feature = "unprivileged"))]
    async fn new_with_unprivileged(
        mount_options: MountOptions,
        mount_path: impl AsRef<Path>,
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

        if !child.status().await?.success() {
            return Err(io::Error::other("fusermount run failed"));
        }

        let fd = {
            let binary_path = binary_path.clone();
            let mount_path = mount_path.clone();
            async_global_executor::spawn_blocking(move || {
                handoff::recv_fd(our_end).inspect_err(|_| {
                    handoff::unmount_after_failed_handoff(&binary_path, &mount_path);
                })
            })
            .await?
        };

        Self::from_fd_or_unmount(fd, move || {
            handoff::unmount_after_failed_handoff(&binary_path, &mount_path);
        })
        .await
    }

    #[cfg(target_os = "linux")]
    fn from_shared_fd(fd: Arc<OwnedFd>) -> io::Result<Self> {
        Ok(Self {
            fd: Async::new(fd)?,
            read: Mutex::new(()),
        })
    }

    #[cfg(all(target_os = "linux", feature = "unprivileged"))]
    async fn from_fd_or_unmount(
        fd: OwnedFd,
        unmount: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        match Self::from_shared_fd(Arc::new(fd)) {
            Ok(connection) => Ok(connection),
            Err(err) => {
                // `fd` was moved into `Async::new` and dropped on error, so the device is closed
                // before unmounting the helper's mount.
                async_global_executor::spawn_blocking(unmount).await;
                Err(err)
            }
        }
    }

    async fn read_vectored<T: DerefMut<Target = [u8]> + Send + 'static>(
        &self,
        mut header_buf: Vec<u8>,
        mut data_buf: T,
    ) -> CompleteIoResult<(Vec<u8>, T), usize> {
        let _guard = self.read.lock().await;

        let res = self
            .fd
            .read_with(|fd| {
                uio::readv(
                    fd,
                    &mut [
                        IoSliceMut::new(&mut header_buf),
                        IoSliceMut::new(&mut data_buf),
                    ],
                )
                .map_err(Into::into)
            })
            .await;

        ((header_buf, data_buf), res)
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
            #[cfg(target_os = "macos")]
            ConnectionMode::Block(connection) => {
                // Safety: we own the File
                connection.file.as_fd()
            }

            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            ConnectionMode::NonBlock(connection) => connection.fd.as_fd(),

            #[cfg(test)]
            ConnectionMode::Memory(_) => unreachable!("only mount code asks for the device fd"),
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::pin::pin;
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    use futures_util::FutureExt;

    use super::BlockFuseConnection;
    use crate::raw::connection::BlockingReads;
    use crate::raw::connection::test_util::{pair, unread, within};

    const LIMIT: Duration = Duration::from_secs(5);

    /// Polls a read once, waits until its worker has entered, then drops the future, so only
    /// the worker is left.
    fn start_and_cancel(connection: &BlockFuseConnection, reads: &Arc<BlockingReads>) {
        let mut read = pin!(connection.read_vectored(reads, vec![0; 16], vec![0; 16]));
        assert!(read.as_mut().now_or_never().is_none());
        let gate = connection
            .gate
            .as_ref()
            .expect("async-io tests gate every read");
        gate.wait();
    }

    #[test]
    fn started_read_keeps_its_descriptor_after_cancel_and_drop() {
        async_global_executor::block_on(async {
            let (ours, mut peer) = pair();
            let gate = Arc::new(Barrier::new(2));
            let mut connection = BlockFuseConnection::from_file(ours).expect("reader thread");
            connection.gate = Some(gate.clone());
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
    fn in_flight_read_ends_only_when_released_and_closed_reads_do_not_start() {
        async_global_executor::block_on(async {
            let (ours, peer) = pair();
            let gate = Arc::new(Barrier::new(2));
            let mut connection = BlockFuseConnection::from_file(ours).expect("reader thread");
            connection.gate = Some(gate.clone());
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
