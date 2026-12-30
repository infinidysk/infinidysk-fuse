//! Opt-in Linux checks that shutdown ends while `invalid_inode` waits for a READ.
//!
//! The kernel wait cannot be interrupted, so a regression leaves a process that not even SIGKILL
//! ends. Each case therefore mounts in a child process, and the parent aborts the connections of
//! its mounts when the child runs out of time.
#![cfg(all(
    target_os = "linux",
    feature = "unprivileged",
    any(
        all(feature = "tokio-runtime", not(feature = "async-io-runtime")),
        all(feature = "async-io-runtime", not(feature = "tokio-runtime")),
    )
))]
use std::assert_matches;
use std::ffi::OsStr;
use std::future::Future;
use std::io;
use std::num::NonZeroU32;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use infinidysk_fuse::notify::Notify;
use infinidysk_fuse::{FileType, Inode, MountOptions, Result, Timestamp, raw::prelude::*};

mod common;
use common::{escape_mountinfo_path, is_mounted};

const CHILD_DIR_ENV: &str = "INFINIDYSK_SHUTDOWN_HANG_DIR";
const SECOND_MOUNT: &str = "second-mount";
/// Limit for one step inside the child.
const STEP: Duration = Duration::from_secs(10);
/// Limit for the whole child, after which the parent aborts its connections.
const CHILD_LIMIT: Duration = Duration::from_secs(25);
/// Long enough that the late requests below arrive while the first READ is still unanswered.
const GRACE: Duration = Duration::from_secs(2);

const ROOT: Inode = 1;
const FILE: Inode = 2;
/// The kernel never looked this one up, so notifications for it change nothing.
const UNKNOWN: Inode = 3;
const FILE_SIZE: u64 = 1 << 20;
/// Beyond the readahead of the first read, so the late read locks a page of its own.
const LATE_OFFSET: u64 = FILE_SIZE / 2;

#[derive(Default)]
struct State {
    notifier: Mutex<Option<Notify>>,
    reads: AtomicUsize,
    writes: AtomicUsize,
    flushes: AtomicUsize,
    hang_flushes: AtomicBool,
    destroyed: AtomicBool,
}

/// Serves one file whose reads and writes never finish.
struct HangingReads(Arc<State>);

fn attr(ino: Inode) -> FileAttr {
    let (kind, perm, size) = if ino == ROOT {
        (FileType::Directory, 0o755, 0)
    } else {
        (FileType::RegularFile, 0o644, FILE_SIZE)
    };
    FileAttr {
        ino,
        size,
        blocks: size / 512,
        atime: Timestamp::new(0, 0),
        mtime: Timestamp::new(0, 0),
        ctime: Timestamp::new(0, 0),
        kind,
        perm,
        nlink: 1,
        uid: nix::unistd::geteuid().as_raw(),
        gid: nix::unistd::getegid().as_raw(),
        rdev: 0,
        blksize: 4096,
    }
}

impl Filesystem for HangingReads {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        // Larger than the first buffer of the loop that rejects late requests, which must grow.
        Ok(ReplyInit::new(NonZeroU32::new(4 << 20).unwrap()))
    }

    async fn ready(&self, notify: Notify) {
        *self.0.notifier.lock().unwrap() = Some(notify);
    }

    async fn destroy(&self, _: Request) {
        self.0.destroyed.store(true, Ordering::SeqCst);
    }

    #[cfg(feature = "file-lock")]
    async fn getlk(
        &self,
        _: Request,
        _: Inode,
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
        _: Inode,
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

    async fn lookup(&self, _: Request, parent: Inode, name: &OsStr) -> Result<ReplyEntry> {
        assert!(name != "panic", "handler panic for the regression test");
        if parent != ROOT || name != "file" {
            return Err(libc::ENOENT.into());
        }
        Ok(ReplyEntry::new(
            Duration::from_secs(60),
            Duration::from_secs(60),
            attr(FILE),
        ))
    }

    async fn getattr(&self, _: Request, ino: Inode, _: Option<u64>, _: u32) -> Result<ReplyAttr> {
        Ok(ReplyAttr::new(Duration::from_secs(60), attr(ino)))
    }

    async fn open(&self, _: Request, _: Inode, _: u32) -> Result<ReplyOpen> {
        Ok(ReplyOpen::new(0, 0))
    }

    async fn read(&self, _: Request, _: Inode, _: u64, _: u64, _: u32) -> Result<ReplyData> {
        self.0.reads.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }

    async fn write(
        &self,
        _: Request,
        _: Inode,
        _: u64,
        _: u64,
        _: &[u8],
        _: u32,
        _: u32,
    ) -> Result<ReplyWrite> {
        self.0.writes.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }

    async fn flush(&self, _: Request, _: Inode, _: u64, _: u64) -> Result<()> {
        self.0.flushes.fetch_add(1, Ordering::SeqCst);
        while self.0.hang_flushes.load(Ordering::SeqCst) {
            Runtime::sleep(Duration::from_millis(1)).await;
        }
        Err(libc::ENOSYS.into())
    }
}

