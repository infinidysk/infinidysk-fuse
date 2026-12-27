//! Dispatcher tests over the in-memory connection. No mount, no `/dev/fuse`.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fmt::Debug;
use std::io::{ErrorKind, Result as IoResult};
use std::num::{NonZeroU16, NonZeroU32};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::task::Poll;
use std::time::Duration;

use futures_util::stream::{self, Stream, StreamExt};
use tokio::sync::Notify as Signal;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use zerocopy::IntoBytes;

use super::{
    MountHandle, READER_EXIT, RequestTasks, Session, grace_expired_from, parse_batch_forget_entries,
};
use crate::helper::get_padding_size;
use crate::notify::Notify;
use crate::raw::abi::*;
use crate::raw::connection::{FuseConnection, KernelSide};
use crate::raw::filesystem::Filesystem;
use crate::raw::mount_ownership::{MockMountOps, MountTarget, UnmountOutcome};
#[cfg(feature = "file-lock")]
use crate::raw::reply::ReplyLock;
use crate::raw::reply::{
    DirectoryEntryPlus, FileAttr, ReplyAttr, ReplyCopyFileRange, ReplyCreated, ReplyData,
    ReplyDirectoryPlus, ReplyEntry, ReplyInit, ReplyXAttr,
};
use crate::raw::request::Request;
use crate::{FileType, Inode, MountOptions, Result, Timestamp};

const MAX_WRITE: u32 = 16 * 1024;
const MAX_READAHEAD: u32 = 128 * 1024;
const ROOT: Inode = 1;
const HELLO: Inode = 2;
const SUBDIR: Inode = 3;
const UNKNOWN_OPCODE: u32 = 9999;
/// `copy_file_range` reports one byte more than it was asked to copy for this input handle.
const OVERREPORTING_FH: u64 = 2;
/// `readdirplus` yields an error in place of its third entry for this handle.
const FAILING_DIR_FH: u64 = 2;
/// `readdirplus` waits forever after its last entry for this handle.
const WAITING_DIR_FH: u64 = 3;
/// `interrupt` succeeds for this request.
#[cfg(target_os = "freebsd")]
const HANDLED_INTERRUPT: u64 = 100;
const WAIT: Duration = Duration::from_secs(5);
const XATTR_DATA: &[u8] = b"abcd";

#[derive(Debug, Default)]
struct TestFs {
    destroyed: AtomicBool,
    /// `init` fails with `EXDEV`.
    fail_init: AtomicBool,
    /// `init` panics directly inside dispatch.
    panic_in_init: AtomicBool,
    max_background: Option<NonZeroU16>,
    congestion_threshold: Option<NonZeroU16>,
    panic_in_ready: AtomicBool,
    /// `init` or `ready` signals `startup_entered` and waits for `startup_gate`.
    gate_init: AtomicBool,
    gate_ready: AtomicBool,
    startup_entered: Signal,
    startup_gate: Signal,
    /// If set, the gated `init` or `ready` stops the session just before it ends.
    stop_at_startup_end: std::sync::OnceLock<Arc<async_notify::Notify>>,
    /// `destroy` signals `destroy_entered` and waits for `destroy_gate`.
    gate_destroy: AtomicBool,
    destroy_entered: Signal,
    destroy_gate: Signal,
    /// `destroy` panics directly inside dispatch.
    panic_in_destroy: AtomicBool,
    copy_length: AtomicU64,
    setxattr_position: AtomicU32,
    notify: Mutex<Option<Notify>>,
    /// What a gated `init` or `ready`, `getattr`, `readdirplus` and `destroy` did, in order.
    events: Mutex<Vec<&'static str>>,
    /// `getattr` signals this on entry, then waits for `getattr_gate`.
    getattr_entered: Signal,
    getattr_gate: Signal,
    mkdir_calls: Mutex<Vec<(Inode, OsString, u32, u32)>>,
    /// The mode, the `rdev` or flags, and the umask of each `mknod` and `create`.
    creations: Mutex<Vec<(&'static str, u32, u32, u32)>>,
    batch_forgets: Mutex<Vec<Vec<(Inode, u64)>>>,
    batch_forget_done: Signal,
    destroy_done: Signal,
    /// The `readdirplus` stream of `WAITING_DIR_FH` signals this when it starts to wait.
    listing_waits: Signal,
    /// The inodes that `on_unsent` reported.
    unsent: Mutex<Vec<Inode>>,
}

impl TestFs {
    fn record(&self, event: &'static str) {
        self.events
            .lock()
            .expect("no test panics while holding the events lock")
            .push(event);
    }

    fn events(&self) -> Vec<&'static str> {
        self.events
            .lock()
            .expect("no test panics while holding the events lock")
            .clone()
    }

    async fn wait_in_startup(&self) {
        let _ended = StartupCallEnded(self);
        self.startup_entered.notify_one();
        self.startup_gate.notified().await;
        self.record("startup call resumed");
        if let Some(stop) = self.stop_at_startup_end.get() {
            stop.notify();
        }
    }

    fn unsent(&self) -> Vec<Inode> {
        self.unsent
            .lock()
            .expect("no test panics while holding the unsent lock")
            .clone()
    }
}

/// Records `startup call ended` when the wait in `init` or `ready` completes or is dropped.
struct StartupCallEnded<'a>(&'a TestFs);

impl Drop for StartupCallEnded<'_> {
    fn drop(&mut self) {
        self.0.record("startup call ended");
    }
}

/// Records `getattr ended` when the `getattr` future completes or is dropped.
struct GetattrEnded<'a>(&'a TestFs);

impl Drop for GetattrEnded<'_> {
    fn drop(&mut self) {
        self.0.record("getattr ended");
    }
}

/// Records `listing dropped` when the stream that owns it is dropped.
struct ListingDropped<'a>(&'a TestFs);

impl Drop for ListingDropped<'_> {
    fn drop(&mut self) {
        self.0.record("listing dropped");
    }
}

impl Filesystem for TestFs {
    async fn init(&self, _req: Request) -> Result<ReplyInit> {
        assert!(
            !self.panic_in_init.load(Ordering::SeqCst),
            "init panics to test dispatch panics"
        );
        if self.gate_init.load(Ordering::SeqCst) {
            self.wait_in_startup().await;
        }
        if self.fail_init.load(Ordering::SeqCst) {
            return Err(libc::EXDEV.into());
        }

        let mut reply =
            ReplyInit::new(NonZeroU32::new(MAX_WRITE).expect("MAX_WRITE is a nonzero constant"));
        reply.max_background = self.max_background;
        reply.congestion_threshold = self.congestion_threshold;
        Ok(reply)
    }

    // Not `async fn`, so the panic happens before a future exists.
    fn ready(&self, notify: Notify) -> impl Future<Output = ()> + Send {
        assert!(
            !self.panic_in_ready.load(Ordering::SeqCst),
            "ready panics to test ready panics"
        );
        async move {
            *self
                .notify
                .lock()
                .expect("no test panics while holding the notify lock") = Some(notify);
            if self.gate_ready.load(Ordering::SeqCst) {
                self.wait_in_startup().await;
            }
        }
    }

    async fn destroy(&self, _req: Request) {
        self.record("destroy");
        if self.gate_destroy.load(Ordering::SeqCst) {
            self.destroy_entered.notify_one();
            self.destroy_gate.notified().await;
        }
        assert!(
            !self.panic_in_destroy.load(Ordering::SeqCst),
            "destroy panics to test destroy panics"
        );
        self.destroyed.store(true, Ordering::SeqCst);
        self.destroy_done.notify_waiters();
    }

    async fn getattr(
        &self,
        _req: Request,
        _inode: Inode,
        _fh: Option<u64>,
        _flags: u32,
    ) -> Result<ReplyAttr> {
        let _ended = GetattrEnded(self);
        self.record("getattr");
        self.getattr_entered.notify_one();
        self.getattr_gate.notified().await;
        self.record("getattr done");

        Err(libc::ENOENT.into())
    }

    async fn readlink(&self, _req: Request, _inode: Inode) -> Result<ReplyData> {
        panic!("readlink panics to test handler panics");
    }

    async fn readdir<'a>(
        &'a self,
        _req: Request,
        _parent: Inode,
        _fh: u64,
        _offset: u64,
    ) -> Result<
        crate::raw::reply::ReplyDirectory<
            impl futures_util::Stream<Item = Result<crate::raw::reply::DirectoryEntry>> + Send + 'a,
        >,
    > {
        Ok(crate::raw::reply::ReplyDirectory {
            entries: futures_util::stream::poll_fn(|_| {
                panic!("the stream panics to test handler panics")
            }),
        })
    }

    async fn forget(&self, _req: Request, _inode: Inode, _nlookup: u64) {
        self.record("forget");
        panic!("forget panics to test handler panics");
    }

    async fn copy_file_range(
        &self,
        _req: Request,
        _inode: Inode,
        fh_in: u64,
        _off_in: u64,
        _inode_out: Inode,
        _fh_out: u64,
        _off_out: u64,
        length: u64,
        _flags: u64,
    ) -> Result<ReplyCopyFileRange> {
        self.copy_length.store(length, Ordering::SeqCst);

        let copied = if fh_in == OVERREPORTING_FH {
            length + 1
        } else {
            length
        };

        Ok(ReplyCopyFileRange { copied })
    }

    #[cfg(target_os = "freebsd")]
    async fn interrupt(&self, _req: Request, unique: u64) -> Result<()> {
        if unique == HANDLED_INTERRUPT {
            Ok(())
        } else {
            Err(libc::ENOSYS.into())
        }
    }

    async fn unlink(&self, _req: Request, _parent: Inode, name: &OsStr) -> Result<()> {
        match name.to_str() {
            Some("zero") => Err(0.into()),
            Some("negative") => Err(libc::c_int::MIN.into()),
            _ => Ok(()),
        }
    }

    async fn setxattr(
        &self,
        _req: Request,
        _inode: Inode,
        _name: &OsStr,
        _value: &[u8],
        _flags: u32,
        position: u32,
    ) -> Result<()> {
        self.setxattr_position.store(position, Ordering::SeqCst);
        Ok(())
    }

    /// `com.apple.ResourceFork` is read like a file. `user.unsupported` fails with `ENOTSUP`,
    /// `user.size` always replies with a size and anything else with 4 bytes of data, whatever
    /// size the kernel asked for.
    async fn getxattr(
        &self,
        _req: Request,
        _inode: Inode,
        name: &OsStr,
        size: u32,
        position: u32,
    ) -> Result<ReplyXAttr> {
        match name.to_str() {
            Some("com.apple.ResourceFork") if size != 0 => {
                let rest = XATTR_DATA.get(position as usize..).unwrap_or_default();
                let part = &rest[..rest.len().min(size as usize)];
                Ok(ReplyXAttr::Data(part.into()))
            }
            Some("com.apple.ResourceFork" | "user.size") => Ok(ReplyXAttr::Size(4)),
            Some("user.unsupported") => Err(libc::ENOTSUP.into()),
            _ => Ok(ReplyXAttr::Data(XATTR_DATA.into())),
        }
    }

    /// `HELLO` always replies with a size and anything else with 4 bytes of data,
    /// whatever size the kernel asked for.
    async fn listxattr(&self, _req: Request, inode: Inode, _size: u32) -> Result<ReplyXAttr> {
        if inode == HELLO {
            Ok(ReplyXAttr::Size(4))
        } else {
            Ok(ReplyXAttr::Data(XATTR_DATA.into()))
        }
    }

    async fn mknod(
        &self,
        _req: Request,
        _parent: Inode,
        _name: &OsStr,
        mode: u32,
        rdev: u32,
        umask: u32,
    ) -> Result<ReplyEntry> {
        self.creations
            .lock()
            .expect("no test panics while holding the creations lock")
            .push(("mknod", mode, rdev, umask));

        Err(libc::EEXIST.into())
    }

    async fn create(
        &self,
        _req: Request,
        _parent: Inode,
        _name: &OsStr,
        mode: u32,
        flags: u32,
        umask: u32,
    ) -> Result<ReplyCreated> {
        self.creations
            .lock()
            .expect("no test panics while holding the creations lock")
            .push(("create", mode, flags, umask));

        Err(libc::EEXIST.into())
    }

    async fn mkdir(
        &self,
        _req: Request,
        parent: Inode,
        name: &OsStr,
        mode: u32,
        umask: u32,
    ) -> Result<ReplyEntry> {
        self.mkdir_calls
            .lock()
            .expect("no test panics while holding the mkdir_calls lock")
            .push((parent, name.to_os_string(), mode, umask));

        if parent == ROOT && name == "subdir" {
            Ok(mkdir_entry())
        } else {
            Err(libc::EEXIST.into())
        }
    }

    async fn notify_reply(
        &self,
        _req: Request,
        _inode: Inode,
        _offset: u64,
        _data: bytes::Bytes,
    ) -> Result<()> {
        self.record("notify_reply");
        Err(libc::ENOSYS.into())
    }

    async fn batch_forget(&self, _req: Request, inodes: &[(Inode, u64)]) {
        self.batch_forgets
            .lock()
            .expect("no test panics while holding the batch_forgets lock")
            .push(inodes.to_vec());
        self.batch_forget_done.notify_one();
    }

    async fn lookup(&self, _req: Request, parent: Inode, name: &OsStr) -> Result<ReplyEntry> {
        if parent != ROOT || name != "hello" {
            return Err(libc::ENOENT.into());
        }

        let time = Timestamp::new(0, 0);

        Ok(ReplyEntry {
            entry_ttl: Duration::from_secs(1),
            attr_ttl: Duration::from_secs(1),
            attr: FileAttr {
                ino: HELLO,
                size: 0,
                blocks: 0,
                atime: time,
                mtime: time,
                ctime: time,
                #[cfg(target_os = "macos")]
                crtime: time,
                kind: FileType::RegularFile,
                perm: 0o644,
                nlink: 1,
                uid: 0,
                gid: 0,
                rdev: 0,
                #[cfg(target_os = "macos")]
                flags: 0,
                blksize: 4096,
            },
            generation: 0,
        })
    }

    /// Lists `a` to `d` with `attr.ino` 10 to 13 and `inode` 110 to 113, and records each name
    /// when the session polls for it. Records `unsent` when it has to undo lookups.
    async fn readdirplus<'a>(
        &'a self,
        _req: Request,
        _parent: Inode,
        fh: u64,
        _offset: u64,
        _lock_owner: u64,
    ) -> Result<ReplyDirectoryPlus<impl Stream<Item = Result<DirectoryEntryPlus>> + Send + 'a>>
    {
        let listing = ListingDropped(self);
        let entries = (0..).zip(["a", "b", "c", "d"]).map(move |(index, name)| {
            // borrows the whole guard, so the closure owns it until the stream is dropped
            let ListingDropped(fs) = &listing;
            if fh == FAILING_DIR_FH && index == 2 {
                fs.record("error");
                return Err(libc::EIO.into());
            }
            fs.record(name);

            let mut attr = mkdir_entry().attr;
            attr.ino = 10 + index;

            Ok(DirectoryEntryPlus {
                inode: 110 + index,
                generation: 0,
                kind: attr.kind,
                name: name.into(),
                offset: (index + 1) as _,
                attr,
                entry_ttl: Duration::ZERO,
                attr_ttl: Duration::ZERO,
            })
        });

        let entries = stream::iter(entries).chain(stream::poll_fn(move |_| {
            if fh != WAITING_DIR_FH {
                return Poll::Ready(None);
            }
            self.listing_waits.notify_one();
            Poll::Pending
        }));

        Ok(ReplyDirectoryPlus::new(entries).on_unsent(move |inodes| {
            self.record("unsent");
            *self
                .unsent
                .lock()
                .expect("no test panics while holding the unsent lock") = inodes;
        }))
    }

    #[cfg(feature = "file-lock")]
    async fn getlk(
        &self,
        _req: Request,
        _inode: Inode,
        _fh: u64,
        _lock_owner: u64,
        _start: u64,
        _end: u64,
        _type: u32,
        _pid: u32,
    ) -> Result<ReplyLock> {
        Err(libc::ENOSYS.into())
    }

    #[cfg(feature = "file-lock")]
    async fn setlk(
        &self,
        _req: Request,
        _inode: Inode,
        _fh: u64,
        _lock_owner: u64,
        _start: u64,
        _end: u64,
        _type: u32,
        _pid: u32,
        _block: bool,
    ) -> Result<()> {
        Err(libc::ENOSYS.into())
    }
}

struct Harness {
    kernel: KernelSide,
    session: JoinHandle<IoResult<()>>,
    fs: Arc<TestFs>,
}

impl Harness {
    fn start() -> Self {
        Self::start_with_grace(super::CALLBACK_GRACE)
    }

    fn start_with_grace(grace: Duration) -> Self {
        Self::start_with(TestFs::default(), grace)
    }

    fn start_with(fs: TestFs, grace: Duration) -> Self {
        Self::start_with_options(fs, grace, MountOptions::default())
    }

    fn start_with_options(fs: TestFs, grace: Duration, options: MountOptions) -> Self {
        let (connection, kernel) = FuseConnection::memory();
        let fs = Arc::new(fs);

        let mut session = Session::new(options);
        session.fuse_connection = Some(Arc::new(connection));
        session.filesystem = Some(fs.clone());
        session.callback_grace = grace;

        Self {
            kernel,
            session: tokio::spawn(session.inner_mount()),
            fs,
        }
    }

    fn send(&self, opcode: u32, unique: u64, nodeid: u64, body: &[u8]) {
        self.kernel
            .requests
            .send(Ok(request_frame(opcode, unique, nodeid, body)))
            .expect("the session holds the request receiver until it ends");
    }

    fn send_frame(&self, frame: Vec<u8>) {
        self.kernel
            .requests
            .send(Ok(frame))
            .expect("the session holds the request receiver until it ends");
    }

    fn send_read_error(&self, errno: i32) {
        self.kernel
            .requests
            .send(Err(std::io::Error::from_raw_os_error(errno)))
            .expect("the session holds the request receiver until it ends");
    }

    async fn reply(&mut self) -> Vec<u8> {
        timeout(WAIT, self.kernel.replies.recv())
            .await
            .expect("reply within the timeout")
            .expect("the session holds the reply sender until it ends")
    }

    async fn init(&mut self, offered_flags: u32) -> Vec<u8> {
        self.init_from_kernel_version(
            FUSE_KERNEL_VERSION,
            FUSE_KERNEL_MINOR_VERSION,
            offered_flags,
        )
        .await
    }

    /// INIT from a kernel that speaks ABI `kernel_major`.`kernel_minor`.
    async fn init_from_kernel_version(
        &mut self,
        kernel_major: u32,
        kernel_minor: u32,
        offered_flags: u32,
    ) -> Vec<u8> {
        self.send(
            fuse_opcode::FUSE_INIT as u32,
            1,
            0,
            &init_body_for_kernel_version(kernel_major, kernel_minor, offered_flags),
        );
        self.reply().await
    }

    /// Closes the device the way an unmount does and waits for the session to end.
    async fn finish(self) -> Arc<TestFs> {
        drop(self.kernel.requests);

        timeout(WAIT, self.session)
            .await
            .expect("session ends within the timeout")
            .expect("session task does not panic")
            .expect("session ends without an error");

        self.fs
    }
}

fn request_frame(opcode: u32, unique: u64, nodeid: u64, body: &[u8]) -> Vec<u8> {
    let len = u32::try_from(FUSE_IN_HEADER_SIZE + body.len()).expect("test frames are small");

    let mut frame = Vec::with_capacity(FUSE_IN_HEADER_SIZE + body.len());
    frame.extend_from_slice(&len.to_ne_bytes());
    frame.extend_from_slice(&opcode.to_ne_bytes());
    frame.extend_from_slice(&unique.to_ne_bytes());
    frame.extend_from_slice(&nodeid.to_ne_bytes());
    // uid, gid, pid, padding
    frame.extend_from_slice(&[0; 16]);
    frame.extend_from_slice(body);

    assert_eq!(frame.len(), len as usize);
    frame
}

fn u16_at(frame: &[u8], offset: usize) -> u16 {
    u16::from_ne_bytes(
        frame[offset..offset + 2]
            .try_into()
            .expect("slice is 2 bytes"),
    )
}

fn u32_at(frame: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(
        frame[offset..offset + 4]
            .try_into()
            .expect("slice is 4 bytes"),
    )
}

fn u64_at(frame: &[u8], offset: usize) -> u64 {
    u64::from_ne_bytes(
        frame[offset..offset + 8]
            .try_into()
            .expect("slice is 8 bytes"),
    )
}

/// `(len, error, unique)` from a `fuse_out_header`.
fn out_header(reply: &[u8]) -> (usize, i32, u64) {
    assert!(
        reply.len() >= FUSE_OUT_HEADER_SIZE,
        "reply shorter than its header"
    );

    (
        u32_at(reply, 0) as usize,
        u32_at(reply, 4) as i32,
        u64_at(reply, 8),
    )
}