#[cfg(feature = "tokio-runtime")]
struct Runtime(tokio::runtime::Runtime);

#[cfg(feature = "tokio-runtime")]
impl Runtime {
    fn multi_thread() -> Self {
        Self(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap(),
        )
    }

    fn current_thread() -> Self {
        Self(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
        )
    }

    fn block_on<F: Future>(&self, fut: F) -> F::Output {
        self.0.block_on(fut)
    }

    fn spawn<F: Future<Output: Send> + Send + 'static>(&self, fut: F) {
        self.0.spawn(fut);
    }

    async fn sleep(limit: Duration) {
        tokio::time::sleep(limit).await;
    }
}

#[cfg(feature = "async-io-runtime")]
struct Runtime;

#[cfg(feature = "async-io-runtime")]
impl Runtime {
    fn block_on<F: Future>(&self, fut: F) -> F::Output {
        async_global_executor::block_on(fut)
    }

    fn spawn<F: Future<Output: Send> + Send + 'static>(&self, fut: F) {
        async_global_executor::spawn(fut).detach();
    }

    async fn sleep(limit: Duration) {
        async_io::Timer::after(limit).await;
    }
}

impl Runtime {
    /// Polls `condition` while the runtime runs.
    fn wait_until(&self, what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + STEP;
        self.block_on(async {
            while !condition() {
                assert!(Instant::now() < deadline, "timed out: {what}");
                Self::sleep(Duration::from_millis(10)).await;
            }
        });
    }

    /// Runs a call that may block in the kernel on its own thread while the runtime runs.
    fn wait_for<T: Send + 'static>(
        &self,
        what: &str,
        call: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let thread = reader_thread(call);
        self.wait_until(what, || thread.is_finished());
        thread.join().unwrap()
    }
}

const READER: &str = "test-reader";

fn reader_thread<T: Send + 'static>(
    call: impl FnOnce() -> T + Send + 'static,
) -> std::thread::JoinHandle<T> {
    std::thread::Builder::new()
        .name(READER.into())
        .spawn(call)
        .unwrap()
}

/// Whether a thread other than a reader is in an uninterruptible kernel wait. Only the
/// notification write can be.
fn notification_is_blocked() -> bool {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("stat")).ok())
        .any(|stat| {
            let (name, rest) = stat.rsplit_once(") ").unwrap();
            !name.ends_with(READER) && rest.starts_with('D')
        })
}

/// The threads of this process that the library started.
fn library_threads() -> Vec<String> {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
        .filter(|name| name.starts_with("fuse-"))
        .collect()
}

/// The descriptors of this process that refer to the FUSE device.
fn device_fds() -> Vec<RawFd> {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|fd| {
            let fd = fd.ok()?;
            let is_device = std::fs::read_link(fd.path()).ok()? == Path::new("/dev/fuse");
            is_device.then(|| fd.file_name().to_str()?.parse().ok())?
        })
        .collect()
}

/// Whether the library is done with the mount. It holds the device open from the moment the
/// handle is dropped until the unmount has a result.
fn teardown_ended() -> bool {
    device_fds().is_empty() && library_threads().is_empty()
}