#[tokio::test]
async fn init_replies_with_negotiated_parameters() {
    let mut harness = Harness::start();
    let offered = FUSE_ASYNC_READ | FUSE_BIG_WRITES;

    let reply = harness.init(offered).await;

    assert_eq!(reply.len(), FUSE_OUT_HEADER_SIZE + FUSE_INIT_OUT_SIZE);
    assert_eq!(out_header(&reply), (reply.len(), 0, 1));

    let init_out = &reply[FUSE_OUT_HEADER_SIZE..];
    assert_eq!(u32_at(init_out, 0), FUSE_KERNEL_VERSION);
    assert_eq!(u32_at(init_out, 4), FUSE_KERNEL_MINOR_VERSION);
    assert_eq!(u32_at(init_out, 8), MAX_READAHEAD);
    let flags = u32_at(init_out, 12);
    assert_eq!(
        flags & !offered,
        0,
        "replied flags {flags:#x} were not offered"
    );
    assert_ne!(flags & FUSE_ASYNC_READ, 0);
    assert_eq!(u16_at(init_out, 16), DEFAULT_MAX_BACKGROUND);
    assert_eq!(u16_at(init_out, 18), 9);
    assert_eq!(u32_at(init_out, 20), MAX_WRITE);

    let fs = harness.finish().await;
    assert!(fs.destroyed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn init_reply_fits_older_kernels() {
    let cases = [
        ("ABI 7.19, macFUSE", 7, 19, FUSE_COMPAT_22_INIT_OUT_SIZE),
        ("ABI 7.22, Linux 3.10", 7, 22, FUSE_COMPAT_22_INIT_OUT_SIZE),
        ("ABI 7.23, Linux 3.15", 7, 23, FUSE_INIT_OUT_SIZE),
        (
            "current ABI",
            FUSE_KERNEL_VERSION,
            FUSE_KERNEL_MINOR_VERSION,
            FUSE_INIT_OUT_SIZE,
        ),
        ("future major 8.0", 8, 0, FUSE_INIT_OUT_SIZE),
    ];

    for (name, kernel_major, kernel_minor, expected_size) in cases {
        let mut harness = Harness::start();
        let reply = harness
            .init_from_kernel_version(kernel_major, kernel_minor, FUSE_ASYNC_READ)
            .await;
        harness.finish().await;

        assert_eq!(
            reply.len(),
            FUSE_OUT_HEADER_SIZE + expected_size,
            "{name}: reply size"
        );
        assert_eq!(out_header(&reply), (reply.len(), 0, 1), "{name}: header");

        let init_out = &reply[FUSE_OUT_HEADER_SIZE..];
        assert_eq!(u32_at(init_out, 0), FUSE_KERNEL_VERSION, "{name}: major");
        assert_eq!(
            u32_at(init_out, 4),
            FUSE_KERNEL_MINOR_VERSION,
            "{name}: minor"
        );
        assert_eq!(u32_at(init_out, 8), MAX_READAHEAD, "{name}: max_readahead");
        assert_eq!(u32_at(init_out, 12), FUSE_ASYNC_READ, "{name}: flags");
        assert_eq!(
            u16_at(init_out, 16),
            DEFAULT_MAX_BACKGROUND,
            "{name}: max_background"
        );
        assert_eq!(u16_at(init_out, 18), 9, "{name}: congestion_threshold");
        assert_eq!(u32_at(init_out, 20), MAX_WRITE, "{name}: max_write");
        if expected_size == FUSE_INIT_OUT_SIZE {
            assert_eq!(u32_at(init_out, 24), DEFAULT_TIME_GRAN, "{name}: time_gran");
        }
    }
}

#[tokio::test]
async fn short_pre_7_6_init_request_replies_einval() {
    let mut harness = Harness::start();
    // Pre-7.6 kernels sent an 8-byte `fuse_init_in_out` containing only `(major, minor)`.
    let mut short_body = Vec::with_capacity(8);
    short_body.extend_from_slice(&FUSE_KERNEL_VERSION.to_ne_bytes());
    short_body.extend_from_slice(&4u32.to_ne_bytes());

    harness.send(fuse_opcode::FUSE_INIT as u32, 1, 0, &short_body);
    let reply = harness.reply().await;
    assert_eq!(out_header(&reply), (FUSE_OUT_HEADER_SIZE, -libc::EINVAL, 1));

    let err = timeout(WAIT, harness.session)
        .await
        .expect("session ends within the timeout")
        .expect("session task does not panic")
        .expect_err("short INIT body must fail the session");
    assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    assert!(!harness.fs.destroyed.load(Ordering::SeqCst));
}

async fn negotiated_background_limits(
    max_background: Option<u16>,
    congestion_threshold: Option<u16>,
) -> (u16, u16) {
    let fs = TestFs {
        max_background: max_background.map(|v| NonZeroU16::new(v).expect("nonzero test value")),
        congestion_threshold: congestion_threshold
            .map(|v| NonZeroU16::new(v).expect("nonzero test value")),
        ..TestFs::default()
    };
    let mut harness =
        Harness::start_with_options(fs, super::CALLBACK_GRACE, MountOptions::default());
    let reply = harness.init(0).await;
    assert_eq!(reply.len(), FUSE_OUT_HEADER_SIZE + FUSE_INIT_OUT_SIZE);
    assert_eq!(out_header(&reply), (reply.len(), 0, 1));
    harness.finish().await;

    let init_out = &reply[FUSE_OUT_HEADER_SIZE..];
    (u16_at(init_out, 16), u16_at(init_out, 18))
}

#[tokio::test]
async fn init_negotiates_background_and_congestion_limits() {
    let cases = [
        ("default", None, None, (12, 9)),
        ("custom max_background only", Some(64), None, (64, 48)),
        ("explicit both", Some(64), Some(32), (64, 32)),
        ("explicit threshold only", None, Some(6), (12, 6)),
        (
            "max_background = 1 floors threshold at 1",
            Some(1),
            None,
            (1, 1),
        ),
        (
            "u16::MAX avoids u16 overflow",
            Some(u16::MAX),
            None,
            (u16::MAX, 49151),
        ),
        (
            "threshold above custom max_background is clamped",
            Some(16),
            Some(17),
            (16, 16),
        ),
        (
            "threshold above default max_background is clamped",
            None,
            Some(20),
            (12, 12),
        ),
    ];

    for (label, max_bg, threshold, expected) in cases {
        assert_eq!(
            negotiated_background_limits(max_bg, threshold).await,
            expected,
            "{label}"
        );
    }
}

/// Flags the session must negotiate only when its `MountOptions` opt in.
fn opt_in_flags() -> u32 {
    let flags = FUSE_ATOMIC_O_TRUNC | FUSE_EXPORT_SUPPORT | FUSE_POSIX_ACL;
    #[cfg(target_os = "macos")]
    let flags = flags | FUSE_CASE_INSENSITIVE;
    #[cfg(not(target_os = "macos"))]
    let flags = flags | FUSE_CACHE_SYMLINKS | FUSE_NO_OPENDIR_SUPPORT;
    flags
}

async fn negotiated_flags(options: MountOptions, offered: u32) -> u32 {
    let mut harness =
        Harness::start_with_options(TestFs::default(), super::CALLBACK_GRACE, options);
    let reply = harness.init(offered).await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 1));
    harness.finish().await;

    u32_at(&reply[FUSE_OUT_HEADER_SIZE..], 12)
}

#[tokio::test]
async fn init_does_not_negotiate_capabilities_by_default() {
    // default_permissions used to turn on FUSE_POSIX_ACL; it no longer does.
    let mut options = MountOptions::default();
    options.default_permissions(true);

    let flags = negotiated_flags(options, opt_in_flags()).await;

    assert_eq!(
        flags & opt_in_flags(),
        0,
        "replied flags {flags:#x} enable a capability without opt-in"
    );
}

#[tokio::test]
async fn init_negotiates_each_opted_in_capability() {
    let mut options = MountOptions::default();
    options
        .atomic_o_trunc(true)
        .export_support(true)
        .posix_acl(true)
        .cache_symlinks(true)
        .no_open_dir_support(true);
    #[cfg(target_os = "macos")]
    options.case_insensitive(true);

    let flags = negotiated_flags(options.clone(), opt_in_flags()).await;
    assert_eq!(flags & opt_in_flags(), opt_in_flags());

    // An opt-in is still limited to what the kernel offers.
    let flags = negotiated_flags(options, 0).await;
    assert_eq!(flags & opt_in_flags(), 0);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn init_declines_linux_flags_that_macfuse_reuses() {
    // Linux names: FUSE_MAX_PAGES, FUSE_CACHE_SYMLINKS, FUSE_NO_OPENDIR_SUPPORT.
    // macFUSE names: FUSE_PAYLOAD_BUF, FUSE_ACCESS_EXTENDED, FUSE_NODE_RWLOCK.
    let reused = 1 << 22 | 1 << 23 | 1 << 24;
    let mut options = MountOptions::default();
    options.cache_symlinks(true).no_open_dir_support(true);

    assert_eq!(negotiated_flags(options, reused).await, 0);
}

#[cfg(all(target_os = "linux", feature = "file-lock"))]
#[tokio::test]
async fn init_negotiates_posix_locks_unless_the_options_decline_them() {
    let flags = negotiated_flags(MountOptions::default(), FUSE_POSIX_LOCKS).await;
    assert_eq!(flags & FUSE_POSIX_LOCKS, FUSE_POSIX_LOCKS);

    let mut options = MountOptions::default();
    options.posix_locks(false);
    let flags = negotiated_flags(options, FUSE_POSIX_LOCKS).await;
    assert_eq!(flags & FUSE_POSIX_LOCKS, 0);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn init_replies_with_one_page_cache_mode() {
    let default = MountOptions::default();
    let mut explicit = MountOptions::default();
    explicit.explicit_inval_data(true);
    let both = FUSE_AUTO_INVAL_DATA | FUSE_EXPLICIT_INVAL_DATA;
    for (options, offered, expected) in [
        (&default, both, FUSE_AUTO_INVAL_DATA),
        (&explicit, both, FUSE_EXPLICIT_INVAL_DATA),
        // Linux before 5.2
        (&explicit, FUSE_AUTO_INVAL_DATA, FUSE_AUTO_INVAL_DATA),
    ] {
        let flags = negotiated_flags(options.clone(), offered).await;

        assert_eq!(flags & both, expected, "offered {offered:#x}, {options:?}");
    }
}

#[tokio::test]
async fn init_replies_with_the_requested_readdirplus_mode() {
    let default = MountOptions::default();
    let mut forced = MountOptions::default();
    forced.force_readdir_plus(true);
    let mut disabled = MountOptions::default();
    disabled.disable_readdir_plus(true);
    let mut forced_and_disabled = forced.clone();
    forced_and_disabled.disable_readdir_plus(true);
    let both = FUSE_DO_READDIRPLUS | FUSE_READDIRPLUS_AUTO;
    for (options, offered, expected) in [
        (&default, both, both),
        (&forced, both, FUSE_DO_READDIRPLUS),
        (&forced, 0, FUSE_DO_READDIRPLUS),
        (&disabled, both, 0),
        (&forced_and_disabled, both, FUSE_DO_READDIRPLUS),
    ] {
        let flags = negotiated_flags(options.clone(), offered).await;

        assert_eq!(flags & both, expected, "offered {offered:#x}, {options:?}");
    }
}

#[tokio::test]
async fn lookup_replies_with_entry_or_errno() {
    let mut harness = Harness::start();
    harness.init(0).await;

    harness.send(fuse_opcode::FUSE_LOOKUP as u32, 2, ROOT, b"hello\0");
    harness.send(fuse_opcode::FUSE_LOOKUP as u32, 3, ROOT, b"missing\0");

    // Handlers run concurrently, so match replies by unique.
    let mut replies = [harness.reply().await, harness.reply().await];
    replies.sort_by_key(|reply| out_header(reply).2);
    let [found, missing] = replies;

    assert_eq!(found.len(), FUSE_OUT_HEADER_SIZE + FUSE_ENTRY_OUT_SIZE);
    assert_eq!(out_header(&found), (found.len(), 0, 2));
    assert_eq!(u64_at(&found, FUSE_OUT_HEADER_SIZE), HELLO);

    assert_eq!(
        out_header(&missing),
        (FUSE_OUT_HEADER_SIZE, -libc::ENOENT, 3)
    );

    harness.finish().await;
}

#[tokio::test]
async fn statfs_has_a_default_reply() {
    let mut harness = Harness::start();
    harness.init(0).await;

    harness.send(fuse_opcode::FUSE_STATFS as u32, 2, ROOT, &[]);
    let reply = harness.reply().await;
    harness.finish().await;

    assert_eq!(
        out_header(&reply),
        (FUSE_OUT_HEADER_SIZE + FUSE_STATFS_OUT_SIZE, 0, 2)
    );
    let statfs_out = &reply[FUSE_OUT_HEADER_SIZE..];
    assert_eq!(u32_at(statfs_out, 40), 512, "bsize");
    assert_eq!(u32_at(statfs_out, 44), 255, "namelen");
    assert_eq!(u32_at(statfs_out, 48), 512, "frsize");
}

#[tokio::test]
async fn unknown_opcode_gets_enosys_and_dispatch_continues() {
    let mut harness = Harness::start();
    harness.init(0).await;

    harness.send(UNKNOWN_OPCODE, 4, ROOT, &[]);
    assert_eq!(
        out_header(&harness.reply().await),
        (FUSE_OUT_HEADER_SIZE, -libc::ENOSYS, 4)
    );

    harness.send(fuse_opcode::FUSE_LOOKUP as u32, 5, ROOT, b"hello\0");
    assert_eq!(out_header(&harness.reply().await).1, 0);

    harness.finish().await;
}

/// macFUSE ends the whole mount when one of these requests stays unanswered.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn unsupported_macos_requests_get_one_enosys_each() {
    let mut harness = Harness::start();
    harness.init(FUSE_VOL_RENAME | FUSE_XTIMES).await;

    for (unique, opcode) in [
        (2, fuse_opcode::FUSE_SETVOLNAME),
        (3, fuse_opcode::FUSE_GETXTIMES),
        (4, fuse_opcode::FUSE_EXCHANGE),
    ] {
        harness.send(opcode as u32, unique, ROOT, &[]);
        assert_eq!(
            out_header(&harness.reply().await),
            (FUSE_OUT_HEADER_SIZE, -libc::ENOSYS, unique)
        );
    }

    // Replies are in order here, so a second one would arrive before the LOOKUP reply.
    harness.send(fuse_opcode::FUSE_LOOKUP as u32, 5, ROOT, b"hello\0");
    let reply = harness.reply().await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 5));

    harness.finish().await;
}

fn copy_file_range_body(fh_in: u64, len: u64) -> Vec<u8> {
    let mut body = Vec::new();
    // fh_in, off_in, nodeid_out, fh_out, off_out, len, flags
    for field in [fh_in, 0, HELLO, 1, 0, len, 0] {
        body.extend_from_slice(&field.to_ne_bytes());
    }
    body
}

#[tokio::test]
async fn copy_file_range_bounds_delegated_length() {
    let mut harness = Harness::start();
    harness.init(0).await;
    let wire_max = u64::from(u32::MAX);

    let body = copy_file_range_body(1, wire_max + 10);
    harness.send(fuse_opcode::FUSE_COPY_FILE_RANGE as u32, 6, HELLO, &body);
    let reply = harness.reply().await;

    assert_eq!(harness.fs.copy_length.load(Ordering::SeqCst), wire_max);
    assert_eq!(reply.len(), FUSE_OUT_HEADER_SIZE + FUSE_WRITE_OUT_SIZE);
    assert_eq!(out_header(&reply), (reply.len(), 0, 6));
    assert_eq!(u32_at(&reply, FUSE_OUT_HEADER_SIZE), u32::MAX);

    let body = copy_file_range_body(OVERREPORTING_FH, wire_max + 10);
    harness.send(fuse_opcode::FUSE_COPY_FILE_RANGE as u32, 7, HELLO, &body);
    assert_eq!(
        out_header(&harness.reply().await),
        (FUSE_OUT_HEADER_SIZE, -libc::EIO, 7)
    );

    harness.finish().await;
}

#[tokio::test]
async fn invalid_errno_becomes_eio() {
    let mut harness = Harness::start();
    harness.init(0).await;

    for (unique, name) in [(8, b"zero\0".as_slice()), (9, b"negative\0")] {
        harness.send(fuse_opcode::FUSE_UNLINK as u32, unique, ROOT, name);
        assert_eq!(
            out_header(&harness.reply().await),
            (FUSE_OUT_HEADER_SIZE, -libc::EIO, unique)
        );
    }

    harness.send(fuse_opcode::FUSE_UNLINK as u32, 10, ROOT, b"hello\0");
    assert_eq!(
        out_header(&harness.reply().await),
        (FUSE_OUT_HEADER_SIZE, 0, 10)
    );

    harness.finish().await;
}

#[tokio::test]
async fn malformed_init_gets_einval_and_ends_session() {
    let mut harness = Harness::start();

    harness.send(fuse_opcode::FUSE_INIT as u32, 1, 0, &[0; 4]);
    assert_eq!(
        out_header(&harness.reply().await),
        (FUSE_OUT_HEADER_SIZE, -libc::EINVAL, 1)
    );

    let result = timeout(WAIT, harness.session)
        .await
        .expect("session ends within the timeout")
        .expect("session task does not panic");
    assert!(result.is_err(), "session ended with {result:?}");
}

/// A `fuse_getxattr_in` asking for `size` bytes, followed by `name` for GETXATTR.
fn xattr_body(size: u32, name: &[u8]) -> Vec<u8> {
    let mut body = size.to_ne_bytes().to_vec();
    body.resize(size_of::<fuse_getxattr_in>(), 0);
    body.extend_from_slice(name);
    body
}

#[tokio::test]
async fn invalid_xattr_reply_is_eio() {
    let getxattr = fuse_opcode::FUSE_GETXATTR as u32;
    let listxattr = fuse_opcode::FUSE_LISTXATTR as u32;
    let data_len = XATTR_DATA.len() as u32;
    let mut harness = Harness::start();
    harness.init(0).await;

    // (opcode, nodeid, requested size, name): each reply breaks the request.
    let invalid: [(u32, Inode, u32, &[u8]); 6] = [
        (getxattr, HELLO, data_len - 1, b"user.data\0"),
        (getxattr, HELLO, 0, b"user.data\0"),
        (getxattr, HELLO, 8, b"user.size\0"),
        (listxattr, ROOT, data_len - 1, b""),
        (listxattr, ROOT, 0, b""),
        (listxattr, HELLO, 8, b""),
    ];

    for (unique, (opcode, nodeid, size, name)) in (11..).zip(invalid) {
        harness.send(opcode, unique, nodeid, &xattr_body(size, name));
        assert_eq!(
            out_header(&harness.reply().await),
            (FUSE_OUT_HEADER_SIZE, -libc::EIO, unique),
            "opcode {opcode}, nodeid {nodeid}, size {size}"
        );
    }

    harness.send(getxattr, 20, HELLO, &xattr_body(data_len, b"user.data\0"));
    let reply = harness.reply().await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 20));
    assert_eq!(&reply[FUSE_OUT_HEADER_SIZE..], XATTR_DATA);

    harness.send(listxattr, 21, HELLO, &xattr_body(0, b""));
    let reply = harness.reply().await;
    assert_eq!(reply.len(), FUSE_OUT_HEADER_SIZE + FUSE_GETXATTR_OUT_SIZE);
    assert_eq!(out_header(&reply), (reply.len(), 0, 21));
    assert_eq!(u32_at(&reply, FUSE_OUT_HEADER_SIZE), data_len);

    harness.finish().await;
}

/// XNU writes a resource fork in 128 KiB parts, each at its own position.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn setxattr_gets_the_position() {
    const POSITION: u32 = 128 * 1024;
    let data_len = XATTR_DATA.len() as u32;
    let mut harness = Harness::start();
    harness.init(0).await;

    let mut body = Vec::new();
    // size, flags, position, padding
    for field in [data_len, 0, POSITION, 0] {
        body.extend_from_slice(&field.to_ne_bytes());
    }
    body.extend_from_slice(b"com.apple.ResourceFork\0");
    body.extend_from_slice(XATTR_DATA);
    harness.send(fuse_opcode::FUSE_SETXATTR as u32, 2, HELLO, &body);
    assert_eq!(
        out_header(&harness.reply().await),
        (FUSE_OUT_HEADER_SIZE, 0, 2)
    );
    assert_eq!(
        harness.fs.setxattr_position.load(Ordering::SeqCst),
        POSITION
    );

    harness.finish().await;
}

/// macOS reads a resource fork in parts. The other systems send no position, only padding.
#[tokio::test]
async fn getxattr_reads_a_resource_fork_from_the_position() {
    let getxattr = fuse_opcode::FUSE_GETXATTR as u32;
    let fork = b"com.apple.ResourceFork\0";
    let position_at = if cfg!(target_os = "macos") { 8 } else { 4 };
    let body = |size: u32, position: u32, name: &[u8]| {
        let mut body = xattr_body(size, name);
        body[position_at..position_at + 4].copy_from_slice(&position.to_ne_bytes());
        body
    };
    let mut harness = Harness::start();
    harness.init(0).await;

    harness.send(getxattr, 2, HELLO, &body(0, 0, fork));
    let reply = harness.reply().await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 2));
    assert_eq!(u32_at(&reply, FUSE_OUT_HEADER_SIZE), 4);

    // The start, the rest and the end of the 4 bytes.
    for (unique, position, on_macos) in [(3, 0, b"abc".as_slice()), (4, 3, b"d"), (5, 4, b"")] {
        let data = if cfg!(target_os = "macos") {
            on_macos
        } else {
            b"abc"
        };
        harness.send(getxattr, unique, HELLO, &body(3, position, fork));
        let reply = harness.reply().await;
        assert_eq!(out_header(&reply), (reply.len(), 0, unique));
        assert_eq!(
            &reply[FUSE_OUT_HEADER_SIZE..],
            data,
            "from position {position}"
        );
    }

    // An error must arrive unchanged: after ENOTSUP for a fork, XNU reads the `._` file.
    harness.send(getxattr, 6, HELLO, &body(3, 3, b"user.unsupported\0"));
    assert_eq!(
        out_header(&harness.reply().await),
        (FUSE_OUT_HEADER_SIZE, -libc::ENOTSUP, 6)
    );

    harness.finish().await;
}

fn init_body(offered_flags: u32) -> Vec<u8> {
    init_body_for_kernel_version(
        FUSE_KERNEL_VERSION,
        FUSE_KERNEL_MINOR_VERSION,
        offered_flags,
    )
}

fn init_body_for_kernel_version(
    kernel_major: u32,
    kernel_minor: u32,
    offered_flags: u32,
) -> Vec<u8> {
    let mut body = Vec::new();
    for field in [kernel_major, kernel_minor, MAX_READAHEAD, offered_flags] {
        body.extend_from_slice(&field.to_ne_bytes());
    }
    body
}

/// Frames whose header `len` disagrees with the bytes delivered, plus one shorter than a header.
fn malformed_frames(
    opcode: u32,
    unique: u64,
    nodeid: u64,
    body: &[u8],
) -> Vec<(&'static str, Vec<u8>)> {
    let frame = request_frame(opcode, unique, nodeid, body);
    let with_len = |len: usize| {
        let mut frame = frame.clone();
        let len = u32::try_from(len).expect("test frames are small");
        frame[..4].copy_from_slice(&len.to_ne_bytes());
        frame
    };

    vec![
        ("short header", frame[..FUSE_IN_HEADER_SIZE - 1].to_vec()),
        ("len below header size", with_len(FUSE_IN_HEADER_SIZE - 1)),
        ("len below bytes read", with_len(frame.len() - 1)),
        ("len above bytes read", with_len(frame.len() + 8)),
    ]
}

#[tokio::test]
async fn malformed_init_frame_ends_session() {
    let init = fuse_opcode::FUSE_INIT as u32;

    for (case, frame) in malformed_frames(init, 1, 0, &init_body(0)) {
        let Harness {
            mut kernel,
            session,
            fs,
        } = Harness::start();
        kernel
            .requests
            .send(Ok(frame))
            .expect("the session holds the request receiver until it ends");

        let err = timeout(WAIT, session)
            .await
            .expect("session ends within the timeout")
            .expect("session task does not panic")
            .expect_err(case);

        assert_eq!(err.kind(), ErrorKind::InvalidData, "{case}: {err}");
        assert!(kernel.replies.try_recv().is_err(), "{case}: got a reply");
        assert!(!fs.destroyed.load(Ordering::SeqCst), "{case}");
    }
}

#[tokio::test]
async fn malformed_frame_ends_session() {
    let lookup = fuse_opcode::FUSE_LOOKUP as u32;

    for (case, frame) in malformed_frames(lookup, 2, ROOT, b"hello\0") {
        let mut harness = Harness::start();
        harness.init(0).await;
        harness.send_frame(frame);

        let Harness {
            mut kernel,
            session,
            fs,
        } = harness;
        let err = timeout(WAIT, session)
            .await
            .expect("session ends within the timeout")
            .expect("session task does not panic")
            .expect_err(case);

        assert_eq!(err.kind(), ErrorKind::InvalidData, "{case}: {err}");
        assert!(kernel.replies.try_recv().is_err(), "{case}: got a reply");
        assert!(fs.destroyed.load(Ordering::SeqCst), "{case}");
    }
}

#[tokio::test]
async fn transient_read_errors_are_retried() {
    let mut harness = Harness::start();
    for errno in [libc::EINTR, libc::EAGAIN, libc::ENOENT] {
        harness.send_read_error(errno);
    }
    harness.init(0).await;

    for errno in [libc::EINTR, libc::EAGAIN, libc::ENOENT] {
        harness.send_read_error(errno);
    }
    harness.send(fuse_opcode::FUSE_LOOKUP as u32, 2, ROOT, b"hello\0");
    let reply = harness.reply().await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 2));

    harness.finish().await;
}