/// Waits for the end of the teardown after the runtime was dropped.
#[cfg(feature = "tokio-runtime")]
fn wait_for_teardown() {
    let deadline = Instant::now() + STEP;
    while !teardown_ended() {
        assert!(
            Instant::now() < deadline,
            "left: {:?} {:?}",
            library_threads(),
            device_fds()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn mount(runtime: &Runtime, path: &Path) -> (infinidysk_fuse::raw::MountHandle, Arc<State>) {
    let state = Arc::new(State::default());
    let mut options = MountOptions::default();
    options
        .fs_name("infinidysk-fuse-shutdown-hang")
        .write_back(true)
        .callback_grace(GRACE);
    let handle = runtime
        .block_on(Session::new(options).mount_with_unprivileged(HangingReads(state.clone()), path))
        .expect("explicitly requested kernel test requires working FUSE");
    runtime.wait_until("filesystem ready", || {
        state.notifier.lock().unwrap().is_some()
    });
    (handle, state)
}

struct Mounted {
    runtime: Runtime,
    handle: infinidysk_fuse::raw::MountHandle,
    state: Arc<State>,
    notify: Notify,
    first_read: std::thread::JoinHandle<io::Result<usize>>,
    /// Opened before shutdown starts.
    late_file: std::fs::File,
    notified: Arc<AtomicBool>,
}

/// Mounts, then leaves one READ unanswered and one `invalid_inode` waiting for its page.
fn mount_with_blocked_notification(runtime: Runtime, path: &Path) -> Mounted {
    let (handle, state) = mount(&runtime, path);
    let notify = state.notifier.lock().unwrap().clone().unwrap();

    let file = path.join("file");
    let late_file = {
        let file = file.clone();
        runtime.wait_for("open before shutdown", move || std::fs::File::open(file))
    }
    .unwrap();
    let first_read = reader_thread(move || std::fs::File::open(file)?.read_at(&mut [0; 4096], 0));
    runtime.wait_until("first READ reaches the filesystem", || {
        state.reads.load(Ordering::SeqCst) > 0
    });

    let notified = Arc::new(AtomicBool::new(false));
    let done = notified.clone();
    let invalidation = notify.clone().invalid_inode(FILE, 0, 0);
    runtime.spawn(async move {
        let _ = invalidation.await;
        done.store(true, Ordering::SeqCst);
    });
    runtime.wait_until("invalid_inode waits for the page", notification_is_blocked);

    Mounted {
        runtime,
        handle,
        state,
        notify,
        first_read,
        late_file,
        notified,
    }
}

/// The runtime stops while the session still serves, so no teardown code of the session runs.
#[cfg(feature = "tokio-runtime")]
fn drop_runtime(runtime: Runtime, path: &Path) {
    let Mounted {
        runtime,
        handle,
        first_read,
        // Closing it sends FUSE_FLUSH, which this thread must not wait for while it is the one
        // that drives the runtime.
        late_file: _late_file,
        ..
    } = mount_with_blocked_notification(runtime, path);

    // Waits for the blocking pool, which runs the notification write.
    drop(runtime);
    first_read
        .join()
        .unwrap()
        .expect_err("nothing served the read");
    drop(handle);
    wait_for_teardown();
}

/// The runtime stops while a WRITE of this process has no reply, and no notification is in flight.
/// The unmount helper inherits the file, and `exec` flushes it, which waits for that write.
#[cfg(feature = "tokio-runtime")]
fn drop_runtime_with_write(runtime: Runtime, path: &Path) {
    let (handle, state) = mount(&runtime, path);
    let file = path.join("file");
    let writer = reader_thread(move || {
        let file = std::fs::File::options().write(true).open(file)?;
        file.write_all_at(&[1; 4096], 0)?;
        file.sync_data()
    });
    runtime.wait_until("WRITE reaches the filesystem", || {
        state.writes.load(Ordering::SeqCst) > 0
    });

    drop(runtime);
    drop(handle);
    wait_for_teardown();
    writer
        .join()
        .unwrap()
        .expect_err("nothing served the write");
}

/// The runtime stops while an explicit unmount runs. The helper of that unmount flushes two files,
/// and sends the second FUSE_FLUSH when nobody serves requests any more.
#[cfg(feature = "tokio-runtime")]
fn drop_runtime_during_unmount(path: &Path) {
    // Without its own close of the device, the helper would still have a copy when it flushes these
    // files: `exec` closes descriptors in ascending order up to Linux v7.3.
    let low_numbers = [(); 2].map(|()| std::fs::File::open("/dev/null").unwrap());
    let runtime = Runtime::multi_thread();
    let (mut handle, state) = mount(&runtime, path);
    drop(low_numbers);
    let file = path.join("file");
    let files = runtime.wait_for("open", move || {
        [(); 2].map(|()| std::fs::File::open(&file).unwrap())
    });
    let device = device_fds().into_iter().min().unwrap();
    assert!(files.iter().all(|file| file.as_raw_fd() < device));

    state.hang_flushes.store(true, Ordering::SeqCst);
    runtime.block_on(async {
        tokio::select! {
            result = handle.unmount() => panic!("the first flush has no reply: {result:?}"),
            () = async {
                while state.flushes.load(Ordering::SeqCst) == 0 {
                    Runtime::sleep(Duration::from_millis(1)).await;
                }
            } => {}
        }
    });

    drop(runtime);
    wait_for_teardown();
    drop(files);
    drop(handle);
}

/// The handle is dropped, and requests keep arriving after the session stopped serving.
fn drop_handle(runtime: Runtime, path: &Path) {
    let Mounted {
        runtime,
        handle,
        state,
        notify,
        first_read,
        late_file,
        notified,
    } = mount_with_blocked_notification(runtime, path);

    // The notification dropped the cached attributes. With fresh ones, the late read below sends
    // FUSE_READ instead of failing at FUSE_GETATTR.
    let file = late_file.try_clone().unwrap();
    runtime
        .wait_for("fstat before shutdown", move || file.metadata())
        .unwrap();

    // These lock the page again as soon as a read fails.
    let stop = Arc::new(AtomicBool::new(false));
    let retrying = (0..4).map(|_| {
        let (stop, file) = (stop.clone(), late_file.try_clone().unwrap());
        reader_thread(move || {
            while !stop.load(Ordering::SeqCst) {
                let _ = file.read_at(&mut [0; 4096], 0);
            }
        })
    });
    let retrying = retrying.collect::<Vec<_>>();

    drop(handle);
    // The session refuses notifications from the moment it stops serving requests.
    let refused = || {
        let result = runtime.block_on(notify.clone().invalid_inode(UNKNOWN, -1, 0));
        matches!(result, Err(err) if err.raw_os_error() == Some(libc::ENODEV))
    };
    let deadline = Instant::now() + STEP;
    while !refused() {
        assert!(Instant::now() < deadline, "the session keeps serving");
        std::thread::sleep(Duration::from_millis(1));
    }

    let late = runtime.wait_for("late READ", move || {
        late_file.read_at(&mut [0; 4096], LATE_OFFSET)
    });
    let missing = path.join("missing");
    let late_lookup = runtime.wait_for("late LOOKUP", move || std::fs::metadata(missing));
    let answered_before_destroy = !state.destroyed.load(Ordering::SeqCst);
    let late = late.expect_err("the session no longer serves reads");
    // Linux v7.0 `fuse_read_folio` drops the error of the reply, and the page cache reports EIO.
    assert_matches!(
        late.raw_os_error(),
        Some(libc::ENOTCONN | libc::EIO),
        "{late}"
    );
    let late_lookup = late_lookup.expect_err("the session no longer serves lookups");
    assert_eq!(late_lookup.raw_os_error(), Some(libc::ENOTCONN));
    assert!(
        answered_before_destroy,
        "late requests must not wait for the callback grace period"
    );

    runtime.wait_until("first read ends", || first_read.is_finished());
    first_read
        .join()
        .unwrap()
        .expect_err("the read was cancelled");
    runtime.wait_until("the notification returns", || {
        notified.load(Ordering::SeqCst)
    });
    stop.store(true, Ordering::SeqCst);
    runtime.wait_until("retrying readers end", || {
        retrying.iter().all(|reader| reader.is_finished())
    });
    runtime.wait_until("destroy runs", || state.destroyed.load(Ordering::SeqCst));
    runtime.wait_until("teardown ends", teardown_ended);
}

/// The unmount helper inherits files that this process has open on the mount. The kernel flushes
/// them when the helper calls `exec`, after the session stopped serving.
fn drop_handle_with_open_file(runtime: Runtime, path: &Path) {
    let (handle, state) = mount(&runtime, path);
    let file = path.join("file");
    let file = runtime
        .wait_for("open", move || std::fs::File::open(file))
        .unwrap();

    drop(handle);
    runtime.wait_until("destroy runs", || state.destroyed.load(Ordering::SeqCst));
    runtime.wait_until("teardown ends", teardown_ended);
    drop(file);
}

/// The helper that unmounts one mount flushes a file of another mount, whose session just ended.
fn unmount_beside_an_ended_session(runtime: Runtime, path: &Path) {
    let unmounted_path = path.with_file_name(SECOND_MOUNT);
    let low_number = std::fs::File::open("/dev/null").unwrap();
    let (mut unmounted, state) = mount(&runtime, &unmounted_path);
    let own_device = device_fds();
    let (ended, _) = mount(&runtime, path);
    drop(low_number);
    let files = [unmounted_path.join("file"), path.join("file")];
    let files = runtime.wait_for("open", move || {
        files.map(|file| std::fs::File::open(file).unwrap())
    });

    // The helper must wait for the first flush before it reaches the file of the ended session.
    // `exec` closes descriptors in ascending order up to Linux v7.3, and in descending order since
    // v7.4. So the file of `unmounted` has the lowest and the highest number.
    let duplicate = |file: &std::fs::File, lowest: RawFd| {
        let fd = nix::fcntl::fcntl(file, nix::fcntl::FcntlArg::F_DUPFD_CLOEXEC(lowest)).unwrap();
        // SAFETY: `fcntl` just created this descriptor, and nothing else owns it.
        unsafe { OwnedFd::from_raw_fd(fd) }
    };
    let duplicates = [duplicate(&files[1], 256), duplicate(&files[0], 512)];
    let between = files[0].as_raw_fd() + 1..256;
    assert!(between.contains(&files[1].as_raw_fd()));
    assert!(device_fds().iter().all(|fd| between.contains(fd)));

    state.hang_flushes.store(true, Ordering::SeqCst);
    let (done, result) = mpsc::channel();
    runtime.spawn(async move { done.send(unmounted.unmount_lazy().await) });
    runtime.wait_until("the helper flushes", || {
        state.flushes.load(Ordering::SeqCst) > 0
    });
    let panic = path.join("panic");
    runtime
        .wait_for("handler panic", move || std::fs::metadata(panic))
        .expect_err("the handler panicked");
    runtime.wait_until("the device of the ended session closes", || {
        device_fds() == own_device
    });
    state.hang_flushes.store(false, Ordering::SeqCst);

    // No limit here: `run_in_child` must abort the connections before this process can end.
    result
        .recv()
        .unwrap()
        .expect("open files do not refuse a lazy unmount");
    drop((files, duplicates, ended));
    runtime.wait_until("teardown ends", teardown_ended);
}

/// A player keeps a file open and waits for a read, so a normal unmount is refused.
fn unmount_lazily_under_a_reader(runtime: Runtime, path: &Path) {
    let (mut handle, state) = mount(&runtime, path);
    let file = path.join("file");
    let file = runtime
        .wait_for("open", move || std::fs::File::open(file))
        .unwrap();
    let reading = file.try_clone().unwrap();
    let first_read = reader_thread(move || reading.read_at(&mut [0; 4096], 0));
    runtime.wait_until("READ arrives", || state.reads.load(Ordering::SeqCst) > 0);

    let busy = runtime.block_on(handle.unmount()).unwrap_err();
    assert_eq!(busy.raw_os_error(), Some(libc::EBUSY), "{busy}");
    assert!(is_mounted(path));

    runtime
        .block_on(handle.unmount_lazy())
        .expect("open files do not refuse a lazy unmount");
    assert!(!is_mounted(path));
    assert!(state.destroyed.load(Ordering::SeqCst));
    runtime.wait_until("the device closes", teardown_ended);

    runtime.wait_until("first read ends", || first_read.is_finished());
    first_read
        .join()
        .unwrap()
        .expect_err("the read was cancelled");
    runtime
        .wait_for("late READ", move || {
            file.read_at(&mut [0; 4096], LATE_OFFSET)
        })
        .expect_err("nobody serves the open file any more");

    // The path is free for the next session.
    let (mut next, _) = mount(&runtime, path);
    runtime.block_on(next.unmount()).unwrap();
    assert!(!is_mounted(path));
}

/// The fusectl directory of the mount at `path`, whose number is taken from its own mount table
/// row. The number stays ours only while that row exists.
fn fusectl_dir(path: &Path) -> Option<PathBuf> {
    let mountinfo = std::fs::read("/proc/self/mountinfo").ok()?;
    let expected = escape_mountinfo_path(path.as_os_str().as_bytes());
    mountinfo.split(|&b| b == b'\n').find_map(|line| {
        let fields = line.split(|&b| b == b' ').collect::<Vec<_>>();
        if fields.get(4)? != &expected.as_slice() {
            return None;
        }
        let minor = std::str::from_utf8(fields[2]).ok()?.strip_prefix("0:")?;
        Some(Path::new("/sys/fs/fuse/connections").join(minor))
    })
}

/// Runs `case` in a child process that mounts at its own directory. An empty directory for a
/// [`SECOND_MOUNT`] is next to it.
fn run_in_child(test: &str, case: impl FnOnce(&Path)) {
    if let Some(path) = std::env::var_os(CHILD_DIR_ENV) {
        case(Path::new(&path));
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let parent = std::fs::canonicalize(directory.path()).unwrap();
    let paths = ["mount", SECOND_MOUNT].map(|name| parent.join(name));
    for path in &paths {
        std::fs::create_dir(path).unwrap();
    }
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--ignored", "--nocapture"])
        .env(CHILD_DIR_ENV, &paths[0])
        .spawn()
        .unwrap();
    let wait = |child: &mut std::process::Child, limit: Duration| {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    let mut status = wait(&mut child, CHILD_LIMIT);
    let hung = status.is_none();
    if hung {
        let _ = child.kill();
        // SIGKILL alone does not end the wait of a notification or of an unmount helper.
        for connection in paths.iter().filter_map(|path| fusectl_dir(path)) {
            let _ = std::fs::write(connection.join("abort"), "1");
        }
        status = wait(&mut child, STEP);
    }
    for path in paths.iter().filter(|path| is_mounted(path)) {
        // A reader that closed late makes the automatic unmount fail with EBUSY.
        let _ = std::process::Command::new("fusermount3")
            .args([OsStr::new("-uz"), OsStr::new("--"), path.as_os_str()])
            .status();
    }
    if paths.iter().any(|path| is_mounted(path)) {
        let _ = directory.keep();
    }

    assert!(!hung, "{test}: shutdown hung; after the abort: {status:?}");
    assert!(status.unwrap().success(), "{test}: {status:?}");
}

#[cfg(feature = "tokio-runtime")]
#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn dropping_the_runtime_ends_a_blocked_notification() {
    run_in_child("dropping_the_runtime_ends_a_blocked_notification", |path| {
        drop_runtime(Runtime::multi_thread(), path);
    });
}

#[cfg(feature = "tokio-runtime")]
#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn dropping_a_current_thread_runtime_ends_a_blocked_notification() {
    run_in_child(
        "dropping_a_current_thread_runtime_ends_a_blocked_notification",
        |path| drop_runtime(Runtime::current_thread(), path),
    );
}

#[cfg(feature = "tokio-runtime")]
#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn dropping_the_runtime_answers_a_write_in_flight() {
    run_in_child("dropping_the_runtime_answers_a_write_in_flight", |path| {
        drop_runtime_with_write(Runtime::multi_thread(), path);
    });
}

#[cfg(feature = "tokio-runtime")]
#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn dropping_the_runtime_during_an_unmount_answers_late_requests() {
    run_in_child(
        "dropping_the_runtime_during_an_unmount_answers_late_requests",
        drop_runtime_during_unmount,
    );
}

#[cfg(feature = "tokio-runtime")]
#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn dropping_the_handle_answers_late_requests() {
    run_in_child("dropping_the_handle_answers_late_requests", |path| {
        drop_handle(Runtime::multi_thread(), path);
    });
}