#[tokio::test]
async fn connection_abort_ends_session_cleanly() {
    let mut harness = Harness::start();
    harness.init(0).await;
    harness.send_read_error(libc::ECONNABORTED);

    timeout(WAIT, harness.session)
        .await
        .expect("session ends within the timeout")
        .expect("session task does not panic")
        .expect("an aborted connection ends the session without an error");
    assert!(harness.fs.destroyed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn persistent_read_error_ends_session() {
    let mut harness = Harness::start();
    harness.init(0).await;
    harness.send_read_error(libc::EIO);

    let (err, fs) = session_error(harness).await;
    assert_eq!(err.raw_os_error(), Some(libc::EIO), "{err}");
    assert!(fs.destroyed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn read_error_before_init_ends_session() {
    let harness = Harness::start();
    harness.send_read_error(libc::EIO);

    let (err, fs) = session_error(harness).await;
    assert_eq!(err.raw_os_error(), Some(libc::EIO), "{err}");
    assert!(!fs.destroyed.load(Ordering::SeqCst));
}

/// Inits the session and returns the notifier the filesystem got in `ready`.
async fn ready_notify(harness: &mut Harness) -> Notify {
    ready_notify_from_kernel(harness, FUSE_KERNEL_MINOR_VERSION).await
}

/// Like [`ready_notify`], with a kernel that speaks ABI 7.`kernel_minor`.
async fn ready_notify_from_kernel(harness: &mut Harness, kernel_minor: u32) -> Notify {
    harness
        .init_from_kernel_version(FUSE_KERNEL_VERSION, kernel_minor, 0)
        .await;
    // Dispatch starts after `ready` returns, so any reply proves `ready` ran.
    harness.send(fuse_opcode::FUSE_LOOKUP as u32, 2, ROOT, b"hello\0");
    harness.reply().await;

    harness
        .fs
        .notify
        .lock()
        .expect("no test panics while holding the notify lock")
        .clone()
        .expect("ready stores the notifier")
}

#[tokio::test]
async fn rejected_notification_keeps_session() {
    // An errno the platform's kernel returns for a rejected notification without ending the connection.
    #[cfg(target_os = "linux")]
    let rejected = libc::ENOTEMPTY;
    #[cfg(target_os = "freebsd")]
    let rejected = libc::ENOSYS;
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    let rejected = libc::ENOENT;

    let mut harness = Harness::start();
    let notify = ready_notify(&mut harness).await;

    harness.kernel.fail_next_write(rejected);
    let error = notify
        .invalid_entry(ROOT, "hello".into())
        .await
        .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(rejected));

    harness.send(fuse_opcode::FUSE_LOOKUP as u32, 3, ROOT, b"hello\0");
    let reply = harness.reply().await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 3));

    harness.finish().await;
}

#[tokio::test]
async fn checked_invalidation_reports_a_local_rejection() {
    let mut harness = Harness::start();
    let notify = ready_notify(&mut harness).await;
    notify.clone().invalid_inode(HELLO, 0, 0).await.unwrap();
    let frame = harness.reply().await;
    assert_eq!(
        out_header(&frame),
        (
            FUSE_OUT_HEADER_SIZE + FUSE_NOTIFY_INVAL_INODE_OUT_SIZE,
            fuse_notify_code::FUSE_NOTIFY_INVAL_INODE as i32,
            0
        )
    );
    harness.kernel.fail_next_write(libc::ENOENT);
    let error = notify.invalid_inode(HELLO, 0, 0).await.unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
    harness.send(fuse_opcode::FUSE_LOOKUP as u32, 3, ROOT, b"hello\0");
    let reply = harness.reply().await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 3));
    harness.finish().await;
}

#[tokio::test]
async fn name_notifications_follow_the_kernel_layout() {
    let mut harness = Harness::start();
    let notify = ready_notify_from_kernel(&mut harness, 44).await;

    notify
        .clone()
        .invalid_entry(ROOT, "hello".into())
        .await
        .unwrap();
    let invalid = harness.reply().await;
    notify
        .clone()
        .expire_entry(ROOT, "hello".into())
        .await
        .unwrap();
    let expire = harness.reply().await;

    // struct fuse_notify_inval_entry_out: parent, namelen, flags. The name follows with its NUL.
    for (frame, flags) in [(&invalid, 0), (&expire, 1)] {
        assert_eq!(out_header(frame), (16 + 16 + 6, 3, 0));
        assert_eq!(u64_at(frame, 16), ROOT);
        assert_eq!(u32_at(frame, 24), 5);
        assert_eq!(u32_at(frame, 28), flags);
        assert_eq!(&frame[32..], b"hello\0");
    }

    notify.increment_epoch().await.unwrap();
    let epoch = harness.reply().await;
    assert_eq!(epoch.len(), 16);
    assert_eq!(out_header(&epoch), (16, 8, 0));

    harness.finish().await;
}

#[tokio::test]
async fn name_notifications_the_kernel_lacks_are_not_sent() {
    for (kernel_minor, expire_supported) in [(37, false), (38, true), (43, true)] {
        let mut harness = Harness::start();
        let notify = ready_notify_from_kernel(&mut harness, kernel_minor).await;

        let expired = notify.clone().expire_entry(ROOT, "hello".into()).await;
        if expire_supported {
            expired.unwrap();
            harness.reply().await;
        } else {
            assert_eq!(expired.unwrap_err().raw_os_error(), Some(libc::ENOSYS));
        }
        let error = notify.increment_epoch().await.unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOSYS));

        // The next frame is the reply, so nothing was sent for the refused notifications.
        harness.send(fuse_opcode::FUSE_LOOKUP as u32, 3, ROOT, b"hello\0");
        let reply = harness.reply().await;
        assert_eq!(out_header(&reply), (reply.len(), 0, 3));
        harness.finish().await;
    }
}

/// Exercise the public API for every notification, including those without mounted tests.
async fn send_test_notification(notify: Notify, code: &fuse_notify_code) -> IoResult<()> {
    match code {
        fuse_notify_code::FUSE_POLL => notify.wakeup(7).await,
        fuse_notify_code::FUSE_NOTIFY_INVAL_INODE => notify.invalid_inode(HELLO, 0, 0).await,
        fuse_notify_code::FUSE_NOTIFY_INVAL_ENTRY => {
            notify.invalid_entry(ROOT, "hello".into()).await
        }
        fuse_notify_code::FUSE_NOTIFY_DELETE => notify.delete(ROOT, HELLO, "hello".into()).await,
        fuse_notify_code::FUSE_NOTIFY_STORE => notify.store(HELLO, 0, &b"hello"[..]).await,
        fuse_notify_code::FUSE_NOTIFY_RETRIEVE => notify.retrieve(7, HELLO, 0, 5).await,
        fuse_notify_code::FUSE_NOTIFY_INC_EPOCH => notify.increment_epoch().await,
    }
}

/// A kernel with every code in [`notification_codes`].
const ALL_NOTIFICATIONS_MINOR: u32 = 44;

fn notification_codes() -> [fuse_notify_code; 7] {
    [
        fuse_notify_code::FUSE_POLL,
        fuse_notify_code::FUSE_NOTIFY_INVAL_INODE,
        fuse_notify_code::FUSE_NOTIFY_INVAL_ENTRY,
        fuse_notify_code::FUSE_NOTIFY_DELETE,
        fuse_notify_code::FUSE_NOTIFY_STORE,
        fuse_notify_code::FUSE_NOTIFY_RETRIEVE,
        fuse_notify_code::FUSE_NOTIFY_INC_EPOCH,
    ]
}

#[tokio::test]
async fn every_notification_reports_success_and_local_rejection() {
    for code in notification_codes() {
        let mut harness = Harness::start();
        let notify = ready_notify_from_kernel(&mut harness, ALL_NOTIFICATIONS_MINOR).await;
        send_test_notification(notify.clone(), &code).await.unwrap();
        let frame = harness.reply().await;

        harness.kernel.fail_next_write(libc::ENOENT);
        let error = send_test_notification(notify, &code).await.unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
        assert_eq!(out_header(&frame), (frame.len(), code as i32, 0));
        // Any synthetic reply with unique 0 would arrive before this unrelated reply.
        harness.send(fuse_opcode::FUSE_LOOKUP as u32, 3, ROOT, b"hello\0");
        let reply = harness.reply().await;
        assert_eq!(out_header(&reply), (reply.len(), 0, 3));
        harness.finish().await;
    }
}

#[tokio::test]
async fn every_notification_reports_a_disconnected_transport() {
    for code in notification_codes() {
        let mut harness = Harness::start();
        let notify = ready_notify_from_kernel(&mut harness, ALL_NOTIFICATIONS_MINOR).await;
        harness.kernel.replies.close();
        let error = send_test_notification(notify, &code).await.unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENODEV));
        let (_, fs) = session_error(harness).await;
        assert!(fs.destroyed.load(Ordering::SeqCst));
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn notification_rejection_never_uses_reply_fallback() {
    for code in notification_codes() {
        let mut harness = Harness::start();
        let notify = ready_notify_from_kernel(&mut harness, ALL_NOTIFICATIONS_MINOR).await;
        harness.kernel.fail_next_write(libc::EINVAL);
        let error = send_test_notification(notify, &code).await.unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
        // EINVAL on an ordinary reply triggers an EIO fallback. Notifications must not.
        harness.send(fuse_opcode::FUSE_LOOKUP as u32, 3, ROOT, b"hello\0");
        let reply = harness.reply().await;
        assert_eq!(out_header(&reply), (reply.len(), 0, 3));
        harness.finish().await;
    }
}

#[tokio::test]
async fn every_notification_rejects_an_incomplete_write() {
    for code in notification_codes() {
        let mut harness = Harness::start();
        let notify = ready_notify_from_kernel(&mut harness, ALL_NOTIFICATIONS_MINOR).await;
        // Shorter than a header, because `FUSE_NOTIFY_INC_EPOCH` is only a header.
        harness.kernel.short_next_write(FUSE_OUT_HEADER_SIZE - 1);
        let error = send_test_notification(notify, &code).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::WriteZero);
        let (_, fs) = session_error(harness).await;
        assert!(fs.destroyed.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn checked_invalidation_reports_a_broken_connection() {
    let mut harness = Harness::start();
    let notify = ready_notify(&mut harness).await;
    harness.kernel.fail_next_write(libc::EIO);
    let error = notify.invalid_inode(HELLO, 0, 0).await.unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO));
    let (_, fs) = session_error(harness).await;
    assert!(fs.destroyed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn checked_invalidation_rejects_an_incomplete_write() {
    let mut harness = Harness::start();
    let notify = ready_notify(&mut harness).await;
    harness.kernel.short_next_write(16);
    let error = notify.invalid_inode(HELLO, 0, 0).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::WriteZero);
    let (_, fs) = session_error(harness).await;
    assert!(fs.destroyed.load(Ordering::SeqCst));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn checked_invalidation_waits_for_the_write_without_blocking_replies() {
    let mut harness = Harness::start();
    let notify = ready_notify(&mut harness).await;
    let mut gate = harness.kernel.gate_next_write();
    let notification = tokio::spawn(async move { notify.invalid_inode(HELLO, 0, 0).await });
    timeout(WAIT, &mut gate.entered).await.unwrap().unwrap();
    assert!(!notification.is_finished());
    harness.send(fuse_opcode::FUSE_LOOKUP as u32, 3, ROOT, b"hello\0");
    let reply = harness.reply().await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 3));
    assert!(gate.release());
    timeout(WAIT, notification).await.unwrap().unwrap().unwrap();
    assert_eq!(out_header(&harness.reply().await).2, 0);
    harness.finish().await;
}

#[tokio::test]
async fn failed_notification_write_ends_session() {
    let mut harness = Harness::start();
    let notify = ready_notify(&mut harness).await;

    harness.kernel.fail_next_write(libc::EIO);
    let error = notify
        .invalid_entry(ROOT, "hello".into())
        .await
        .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO));

    let err = timeout(WAIT, harness.session)
        .await
        .expect("session ends within the timeout")
        .expect("session task does not panic")
        .expect_err("an unclassified notification error ends the session");
    assert_eq!(err.kind(), ErrorKind::Other, "{err}");
    assert!(harness.fs.destroyed.load(Ordering::SeqCst));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn blocked_notification_does_not_hold_back_replies() {
    let mut harness = Harness::start();
    let notify = ready_notify(&mut harness).await;

    let mut gate = harness.kernel.gate_next_write();
    let notification =
        tokio::spawn(async move { notify.invalid_entry(ROOT, "hello".into()).await });
    timeout(WAIT, &mut gate.entered)
        .await
        .expect("the notification reaches its write within the timeout")
        .expect("the gate is kept until the write enters it");

    harness.send(fuse_opcode::FUSE_LOOKUP as u32, 3, ROOT, b"hello\0");
    let reply = harness.reply().await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 3));

    assert!(
        gate.release(),
        "the reply waited for the blocked notification"
    );
    timeout(WAIT, notification)
        .await
        .expect("the notification finishes within the timeout")
        .expect("the notification task does not panic")
        .expect("the kernel accepts the notification");
    let notification = harness.reply().await;
    assert_eq!(out_header(&notification).2, 0);

    harness.finish().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn rejected_reply_is_answered_with_eio() {
    let lookup = fuse_opcode::FUSE_LOOKUP as u32;
    let mut harness = Harness::start();
    harness.init(0).await;

    harness.kernel.fail_next_write(libc::EINVAL);
    harness.send(UNKNOWN_OPCODE, 2, ROOT, &[]);
    let reply = harness.reply().await;
    assert_eq!(out_header(&reply), (FUSE_OUT_HEADER_SIZE, -libc::EIO, 2));

    harness.send(lookup, 3, ROOT, b"hello\0");
    let reply = harness.reply().await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 3));

    harness.finish().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn reply_rejected_after_completion_keeps_session() {
    let lookup = fuse_opcode::FUSE_LOOKUP as u32;
    let mut harness = Harness::start();
    harness.init(0).await;

    harness.kernel.fail_next_write(libc::EINVAL);
    harness.kernel.fail_next_write(libc::ENOENT);
    // The serve loop replies to an unknown opcode before it reads the next request.
    harness.send(UNKNOWN_OPCODE, 2, ROOT, &[]);

    harness.send(lookup, 3, ROOT, b"hello\0");
    let reply = harness.reply().await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 3));

    harness.finish().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn failed_reply_fallback_ends_session() {
    let mut harness = Harness::start();
    harness.init(0).await;

    harness.kernel.fail_next_write(libc::EINVAL);
    harness.kernel.fail_next_write(libc::ENODEV);
    harness.send(fuse_opcode::FUSE_LOOKUP as u32, 2, ROOT, b"hello\0");

    let (err, fs) = session_error(harness).await;
    assert_eq!(err.kind(), ErrorKind::Other, "{err}");
    assert!(fs.destroyed.load(Ordering::SeqCst));
}

#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn rejected_reply_ends_session() {
    let mut harness = Harness::start();
    harness.init(0).await;

    harness.kernel.fail_next_write(libc::EINVAL);
    harness.send(fuse_opcode::FUSE_LOOKUP as u32, 2, ROOT, b"hello\0");

    let (err, fs) = session_error(harness).await;
    assert_eq!(err.kind(), ErrorKind::Other, "{err}");
    assert!(fs.destroyed.load(Ordering::SeqCst));
}

/// FreeBSD 15 rejects a success reply, and once the interrupted request is complete, all but
/// `EAGAIN`.
#[cfg(target_os = "freebsd")]
#[tokio::test]
async fn interrupt_replies_do_not_end_the_session() {
    let mut harness = Harness::start();
    harness.init(0).await;

    // The first write takes the rejection, so one of the two ENOSYS replies arrives.
    harness.kernel.fail_next_write(libc::EINVAL);
    for (unique, interrupted) in [(2, HANDLED_INTERRUPT), (3, 101), (4, 101)] {
        let body = u64::to_ne_bytes(interrupted);
        harness.send(fuse_opcode::FUSE_INTERRUPT as u32, unique, ROOT, &body);
    }

    let Harness {
        mut kernel,
        session,
        ..
    } = harness;
    drop(kernel.requests);
    timeout(WAIT, session)
        .await
        .expect("session ends within the timeout")
        .expect("session task does not panic")
        .expect("a rejected interrupt reply keeps the session");

    let reply = kernel.replies.try_recv().expect("one ENOSYS reply arrives");
    assert_eq!(out_header(&reply).1, -libc::ENOSYS);
    let extra = kernel.replies.try_recv();
    assert!(extra.is_err(), "a handled interrupt got a reply: {extra:?}");
}

/// Inits the session and leaves a GETATTR (unique 2) waiting in `getattr`.
async fn start_with_getattr_waiting(grace: Duration) -> Harness {
    let mut harness = Harness::start_with_grace(grace);
    harness.init(0).await;

    harness.send(fuse_opcode::FUSE_GETATTR as u32, 2, HELLO, &[0; 16]);
    timeout(WAIT, harness.fs.getattr_entered.notified())
        .await
        .expect("getattr starts within the timeout");

    harness
}

#[tokio::test]
async fn destroy_waits_for_request_handlers() {
    let Harness {
        mut kernel,
        session,
        fs,
    } = start_with_getattr_waiting(WAIT).await;

    drop(kernel.requests);
    sleep(Duration::from_millis(50)).await;
    assert!(!session.is_finished(), "session ended with getattr running");
    assert_eq!(fs.events(), ["getattr"]);

    fs.getattr_gate.notify_one();
    let reply = timeout(WAIT, kernel.replies.recv())
        .await
        .expect("reply within the timeout")
        .expect("the session holds the reply sender until it ends");
    assert_eq!(out_header(&reply), (FUSE_OUT_HEADER_SIZE, -libc::ENOENT, 2));

    timeout(WAIT, session)
        .await
        .expect("session ends within the timeout")
        .expect("session task does not panic")
        .expect("session ends without an error");
    assert_eq!(
        fs.events(),
        ["getattr", "getattr done", "getattr ended", "destroy"]
    );
}

#[tokio::test]
async fn handlers_past_the_grace_period_are_cancelled_before_destroy() {
    let Harness {
        mut kernel,
        session,
        fs,
    } = start_with_getattr_waiting(Duration::from_millis(50)).await;

    drop(kernel.requests);

    timeout(WAIT, session)
        .await
        .expect("session ends within the timeout")
        .expect("session task does not panic")
        .expect("session ends without an error");
    assert_eq!(fs.events(), ["getattr", "getattr ended", "destroy"]);
    let reply = kernel
        .replies
        .try_recv()
        .expect("cancelled getattr replies EINTR so the kernel releases locks");
    assert_eq!(out_header(&reply), (FUSE_OUT_HEADER_SIZE, -libc::EINTR, 2));
}

#[tokio::test]
async fn handler_panic_ends_session_after_destroy() {
    let readlink = (fuse_opcode::FUSE_READLINK as u32, vec![]);
    let directory_stream = (fuse_opcode::FUSE_READDIR as u32, vec![0; 40]);

    for (opcode, body) in [readlink, directory_stream] {
        let mut harness = Harness::start();
        harness.init(0).await;

        harness.send(opcode, 2, HELLO, &body);
        let reply = harness.reply().await;
        assert_eq!(out_header(&reply), (FUSE_OUT_HEADER_SIZE, -libc::EIO, 2));

        let (err, fs) = session_error(harness).await;
        assert_eq!(err.kind(), ErrorKind::Other, "{opcode}: {err}");
        assert!(fs.destroyed.load(Ordering::SeqCst), "{opcode}");
    }
}

async fn session_error(harness: Harness) -> (std::io::Error, Arc<TestFs>) {
    let err = timeout(WAIT, harness.session)
        .await
        .expect("session ends within the timeout")
        .expect("session task does not panic")
        .expect_err("the session ends with an error");
    (err, harness.fs)
}

#[tokio::test]
async fn failed_backend_init_skips_destroy() {
    let fs = TestFs::default();
    fs.fail_init.store(true, Ordering::SeqCst);
    let mut harness = Harness::start_with(fs, super::CALLBACK_GRACE);

    let reply = harness.init(0).await;
    assert_eq!(out_header(&reply), (FUSE_OUT_HEADER_SIZE, -libc::EXDEV, 1));

    let (err, fs) = session_error(harness).await;
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
    assert!(!fs.destroyed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn failed_init_reply_runs_destroy() {
    let harness = Harness::start();

    harness.kernel.fail_next_write(libc::EIO);
    harness.send(fuse_opcode::FUSE_INIT as u32, 1, 0, &init_body(0));

    let (err, fs) = session_error(harness).await;
    assert_eq!(err.raw_os_error(), Some(libc::EIO), "{err}");
    assert!(fs.destroyed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn ready_panic_runs_destroy() {
    let fs = TestFs::default();
    fs.panic_in_ready.store(true, Ordering::SeqCst);
    let mut harness = Harness::start_with(fs, super::CALLBACK_GRACE);

    harness.init(0).await;

    let (err, fs) = session_error(harness).await;
    assert_eq!(err.kind(), ErrorKind::Other, "{err}");
    assert!(fs.destroyed.load(Ordering::SeqCst));
}

/// Mock mount target returning a scripted outcome while counting invocations.
#[derive(Debug)]
struct ScriptedMount {
    calls: AtomicUsize,
    outcome: fn() -> UnmountOutcome,
}

impl ScriptedMount {
    fn new(outcome: fn() -> UnmountOutcome) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            outcome,
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl MockMountOps for ScriptedMount {
    fn try_unmount(&self, _lazy: bool) -> UnmountOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        (self.outcome)()
    }
}

/// A [`MountHandle`] for a session on the in-memory connection backed by `mount` and `options`.
fn mount_handle_with_options(
    fs: TestFs,
    mount: Arc<dyn MockMountOps>,
    options: MountOptions,
) -> (MountHandle, KernelSide, Arc<TestFs>) {
    let (connection, kernel) = FuseConnection::memory();
    let fs = Arc::new(fs);

    let reads = connection.blocking_reads();
    let destroy_notify = connection.unmount_notify();
    let connection = Arc::new(connection);
    let connection_weak = Arc::downgrade(&connection);
    let mut session = Session::new(options);
    session.fuse_connection = Some(connection);
    session.filesystem = Some(fs.clone());

    let handle = session.start_handle(
        MountTarget::Mock(mount),
        connection_weak,
        destroy_notify,
        reads,
    );

    (handle, kernel, fs)
}

/// A [`MountHandle`] for a session on the in-memory connection backed by `mount`.
fn mount_handle_with(
    fs: TestFs,
    mount: Arc<dyn MockMountOps>,
) -> (MountHandle, KernelSide, Arc<TestFs>) {
    mount_handle_with_options(fs, mount, MountOptions::default())
}

/// A [`MountHandle`] for a session whose unmount fails with `ENOENT`.
fn mount_handle(fs: TestFs) -> (MountHandle, KernelSide, Arc<TestFs>) {
    mount_handle_with(
        fs,
        ScriptedMount::new(|| {
            UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::ENOENT))
        }),
    )
}

/// Mock mount target returning a scripted sequence of outcomes.
#[derive(Debug)]
struct SequenceMount {
    calls: AtomicUsize,
    outcomes: Mutex<VecDeque<UnmountOutcome>>,
}

impl SequenceMount {
    fn new(outcomes: impl IntoIterator<Item = UnmountOutcome>) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            outcomes: Mutex::new(outcomes.into_iter().collect()),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl MockMountOps for SequenceMount {
    fn try_unmount(&self, _lazy: bool) -> UnmountOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.outcomes
            .lock()
            .expect("no test panics while holding sequence mount lock")
            .pop_front()
            .expect("unexpected extra try_unmount call")
    }
}

/// Mock mount target whose first `try_unmount` blocks until `release` is sent, allowing tests
/// to cancel or drop `MountHandle` while an OS attempt is genuinely in flight.
#[derive(Debug)]
struct GatedMount {
    calls: AtomicUsize,
    /// Whether each call was lazy.
    lazy: Mutex<Vec<bool>>,
    entered: Signal,
    release: Mutex<Option<mpsc::Receiver<()>>>,
    outcomes: Mutex<VecDeque<UnmountOutcome>>,
}

impl GatedMount {
    fn new(outcomes: impl IntoIterator<Item = UnmountOutcome>) -> (Arc<Self>, mpsc::Sender<()>) {
        let (tx, rx) = mpsc::channel();
        (
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                lazy: Mutex::default(),
                entered: Signal::new(),
                release: Mutex::new(Some(rx)),
                outcomes: Mutex::new(outcomes.into_iter().collect()),
            }),
            tx,
        )
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl MockMountOps for GatedMount {
    fn try_unmount(&self, lazy: bool) -> UnmountOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.lazy
            .lock()
            .expect("no test panics while holding gated mount lock")
            .push(lazy);
        if let Some(rx) = self
            .release
            .lock()
            .expect("no test panics while holding gated mount lock")
            .take()
        {
            self.entered.notify_waiters();
            let _ = rx.recv_timeout(WAIT);
        }
        self.outcomes
            .lock()
            .expect("no test panics while holding gated mount lock")
            .pop_front()
            .expect("unexpected extra try_unmount call")
    }
}

fn send_init(kernel: &KernelSide) {
    kernel
        .requests
        .send(Ok(request_frame(
            fuse_opcode::FUSE_INIT as u32,
            1,
            0,
            &init_body(0),
        )))
        .expect("the session holds the request receiver until it ends");
}

async fn init_reply(kernel: &mut KernelSide) -> Vec<u8> {
    send_init(kernel);
    timeout(WAIT, kernel.replies.recv())
        .await
        .expect("reply within the timeout")
        .expect("the session holds the reply sender until it ends")
}

async fn lookup_hello(kernel: &mut KernelSide, unique: u64) -> Vec<u8> {
    kernel
        .requests
        .send(Ok(request_frame(
            fuse_opcode::FUSE_LOOKUP as u32,
            unique,
            ROOT,
            b"hello\0",
        )))
        .expect("the session holds the request receiver until it ends");
    timeout(WAIT, kernel.replies.recv())
        .await
        .expect("reply within the timeout")
        .expect("the session holds the reply sender until it ends")
}

async fn wait_destroyed(fs: &TestFs) {
    loop {
        let notified = fs.destroy_done.notified();
        if fs.destroyed.load(Ordering::SeqCst) {
            return;
        }
        timeout(WAIT, notified)
            .await
            .expect("destroy runs within the timeout");
    }
}

async fn failed_mount_handle() -> (MountHandle, KernelSide) {
    let fs = TestFs::default();
    fs.fail_init.store(true, Ordering::SeqCst);
    let (handle, mut kernel, _fs) = mount_handle(fs);
    init_reply(&mut kernel).await;
    // Wait until the failing session drops its connection (closing the reply channel) so the
    // session task has finished before tests invoke `unmount()` or `&mut handle`.
    assert!(
        timeout(WAIT, kernel.replies.recv())
            .await
            .expect("session closes replies within timeout")
            .is_none(),
        "failed init must end the session without extra replies"
    );
    (handle, kernel)
}

#[test]
fn mount_handle_is_send_sync_unpin_and_debug() {
    fn assert_traits<T: Send + Sync + Unpin + Debug>() {}
    assert_traits::<MountHandle>();
}

#[tokio::test]
async fn unmount_returns_the_session_error_over_the_unmount_error() {
    let (mut handle, _kernel) = failed_mount_handle().await;

    let err = timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within the timeout")
        .expect_err("the session failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
}

#[tokio::test]
async fn unmount_after_the_handle_returned_still_unmounts() {
    let (mut handle, _kernel) = failed_mount_handle().await;

    let err = timeout(WAIT, &mut handle)
        .await
        .expect("session ends within the timeout")
        .expect_err("the session failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");

    let err = timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within the timeout")
        .expect_err("nothing is mounted at the path");
    assert_ne!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
}

#[tokio::test]
async fn dropping_the_handle_off_the_runtime_does_not_panic() {
    let (handle, mut kernel, fs) = mount_handle(TestFs::default());
    init_reply(&mut kernel).await;

    std::thread::spawn(move || drop(handle))
        .join()
        .expect("dropping the handle does not panic");
    wait_destroyed(&fs).await;
}

#[tokio::test]
async fn confirmed_external_unmount_succeeds_without_error() {
    let mount = ScriptedMount::new(|| UnmountOutcome::ConfirmedExternalUnmount);
    let (mut handle, mut kernel, _fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;
    drop(kernel.requests);

    timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within the timeout")
        .expect("confirmed external unmount succeeds");
    assert_eq!(mount.calls(), 1);
}

#[tokio::test]
async fn unknown_ownership_reports_cleanup_error() {
    let mount = ScriptedMount::new(|| UnmountOutcome::UnknownOwnership {
        err: std::io::Error::other("ownership unknown"),
        unverifiable_dead_conn: false,
    });
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;

    let err = timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within the timeout")
        .expect_err("unknown ownership returns a cleanup error");
    assert_eq!(err.kind(), ErrorKind::Other, "{err}");
    assert_eq!(mount.calls(), 1);
    assert!(
        !fs.destroyed.load(Ordering::SeqCst),
        "unknown ownership while live must not call destroy"
    );
}

#[tokio::test]
async fn busy_unmount_preserves_ebusy() {
    let mount = ScriptedMount::new(|| {
        UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EBUSY))
    });
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;

    let err = timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within the timeout")
        .expect_err("busy mount returns EBUSY");
    assert_eq!(err.raw_os_error(), Some(libc::EBUSY), "{err}");
    assert_eq!(mount.calls(), 1);
    assert!(
        !fs.destroyed.load(Ordering::SeqCst),
        "busy refusal must not call destroy"
    );
}

#[tokio::test]
async fn busy_refusal_keeps_dispatch_and_notifications_live_and_retries_on_same_handle() {
    let mount = SequenceMount::new([
        UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EBUSY)),
        UnmountOutcome::Unmounted,
    ]);
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;
    // Complete one lookup so `ready` has stored `Notify`.
    let reply = lookup_hello(&mut kernel, 2).await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 2));
    let notify = fs
        .notify
        .lock()
        .expect("no test panics while holding notify lock")
        .clone()
        .expect("ready stores the notifier");

    // First unmount hits EBUSY; dispatch and notifications stay live and `destroy` does not run.
    let err = timeout(WAIT, handle.unmount())
        .await
        .expect("busy unmount returns within timeout")
        .expect_err("busy mount returns EBUSY");
    assert_eq!(err.raw_os_error(), Some(libc::EBUSY), "{err}");
    assert_eq!(mount.calls(), 1);
    assert!(!fs.destroyed.load(Ordering::SeqCst));

    // A fresh lookup and a notification both succeed while the session stays live.
    let reply = lookup_hello(&mut kernel, 3).await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 3));
    timeout(WAIT, notify.clone().invalid_inode(HELLO, 0, 0))
        .await
        .expect("notification finishes within timeout")
        .expect("notification succeeds after EBUSY");
    let frame = timeout(WAIT, kernel.replies.recv())
        .await
        .expect("notification frame arrives within timeout")
        .expect("reply channel open");
    assert_eq!(
        out_header(&frame),
        (
            FUSE_OUT_HEADER_SIZE + FUSE_NOTIFY_INVAL_INODE_OUT_SIZE,
            fuse_notify_code::FUSE_NOTIFY_INVAL_INODE as i32,
            0
        )
    );

    // Retry on the same handle succeeds, commits shutdown, and calls `destroy` once.
    timeout(WAIT, handle.unmount())
        .await
        .expect("retry unmount within timeout")
        .expect("retry unmount succeeds");
    assert_eq!(mount.calls(), 2);
    assert!(fs.destroyed.load(Ordering::SeqCst));
    assert_eq!(
        fs.events().iter().filter(|&&e| e == "destroy").count(),
        1,
        "destroy must run exactly once"
    );

    // Calling unmount again after detach is idempotent and does not invoke the OS again.
    timeout(WAIT, handle.unmount())
        .await
        .expect("idempotent unmount within timeout")
        .expect("idempotent unmount succeeds");
    assert_eq!(mount.calls(), 2);
}

#[tokio::test]
async fn unknown_ownership_while_live_keeps_serving_and_retries() {
    let mount = SequenceMount::new([
        UnmountOutcome::UnknownOwnership {
            err: std::io::Error::other("ownership temporarily unknown"),
            unverifiable_dead_conn: false,
        },
        UnmountOutcome::Unmounted,
    ]);
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;

    let err = timeout(WAIT, handle.unmount())
        .await
        .expect("first unmount within timeout")
        .expect_err("unknown ownership returns error");
    assert_eq!(err.kind(), ErrorKind::Other, "{err}");
    assert!(!fs.destroyed.load(Ordering::SeqCst));

    let reply = lookup_hello(&mut kernel, 2).await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 2));

    timeout(WAIT, handle.unmount())
        .await
        .expect("retry unmount within timeout")
        .expect("retry succeeds once ownership resolves");
    assert_eq!(mount.calls(), 2);
    assert!(fs.destroyed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn cancelling_unmount_joins_in_flight_attempt_without_duplicating() {
    let (mount, release) = GatedMount::new([UnmountOutcome::Unmounted]);
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;

    // Start the first unmount and cancel its future once the OS attempt has entered.
    {
        let entered = mount.entered.notified();
        let unmount = handle.unmount();
        tokio::pin!(entered);
        tokio::pin!(unmount);
        tokio::select! {
            _ = &mut entered => {}
            res = &mut unmount => panic!("gated unmount finished early: {res:?}"),
            _ = sleep(WAIT) => panic!("unmount attempt did not start within timeout"),
        }
    }
    assert_eq!(mount.calls(), 1);

    // Call `unmount()` again while attempt 1 is still in flight; it must join without duplicating.
    let second_unmount = handle.unmount();
    tokio::pin!(second_unmount);
    assert!(
        timeout(Duration::from_millis(30), &mut second_unmount)
            .await
            .is_err(),
        "second unmount must wait on the in-flight attempt"
    );
    assert_eq!(mount.calls(), 1, "must not start a second OS unmount");

    release.send(()).expect("release gated unmount");
    timeout(WAIT, second_unmount)
        .await
        .expect("joined unmount finishes within timeout")
        .expect("joined unmount succeeds");
    assert_eq!(mount.calls(), 1);
    assert!(fs.destroyed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn cancelling_unmount_that_completes_while_unawaited_commits_and_reuses_result() {
    let (mount, release) = GatedMount::new([UnmountOutcome::Unmounted]);
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;

    {
        let entered = mount.entered.notified();
        let unmount = handle.unmount();
        tokio::pin!(entered);
        tokio::pin!(unmount);
        tokio::select! {
            _ = &mut entered => {}
            res = &mut unmount => panic!("gated unmount finished early: {res:?}"),
            _ = sleep(WAIT) => panic!("unmount attempt did not start within timeout"),
        }
    }

    // Release the OS attempt with no active `unmount()` waiter; shutdown must still commit.
    release.send(()).expect("release gated unmount");
    timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves after committed shutdown")
        .expect("committed shutdown succeeds");
    assert_eq!(mount.calls(), 1);
    assert!(fs.destroyed.load(Ordering::SeqCst));

    // A later `unmount()` returns Ok without invoking the OS a second time.
    timeout(WAIT, handle.unmount())
        .await
        .expect("post-commit unmount within timeout")
        .expect("post-commit unmount succeeds");
    assert_eq!(mount.calls(), 1);
}

#[tokio::test]
async fn cancelling_unmount_that_fails_busy_starts_fresh_attempt_on_next_call() {
    let (mount, release) = GatedMount::new([
        UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EBUSY)),
        UnmountOutcome::Unmounted,
    ]);
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;

    {
        let entered = mount.entered.notified();
        let unmount = handle.unmount();
        tokio::pin!(entered);
        tokio::pin!(unmount);
        tokio::select! {
            _ = &mut entered => {}
            res = &mut unmount => panic!("gated unmount finished early: {res:?}"),
            _ = sleep(WAIT) => panic!("unmount attempt did not start within timeout"),
        }
    }

    // Attempt 1 completes with EBUSY while unawaited; session remains live.
    release.send(()).expect("release gated EBUSY");
    timeout(WAIT, handle.wait_completed_generation(1))
        .await
        .expect("owner processes cancelled EBUSY within timeout");
    let reply = lookup_hello(&mut kernel, 2).await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 2));
    assert!(!fs.destroyed.load(Ordering::SeqCst));

    // Calling `unmount()` now starts attempt 2 rather than returning attempt 1's stale EBUSY.
    timeout(WAIT, handle.unmount())
        .await
        .expect("fresh retry within timeout")
        .expect("fresh retry succeeds");
    assert_eq!(mount.calls(), 2);
    assert!(fs.destroyed.load(Ordering::SeqCst));
}

/// Leaves a normal unmount in flight and a lazy request waiting behind it, both cancelled.
async fn queue_lazy_request_behind_normal_attempt(handle: &mut MountHandle, mount: &GatedMount) {
    let entered = mount.entered.notified();
    tokio::select! {
        _ = entered => {}
        res = handle.unmount() => panic!("gated unmount finished early: {res:?}"),
        _ = sleep(WAIT) => panic!("unmount attempt did not start within timeout"),
    }
    let lazy = handle.request_unmount(true);
    assert!(futures_util::FutureExt::now_or_never(lazy).is_none());
}

#[tokio::test]
async fn lazy_request_gets_its_own_attempt_after_a_normal_one_is_refused() {
    let (mount, release) = GatedMount::new([
        UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EBUSY)),
        UnmountOutcome::Unmounted,
    ]);
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;
    queue_lazy_request_behind_normal_attempt(&mut handle, &mount).await;

    release.send(()).expect("release gated EBUSY");
    // Joins the waiting lazy request. A third attempt would panic in the mock.
    timeout(WAIT, handle.request_unmount(true))
        .await
        .expect("lazy unmount within timeout")
        .expect("the EBUSY of the normal attempt is not the result of the lazy one");
    assert_eq!(*mount.lazy.lock().unwrap(), [false, true]);
    assert!(fs.destroyed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn handle_resolves_when_a_normal_attempt_detaches_before_a_waiting_lazy_request() {
    let (mount, release) = GatedMount::new([UnmountOutcome::Unmounted]);
    let (mut handle, mut kernel, _fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;
    queue_lazy_request_behind_normal_attempt(&mut handle, &mount).await;

    release.send(()).expect("release gated unmount");
    timeout(WAIT, &mut handle)
        .await
        .expect("the handle resolves although the lazy request had no attempt")
        .expect("the normal attempt detached the mount");
    assert_eq!(*mount.lazy.lock().unwrap(), [false]);
}

#[tokio::test]
async fn dropping_the_handle_never_unmounts_lazily() {
    let (mount, release) = GatedMount::new([
        UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EBUSY)),
        UnmountOutcome::Unmounted,
    ]);
    let (mut handle, mut kernel, _fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;
    let control = handle.control.clone();
    queue_lazy_request_behind_normal_attempt(&mut handle, &mount).await;

    // The unmount on drop takes over the generation of the waiting lazy request.
    drop(handle);
    release.send(()).expect("release gated EBUSY");
    wait_owner_committed(&control, 2).await;
    assert_eq!(*mount.lazy.lock().unwrap(), [false, false]);
}

async fn wait_owner_committed(control: &Arc<super::OwnerControl>, min_generation: u64) {
    timeout(WAIT, async {
        loop {
            {
                let state = control.lock_state();
                if state.committed && state.completed_generation >= min_generation {
                    assert!(
                        !state.owner_abandoned,
                        "owner was abandoned before committing drop cleanup"
                    );
                    return;
                }
            }
            control.wake_handle.notified().await;
        }
    })
    .await
    .expect("session owner committed within timeout");
}

#[tokio::test]
async fn dropping_handle_while_unmount_in_flight_retries_once_on_explicit_busy_and_does_not_duplicate_on_detach()
 {
    // 1. If an in-flight explicit attempt detaches after Drop, no second OS unmount runs.
    let (mount, release) = GatedMount::new([UnmountOutcome::Unmounted]);
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;
    let control = handle.control.clone();

    {
        let entered = mount.entered.notified();
        let unmount = handle.unmount();
        tokio::pin!(entered);
        tokio::pin!(unmount);
        tokio::select! {
            _ = &mut entered => {}
            res = &mut unmount => panic!("gated unmount finished early: {res:?}"),
            _ = sleep(WAIT) => panic!("unmount attempt did not start within timeout"),
        }
    }

    drop(handle);
    release.send(()).expect("release gated Unmounted");

    wait_owner_committed(&control, 1).await;
    wait_destroyed(&fs).await;
    assert_eq!(
        mount.calls(),
        1,
        "drop must not start a duplicate OS unmount when the in-flight attempt detached"
    );
    assert_eq!(
        fs.events().iter().filter(|&&e| e == "destroy").count(),
        1,
        "destroy must run exactly once"
    );

    // 2. If an in-flight explicit attempt returns EBUSY and Drop is pending, the owner must not
    // reclassify that earlier refusal as the Drop attempt; it runs one Drop attempt instead.
    let (mount, release) = GatedMount::new([
        UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EBUSY)),
        UnmountOutcome::Unmounted,
    ]);
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;
    let control = handle.control.clone();

    {
        let entered = mount.entered.notified();
        let unmount = handle.unmount();
        tokio::pin!(entered);
        tokio::pin!(unmount);
        tokio::select! {
            _ = &mut entered => {}
            res = &mut unmount => panic!("gated unmount finished early: {res:?}"),
            _ = sleep(WAIT) => panic!("unmount attempt did not start within timeout"),
        }
    }

    drop(handle);
    release.send(()).expect("release gated EBUSY");

    wait_owner_committed(&control, 2).await;
    wait_destroyed(&fs).await;
    assert!(
        control.lock_state().detached,
        "Drop attempt after earlier explicit EBUSY must detach the now-idle mount"
    );
    assert_eq!(
        mount.calls(),
        2,
        "owner must run one Drop attempt after an earlier explicit refusal"
    );
    assert_eq!(
        fs.events().iter().filter(|&&e| e == "destroy").count(),
        1,
        "destroy must run exactly once"
    );
}

#[tokio::test]
async fn dropping_handle_on_busy_refusal_commits_shutdown_and_runs_destroy_once() {
    let unmount_done = Arc::new(Signal::new());
    let mount = Arc::new(SignalingMount {
        unmount_done: unmount_done.clone(),
        calls: AtomicUsize::new(0),
        outcome: || UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EBUSY)),
    });
    let (handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;
    let control = handle.control.clone();

    drop(handle);
    timeout(WAIT, unmount_done.notified())
        .await
        .expect("drop invokes unmount within timeout");
    wait_owner_committed(&control, 1).await;
    wait_destroyed(&fs).await;
    assert_eq!(mount.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        fs.events().iter().filter(|&&e| e == "destroy").count(),
        1,
        "destroy must run exactly once on drop refusal"
    );
}

#[tokio::test]
async fn stop_waits_for_destroy_and_reports_the_refusal() {
    let mount = SequenceMount::new([UnmountOutcome::Refused(std::io::Error::from_raw_os_error(
        libc::EBUSY,
    ))]);
    let fs = TestFs::default();
    fs.gate_destroy.store(true, Ordering::SeqCst);
    let (handle, mut kernel, fs) = mount_handle_with(fs, mount.clone());
    init_reply(&mut kernel).await;

    let mut stop = Box::pin(handle.stop());
    tokio::select! {
        _ = fs.destroy_entered.notified() => {}
        res = &mut stop => panic!("stop returned before destroy ran: {res:?}"),
        _ = sleep(WAIT) => panic!("destroy did not start within timeout"),
    }
    assert!(
        timeout(Duration::from_millis(30), &mut stop).await.is_err(),
        "stop returned while destroy was still running"
    );

    fs.destroy_gate.notify_one();
    let err = timeout(WAIT, stop)
        .await
        .expect("stop returns after destroy")
        .expect_err("the mount is still attached");
    assert_eq!(err.raw_os_error(), Some(libc::EBUSY), "{err}");
    assert!(fs.destroyed.load(Ordering::SeqCst));
    assert_eq!(Arc::strong_count(&fs), 1, "the session released it");
    assert_eq!(mount.calls(), 1);
}

#[tokio::test]
async fn stop_returns_an_unseen_session_error() {
    // The unmount of `stop` detaches the mount.
    let mount = SequenceMount::new([
        UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EBUSY)),
        UnmountOutcome::Unmounted,
    ]);
    let fs = TestFs::default();
    fs.fail_init.store(true, Ordering::SeqCst);
    let (handle, mut kernel, _fs) = mount_handle_with(fs, mount.clone());
    init_reply(&mut kernel).await;
    timeout(WAIT, handle.wait_completed_generation(1))
        .await
        .expect("automatic cleanup within timeout");
    let err = timeout(WAIT, handle.stop())
        .await
        .expect("stop within timeout")
        .expect_err("the session failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
    assert_eq!(mount.calls(), 2);

    // The unmount of `stop` is refused.
    let (handle, _kernel) = failed_mount_handle().await;
    let err = timeout(WAIT, handle.stop())
        .await
        .expect("stop within timeout")
        .expect_err("the session failed");
    assert_eq!(err.raw_os_error(), Some(libc::EXDEV), "{err}");
}

// The async-io executor is global, so it cannot go away before the session.
#[cfg(all(feature = "tokio-runtime", not(feature = "async-io-runtime")))]
#[test]
fn stop_is_an_error_when_the_runtime_is_gone() {
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    };
    let session_runtime = runtime();
    let (handle, _kernel, _fs) = session_runtime.block_on(async {
        let (mount, release) = GatedMount::new([
            UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EBUSY)),
            // For the teardown thread that takes over when the runtime goes away.
            UnmountOutcome::Unmounted,
        ]);
        let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
        init_reply(&mut kernel).await;

        // Cancel an `unmount` before it reports its `EBUSY`.
        let entered = mount.entered.notified();
        tokio::select! {
            _ = entered => {}
            res = handle.unmount() => panic!("gated unmount finished early: {res:?}"),
            _ = sleep(WAIT) => panic!("unmount attempt did not start within timeout"),
        }
        release.send(()).expect("release gated EBUSY");
        timeout(WAIT, handle.wait_completed_generation(1))
            .await
            .expect("owner processes the EBUSY within timeout");
        (handle, kernel, fs)
    });
    drop(session_runtime);

    let err = runtime()
        .block_on(async { timeout(WAIT, handle.stop()).await })
        .expect("stop does not wait for a session that is gone")
        .expect_err("destroy may not have run");
    assert_eq!(err.raw_os_error(), None, "{err}");
}

#[tokio::test]
async fn dropping_handle_while_unmount_stuck_stops_dispatch_and_drops_fs_after_grace() {
    struct DropTrackedFs {
        inner: Arc<TestFs>,
        _dropped: tokio::sync::oneshot::Sender<()>,
    }

    impl Filesystem for DropTrackedFs {
        async fn init(&self, req: Request) -> Result<ReplyInit> {
            self.inner.init(req).await
        }

        async fn ready(&self, notify: Notify) {
            self.inner.ready(notify).await;
        }

        async fn destroy(&self, req: Request) {
            self.inner.destroy(req).await;
        }

        #[cfg(feature = "file-lock")]
        async fn getlk(
            &self,
            req: Request,
            inode: Inode,
            fh: u64,
            lock_owner: u64,
            start: u64,
            end: u64,
            r#type: u32,
            pid: u32,
        ) -> Result<ReplyLock> {
            self.inner
                .getlk(req, inode, fh, lock_owner, start, end, r#type, pid)
                .await
        }

        #[cfg(feature = "file-lock")]
        async fn setlk(
            &self,
            req: Request,
            inode: Inode,
            fh: u64,
            lock_owner: u64,
            start: u64,
            end: u64,
            r#type: u32,
            pid: u32,
            block: bool,
        ) -> Result<()> {
            self.inner
                .setlk(req, inode, fh, lock_owner, start, end, r#type, pid, block)
                .await
        }
    }

    // 1. Stuck in-flight unmount that eventually returns Unmounted: destroy and final FS drop
    // complete after in_flight_drop_grace while unmount is still blocked, and destroy runs once.
    for (outcomes, expected_gen, expected_calls) in [
        (vec![UnmountOutcome::Unmounted], 1u64, 1usize),
        (
            vec![
                UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EBUSY)),
                UnmountOutcome::Unmounted,
            ],
            2u64,
            2usize,
        ),
    ] {
        let (mount, release) = GatedMount::new(outcomes);
        let (connection, mut kernel) = FuseConnection::memory();
        let fs = Arc::new(TestFs::default());
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let reads = connection.blocking_reads();
        let destroy_notify = connection.unmount_notify();
        let connection = Arc::new(connection);
        let connection_weak = Arc::downgrade(&connection);
        let mut session = Session::new(MountOptions::default());
        session.fuse_connection = Some(connection);
        session.filesystem = Some(Arc::new(DropTrackedFs {
            inner: fs.clone(),
            _dropped: dropped_tx,
        }));
        let mut handle = session.start_handle_with_timeouts(
            MountTarget::Mock(mount.clone()),
            connection_weak,
            destroy_notify,
            reads,
            READER_EXIT,
            Duration::from_millis(50),
        );
        let control = handle.control.clone();
        init_reply(&mut kernel).await;

        {
            let entered = mount.entered.notified();
            let unmount = handle.unmount();
            tokio::pin!(entered);
            tokio::pin!(unmount);
            tokio::select! {
                _ = &mut entered => {}
                res = &mut unmount => panic!("gated unmount finished early: {res:?}"),
                _ = sleep(WAIT) => panic!("unmount attempt did not start within timeout"),
            }
        }

        // Drop the handle while GatedMount stays blocked.
        drop(handle);

        // Both destroy and final FS drop must complete before GatedMount is released.
        wait_destroyed(&fs).await;
        let _ = timeout(WAIT, dropped_rx).await.expect(
            "filesystem must drop after in-flight drop grace even while unmount is blocked",
        );
        assert_eq!(
            fs.events().iter().filter(|&&e| e == "destroy").count(),
            1,
            "destroy must run once when in-flight drop grace expires"
        );

        // Now release the blocked unmount and confirm shutdown finishes without running destroy again.
        release.send(()).expect("release gated unmount");
        wait_owner_committed(&control, expected_gen).await;
        assert_eq!(mount.calls(), expected_calls);
        assert_eq!(
            fs.events().iter().filter(|&&e| e == "destroy").count(),
            1,
            "destroy must still have run only once after the blocked unmount returns"
        );
    }
}