#[cfg(feature = "tokio-runtime")]
#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn dropping_the_handle_on_a_current_thread_runtime_answers_late_requests() {
    run_in_child(
        "dropping_the_handle_on_a_current_thread_runtime_answers_late_requests",
        |path| drop_handle(Runtime::current_thread(), path),
    );
}

#[cfg(feature = "async-io-runtime")]
#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn dropping_the_handle_answers_late_requests() {
    run_in_child("dropping_the_handle_answers_late_requests", |path| {
        drop_handle(Runtime, path);
    });
}

#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn a_file_open_in_this_process_does_not_block_teardown() {
    run_in_child(
        "a_file_open_in_this_process_does_not_block_teardown",
        |path| {
            #[cfg(feature = "tokio-runtime")]
            let runtime = Runtime::multi_thread();
            #[cfg(feature = "async-io-runtime")]
            let runtime = Runtime;
            drop_handle_with_open_file(runtime, path);
        },
    );
}

#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn unmount_does_not_wait_for_an_ended_session_of_another_mount() {
    run_in_child(
        "unmount_does_not_wait_for_an_ended_session_of_another_mount",
        |path| {
            #[cfg(feature = "tokio-runtime")]
            let runtime = Runtime::multi_thread();
            #[cfg(feature = "async-io-runtime")]
            let runtime = Runtime;
            unmount_beside_an_ended_session(runtime, path);
        },
    );
}

#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn unmount_lazy_frees_the_path_under_a_reader() {
    run_in_child("unmount_lazy_frees_the_path_under_a_reader", |path| {
        #[cfg(feature = "tokio-runtime")]
        let runtime = Runtime::multi_thread();
        #[cfg(feature = "async-io-runtime")]
        let runtime = Runtime;
        unmount_lazily_under_a_reader(runtime, path);
    });
}