#[tokio::test]
async fn settle_cancels_handlers_immediately_when_grace_timer_fails() {
    let (connection, mut kernel) = FuseConnection::memory();
    let mut tasks = RequestTasks::new(Arc::new(connection), Arc::default(), false);
    let entered = Arc::new(Signal::new());
    let entered_tx = entered.clone();
    tasks.spawn(Some(42), tracing::Span::none(), async move {
        entered_tx.notify_one();
        std::future::pending::<()>().await;
    });
    timeout(WAIT, entered.notified())
        .await
        .expect("handler entered within timeout");

    let panicked = timeout(
        WAIT,
        tasks.settle_with_deadline(
            Duration::from_secs(60),
            grace_expired_from(async {
                Err(std::io::Error::other("simulated thread spawn failure"))
            }),
        ),
    )
    .await
    .expect("settle must not wait forever when the grace timer cannot start");
    assert!(!panicked);

    let reply = timeout(WAIT, kernel.replies.recv())
        .await
        .expect("EINTR reply within timeout")
        .expect("reply channel remains open");
    assert_eq!(out_header(&reply), (FUSE_OUT_HEADER_SIZE, -libc::EINTR, 42));
}

/// Only on macOS and FreeBSD can a reply write suspend.
#[cfg(all(not(target_os = "linux"), not(feature = "async-io-runtime")))]
#[tokio::test]
async fn settle_does_not_join_a_finished_handler_twice() {
    let (connection, mut kernel) = FuseConnection::memory();
    let mut tasks = RequestTasks::new(Arc::new(connection), Arc::default(), false);
    tasks.spawn(Some(42), tracing::Span::none(), std::future::pending());
    // A stopping runtime also cancels a handler before the session joins it.
    tasks.running[0].0.abort();

    // The grace period ends while the handler is joined but its EINTR reply is not written yet.
    let gate = kernel.gate_next_async_write();
    let grace_ends = async { gate.entered.await.expect("the reply write starts") };
    timeout(
        WAIT,
        tasks.settle_with_deadline(Duration::from_secs(60), grace_ends),
    )
    .await
    .expect("settle within timeout");

    let reply = timeout(WAIT, kernel.replies.recv())
        .await
        .expect("EINTR reply within timeout")
        .expect("reply channel remains open");
    assert_eq!(out_header(&reply), (FUSE_OUT_HEADER_SIZE, -libc::EINTR, 42));
}

#[tokio::test]
async fn awaiting_handle_waits_for_automatic_cleanup_on_external_unmount() {
    let (mount, release) = GatedMount::new([UnmountOutcome::ConfirmedExternalUnmount]);
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;

    let entered = mount.entered.notified();
    drop(kernel.requests);
    timeout(WAIT, entered)
        .await
        .expect("automatic cleanup starts after dispatch exits");

    // `&mut handle` must not resolve before automatic OS cleanup finishes.
    assert!(
        timeout(Duration::from_millis(30), &mut handle)
            .await
            .is_err(),
        "MountHandle future resolved before automatic cleanup completed"
    );

    release.send(()).expect("release automatic cleanup");
    timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves after cleanup")
        .expect("external unmount succeeds");
    assert_eq!(mount.calls(), 1);
    assert!(fs.destroyed.load(Ordering::SeqCst));

    timeout(WAIT, handle.unmount())
        .await
        .expect("idempotent unmount after await")
        .expect("idempotent unmount succeeds");
    timeout(WAIT, handle.stop())
        .await
        .expect("stop of a finished session within timeout")
        .expect("the mount is gone");
    assert_eq!(mount.calls(), 1);
}

#[tokio::test]
async fn awaiting_handle_after_external_unmount_reports_cleanup_error_and_allows_retry() {
    let mount = SequenceMount::new([
        UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EBUSY)),
        UnmountOutcome::Unmounted,
    ]);
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;
    drop(kernel.requests);

    let err = timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves with automatic cleanup error")
        .expect_err("cleanup refusal is reported");
    assert_eq!(err.raw_os_error(), Some(libc::EBUSY), "{err}");
    assert_eq!(mount.calls(), 1);
    assert!(fs.destroyed.load(Ordering::SeqCst));

    timeout(WAIT, handle.unmount())
        .await
        .expect("retry unmount after failed automatic cleanup")
        .expect("retry detaches mount");
    assert_eq!(mount.calls(), 2);
}

#[tokio::test]
async fn retained_notify_does_not_keep_connection_alive_after_session_ends() {
    let mut harness = Harness::start();
    let notify = ready_notify(&mut harness).await;
    let Harness {
        mut kernel,
        session,
        ..
    } = harness;

    // Close only the request sender while keeping `kernel.replies` AND `notify` alive.
    drop(kernel.requests);
    timeout(WAIT, session)
        .await
        .expect("session ends within timeout")
        .expect("session does not panic")
        .expect("session ends cleanly");

    // If `Notify` held a strong `ResponseSender`/`FuseConnection`, the reply sender would stay
    // open here. Seeing `None` proves the connection dropped while `notify` is still retained.
    assert!(
        timeout(WAIT, kernel.replies.recv())
            .await
            .expect("reply channel closes within timeout")
            .is_none(),
        "retained Notify kept FuseConnection alive after session ended"
    );

    let err = notify
        .invalid_inode(HELLO, 0, 0)
        .await
        .expect_err("retained Notify fails once session has ended");
    assert_eq!(err.raw_os_error(), Some(libc::ENODEV), "{err}");
    drop(kernel.replies);
}

/// A caller can stop polling a notification and keep its future.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn unpolled_notification_does_not_keep_connection_alive_after_its_write() {
    let mut harness = Harness::start();
    let notify = ready_notify(&mut harness).await;
    let Harness {
        mut kernel,
        session,
        ..
    } = harness;

    let gate = kernel.gate_next_write();
    let mut notification = Box::pin(notify.invalid_inode(HELLO, 0, 0));
    assert!(
        futures_util::poll!(notification.as_mut()).is_pending(),
        "the write waits at the gate"
    );
    assert!(gate.release(), "the gate gave up before its release");
    timeout(WAIT, kernel.replies.recv())
        .await
        .expect("the write ends without the caller")
        .expect("notification frame");

    drop(kernel.requests);
    timeout(WAIT, session)
        .await
        .expect("session ends within timeout")
        .expect("session does not panic")
        .expect("session ends cleanly");
    assert!(
        timeout(WAIT, kernel.replies.recv())
            .await
            .expect("the connection closes while the caller keeps the future")
            .is_none()
    );
    drop(notification);
}

#[tokio::test]
async fn kernel_fuse_destroy_confirms_external_unmount_when_dead_conn_unverifiable() {
    let mount = ScriptedMount::new(|| UnmountOutcome::UnknownOwnership {
        err: std::io::Error::other("cannot verify 16-bit fsid after disconnect"),
        unverifiable_dead_conn: true,
    });
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;

    kernel
        .requests
        .send(Ok(request_frame(
            fuse_opcode::FUSE_DESTROY as u32,
            2,
            0,
            &[],
        )))
        .expect("send FUSE_DESTROY");

    timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves after FUSE_DESTROY")
        .expect("FUSE_DESTROY confirms clean external unmount");
    assert!(fs.destroyed.load(Ordering::SeqCst));
    assert_eq!(mount.calls(), 1);

    timeout(WAIT, handle.unmount())
        .await
        .expect("post-destroy unmount within timeout")
        .expect("post-destroy unmount is an idempotent no-op");
    assert_eq!(mount.calls(), 1);
}

#[tokio::test]
async fn clean_disconnect_without_unique_id_resolves_handle_await_but_fails_explicit_unmount() {
    let mount = ScriptedMount::new(|| UnmountOutcome::UnknownOwnership {
        err: std::io::Error::other("cannot verify without unique mount ID"),
        unverifiable_dead_conn: true,
    });
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;

    // Clean ENODEV/ECONNABORTED disconnect without FUSE_DESTROY (Linux < 6.8 external umount).
    drop(kernel.requests);

    timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves after clean disconnect")
        .expect("handle.await succeeds on clean disconnect without unique mount ID");
    assert!(fs.destroyed.load(Ordering::SeqCst));
    assert_eq!(mount.calls(), 1);

    // Explicit `unmount()` still fails closed without claiming detach.
    let err = timeout(WAIT, handle.unmount())
        .await
        .expect("explicit unmount within timeout")
        .expect_err("explicit unmount fails closed without unique mount ID");
    assert_eq!(err.kind(), ErrorKind::Other, "{err}");
    assert_eq!(mount.calls(), 2);

    timeout(WAIT, handle.stop())
        .await
        .expect("stop within timeout")
        .expect_err("stop does not claim a detach that it cannot verify");
}

#[tokio::test]
async fn retry_after_reader_exit_timeout_does_not_repeat_unmount_or_report_ok_while_read_active() {
    let mount = SequenceMount::new([UnmountOutcome::Unmounted]);
    let (connection, mut kernel) = FuseConnection::memory();
    let fs = Arc::new(TestFs::default());
    let reads = connection.blocking_reads();
    let destroy_notify = connection.unmount_notify();
    let connection = Arc::new(connection);
    let connection_weak = Arc::downgrade(&connection);
    let mut session = Session::new(MountOptions::default());
    session.fuse_connection = Some(connection);
    session.filesystem = Some(fs.clone());

    let mut handle = session.start_handle_with_reader_timeout(
        MountTarget::Mock(mount.clone()),
        connection_weak,
        destroy_notify,
        reads.clone(),
        Duration::from_millis(30),
    );
    init_reply(&mut kernel).await;

    // Hold a synthetic blocking read across unmount so reader_exit_timeout expires.
    let active_read = reads.enter_test_read();

    let err = timeout(WAIT, handle.unmount())
        .await
        .expect("first unmount finishes after reader timeout")
        .expect_err("active blocking read must report timeout error");
    assert_eq!(err.kind(), ErrorKind::Other, "{err}");
    assert_eq!(mount.calls(), 1);
    assert!(fs.destroyed.load(Ordering::SeqCst));

    // Retrying while the read is still active must NOT repeat OS unmount and must NOT return Ok.
    let err = timeout(WAIT, handle.unmount())
        .await
        .expect("second unmount finishes after reader timeout")
        .expect_err("retry must still fail while blocking read runs");
    assert_eq!(err.kind(), ErrorKind::Other, "{err}");
    assert_eq!(
        mount.calls(),
        1,
        "retry must not repeat the OS unmount syscall after OS detach"
    );

    // Once the blocking read exits, retry succeeds without repeating OS unmount.
    drop(active_read);
    timeout(WAIT, handle.unmount())
        .await
        .expect("third unmount finishes once read exits")
        .expect("retry succeeds once blocking read has exited");
    assert_eq!(mount.calls(), 1);
}

#[tokio::test]
async fn refused_explicit_unmount_followed_by_refused_automatic_cleanup_never_returns_ok() {
    let (mount, release) = GatedMount::new([
        UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EBUSY)),
        UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EPERM)),
    ]);
    let (mut handle, mut kernel, _fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;
    let control = handle.control.clone();

    // Keep the generation-1 unmount future alive without polling it after attempt 1 enters.
    let mut unmount_fut = Box::pin(handle.unmount());
    {
        let entered = mount.entered.notified();
        tokio::pin!(entered);
        tokio::select! {
            _ = &mut entered => {}
            res = &mut unmount_fut => panic!("gated unmount finished early: {res:?}"),
            _ = sleep(WAIT) => panic!("unmount attempt did not start within timeout"),
        }
    }

    // Let generation 1 finish with EBUSY while dispatch is still live.
    release.send(()).expect("release generation 1 EBUSY");
    let deadline = tokio::time::Instant::now() + WAIT;
    while control.lock_state().completed_generation < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "generation 1 did not complete within timeout"
        );
        sleep(Duration::from_millis(5)).await;
    }

    // Now end dispatch cleanly so automatic generation 2 runs and also fails with EBUSY before
    // the generation-1 waiter polls again.
    drop(kernel.requests);
    let deadline = tokio::time::Instant::now() + WAIT;
    while control.lock_state().completed_generation < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "automatic generation 2 did not complete within timeout"
        );
        sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(mount.calls(), 2);

    let err = timeout(WAIT, unmount_fut)
        .await
        .expect("generation-1 waiter resolves within timeout")
        .expect_err("refused unmount must never return Ok when neither attempt detached");
    assert_eq!(err.raw_os_error(), Some(libc::EBUSY), "{err}");
}

#[tokio::test]
async fn clean_fuse_destroy_confirms_external_unmount_without_captured_fsid() {
    let mount = ScriptedMount::new(|| UnmountOutcome::UnknownOwnership {
        err: std::io::Error::other("FreeBSD mount fsid was not captured"),
        unverifiable_dead_conn: false,
    });
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;

    // Kernel sends FUSE_DESTROY (past vflush on FreeBSD) and closes the device.
    kernel
        .requests
        .send(Ok(request_frame(
            fuse_opcode::FUSE_DESTROY as u32,
            2,
            0,
            &[],
        )))
        .expect("send FUSE_DESTROY");
    drop(kernel.requests);

    timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves after FUSE_DESTROY")
        .expect("clean FUSE_DESTROY confirms external unmount even without a captured FSID");
    assert!(fs.destroyed.load(Ordering::SeqCst));
    assert_eq!(mount.calls(), 1);

    timeout(WAIT, handle.unmount())
        .await
        .expect("idempotent unmount after confirmed FUSE_DESTROY")
        .expect("confirmed external unmount is idempotent");
    assert_eq!(mount.calls(), 1);
}

#[tokio::test]
async fn explicit_ebusy_survives_automatic_clean_disconnect_without_unique_mount_id() {
    let (mount, release) = GatedMount::new([
        UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EBUSY)),
        UnmountOutcome::UnknownOwnership {
            err: std::io::Error::other(
                "cannot verify mount ownership after POLLERR without unique mount ID (Linux < 6.8)",
            ),
            unverifiable_dead_conn: true,
        },
    ]);
    let (mut handle, mut kernel, _fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;

    let control = handle.control.clone();
    let mut unmount_fut = Box::pin(handle.unmount());
    {
        let entered = mount.entered.notified();
        tokio::pin!(entered);
        tokio::select! {
            _ = &mut entered => {}
            res = &mut unmount_fut => panic!("gated unmount finished early: {res:?}"),
            _ = sleep(WAIT) => panic!("unmount attempt 1 did not start within timeout"),
        }
    }
    release.send(()).expect("release EBUSY for attempt 1");

    let deadline = tokio::time::Instant::now() + WAIT;
    while control.lock_state().completed_generation < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "generation 1 did not complete within timeout"
        );
        sleep(Duration::from_millis(5)).await;
    }

    // End dispatch cleanly before the generation-1 waiter resumes so automatic generation 2 runs
    // and skips unmount on a host without unique mount IDs.
    drop(kernel.requests);
    let deadline = tokio::time::Instant::now() + WAIT;
    while control.lock_state().completed_generation < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "automatic generation 2 did not complete within timeout"
        );
        sleep(Duration::from_millis(5)).await;
    }

    let err = timeout(WAIT, unmount_fut)
        .await
        .expect("generation-1 waiter resolves within timeout")
        .expect_err("explicit EBUSY must be preserved for its waiter");
    assert_eq!(err.raw_os_error(), Some(libc::EBUSY), "{err}");
}

#[tokio::test]
async fn awaiting_handle_after_cancelling_post_commit_retry_waits_for_retry() {
    #[derive(Debug)]
    struct GateSecondMount {
        calls: AtomicUsize,
        second_entered: Signal,
        release_second: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl MockMountOps for GateSecondMount {
        fn try_unmount(&self, _lazy: bool) -> UnmountOutcome {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 1 {
                return UnmountOutcome::Refused(std::io::Error::from_raw_os_error(libc::EBUSY));
            }
            if let Some(rx) = self
                .release_second
                .lock()
                .expect("no test panics while holding gate lock")
                .take()
            {
                self.second_entered.notify_waiters();
                let _ = rx.recv_timeout(WAIT);
            }
            UnmountOutcome::Unmounted
        }
    }

    let (release_tx, release_rx) = mpsc::channel();
    let mount = Arc::new(GateSecondMount {
        calls: AtomicUsize::new(0),
        second_entered: Signal::new(),
        release_second: Mutex::new(Some(release_rx)),
    });
    let (mut handle, mut kernel, _fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;

    // Dispatch exits cleanly; automatic cleanup (generation 1) runs and returns EBUSY (committed).
    drop(kernel.requests);
    timeout(WAIT, handle.wait_completed_generation(1))
        .await
        .expect("automatic attempt 1 completes");

    // Start an explicit retry (generation 2), then cancel its future while attempt 2 is in flight.
    {
        let entered2 = mount.second_entered.notified();
        let retry = handle.unmount();
        tokio::pin!(entered2);
        tokio::pin!(retry);
        tokio::select! {
            _ = &mut entered2 => {}
            res = &mut retry => panic!("gated retry finished early: {res:?}"),
            _ = sleep(WAIT) => panic!("retry attempt 2 did not start within timeout"),
        }
    }

    // Awaiting the handle must wait for in-flight generation 2 instead of failing immediately.
    assert!(
        timeout(Duration::from_millis(30), &mut handle)
            .await
            .is_err(),
        "MountHandle resolved while retry generation 2 was still in flight"
    );

    release_tx
        .send(())
        .expect("release Unmounted for attempt 2");
    timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves once retry generation 2 finishes")
        .expect("retry generation 2 detached cleanly");
    assert_eq!(mount.calls.load(Ordering::SeqCst), 2);
}

#[derive(Debug)]
struct SignalingMount {
    unmount_done: Arc<Signal>,
    calls: AtomicUsize,
    outcome: fn() -> UnmountOutcome,
}

impl MockMountOps for SignalingMount {
    fn try_unmount(&self, _lazy: bool) -> UnmountOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.unmount_done.notify_one();
        (self.outcome)()
    }
}

#[tokio::test]
async fn dropping_the_handle_runs_mount_cleanup() {
    let unmount_done = Arc::new(Signal::new());
    let mount = Arc::new(SignalingMount {
        unmount_done: unmount_done.clone(),
        calls: AtomicUsize::new(0),
        outcome: || UnmountOutcome::ConfirmedExternalUnmount,
    });
    let (handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;
    let control = handle.control.clone();

    // Keep `kernel.requests` open so dispatch is still live and cleanup is driven by Drop.
    drop(handle);
    timeout(WAIT, unmount_done.notified())
        .await
        .expect("drop runs mount cleanup within the timeout");
    wait_owner_committed(&control, 1).await;
    wait_destroyed(&fs).await;
    assert_eq!(mount.calls.load(Ordering::SeqCst), 1);
    drop(kernel.requests);
}

/// The unmount attempt decides when the device of a failed session closes.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn dropping_the_handle_of_a_failed_session_does_not_keep_the_connection() {
    let (handle, mut kernel, _fs) = mount_handle(TestFs::default());
    init_reply(&mut kernel).await;
    let control = handle.control.clone();
    let connection = handle.connection.upgrade();
    assert!(connection.is_some());
    control.lock_state().session_failed = true;

    // The owner cannot run before the next `await`.
    drop(handle);
    assert!(control.lock_state().drop_live_connection.is_none());
}

#[tokio::test]
async fn drop_unmount_stops_dispatch_and_runs_destroy_before_os_unmount() {
    #[derive(Debug)]
    struct ObserveDestroyMount {
        fs: std::sync::OnceLock<Arc<TestFs>>,
        saw_destroyed: AtomicBool,
        calls: AtomicUsize,
    }

    impl MockMountOps for ObserveDestroyMount {
        fn try_unmount(&self, _lazy: bool) -> UnmountOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let destroyed = self
                .fs
                .get()
                .expect("fs stored before drop")
                .destroyed
                .load(Ordering::SeqCst);
            self.saw_destroyed.store(destroyed, Ordering::SeqCst);
            UnmountOutcome::Unmounted
        }
    }

    let mount = Arc::new(ObserveDestroyMount {
        fs: std::sync::OnceLock::new(),
        saw_destroyed: AtomicBool::new(false),
        calls: AtomicUsize::new(0),
    });
    let (handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    mount.fs.set(fs).expect("store fs once");
    init_reply(&mut kernel).await;
    let control = handle.control.clone();

    drop(handle);
    wait_owner_committed(&control, 1).await;
    assert_eq!(mount.calls.load(Ordering::SeqCst), 1);
    assert!(
        mount.saw_destroyed.load(Ordering::SeqCst),
        "drop-triggered unmount must stop dispatch and run destroy before OS unmount"
    );
    drop(kernel.requests);
}

#[tokio::test]
async fn joining_automatic_cleanup_during_probe_and_cancelling_still_lets_handle_await_succeed() {
    let (mount, release) = GatedMount::new([UnmountOutcome::UnknownOwnership {
        err: std::io::Error::other(
            "cannot verify mount ownership after POLLERR without unique mount ID (Linux < 6.8)",
        ),
        unverifiable_dead_conn: true,
    }]);
    let (mut handle, mut kernel, _fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;

    // Clean disconnect starts automatic generation 1; gate its ownership probe.
    let entered = mount.entered.notified();
    drop(kernel.requests);
    timeout(WAIT, entered)
        .await
        .expect("automatic cleanup probe starts");

    // Join generation 1 with `unmount()` while the probe is still running, then cancel it.
    {
        let unmount = handle.unmount();
        tokio::pin!(unmount);
        let _ = timeout(Duration::from_millis(20), &mut unmount).await;
    }

    release
        .send(())
        .expect("release automatic UnknownOwnership probe");
    timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves after clean automatic cleanup")
        .expect(
            "handle.await succeeds after clean disconnect even if unmount() joined and cancelled",
        );
    assert!(
        !handle.control.lock_state().detached,
        "detached must remain false so explicit unmount() still fails closed"
    );
}

#[tokio::test]
async fn mount_options_callback_grace_cancels_slow_callbacks_before_destroy() {
    let mount = ScriptedMount::new(|| UnmountOutcome::Unmounted);
    let mut options = MountOptions::default();
    options.callback_grace(Duration::from_millis(50));
    let (mut handle, mut kernel, fs) =
        mount_handle_with_options(TestFs::default(), mount.clone(), options);
    init_reply(&mut kernel).await;

    kernel
        .requests
        .send(Ok(request_frame(
            fuse_opcode::FUSE_GETATTR as u32,
            2,
            HELLO,
            &[0u8; std::mem::size_of::<fuse_getattr_in>()],
        )))
        .expect("send gated getattr");
    timeout(WAIT, fs.getattr_entered.notified())
        .await
        .expect("getattr entered within timeout");

    // Unmount commits shutdown; callback_grace (50 ms) cancels and joins getattr before destroy.
    timeout(WAIT, handle.unmount())
        .await
        .expect("unmount completes well within callback_grace + overhead")
        .expect("unmount succeeds");
    assert_eq!(mount.calls(), 1);
    assert_eq!(fs.events(), vec!["getattr", "getattr ended", "destroy"]);
}

/// A filesystem that waits in `init` or in `ready`.
fn slow_startup_fs(in_init: bool) -> TestFs {
    let fs = TestFs::default();
    let gate = if in_init {
        &fs.gate_init
    } else {
        &fs.gate_ready
    };
    gate.store(true, Ordering::SeqCst);
    fs
}

async fn send_init_and_wait_for_the_slow_call(kernel: &KernelSide, fs: &TestFs) {
    kernel
        .requests
        .send(Ok(request_frame(
            fuse_opcode::FUSE_INIT as u32,
            1,
            0,
            &init_body(0),
        )))
        .expect("send init");
    timeout(WAIT, fs.startup_entered.notified())
        .await
        .expect("the slow call starts within the timeout");
}

/// Asserts that the only reply answers INIT: with success before `ready`, and after a stop during
/// `init` or a panic in it with an error on Linux and not at all elsewhere.
fn assert_only_init_was_answered(kernel: &mut KernelSide, in_init: bool, case: &str) {
    let replies: Vec<_> = std::iter::from_fn(|| kernel.replies.try_recv().ok())
        .map(|reply| {
            let (_, error, unique) = out_header(&reply);
            (error, unique)
        })
        .collect();
    let expected = match (in_init, cfg!(target_os = "linux")) {
        (false, _) => vec![(0, 1)],
        (true, true) => vec![(-libc::EINTR, 1)],
        (true, false) => vec![],
    };
    assert_eq!(replies, expected, "{case}");
}

#[tokio::test]
async fn shutdown_cancels_an_init_or_ready_that_never_returns() {
    for (in_init, stop) in [(true, false), (true, true), (false, false), (false, true)] {
        let case = format!("in_init: {in_init}, stop: {stop}");
        let mount = ScriptedMount::new(|| UnmountOutcome::Unmounted);
        let mut options = MountOptions::default();
        options.callback_grace(Duration::from_millis(50));
        let (mut handle, mut kernel, fs) =
            mount_handle_with_options(slow_startup_fs(in_init), mount.clone(), options);
        send_init_and_wait_for_the_slow_call(&kernel, &fs).await;

        let result = if stop {
            timeout(WAIT, handle.stop()).await
        } else {
            timeout(WAIT, handle.unmount()).await
        };
        result
            .unwrap_or_else(|_| panic!("no end within the timeout, {case}"))
            .unwrap_or_else(|err| panic!("{err}, {case}"));

        let expected: &[_] = if in_init {
            &["startup call ended"]
        } else {
            &["startup call ended", "destroy"]
        };
        assert_eq!(fs.events(), expected, "{case}");
        assert_eq!(mount.calls(), 1, "{case}");
        assert_only_init_was_answered(&mut kernel, in_init, &case);
    }
}

#[tokio::test]
async fn an_init_or_ready_that_ends_during_the_grace_is_not_followed_by_serving() {
    // The call ends after the session saw the stop, or raises it itself in its last poll.
    for stop_seen_first in [true, false] {
        for (in_init, fail) in [(true, false), (true, true), (false, false)] {
            let case =
                format!("stop_seen_first: {stop_seen_first}, in_init: {in_init}, fail: {fail}");
            let fs = Arc::new(slow_startup_fs(in_init));
            fs.fail_init.store(fail, Ordering::SeqCst);
            let (connection, mut kernel) = FuseConnection::memory();
            let stop = connection.unmount_notify();
            let mut session = Session::new(MountOptions::default());
            let notifications = session.notifications_gate.clone();
            session.fuse_connection = Some(Arc::new(connection));
            session.filesystem = Some(fs.clone());
            let session = tokio::spawn(session.inner_mount());
            send_init_and_wait_for_the_slow_call(&kernel, &fs).await;
            kernel
                .requests
                .send(Ok(request_frame(
                    fuse_opcode::FUSE_LOOKUP as u32,
                    2,
                    ROOT,
                    b"hello\0",
                )))
                .expect("send lookup");

            if stop_seen_first {
                stop.notify();
                timeout(WAIT, async {
                    while !notifications.lock_state().closed {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("the session does not see the stop, {case}"));
            } else {
                assert!(fs.stop_at_startup_end.set(stop).is_ok(), "{case}");
            }
            fs.startup_gate.notify_one();

            let result = timeout(WAIT, session)
                .await
                .unwrap_or_else(|_| panic!("no end within the timeout, {case}"))
                .expect("session task does not panic");
            let result = result.map_err(|err| err.raw_os_error());
            let (expected_result, expected_events): (_, &[_]) = if fail {
                (
                    Err(Some(libc::EXDEV)),
                    &["startup call resumed", "startup call ended"],
                )
            } else {
                (
                    Ok(()),
                    &["startup call resumed", "startup call ended", "destroy"],
                )
            };
            assert_eq!(result, expected_result, "{case}");
            assert_eq!(fs.events(), expected_events, "{case}");
            let ready_ran = fs.notify.lock().expect("no test panics here").is_some();
            assert_eq!(ready_ran, !in_init, "{case}");
            assert_only_init_was_answered(&mut kernel, in_init, &case);
        }
    }
}

async fn wait_ready_notify(kernel: &mut KernelSide, fs: &TestFs) -> Notify {
    // Dispatch starts serving requests only after `Filesystem::ready` finishes, so awaiting one
    // lookup reply guarantees `fs.notify` is populated even when dispatch runs on another executor.
    kernel
        .requests
        .send(Ok(request_frame(
            fuse_opcode::FUSE_LOOKUP as u32,
            2,
            ROOT,
            b"hello\0",
        )))
        .expect("send lookup after init");
    timeout(WAIT, kernel.replies.recv())
        .await
        .expect("lookup reply within timeout")
        .expect("lookup reply received");
    fs.notify
        .lock()
        .expect("no test panics while holding notify lock")
        .clone()
        .expect("ready stores Notify")
}

#[tokio::test]
async fn retained_notifier_rejects_new_submissions_after_shutdown_and_drains_in_flight_before_destroy()
 {
    let (connection, mut kernel) = FuseConnection::memory();
    let fs = Arc::new(TestFs::default());
    let mount = ScriptedMount::new(|| UnmountOutcome::Unmounted);
    let reads = connection.blocking_reads();
    let destroy_notify = connection.unmount_notify();
    let connection = Arc::new(connection);
    let connection_weak = Arc::downgrade(&connection);
    let mut session = Session::new(MountOptions::default());
    let notifications_gate = session.notifications_gate.clone();
    session.fuse_connection = Some(connection);
    session.filesystem = Some(fs.clone());
    let mut handle = session.start_handle(
        MountTarget::Mock(mount.clone()),
        connection_weak,
        destroy_notify,
        reads,
    );

    init_reply(&mut kernel).await;
    let notify = wait_ready_notify(&mut kernel, &fs).await;

    #[cfg(target_os = "linux")]
    let mut gate = kernel.gate_next_write();
    #[cfg(not(target_os = "linux"))]
    let mut gate = kernel.gate_next_async_write();

    let in_flight_notify = tokio::spawn(notify.clone().invalid_entry(ROOT, "hello".into()));
    timeout(WAIT, &mut gate.entered)
        .await
        .expect("notification write enters gate")
        .expect("gate sender alive");

    // Trigger committed shutdown and wait until dispatch has closed the gate and entered drain.
    let mut unmount_fut = Box::pin(handle.unmount());
    {
        let entered = notifications_gate.drain_entered.notified();
        tokio::pin!(entered);
        tokio::select! {
            _ = &mut entered => {}
            res = &mut unmount_fut => panic!("unmount finished before notification drain: {res:?}"),
            _ = sleep(WAIT) => panic!("dispatch did not enter notification drain within timeout"),
        }
    }
    assert!(
        !fs.destroyed.load(Ordering::SeqCst),
        "destroy must not run while a notification write is still in flight"
    );

    // Retained Notify clones must reject new submissions immediately once shutdown begins.
    let err = timeout(WAIT, notify.clone().invalid_entry(ROOT, "new".into()))
        .await
        .expect("new notification rejects immediately")
        .expect_err("retained notifier must reject submissions after shutdown");
    assert_eq!(err.raw_os_error(), Some(libc::ENODEV), "{err}");

    // Releasing the gated write lets notification drain, destroy, and unmount finish.
    #[cfg(target_os = "linux")]
    assert!(gate.release(), "gated write released before timeout");
    #[cfg(not(target_os = "linux"))]
    gate.release();

    timeout(WAIT, unmount_fut)
        .await
        .expect("unmount finishes after notification drains")
        .expect("unmount succeeds");
    timeout(WAIT, in_flight_notify)
        .await
        .expect("in-flight notification task finishes")
        .expect("in-flight notification task does not panic")
        .expect("in-flight notification write succeeds");
    assert!(fs.destroyed.load(Ordering::SeqCst));
    assert_eq!(mount.calls(), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancelled_in_flight_notification_worker_still_drains_before_destroy() {
    let (connection, mut kernel) = FuseConnection::memory();
    let fs = Arc::new(TestFs::default());
    let mount = ScriptedMount::new(|| UnmountOutcome::Unmounted);
    let reads = connection.blocking_reads();
    let destroy_notify = connection.unmount_notify();
    let connection = Arc::new(connection);
    let connection_weak = Arc::downgrade(&connection);
    let mut session = Session::new(MountOptions::default());
    let notifications_gate = session.notifications_gate.clone();
    session.fuse_connection = Some(connection);
    session.filesystem = Some(fs.clone());
    let mut handle = session.start_handle(
        MountTarget::Mock(mount.clone()),
        connection_weak,
        destroy_notify,
        reads,
    );

    init_reply(&mut kernel).await;
    let notify = wait_ready_notify(&mut kernel, &fs).await;

    let mut gate = kernel.gate_next_write();
    let in_flight = tokio::spawn(notify.clone().invalid_entry(ROOT, "hello".into()));
    timeout(WAIT, &mut gate.entered)
        .await
        .expect("blocking notification worker enters gate")
        .expect("gate sender alive");

    // Cancel the caller future while the blocking worker is still inside the kernel write.
    in_flight.abort();
    let _ = in_flight.await;

    let mut unmount_fut = Box::pin(handle.unmount());
    {
        let entered = notifications_gate.drain_entered.notified();
        tokio::pin!(entered);
        tokio::select! {
            _ = &mut entered => {}
            res = &mut unmount_fut => {
                panic!("unmount finished before cancelled notification worker drained: {res:?}")
            }
            _ = sleep(WAIT) => panic!("dispatch did not enter notification drain within timeout"),
        }
    }
    assert!(
        !fs.destroyed.load(Ordering::SeqCst),
        "destroy must not run while the blocking notification worker is still running"
    );

    assert!(gate.release(), "gated write released before timeout");
    timeout(WAIT, unmount_fut)
        .await
        .expect("unmount finishes after blocking worker exits")
        .expect("unmount succeeds");
    assert!(fs.destroyed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn unmount_before_init_skips_destroy_and_unmounts_cleanly() {
    let mount = ScriptedMount::new(|| UnmountOutcome::Unmounted);
    let (mut handle, _kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());

    timeout(WAIT, handle.unmount())
        .await
        .expect("unmount before FUSE_INIT finishes within timeout")
        .expect("unmount before FUSE_INIT succeeds");
    assert_eq!(mount.calls(), 1);
    assert!(
        !fs.destroyed.load(Ordering::SeqCst),
        "destroy must not run when FUSE_INIT never arrived"
    );
}

#[tokio::test]
async fn connection_info_matches_the_sent_init_reply() {
    // (kernel version, offered flags, agreed version). The session declines the writeback cache.
    let cases = [
        ((7, 45), FUSE_MAX_PAGES | FUSE_WRITEBACK_CACHE, (7, 31)),
        ((7, 29), FUSE_ASYNC_READ, (7, 29)),
        // macFUSE. The short reply has no `max_pages`.
        ((7, 19), FUSE_ASYNC_READ, (7, 19)),
    ];

    for ((major, minor), offered, (proto_major, proto_minor)) in cases {
        let mount = ScriptedMount::new(|| UnmountOutcome::Unmounted);
        let (mut handle, mut kernel, _fs) = mount_handle_with(TestFs::default(), mount);
        assert_eq!(handle.connection_info(), None, "{major}.{minor}: no INIT");

        kernel
            .requests
            .send(Ok(request_frame(
                fuse_opcode::FUSE_INIT as u32,
                1,
                0,
                &init_body_for_kernel_version(major, minor, offered),
            )))
            .expect("the session holds the request receiver until it ends");
        let reply = timeout(WAIT, kernel.replies.recv())
            .await
            .expect("reply within the timeout")
            .expect("the session holds the reply sender until it ends");
        // The reply can arrive here before the session stores the value. An answered request
        // proves that it did.
        lookup_hello(&mut kernel, 2).await;

        let sent = &reply[FUSE_OUT_HEADER_SIZE..];
        let flags = u32_at(sent, 12);
        let expected = Some(super::ConnectionInfo {
            proto_major,
            proto_minor,
            flags,
            max_write: u32_at(sent, 20),
            max_readahead: u32_at(sent, 8),
            max_pages: (flags & FUSE_MAX_PAGES != 0).then(|| u16_at(sent, 28)),
            connection_id: None,
        });
        assert_eq!(handle.connection_info(), expected, "{major}.{minor}");

        drop(kernel.requests);
        timeout(WAIT, &mut handle)
            .await
            .expect("session ends within the timeout")
            .expect("session ends without an error");
        assert_eq!(handle.connection_info(), expected, "{major}.{minor}: ended");
    }
}

#[tokio::test]
async fn connection_info_stays_empty_when_init_fails() {
    type Prepare = fn(&TestFs, &KernelSide);
    let cases: [(&str, Prepare, Option<i32>); 3] = [
        (
            "init error",
            |fs, _| fs.fail_init.store(true, Ordering::SeqCst),
            Some(libc::EXDEV),
        ),
        (
            "failed reply",
            |_, kernel| kernel.fail_next_write(libc::EIO),
            Some(libc::EIO),
        ),
        // FreeBSD takes only the header if it gave up the session during INIT.
        (
            "short reply",
            |_, kernel| kernel.short_next_write(FUSE_OUT_HEADER_SIZE),
            None,
        ),
    ];

    for (name, prepare, errno) in cases {
        let mount = ScriptedMount::new(|| UnmountOutcome::Unmounted);
        let (mut handle, kernel, fs) = mount_handle_with(TestFs::default(), mount);
        prepare(&fs, &kernel);

        send_init(&kernel);
        drop(kernel.requests);

        let result = timeout(WAIT, &mut handle)
            .await
            .expect("session ends within the timeout");
        assert_eq!(
            result.err().map(|err| err.raw_os_error()),
            errno.map(Some),
            "{name}"
        );
        assert_eq!(handle.connection_info(), None, "{name}");
    }
}

#[tokio::test]
async fn dispatch_panic_preserves_session_error_and_runs_cleanup() {
    let fs = TestFs::default();
    fs.panic_in_init.store(true, Ordering::SeqCst);
    let mount = ScriptedMount::new(|| UnmountOutcome::Unmounted);
    let (mut handle, mut kernel, fs) = mount_handle_with(fs, mount.clone());

    send_init(&kernel);
    let err = timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves after dispatch panic")
        .expect_err("dispatch panic must surface as session error");
    assert!(
        err.to_string().contains("fuse session panicked"),
        "unexpected error: {err}"
    );
    assert_eq!(
        mount.calls(),
        1,
        "cleanup must still run after dispatch panic"
    );
    assert!(
        !fs.destroyed.load(Ordering::SeqCst),
        "destroy must not run when init panicked before succeeding"
    );
    assert_only_init_was_answered(&mut kernel, true, "init panicked");
}

#[tokio::test]
async fn dispatch_panic_after_init_runs_destroy_and_preserves_session_error() {
    let (connection, mut kernel) = FuseConnection::memory();
    let fs = Arc::new(TestFs::default());
    let mount = ScriptedMount::new(|| UnmountOutcome::Unmounted);
    let reads = connection.blocking_reads();
    let destroy_notify = connection.unmount_notify();
    let connection = Arc::new(connection);
    let connection_weak = Arc::downgrade(&connection);
    let mut session = Session::new(MountOptions::default());
    session.fuse_connection = Some(connection);
    session.filesystem = Some(fs.clone());
    session.panic_in_serve = true;

    let mut handle = session.start_handle(
        MountTarget::Mock(mount.clone()),
        connection_weak,
        destroy_notify,
        reads,
    );

    init_reply(&mut kernel).await;
    let err = timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves after post-init dispatch panic")
        .expect_err("post-init dispatch panic must surface as session error");
    assert!(
        err.to_string().contains("fuse session panicked"),
        "unexpected error: {err}"
    );
    assert_eq!(
        mount.calls(),
        1,
        "cleanup must run after post-init dispatch panic"
    );
    assert_eq!(
        fs.events().iter().filter(|&&e| e == "destroy").count(),
        1,
        "destroy must run exactly once when dispatch panics after init succeeded"
    );
}

#[tokio::test]
async fn stuck_notification_drain_times_out_and_still_runs_destroy() {
    let (connection, mut kernel) = FuseConnection::memory();
    let fs = Arc::new(TestFs::default());
    let mount = ScriptedMount::new(|| UnmountOutcome::Unmounted);
    let reads = connection.blocking_reads();
    let destroy_notify = connection.unmount_notify();
    let connection = Arc::new(connection);
    let connection_weak = Arc::downgrade(&connection);
    let mut options = MountOptions::default();
    options.callback_grace(Duration::ZERO);
    let mut session = Session::new(options);
    session.fuse_connection = Some(connection);
    session.filesystem = Some(fs.clone());
    session.notification_drain_timeout = Duration::from_millis(50);

    let mut handle = session.start_handle(
        MountTarget::Mock(mount.clone()),
        connection_weak,
        destroy_notify,
        reads,
    );

    init_reply(&mut kernel).await;
    let notify = wait_ready_notify(&mut kernel, &fs).await;

    #[cfg(target_os = "linux")]
    let mut gate = kernel.gate_next_write();
    #[cfg(not(target_os = "linux"))]
    let mut gate = kernel.gate_next_async_write();

    let stuck_notify = tokio::spawn(notify.clone().invalid_entry(ROOT, "hello".into()));
    timeout(WAIT, &mut gate.entered)
        .await
        .expect("notification write enters gate")
        .expect("gate sender alive");

    // Unmount must not hang even though the notification write never finishes during shutdown.
    let err = timeout(WAIT, handle.unmount())
        .await
        .expect("unmount finishes after bounded notification drain")
        .expect_err("drain timeout must be reported as an error");
    assert!(
        err.to_string().contains("did not finish before destroy"),
        "unexpected error: {err}"
    );
    assert!(
        fs.destroyed.load(Ordering::SeqCst),
        "destroy must still run after bounded notification drain times out"
    );
    assert_eq!(mount.calls(), 1);

    // Release the gate so the background task cleans up cleanly.
    #[cfg(target_os = "linux")]
    let _ = gate.release();
    #[cfg(not(target_os = "linux"))]
    gate.release();
    let _ = timeout(WAIT, stuck_notify).await;
}

#[tokio::test]
async fn dropping_handle_from_non_runtime_thread_runs_cleanup() {
    let mount = ScriptedMount::new(|| UnmountOutcome::Unmounted);
    let (handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;
    let control = handle.control.clone();

    std::thread::spawn(move || drop(handle))
        .join()
        .expect("non-runtime drop thread succeeds");

    wait_owner_committed(&control, 1).await;
    wait_destroyed(&fs).await;
    assert_eq!(mount.calls(), 1);
    drop(kernel.requests);
}

#[tokio::test]
async fn fuse_destroy_replies_with_ok_header_after_destroy_completes() {
    let fs = TestFs::default();
    fs.gate_destroy.store(true, Ordering::SeqCst);
    let mount = ScriptedMount::new(|| UnmountOutcome::ConfirmedExternalUnmount);
    let (mut handle, mut kernel, fs) = mount_handle_with(fs, mount);
    init_reply(&mut kernel).await;

    kernel
        .requests
        .send(Ok(request_frame(
            fuse_opcode::FUSE_DESTROY as u32,
            42,
            0,
            &[],
        )))
        .expect("send FUSE_DESTROY");

    timeout(WAIT, fs.destroy_entered.notified())
        .await
        .expect("destroy entered within timeout");
    assert!(
        kernel.replies.try_recv().is_err(),
        "FUSE_DESTROY reply must not be sent before destroy finishes"
    );

    fs.destroy_gate.notify_one();

    let reply = timeout(WAIT, kernel.replies.recv())
        .await
        .expect("FUSE_DESTROY reply within timeout")
        .expect("FUSE_DESTROY reply arrives before connection closes");
    assert_eq!(reply.len(), FUSE_OUT_HEADER_SIZE);
    assert_eq!(out_header(&reply), (FUSE_OUT_HEADER_SIZE, 0, 42));

    assert!(
        timeout(WAIT, kernel.replies.recv())
            .await
            .expect("reply channel closes within timeout")
            .is_none(),
        "no extra reply after FUSE_DESTROY"
    );

    timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves after FUSE_DESTROY")
        .expect("session ends cleanly after FUSE_DESTROY");
    assert!(fs.destroyed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn fuse_destroy_waits_for_handlers_before_destroy_and_reply() {
    let mount = ScriptedMount::new(|| UnmountOutcome::ConfirmedExternalUnmount);
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount);
    init_reply(&mut kernel).await;

    kernel
        .requests
        .send(Ok(request_frame(
            fuse_opcode::FUSE_GETATTR as u32,
            10,
            HELLO,
            &[0u8; std::mem::size_of::<fuse_getattr_in>()],
        )))
        .expect("send gated getattr");
    timeout(WAIT, fs.getattr_entered.notified())
        .await
        .expect("getattr entered within timeout");

    kernel
        .requests
        .send(Ok(request_frame(
            fuse_opcode::FUSE_DESTROY as u32,
            11,
            0,
            &[],
        )))
        .expect("send FUSE_DESTROY");

    assert!(
        timeout(Duration::from_millis(30), kernel.replies.recv())
            .await
            .is_err(),
        "neither getattr nor FUSE_DESTROY should reply while getattr is blocked"
    );
    assert!(
        !fs.destroyed.load(Ordering::SeqCst),
        "destroy must wait for in-flight getattr"
    );

    fs.getattr_gate.notify_one();

    let getattr_reply = timeout(WAIT, kernel.replies.recv())
        .await
        .expect("getattr reply within timeout")
        .expect("getattr reply frame");
    assert_eq!(
        out_header(&getattr_reply),
        (FUSE_OUT_HEADER_SIZE, -libc::ENOENT, 10)
    );

    let destroy_reply = timeout(WAIT, kernel.replies.recv())
        .await
        .expect("FUSE_DESTROY reply within timeout")
        .expect("FUSE_DESTROY reply frame");
    assert_eq!(destroy_reply.len(), FUSE_OUT_HEADER_SIZE);
    assert_eq!(out_header(&destroy_reply), (FUSE_OUT_HEADER_SIZE, 0, 11));

    timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves after FUSE_DESTROY")
        .expect("session ends cleanly");
    assert_eq!(
        fs.events(),
        ["getattr", "getattr done", "getattr ended", "destroy"]
    );
}

#[tokio::test]
async fn disconnect_without_fuse_destroy_sends_no_destroy_reply() {
    let mount = ScriptedMount::new(|| UnmountOutcome::ConfirmedExternalUnmount);
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount);
    init_reply(&mut kernel).await;

    drop(kernel.requests);

    timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves after disconnect")
        .expect("session ends cleanly");
    assert!(fs.destroyed.load(Ordering::SeqCst));
    assert!(
        timeout(WAIT, kernel.replies.recv())
            .await
            .expect("reply channel closes within timeout")
            .is_none(),
        "disconnect without FUSE_DESTROY must not emit a destroy reply header"
    );
}

#[tokio::test]
async fn fuse_destroy_reply_write_error_does_not_fail_session_or_confirmation() {
    let mount = ScriptedMount::new(|| UnmountOutcome::UnknownOwnership {
        err: std::io::Error::other("cannot verify 16-bit fsid after disconnect"),
        unverifiable_dead_conn: true,
    });
    let (mut handle, mut kernel, fs) = mount_handle_with(TestFs::default(), mount.clone());
    init_reply(&mut kernel).await;

    kernel.fail_next_write(libc::ENOTCONN);
    kernel
        .requests
        .send(Ok(request_frame(
            fuse_opcode::FUSE_DESTROY as u32,
            7,
            0,
            &[],
        )))
        .expect("send FUSE_DESTROY");

    timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves after FUSE_DESTROY write failure")
        .expect("failed FUSE_DESTROY reply write must not fail session or unmount confirmation");
    assert!(fs.destroyed.load(Ordering::SeqCst));
    assert_eq!(mount.calls(), 1);

    timeout(WAIT, handle.unmount())
        .await
        .expect("idempotent unmount within timeout")
        .expect("confirmed external unmount remains idempotent");
    assert_eq!(mount.calls(), 1);
}

#[tokio::test]
async fn fuse_destroy_panic_replies_eio_and_surfaces_session_panic() {
    let fs = TestFs::default();
    fs.panic_in_destroy.store(true, Ordering::SeqCst);
    let mount = ScriptedMount::new(|| UnmountOutcome::Unmounted);
    let (mut handle, mut kernel, _fs) = mount_handle_with(fs, mount.clone());
    init_reply(&mut kernel).await;

    kernel
        .requests
        .send(Ok(request_frame(
            fuse_opcode::FUSE_DESTROY as u32,
            99,
            0,
            &[],
        )))
        .expect("send FUSE_DESTROY");

    let reply = timeout(WAIT, kernel.replies.recv())
        .await
        .expect("FUSE_DESTROY EIO reply within timeout")
        .expect("FUSE_DESTROY EIO reply arrives before connection closes");
    assert_eq!(reply.len(), FUSE_OUT_HEADER_SIZE);
    assert_eq!(out_header(&reply), (FUSE_OUT_HEADER_SIZE, -libc::EIO, 99));

    let err = timeout(WAIT, &mut handle)
        .await
        .expect("handle resolves after destroy panic")
        .expect_err("destroy panic must surface as session error");
    assert!(
        err.to_string().contains("fuse session panicked"),
        "unexpected error: {err}"
    );
    assert_eq!(mount.calls(), 1);
}

mod request_spans {
    use std::fmt::Debug;
    use std::num::NonZeroU32;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use bytes::Bytes;
    use tokio::time::timeout;
    use tracing::field::{Field, Visit};
    use tracing::metadata::LevelFilter;
    use tracing::span::{Attributes, Id, Record};
    use tracing::subscriber::{Interest, NoSubscriber};
    use tracing::{Dispatch, Event, Level, Metadata, Subscriber};

    use super::{
        HELLO, Harness, MAX_WRITE, ROOT, Session, TestFs, UNKNOWN_OPCODE, WAIT, init_body,
        out_header, ready_notify, request_frame,
    };
    #[cfg(feature = "file-lock")]
    use crate::raw::abi::fuse_lk_in;
    use crate::raw::abi::{
        FUSE_OUT_HEADER_SIZE, fuse_access_in, fuse_batch_forget_in, fuse_bmap_in,
        fuse_copy_file_range_in, fuse_create_in, fuse_fallocate_in, fuse_flush_in, fuse_forget_in,
        fuse_fsync_in, fuse_getattr_in, fuse_getxattr_in, fuse_interrupt_in, fuse_link_in,
        fuse_lseek_in, fuse_mkdir_in, fuse_mknod_in, fuse_notify_retrieve_in, fuse_opcode,
        fuse_open_in, fuse_poll_in, fuse_release_in, fuse_rename_in, fuse_rename2_in,
        fuse_setattr_in, fuse_setxattr_in,
    };
    use crate::raw::connection::{FuseConnection, KernelSide};
    use crate::raw::filesystem::Filesystem;
    #[cfg(feature = "file-lock")]
    use crate::raw::reply::ReplyLock;
    use crate::raw::reply::{ReplyData, ReplyInit};
    use crate::raw::request::Request;
    use crate::{Inode, MountOptions, Result};

    #[derive(Debug, Clone)]
    struct RecordedSpan {
        level: Level,
        name: &'static str,
        fields: Vec<(&'static str, String)>,
    }

    #[derive(Debug, Clone)]
    struct RecordedEvent {
        level: Level,
        fields: Vec<(&'static str, String)>,
    }

    #[derive(Default)]
    struct FieldRecorder(Vec<(&'static str, String)>);

    impl Visit for FieldRecorder {
        fn record_u64(&mut self, field: &Field, value: u64) {
            self.0.push((field.name(), value.to_string()));
        }

        fn record_i64(&mut self, field: &Field, value: i64) {
            self.0.push((field.name(), value.to_string()));
        }

        fn record_bool(&mut self, field: &Field, value: bool) {
            self.0.push((field.name(), value.to_string()));
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.push((field.name(), value.to_owned()));
        }

        fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
            self.0.push((field.name(), format!("{value:?}")));
        }
    }

    #[derive(Default)]
    struct Records {
        spans: Vec<RecordedSpan>,
        events: Vec<RecordedEvent>,
    }

    /// Scoped subscriber that never caches static callsite interest, so parallel INFO and DEBUG
    /// tests do not leak spans across threads.
    struct RecordingSubscriber {
        max_level: Level,
        next_id: AtomicU64,
        records: Arc<Mutex<Records>>,
    }

    impl RecordingSubscriber {
        fn new(max_level: Level) -> (Self, Arc<Mutex<Records>>) {
            let records = Arc::new(Mutex::new(Records::default()));
            (
                Self {
                    max_level,
                    next_id: AtomicU64::new(1),
                    records: records.clone(),
                },
                records,
            )
        }
    }

    impl Subscriber for RecordingSubscriber {
        fn register_callsite(&self, _metadata: &'static Metadata<'static>) -> Interest {
            Interest::sometimes()
        }

        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() <= self.max_level
        }

        fn max_level_hint(&self) -> Option<LevelFilter> {
            Some(self.max_level.into())
        }

        fn new_span(&self, attrs: &Attributes<'_>) -> Id {
            let mut visitor = FieldRecorder::default();
            attrs.record(&mut visitor);

            self.records
                .lock()
                .expect("no test panics while holding records")
                .spans
                .push(RecordedSpan {
                    level: *attrs.metadata().level(),
                    name: attrs.metadata().name(),
                    fields: visitor.0,
                });

            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            Id::from_u64(id)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            let mut visitor = FieldRecorder::default();
            event.record(&mut visitor);

            self.records
                .lock()
                .expect("no test panics while holding records")
                .events
                .push(RecordedEvent {
                    level: *event.metadata().level(),
                    fields: visitor.0,
                });
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    /// Minimal filesystem that neither panics nor blocks on any opcode.
    struct QuietFs;

    impl Filesystem for QuietFs {
        async fn init(&self, _req: Request) -> Result<ReplyInit> {
            Ok(ReplyInit::new(
                NonZeroU32::new(MAX_WRITE).expect("MAX_WRITE is nonzero"),
            ))
        }

        async fn destroy(&self, _req: Request) {}

        async fn read(
            &self,
            _req: Request,
            _inode: Inode,
            _fh: u64,
            _offset: u64,
            size: u32,
        ) -> Result<ReplyData> {
            Ok(ReplyData {
                data: Bytes::from(vec![b'x'; size as usize]),
            })
        }

        #[cfg(feature = "file-lock")]
        async fn getlk(
            &self,
            _req: Request,
            _inode: Inode,
            _fh: u64,
            _lock_owner: u64,
            _start: u64,
            _end: u64,
            _type: u32,
            _pid: u32,
        ) -> Result<ReplyLock> {
            Err(libc::ENOSYS.into())
        }

        #[cfg(feature = "file-lock")]
        async fn setlk(
            &self,
            _req: Request,
            _inode: Inode,
            _fh: u64,
            _lock_owner: u64,
            _start: u64,
            _end: u64,
            _type: u32,
            _pid: u32,
            _block: bool,
        ) -> Result<()> {
            Err(libc::ENOSYS.into())
        }
    }

    fn read_body(size: u32) -> Vec<u8> {
        let mut body = Vec::with_capacity(40);
        body.extend_from_slice(&1u64.to_ne_bytes()); // fh
        body.extend_from_slice(&0u64.to_ne_bytes()); // offset
        body.extend_from_slice(&size.to_ne_bytes()); // size
        body.extend_from_slice(&0u32.to_ne_bytes()); // _read_flags
        body.extend_from_slice(&0u64.to_ne_bytes()); // lock_owner
        body.extend_from_slice(&0u32.to_ne_bytes()); // _flags
        body.extend_from_slice(&0u32.to_ne_bytes()); // _padding
        body
    }

    fn write_body(declared_size: u32, payload: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(40 + payload.len());
        body.extend_from_slice(&1u64.to_ne_bytes()); // fh
        body.extend_from_slice(&0u64.to_ne_bytes()); // offset
        body.extend_from_slice(&declared_size.to_ne_bytes()); // size
        body.extend_from_slice(&0u32.to_ne_bytes()); // write_flags
        body.extend_from_slice(&0u64.to_ne_bytes()); // lock_owner
        body.extend_from_slice(&0u32.to_ne_bytes()); // flags
        body.extend_from_slice(&0u32.to_ne_bytes()); // padding
        body.extend_from_slice(payload);
        body
    }

    fn start_quiet_session() -> (KernelSide, tokio::task::JoinHandle<std::io::Result<()>>) {
        let (connection, kernel) = FuseConnection::memory();
        let mut session = Session::new(MountOptions::default());
        session.fuse_connection = Some(Arc::new(connection));
        session.filesystem = Some(Arc::new(QuietFs));
        (kernel, tokio::spawn(session.inner_mount()))
    }

    fn run_with_subscriber<F, Fut>(max_level: Level, f: F) -> Records
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ()>,
    {
        // tracing-core caches each callsite's interest for the whole process. While only one
        // dispatcher is registered, it asks the default dispatcher of the thread that reaches
        // the callsite first. Another test thread with no subscriber then caches `never`, and
        // this test misses the span. A second dispatcher that stays alive makes tracing-core
        // ask every live dispatcher instead.
        static ANCHOR: OnceLock<Dispatch> = OnceLock::new();
        ANCHOR.get_or_init(|| Dispatch::new(NoSubscriber::default()));

        let (subscriber, records) = RecordingSubscriber::new(max_level);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("single-threaded tokio runtime");

        tracing::subscriber::with_default(subscriber, || rt.block_on(f()));

        let guard = records
            .lock()
            .expect("no test panics while holding records");
        Records {
            spans: guard.spans.clone(),
            events: guard.events.clone(),
        }
    }

    /// A zeroed `T`, which every request struct here accepts as a valid body.
    fn zeroed<T>() -> Vec<u8> {
        vec![0; size_of::<T>()]
    }

    /// A zeroed `T` followed by NUL-terminated names.
    fn zeroed_with_names<T>(names: &[&str]) -> Vec<u8> {
        let mut body = zeroed::<T>();
        for name in names {
            body.extend_from_slice(name.as_bytes());
            body.push(0);
        }
        body
    }

    fn names(names: &[&str]) -> Vec<u8> {
        zeroed_with_names::<()>(names)
    }

    /// One valid minimal request for every opcode `Session::serve` dispatches to a handler, with
    /// the span name the handler creates. Each body passes decoding and every check before
    /// `spawn`, so the handler reaches its span.
    fn opcode_fixtures() -> Vec<(fuse_opcode, &'static str, Vec<u8>)> {
        let fixtures = vec![
            (fuse_opcode::FUSE_LOOKUP, "fuse_lookup", names(&["a"])),
            (
                fuse_opcode::FUSE_FORGET,
                "fuse_forget",
                zeroed::<fuse_forget_in>(),
            ),
            (
                fuse_opcode::FUSE_GETATTR,
                "fuse_getattr",
                zeroed::<fuse_getattr_in>(),
            ),
            (
                fuse_opcode::FUSE_SETATTR,
                "fuse_setattr",
                zeroed::<fuse_setattr_in>(),
            ),
            (fuse_opcode::FUSE_READLINK, "fuse_readlink", Vec::new()),
            (
                fuse_opcode::FUSE_SYMLINK,
                "fuse_symlink",
                names(&["a", "b"]),
            ),
            (
                fuse_opcode::FUSE_MKNOD,
                "fuse_mknod",
                zeroed_with_names::<fuse_mknod_in>(&["a"]),
            ),
            (
                fuse_opcode::FUSE_MKDIR,
                "fuse_mkdir",
                zeroed_with_names::<fuse_mkdir_in>(&["a"]),
            ),
            (fuse_opcode::FUSE_UNLINK, "fuse_unlink", names(&["a"])),
            (fuse_opcode::FUSE_RMDIR, "fuse_rmdir", names(&["a"])),
            (
                fuse_opcode::FUSE_RENAME,
                "fuse_rename",
                zeroed_with_names::<fuse_rename_in>(&["a", "b"]),
            ),
            (
                fuse_opcode::FUSE_LINK,
                "fuse_link",
                zeroed_with_names::<fuse_link_in>(&["a"]),
            ),
            (
                fuse_opcode::FUSE_OPEN,
                "fuse_open",
                zeroed::<fuse_open_in>(),
            ),
            (fuse_opcode::FUSE_READ, "fuse_read", read_body(16)),
            (
                fuse_opcode::FUSE_WRITE,
                "fuse_write",
                write_body(4, b"data"),
            ),
            (fuse_opcode::FUSE_STATFS, "fuse_statfs", Vec::new()),
            (
                fuse_opcode::FUSE_RELEASE,
                "fuse_release",
                zeroed::<fuse_release_in>(),
            ),
            (
                fuse_opcode::FUSE_FSYNC,
                "fuse_fsync",
                zeroed::<fuse_fsync_in>(),
            ),
            // A zero `size` matches the empty value after the name.
            (
                fuse_opcode::FUSE_SETXATTR,
                "fuse_setxattr",
                zeroed_with_names::<fuse_setxattr_in>(&["user.a"]),
            ),
            (
                fuse_opcode::FUSE_GETXATTR,
                "fuse_getxattr",
                zeroed_with_names::<fuse_getxattr_in>(&["user.a"]),
            ),
            (
                fuse_opcode::FUSE_LISTXATTR,
                "fuse_listxattr",
                zeroed::<fuse_getxattr_in>(),
            ),
            (
                fuse_opcode::FUSE_REMOVEXATTR,
                "fuse_removexattr",
                names(&["user.a"]),
            ),
            (
                fuse_opcode::FUSE_FLUSH,
                "fuse_flush",
                zeroed::<fuse_flush_in>(),
            ),
            (
                fuse_opcode::FUSE_OPENDIR,
                "fuse_opendir",
                zeroed::<fuse_open_in>(),
            ),
            (fuse_opcode::FUSE_READDIR, "fuse_readdir", read_body(16)),
            (
                fuse_opcode::FUSE_RELEASEDIR,
                "fuse_releasedir",
                zeroed::<fuse_release_in>(),
            ),
            (
                fuse_opcode::FUSE_FSYNCDIR,
                "fuse_fsyncdir",
                zeroed::<fuse_fsync_in>(),
            ),
            (
                fuse_opcode::FUSE_ACCESS,
                "fuse_access",
                zeroed::<fuse_access_in>(),
            ),
            (
                fuse_opcode::FUSE_CREATE,
                "fuse_create",
                zeroed_with_names::<fuse_create_in>(&["a"]),
            ),
            (
                fuse_opcode::FUSE_INTERRUPT,
                "fuse_interrupt",
                zeroed::<fuse_interrupt_in>(),
            ),
            (
                fuse_opcode::FUSE_BMAP,
                "fuse_bmap",
                zeroed::<fuse_bmap_in>(),
            ),
            (
                fuse_opcode::FUSE_POLL,
                "fuse_poll",
                zeroed::<fuse_poll_in>(),
            ),
            // A zero `size` needs no retrieved data after the struct.
            (
                fuse_opcode::FUSE_NOTIFY_REPLY,
                "fuse_notify_reply",
                zeroed::<fuse_notify_retrieve_in>(),
            ),
            // A zero `count` needs no `fuse_forget_one` entries.
            (
                fuse_opcode::FUSE_BATCH_FORGET,
                "fuse_batch_forget",
                zeroed::<fuse_batch_forget_in>(),
            ),
            (
                fuse_opcode::FUSE_FALLOCATE,
                "fuse_fallocate",
                zeroed::<fuse_fallocate_in>(),
            ),
            (
                fuse_opcode::FUSE_READDIRPLUS,
                "fuse_readdirplus",
                read_body(16),
            ),
            (
                fuse_opcode::FUSE_RENAME2,
                "fuse_rename2",
                zeroed_with_names::<fuse_rename2_in>(&["a", "b"]),
            ),
            (
                fuse_opcode::FUSE_LSEEK,
                "fuse_lseek",
                zeroed::<fuse_lseek_in>(),
            ),
            (
                fuse_opcode::FUSE_COPY_FILE_RANGE,
                "fuse_copy_file_range",
                zeroed::<fuse_copy_file_range_in>(),
            ),
        ];
        #[cfg(feature = "file-lock")]
        let fixtures = {
            let mut fixtures = fixtures;
            fixtures.extend([
                (
                    fuse_opcode::FUSE_GETLK,
                    "fuse_getlk",
                    zeroed::<fuse_lk_in>(),
                ),
                (
                    fuse_opcode::FUSE_SETLK,
                    "fuse_setlk",
                    zeroed::<fuse_lk_in>(),
                ),
                (
                    fuse_opcode::FUSE_SETLKW,
                    "fuse_setlk",
                    zeroed::<fuse_lk_in>(),
                ),
            ]);
            fixtures
        };
        fixtures
    }

    /// Runs INIT, one checked READ (unique 42, nodeid 7), then every opcode fixture, and ends
    /// the session cleanly.
    fn drive_all_opcodes(max_level: Level) -> Records {
        run_with_subscriber(max_level, || async {
            let (mut kernel, session) = start_quiet_session();

            kernel
                .requests
                .send(Ok(request_frame(
                    fuse_opcode::FUSE_INIT as u32,
                    1,
                    0,
                    &init_body(0),
                )))
                .expect("send init");
            let init_reply = timeout(WAIT, kernel.replies.recv())
                .await
                .expect("init reply in time")
                .expect("init reply");
            assert!(init_reply.len() > FUSE_OUT_HEADER_SIZE);

            // A valid read succeeds and returns the requested payload.
            kernel
                .requests
                .send(Ok(request_frame(
                    fuse_opcode::FUSE_READ as u32,
                    42,
                    7,
                    &read_body(16),
                )))
                .expect("send read");
            let read_reply = timeout(WAIT, kernel.replies.recv())
                .await
                .expect("read reply in time")
                .expect("read reply");
            assert_eq!(read_reply.len(), FUSE_OUT_HEADER_SIZE + 16);

            for (idx, (opcode, _, body)) in opcode_fixtures().into_iter().enumerate() {
                kernel
                    .requests
                    .send(Ok(request_frame(
                        opcode as u32,
                        (idx as u64) + 100,
                        2,
                        &body,
                    )))
                    .expect("send opcode frame");
            }

            // Close requests so serve drains every queued frame, settles handlers, and exits.
            drop(kernel.requests);
            timeout(WAIT, session)
                .await
                .expect("session ends in time")
                .expect("session does not panic")
                .expect("session ends cleanly");
        })
    }

    #[test]
    fn no_info_spans_across_all_opcodes() {
        let records = drive_all_opcodes(Level::INFO);

        let info_or_higher: Vec<_> = records
            .spans
            .iter()
            .filter(|s| s.level <= Level::INFO)
            .collect();
        assert!(
            info_or_higher.is_empty(),
            "routine requests must not create INFO+ spans, got: {info_or_higher:?}"
        );
    }

    #[test]
    fn errors_and_warnings_stay_visible_at_info() {
        let records = run_with_subscriber(Level::INFO, || async {
            let (mut kernel, session) = start_quiet_session();

            // Valid FUSE_INIT.
            kernel
                .requests
                .send(Ok(request_frame(
                    fuse_opcode::FUSE_INIT as u32,
                    1,
                    0,
                    &init_body(0),
                )))
                .expect("send init");
            let _ = timeout(WAIT, kernel.replies.recv())
                .await
                .expect("init reply in time")
                .expect("init reply");

            // Truncated FUSE_READ payload -> ERROR event.
            kernel
                .requests
                .send(Ok(request_frame(
                    fuse_opcode::FUSE_READ as u32,
                    2,
                    2,
                    &[0u8; 4],
                )))
                .expect("send bad read");
            let _ = timeout(WAIT, kernel.replies.recv())
                .await
                .expect("bad read reply in time")
                .expect("bad read reply");

            // Mismatched FUSE_WRITE body len -> ERROR event carrying structured unique.
            kernel
                .requests
                .send(Ok(request_frame(
                    fuse_opcode::FUSE_WRITE as u32,
                    77,
                    2,
                    &write_body(10, b"short"),
                )))
                .expect("send bad write");
            let _ = timeout(WAIT, kernel.replies.recv())
                .await
                .expect("bad write reply in time")
                .expect("bad write reply");

            // Duplicate FUSE_INIT -> WARN event.
            kernel
                .requests
                .send(Ok(request_frame(
                    fuse_opcode::FUSE_INIT as u32,
                    3,
                    0,
                    &init_body(0),
                )))
                .expect("send dup init");
            let _ = timeout(WAIT, kernel.replies.recv())
                .await
                .expect("dup init reply in time")
                .expect("dup init reply");

            // Under tokio-runtime, spawned reply writes run on the same thread so we can also
            // verify reply-write ERROR visibility here.
            #[cfg(all(not(feature = "async-io-runtime"), feature = "tokio-runtime"))]
            {
                kernel.fail_next_write(libc::EIO);
                kernel
                    .requests
                    .send(Ok(request_frame(
                        fuse_opcode::FUSE_READ as u32,
                        4,
                        2,
                        &read_body(8),
                    )))
                    .expect("send failing write read");
                let err = timeout(WAIT, session)
                    .await
                    .expect("session ends in time")
                    .expect("session does not panic")
                    .expect_err("reply write failure ends session");
                assert_eq!(err.kind(), std::io::ErrorKind::Other);
            }

            #[cfg(all(not(feature = "tokio-runtime"), feature = "async-io-runtime"))]
            {
                drop(kernel.requests);
                timeout(WAIT, session)
                    .await
                    .expect("session ends in time")
                    .expect("session does not panic")
                    .expect("session ends cleanly");
            }
        });

        assert!(
            records.spans.iter().all(|s| s.level > Level::INFO),
            "expected zero INFO+ spans, got: {:?}",
            records.spans
        );

        let has_read_decode_err = records.events.iter().any(|e| {
            e.level == Level::ERROR
                && e.fields
                    .iter()
                    .any(|(_, v)| v.contains("deserialize fuse_read_in failed"))
        });
        assert!(
            has_read_decode_err,
            "missing read decode ERROR event: {:?}",
            records.events
        );

        let has_write_len_err = records.events.iter().any(|e| {
            e.level == Level::ERROR
                && e.fields.iter().any(|(k, v)| *k == "unique" && v == "77")
                && e.fields
                    .iter()
                    .any(|(_, v)| v.contains("fuse_write_in body len is invalid"))
        });
        assert!(
            has_write_len_err,
            "missing write len ERROR event with unique=77: {:?}",
            records.events
        );

        let has_dup_init_warn = records.events.iter().any(|e| {
            e.level == Level::WARN
                && e.fields
                    .iter()
                    .any(|(_, v)| v.contains("duplicated fuse init request"))
        });
        assert!(
            has_dup_init_warn,
            "missing duplicate init WARN event: {:?}",
            records.events
        );

        #[cfg(all(not(feature = "async-io-runtime"), feature = "tokio-runtime"))]
        {
            let has_reply_write_err = records.events.iter().any(|e| {
                e.level == Level::ERROR
                    && e.fields
                        .iter()
                        .any(|(_, v)| v.contains("reply write failed"))
            });
            assert!(
                has_reply_write_err,
                "missing reply write ERROR event: {:?}",
                records.events
            );
        }
    }

    fn field<'a>(span: &'a RecordedSpan, name: &str) -> Option<&'a str> {
        span.fields
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }

    fn span_named<'a>(records: &'a Records, name: &str) -> &'a RecordedSpan {
        records
            .spans
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("{name} span recorded, got: {:?}", records.spans))
    }

    #[test]
    fn handler_panic_keeps_the_session_when_opted_in() {
        let records = run_with_subscriber(Level::INFO, || async {
            let mut options = MountOptions::default();
            options.keep_serving_on_handler_panic(true);
            let mut harness = Harness::start_with_options(TestFs::default(), WAIT, options);
            harness.init(0).await;

            harness.send(fuse_opcode::FUSE_READLINK as u32, 2, HELLO, &[]);
            let reply = harness.reply().await;
            assert_eq!(out_header(&reply), (FUSE_OUT_HEADER_SIZE, -libc::EIO, 2));

            harness.send(fuse_opcode::FUSE_READDIR as u32, 3, ROOT, &read_body(4096));
            let reply = harness.reply().await;
            assert_eq!(out_header(&reply), (FUSE_OUT_HEADER_SIZE, -libc::EIO, 3));

            harness.send(
                fuse_opcode::FUSE_FORGET as u32,
                4,
                HELLO,
                &zeroed::<fuse_forget_in>(),
            );
            harness.send(fuse_opcode::FUSE_LOOKUP as u32, 5, ROOT, b"hello\0");
            let reply = harness.reply().await;
            assert_eq!(out_header(&reply), (reply.len(), 0, 5));

            drop(harness.kernel.requests);
            timeout(WAIT, harness.session)
                .await
                .expect("session ends in time")
                .expect("session does not panic")
                .expect("session ends cleanly");
            assert_eq!(harness.fs.events(), ["forget", "destroy"]);
            let extra = harness.kernel.replies.try_recv();
            assert!(extra.is_err(), "FORGET has no reply, got: {extra:?}");
        });

        // Only under tokio-runtime do the handlers run on the thread with the subscriber.
        if cfg!(feature = "tokio-runtime") {
            let panics: Vec<_> = records
                .events
                .iter()
                .filter(|e| {
                    e.level == Level::ERROR
                        && e.fields
                            .iter()
                            .any(|(_, v)| v == "request handler panicked")
                })
                .map(|e| {
                    let unique = e.fields.iter().find(|(k, _)| *k == "unique");
                    unique.map(|(_, v)| v.as_str())
                })
                .collect();
            assert_eq!(panics, [Some("2"), Some("3"), None]);
        }
    }

    #[test]
    fn debug_subscriber_records_request_spans() {
        let records = drive_all_opcodes(Level::DEBUG);

        assert!(
            records.spans.iter().all(|s| s.level > Level::INFO),
            "expected zero INFO+ spans even under DEBUG subscriber, got: {:?}",
            records.spans
        );

        // The same fixtures as the INFO test reach every handler span, so that test covers them.
        for (_, name, _) in opcode_fixtures() {
            let span = span_named(&records, name);
            assert_eq!(span.level, Level::DEBUG, "{name} must be a DEBUG span");
            assert!(field(span, "unique").is_some(), "{name} missing unique");
            assert!(field(span, "pid").is_some(), "{name} missing pid");
        }

        // Per-request and init spans do not format the connection.
        for name in ["handle_init", "init_filesystem", "read_fuse_request"] {
            let span = span_named(&records, name);
            assert!(
                field(span, "fuse_connection").is_none(),
                "{name} must skip fuse_connection, got: {:?}",
                span.fields
            );
        }

        let read_span = records
            .spans
            .iter()
            .find(|s| s.name == "fuse_read" && field(s, "unique") == Some("42"))
            .expect("fuse_read span for unique 42");
        assert_eq!(field(read_span, "nodeid"), Some("7"));
        assert_eq!(field(read_span, "pid"), Some("0"));

        // Spans for two-inode requests also name the second inode.
        assert!(field(span_named(&records, "fuse_link"), "oldnodeid").is_some());
        assert!(field(span_named(&records, "fuse_rename"), "newdir").is_some());
        assert!(field(span_named(&records, "fuse_rename2"), "newdir").is_some());

        assert!(
            !records
                .spans
                .iter()
                .any(|s| s.name.starts_with("handle_") && s.name != "handle_init"),
            "redundant handle_* intake spans must not be created: {:?}",
            records.spans
        );
    }

    #[test]
    fn interrupted_reply_logs_debug_and_write_error_logs_error() {
        let records = run_with_subscriber(Level::DEBUG, || async {
            let (mut kernel, session) = start_quiet_session();

            kernel
                .requests
                .send(Ok(request_frame(
                    fuse_opcode::FUSE_INIT as u32,
                    1,
                    0,
                    &init_body(0),
                )))
                .expect("send init");
            let _ = timeout(WAIT, kernel.replies.recv())
                .await
                .expect("init reply in time")
                .expect("init reply");

            // Unknown opcodes reply inline in `serve`, so scripted write errors stay ordered and
            // run on the subscriber thread under both tokio-runtime and async-io-runtime.
            kernel.fail_next_write(libc::ENOENT);
            kernel
                .requests
                .send(Ok(request_frame(UNKNOWN_OPCODE, 2, 0, &[])))
                .expect("send interrupted reply request");

            kernel
                .requests
                .send(Ok(request_frame(UNKNOWN_OPCODE, 3, 0, &[])))
                .expect("send follow-up request");
            let follow_up = timeout(WAIT, kernel.replies.recv())
                .await
                .expect("follow-up reply in time")
                .expect("follow-up reply");
            assert_eq!(
                out_header(&follow_up),
                (FUSE_OUT_HEADER_SIZE, -libc::ENOSYS, 3)
            );

            kernel.fail_next_write(libc::EIO);
            kernel
                .requests
                .send(Ok(request_frame(UNKNOWN_OPCODE, 4, 0, &[])))
                .expect("send failing reply request");

            let err = timeout(WAIT, session)
                .await
                .expect("session ends in time")
                .expect("session does not panic")
                .expect_err("reply write failure ends session");
            assert_eq!(err.kind(), std::io::ErrorKind::Other);
        });

        let has_enoent_debug = records.events.iter().any(|e| {
            e.level == Level::DEBUG
                && e.fields.iter().any(|(k, v)| *k == "unique" && v == "2")
                && e.fields.iter().any(|(k, _)| *k == "err")
                && e.fields.iter().any(|(_, v)| {
                    v.contains("no pending request for this reply, it may have been interrupted")
                })
        });
        assert!(
            has_enoent_debug,
            "missing interrupted reply DEBUG event for unique=2: {:?}",
            records.events
        );

        let info_or_higher_enoent: Vec<_> = records
            .events
            .iter()
            .filter(|e| {
                e.level <= Level::INFO
                    && (e.fields.iter().any(|(k, v)| *k == "unique" && v == "2")
                        || e.fields
                            .iter()
                            .any(|(_, v)| v.contains("no pending request")))
            })
            .collect();
        assert!(
            info_or_higher_enoent.is_empty(),
            "interrupted reply must not log at INFO or higher, got: {info_or_higher_enoent:?}"
        );

        let has_reply_write_err = records.events.iter().any(|e| {
            e.level == Level::ERROR
                && e.fields.iter().any(|(k, v)| *k == "unique" && v == "4")
                && e.fields
                    .iter()
                    .any(|(_, v)| v.contains("reply write failed"))
        });
        assert!(
            has_reply_write_err,
            "missing reply write ERROR event for unique=4: {:?}",
            records.events
        );
    }

    #[test]
    fn notification_for_an_uncached_target_logs_debug_and_other_rejections_warn() {
        // Every errno here keeps the session. macFUSE has no other verified one.
        #[cfg(target_os = "linux")]
        let other = Some(libc::ENOTEMPTY);
        #[cfg(target_os = "freebsd")]
        let other = Some(libc::ENOSYS);
        #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
        let other = None;

        for (errno, expected) in std::iter::once((libc::ENOENT, Level::DEBUG))
            .chain(other.map(|errno| (errno, Level::WARN)))
        {
            let records = run_with_subscriber(Level::DEBUG, || async {
                let mut harness = Harness::start();
                let notify = ready_notify(&mut harness).await;
                harness.kernel.fail_next_write(errno);
                let error = notify.invalid_inode(HELLO, 0, 0).await.unwrap_err();
                assert_eq!(error.raw_os_error(), Some(errno));
                harness.finish().await;
            });

            let text = std::io::Error::from_raw_os_error(errno).to_string();
            let levels: Vec<_> = records
                .events
                .iter()
                .filter(|e| e.fields.iter().any(|(k, v)| *k == "err" && *v == text))
                .map(|e| e.level)
                .collect();
            assert_eq!(levels, [expected], "{text}: {:?}", records.events);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rejected_reply_enoent_fallback_still_warns() {
        let records = run_with_subscriber(Level::INFO, || async {
            let (mut kernel, session) = start_quiet_session();

            kernel
                .requests
                .send(Ok(request_frame(
                    fuse_opcode::FUSE_INIT as u32,
                    1,
                    0,
                    &init_body(0),
                )))
                .expect("send init");
            let _ = timeout(WAIT, kernel.replies.recv())
                .await
                .expect("init reply in time")
                .expect("init reply");

            kernel.fail_next_write(libc::EINVAL);
            kernel.fail_next_write(libc::ENOENT);
            kernel
                .requests
                .send(Ok(request_frame(UNKNOWN_OPCODE, 5, 0, &[])))
                .expect("send rejected reply request");

            kernel
                .requests
                .send(Ok(request_frame(UNKNOWN_OPCODE, 6, 0, &[])))
                .expect("send follow-up request");
            let follow_up = timeout(WAIT, kernel.replies.recv())
                .await
                .expect("follow-up reply in time")
                .expect("follow-up reply");
            assert_eq!(
                out_header(&follow_up),
                (FUSE_OUT_HEADER_SIZE, -libc::ENOSYS, 6)
            );

            drop(kernel.requests);
            timeout(WAIT, session)
                .await
                .expect("session ends in time")
                .expect("session does not panic")
                .expect("session ends cleanly");
        });

        let has_rejected_warn = records.events.iter().any(|e| {
            e.level == Level::WARN
                && e.fields.iter().any(|(k, v)| *k == "unique" && v == "5")
                && e.fields.iter().any(|(_, v)| {
                    v.contains("kernel rejected a reply after completing its request")
                })
        });
        assert!(
            has_rejected_warn,
            "missing rejected-reply WARN event for unique=5: {:?}",
            records.events
        );

        let errors: Vec<_> = records
            .events
            .iter()
            .filter(|e| e.level == Level::ERROR)
            .collect();
        assert!(
            errors.is_empty(),
            "recovered rejected reply must not emit ERROR, got: {errors:?}"
        );
    }
}

fn mkdir_entry() -> ReplyEntry {
    let time = Timestamp::new(1_700_000_000, 123_456_789);

    ReplyEntry {
        entry_ttl: Duration::new(2, 500_000_000),
        attr_ttl: Duration::new(2, 500_000_000),
        attr: FileAttr {
            ino: SUBDIR,
            size: 0,
            blocks: 0,
            atime: time,
            mtime: time,
            ctime: time,
            #[cfg(target_os = "macos")]
            crtime: time,
            kind: FileType::Directory,
            perm: 0o755,
            nlink: 2,
            uid: 1000,
            gid: 1000,
            rdev: 0,
            #[cfg(target_os = "macos")]
            flags: 0,
            blksize: 4096,
        },
        generation: 7,
    }
}

fn mkdir_body(mode: u32, umask: u32, name: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(8 + name.len());
    body.extend_from_slice(&mode.to_ne_bytes());
    body.extend_from_slice(&umask.to_ne_bytes());
    body.extend_from_slice(name);
    body
}

fn batch_forget_body(count: u32, entries: &[(u64, u64)], trailing: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(8 + entries.len() * FUSE_FORGET_ONE_SIZE + trailing.len());
    body.extend_from_slice(&count.to_ne_bytes());
    body.extend_from_slice(&0u32.to_ne_bytes());
    for &(nodeid, nlookup) in entries {
        body.extend_from_slice(&nodeid.to_ne_bytes());
        body.extend_from_slice(&nlookup.to_ne_bytes());
    }
    body.extend_from_slice(trailing);
    body
}

#[tokio::test]
async fn mkdir_replies_with_entry_bytes_or_errno() {
    let mkdir = fuse_opcode::FUSE_MKDIR as u32;
    let mut harness = Harness::start();
    harness.init(0).await;

    harness.send(mkdir, 2, ROOT, &mkdir_body(0o755, 0o022, b"subdir\0"));
    let reply = harness.reply().await;

    let expected_header = fuse_out_header {
        len: (FUSE_OUT_HEADER_SIZE + FUSE_ENTRY_OUT_SIZE) as u32,
        error: 0,
        unique: 2,
    };
    let expected_entry: fuse_entry_out = mkdir_entry().into();
    let expected: Vec<u8> = [expected_header.as_bytes(), expected_entry.as_bytes()].concat();
    assert_eq!(reply, expected);

    harness.send(mkdir, 3, ROOT, &mkdir_body(0o755, 0o022, b"exists\0"));
    assert_eq!(
        out_header(&harness.reply().await),
        (FUSE_OUT_HEADER_SIZE, -libc::EEXIST, 3)
    );

    // Truncated fuse_mkdir_in and missing NUL terminator both reply EINVAL.
    harness.send(mkdir, 4, ROOT, &[0; 4]);
    assert_eq!(
        out_header(&harness.reply().await),
        (FUSE_OUT_HEADER_SIZE, -libc::EINVAL, 4)
    );
    harness.send(mkdir, 5, ROOT, &mkdir_body(0o755, 0o022, b"no_null"));
    assert_eq!(
        out_header(&harness.reply().await),
        (FUSE_OUT_HEADER_SIZE, -libc::EINVAL, 5)
    );

    let calls = harness
        .fs
        .mkdir_calls
        .lock()
        .expect("no test panics while holding the mkdir_calls lock")
        .clone();
    assert_eq!(
        calls,
        vec![
            (ROOT, OsString::from("subdir"), 0o755, 0o022),
            (ROOT, OsString::from("exists"), 0o755, 0o022),
        ]
    );

    harness.finish().await;
}

#[tokio::test]
async fn mknod_and_create_get_the_umask() {
    let mut harness = Harness::start();
    harness.init(0).await;

    // mode, rdev, umask, padding
    let mknod = [1u32, 2, 3, 0].map(u32::to_ne_bytes).concat();
    // flags, mode, umask, padding
    let create = [4u32, 5, 6, 0].map(u32::to_ne_bytes).concat();
    for (opcode, unique, body) in [
        (fuse_opcode::FUSE_MKNOD, 2, mknod),
        (fuse_opcode::FUSE_CREATE, 3, create),
    ] {
        harness.send(opcode as u32, unique, ROOT, &[&body[..], b"a\0"].concat());
        assert_eq!(
            out_header(&harness.reply().await),
            (FUSE_OUT_HEADER_SIZE, -libc::EEXIST, unique)
        );
    }

    let fs = harness.finish().await;
    assert_eq!(
        *fs.creations
            .lock()
            .expect("no test panics while holding the creations lock"),
        [("mknod", 1, 2, 3), ("create", 5, 4, 6)]
    );
}

/// The size of a reply record for an entry with a one-byte name.
const DIRENTPLUS_RECORD: usize =
    FUSE_DIRENTPLUS_SIZE + 1 + get_padding_size(FUSE_DIRENTPLUS_SIZE + 1);

/// A `fuse_read_in` for offset 0 with room for `records` records.
fn readdirplus_body(fh: u64, records: usize) -> Vec<u8> {
    let size = u32::try_from(records * DIRENTPLUS_RECORD).expect("test replies are small");

    let mut body = Vec::with_capacity(40);
    body.extend_from_slice(&fh.to_ne_bytes());
    body.extend_from_slice(&0u64.to_ne_bytes());
    body.extend_from_slice(&size.to_ne_bytes());
    // read_flags, lock_owner, flags, padding
    body.extend_from_slice(&[0; 20]);
    body
}

#[tokio::test]
async fn full_readdirplus_reply_leaves_out_the_next_entry() {
    let mut harness = Harness::start();
    harness.init(0).await;

    harness.send(
        fuse_opcode::FUSE_READDIRPLUS as u32,
        2,
        ROOT,
        &readdirplus_body(1, 2),
    );
    let reply = harness.reply().await;

    assert_eq!(reply.len(), FUSE_OUT_HEADER_SIZE + 2 * DIRENTPLUS_RECORD);
    assert_eq!(out_header(&reply), (reply.len(), 0, 2));
    // the nodeid comes first in a record: the kernel counts a lookup of this inode
    let nodeids =
        [0, DIRENTPLUS_RECORD].map(|record| u64_at(&reply, FUSE_OUT_HEADER_SIZE + record));
    assert_eq!(nodeids, [10, 11]);

    // `c` was yielded although the buffer was already full
    let fs = harness.finish().await;
    assert_eq!(
        fs.events(),
        ["a", "b", "c", "listing dropped", "unsent", "destroy"]
    );
    assert_eq!(fs.unsent(), [12]);
}

#[tokio::test]
async fn readdirplus_error_discards_the_entries_before_it() {
    let mut harness = Harness::start();
    harness.init(0).await;

    harness.send(
        fuse_opcode::FUSE_READDIRPLUS as u32,
        2,
        ROOT,
        &readdirplus_body(FAILING_DIR_FH, 4),
    );
    let reply = harness.reply().await;

    assert_eq!(reply.len(), FUSE_OUT_HEADER_SIZE);
    assert_eq!(out_header(&reply), (FUSE_OUT_HEADER_SIZE, -libc::EIO, 2));

    let fs = harness.finish().await;
    assert_eq!(
        fs.events(),
        ["a", "b", "error", "listing dropped", "unsent", "destroy"]
    );
    assert_eq!(fs.unsent(), [10, 11]);
}

#[tokio::test]
async fn cancelled_readdirplus_reports_its_entries_as_unsent_before_destroy() {
    let mut harness = Harness::start_with_grace(Duration::ZERO);
    harness.init(0).await;

    harness.send(
        fuse_opcode::FUSE_READDIRPLUS as u32,
        2,
        ROOT,
        &readdirplus_body(WAITING_DIR_FH, 5),
    );
    timeout(WAIT, harness.fs.listing_waits.notified())
        .await
        .expect("the listing waits within the timeout");

    let Harness {
        mut kernel,
        session,
        fs,
    } = harness;
    drop(kernel.requests);
    timeout(WAIT, session)
        .await
        .expect("session ends within the timeout")
        .expect("session task does not panic")
        .expect("session ends without an error");

    let reply = kernel
        .replies
        .try_recv()
        .expect("a cancelled request gets a reply");
    assert_eq!(out_header(&reply), (FUSE_OUT_HEADER_SIZE, -libc::EINTR, 2));
    assert_eq!(
        fs.events(),
        ["a", "b", "c", "d", "listing dropped", "unsent", "destroy"]
    );
    assert_eq!(fs.unsent(), [10, 11, 12, 13]);
}

#[tokio::test]
async fn batch_forget_delivers_all_inodes_in_order() {
    let mut harness = Harness::start();
    harness.init(0).await;

    let expected = vec![
        (HELLO, 1u64),
        (0x8000_0000_0000_0042, 0xfedc_ba98_7654_3210),
        (SUBDIR, 3),
    ];
    let body = batch_forget_body(expected.len() as u32, &expected, &[]);
    harness.send(fuse_opcode::FUSE_BATCH_FORGET as u32, 2, 0, &body);

    timeout(WAIT, harness.fs.batch_forget_done.notified())
        .await
        .expect("batch_forget completes within the timeout");

    // BATCH_FORGET emits no reply; a follow-up LOOKUP reply must arrive next.
    harness.send(fuse_opcode::FUSE_LOOKUP as u32, 3, ROOT, b"hello\0");
    let reply = harness.reply().await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 3));

    let batches = harness
        .fs
        .batch_forgets
        .lock()
        .expect("no test panics while holding the batch_forgets lock")
        .clone();
    assert_eq!(batches, vec![expected]);

    harness.finish().await;
}

#[tokio::test]
async fn batch_forget_empty_batch() {
    let mut harness = Harness::start();
    harness.init(0).await;

    harness.send(
        fuse_opcode::FUSE_BATCH_FORGET as u32,
        2,
        0,
        &batch_forget_body(0, &[], &[]),
    );
    timeout(WAIT, harness.fs.batch_forget_done.notified())
        .await
        .expect("empty batch_forget completes within the timeout");

    let batches = harness
        .fs
        .batch_forgets
        .lock()
        .expect("no test panics while holding the batch_forgets lock")
        .clone();
    assert_eq!(batches, vec![Vec::new()]);

    harness.finish().await;
}

#[tokio::test]
async fn batch_forget_ignores_malformed_frames_and_continues() {
    let batch_forget = fuse_opcode::FUSE_BATCH_FORGET as u32;
    let mut harness = Harness::start();
    harness.init(0).await;

    let two = [(HELLO, 1), (SUBDIR, 2)];
    let cases = [
        vec![0u8; 4],                          // truncated fuse_batch_forget_in
        batch_forget_body(3, &two, &[]),       // count larger than entries
        batch_forget_body(1, &two, &[]),       // count smaller than entries
        batch_forget_body(u32::MAX, &[], &[]), // huge count must not allocate
    ];

    for (idx, body) in cases.into_iter().enumerate() {
        harness.send(batch_forget, 2 + idx as u64, 0, &body);
    }

    harness.send(fuse_opcode::FUSE_LOOKUP as u32, 20, ROOT, b"hello\0");
    let reply = harness.reply().await;
    assert_eq!(out_header(&reply), (reply.len(), 0, 20));

    let batches = harness
        .fs
        .batch_forgets
        .lock()
        .expect("no test panics while holding the batch_forgets lock")
        .clone();
    assert!(
        batches.is_empty(),
        "malformed batches reached fs: {batches:?}"
    );

    harness.finish().await;
}

#[tokio::test]
async fn failed_notify_reply_callback_sends_no_reply() {
    let mut harness = Harness::start();
    harness.init(0).await;

    let body = [0; size_of::<fuse_notify_retrieve_in>()];
    harness.send(fuse_opcode::FUSE_NOTIFY_REPLY as u32, 2, HELLO, &body);

    drop(harness.kernel.requests);
    timeout(WAIT, harness.session)
        .await
        .expect("session ends within the timeout")
        .expect("session task does not panic")
        .expect("session ends without an error");
    assert_eq!(harness.fs.events(), ["notify_reply", "destroy"]);
    let extra = harness.kernel.replies.try_recv();
    assert!(extra.is_err(), "NOTIFY_REPLY has no reply, got: {extra:?}");
}

#[test]
fn parse_batch_forget_entries_decodes_and_validates() {
    assert_eq!(parse_batch_forget_entries(0, &[]), Some(Vec::new()));

    let mut payload = Vec::new();
    for &(nodeid, nlookup) in &[(2u64, 1u64), (u64::MAX, 0x0123_4567_89ab_cdef)] {
        payload.extend_from_slice(&nodeid.to_ne_bytes());
        payload.extend_from_slice(&nlookup.to_ne_bytes());
    }
    assert_eq!(
        parse_batch_forget_entries(2, &payload),
        Some(vec![(2, 1), (u64::MAX, 0x0123_4567_89ab_cdef)])
    );

    // Trailing bytes shorter than one entry remain accepted, matching prior behavior.
    let mut with_trailing = payload.clone();
    with_trailing.extend_from_slice(&[0xaa; 5]);
    assert_eq!(
        parse_batch_forget_entries(2, &with_trailing),
        Some(vec![(2, 1), (u64::MAX, 0x0123_4567_89ab_cdef)])
    );

    assert_eq!(parse_batch_forget_entries(1, &payload), None);
    assert_eq!(parse_batch_forget_entries(3, &payload), None);
    assert_eq!(parse_batch_forget_entries(u32::MAX, &[]), None);
}
