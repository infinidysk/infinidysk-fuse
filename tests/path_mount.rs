//! Opt-in checks of the path layer on a real mount, on Linux and FreeBSD.
#![cfg(all(
    any(target_os = "linux", target_os = "freebsd"),
    feature = "unprivileged"
))]
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::num::NonZeroU32;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use infinidysk_fuse::path::prelude::*;
use infinidysk_fuse::raw::flags::FOPEN_DIRECT_IO;
use infinidysk_fuse::{MountOptions, Result};
use tokio::sync::{Notify as Signal, oneshot};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);

/// The kernel asks again for every name and attribute.
const TTL: Duration = Duration::ZERO;

type Content = Arc<Mutex<Vec<u8>>>;

/// A small filesystem in memory: the root and the directory `/d`, with files in both.
#[derive(Default)]
struct State {
    files: Mutex<HashMap<OsString, Content>>,
    /// The file handle is the index. A file without a name keeps its content here.
    handles: Mutex<Vec<Content>>,
    /// Name and path of the calls that the checks look at.
    calls: Mutex<Vec<(&'static str, Option<OsString>)>>,
    /// Ends the read of `/blocked`.
    interrupted: Signal,
    #[cfg(target_os = "linux")]
    lookup_fails: std::sync::atomic::AtomicBool,
}

impl State {
    fn record(&self, call: &'static str, path: Option<&OsStr>) {
        let call = (call, path.map(OsStr::to_owned));
        self.calls.lock().unwrap().push(call);
    }

    /// Removes the first record of `call` and returns its path.
    fn take(&self, call: &str) -> Option<Option<OsString>> {
        let mut calls = self.calls.lock().unwrap();
        let index = calls.iter().position(|(name, _)| *name == call)?;
        Some(calls.remove(index).1)
    }

    fn wait_for(&self, call: &str, path: Option<&str>) {
        let path = Some(path.map(OsString::from));
        wait_until(call, || self.take(call) == path);
    }

    /// Reads through `file`. The filesystem must get the read with this path.
    fn check_read(&self, file: &File, content: &str, path: Option<&str>) {
        let mut buffer = [0; 16];
        let size = file.read_at(&mut buffer, 0).unwrap();
        assert_eq!(&buffer[..size], content.as_bytes());
        assert_eq!(self.take("read"), Some(path.map(OsString::from)));
    }

    fn content(&self, path: &OsStr) -> Result<Content> {
        let files = self.files.lock().unwrap();
        files.get(path).cloned().ok_or(libc::ENOENT.into())
    }

    fn open(&self, content: Content) -> u64 {
        let mut handles = self.handles.lock().unwrap();
        handles.push(content);
        handles.len() as u64 - 1
    }

    fn handle(&self, fh: u64) -> Content {
        self.handles.lock().unwrap()[fh as usize].clone()
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < WAIT, "no {what} within {WAIT:?}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn join(parent: &OsStr, name: &OsStr) -> OsString {
    Path::new(parent).join(name).into_os_string()
}

fn attr(kind: FileType, size: usize) -> FileAttr {
    FileAttr {
        size: size as u64,
        blocks: 0,
        atime: SystemTime::UNIX_EPOCH,
        mtime: SystemTime::UNIX_EPOCH,
        ctime: SystemTime::UNIX_EPOCH,
        kind,
        perm: 0o755,
        nlink: 1,
        uid: nix::unistd::geteuid().as_raw(),
        gid: nix::unistd::getegid().as_raw(),
        rdev: 0,
        blksize: 4096,
    }
}

struct TestFs(Arc<State>);

impl TestFs {
    fn attr(&self, path: &OsStr) -> Result<FileAttr> {
        if path == "/" || path == "/d" {
            return Ok(attr(FileType::Directory, 0));
        }
        let content = self.0.content(path)?;
        let size = content.lock().unwrap().len();
        Ok(attr(FileType::RegularFile, size))
    }
}

impl PathFilesystem for TestFs {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        Ok(ReplyInit::new(NonZeroU32::new(65536).unwrap()))
    }

    async fn destroy(&self, _: Request) {}

    async fn lookup(&self, _: Request, parent: &OsStr, name: &OsStr) -> Result<ReplyEntry> {
        #[cfg(target_os = "linux")]
        if self
            .0
            .lookup_fails
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(libc::EIO.into());
        }
        Ok(ReplyEntry::new(TTL, TTL, self.attr(&join(parent, name))?))
    }

    async fn forget(&self, _: Request, path: &OsStr, _: u64) {
        self.0.record("forget", Some(path));
    }

    async fn batch_forget(&self, _: Request, paths: &[&OsStr]) {
        for path in paths {
            self.0.record("forget", Some(path));
        }
    }

    async fn getattr(
        &self,
        _: Request,
        path: Option<&OsStr>,
        _: Option<u64>,
        _: u32,
    ) -> Result<ReplyAttr> {
        let path = path.ok_or(libc::ENOENT)?;
        Ok(ReplyAttr::new(TTL, self.attr(path)?))
    }

    async fn create(
        &self,
        _: Request,
        parent: &OsStr,
        name: &OsStr,
        _: u32,
        _: u32,
        _: u32,
    ) -> Result<ReplyCreated> {
        let path = join(parent, name);
        let content = Content::default();
        let mut files = self.0.files.lock().unwrap();
        files.insert(path, content.clone());
        drop(files);
        Ok(ReplyCreated::new(
            TTL,
            TTL,
            attr(FileType::RegularFile, 0),
            self.0.open(content),
            FOPEN_DIRECT_IO,
        ))
    }

    /// Without direct I/O the kernel answers a read after a write from its cache.
    async fn open(&self, _: Request, path: &OsStr, _: u32) -> Result<ReplyOpen> {
        let content = self.0.content(path)?;
        Ok(ReplyOpen::new(self.0.open(content), FOPEN_DIRECT_IO))
    }

    async fn read(
        &self,
        _: Request,
        path: Option<&OsStr>,
        fh: u64,
        offset: u64,
        size: u32,
    ) -> Result<ReplyData> {
        self.0.record("read", path);
        if path == Some(OsStr::new("/blocked")) {
            self.0.interrupted.notified().await;
            return Err(libc::EINTR.into());
        }
        let content = self.0.handle(fh);
        let content = content.lock().unwrap();
        let start = content.len().min(offset as usize);
        let end = content.len().min(start + size as usize);
        Ok(bytes::Bytes::copy_from_slice(&content[start..end]).into())
    }

    async fn write(
        &self,
        _: Request,
        _: Option<&OsStr>,
        fh: u64,
        offset: u64,
        data: &[u8],
        _: u32,
        _: u32,
    ) -> Result<ReplyWrite> {
        let content = self.0.handle(fh);
        let mut content = content.lock().unwrap();
        assert_eq!(content.len() as u64, offset, "the checks only append");
        content.extend_from_slice(data);
        Ok(ReplyWrite::new(data.len() as u32))
    }

    async fn rename(
        &self,
        _: Request,
        from_parent: &OsStr,
        from: &OsStr,
        parent: &OsStr,
        name: &OsStr,
    ) -> Result<()> {
        let mut files = self.0.files.lock().unwrap();
        let content = files.remove(&join(from_parent, from)).ok_or(libc::ENOENT)?;
        files.insert(join(parent, name), content);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    async fn link(
        &self,
        _: Request,
        path: &OsStr,
        parent: &OsStr,
        name: &OsStr,
    ) -> Result<ReplyEntry> {
        let content = self.0.content(path)?;
        let new_path = join(parent, name);
        self.0.files.lock().unwrap().insert(new_path, content);
        Ok(ReplyEntry::new(TTL, TTL, self.attr(path)?))
    }

    async fn unlink(&self, _: Request, parent: &OsStr, name: &OsStr) -> Result<()> {
        let mut files = self.0.files.lock().unwrap();
        files.remove(&join(parent, name)).ok_or(libc::ENOENT)?;
        Ok(())
    }

    /// The checks remove only `/d`. It stays in [`TestFs::attr`], and nothing looks it up again.
    async fn rmdir(&self, _: Request, _: &OsStr, _: &OsStr) -> Result<()> {
        Ok(())
    }

    async fn statfs(&self, _: Request, path: &OsStr) -> Result<ReplyStatFs> {
        self.0.record("statfs", Some(path));
        Ok(ReplyStatFs::new())
    }

    /// The kernel sends no `releasedir` if this returns `ENOSYS`, as the default does.
    async fn opendir(&self, _: Request, _: &OsStr, _: u32) -> Result<ReplyOpen> {
        Ok(ReplyOpen::new(0, 0))
    }

    async fn releasedir(&self, _: Request, path: Option<&OsStr>, _: u64, _: u32) -> Result<()> {
        self.0.record("releasedir", path);
        Ok(())
    }

    async fn interrupt(&self, _: Request, _: u64) -> Result<()> {
        self.0.interrupted.notify_one();
        self.0.record("interrupt", None);
        Ok(())
    }

    #[cfg(feature = "file-lock")]
    async fn getlk(
        &self,
        _: Request,
        _: Option<&OsStr>,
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
        _: Option<&OsStr>,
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

/// Runs file calls on their own thread, so that a call that does not return fails the test.
async fn on_thread(run: impl FnOnce() + Send + 'static) {
    let (done, finished) = oneshot::channel();
    thread::spawn(move || {
        run();
        let _ = done.send(());
    });
    timeout(3 * WAIT, finished)
        .await
        .expect("a file call does not return")
        .expect("the checks failed");
}

/// Mounts the filesystem, runs `checks`, and unmounts.
async fn with_mount(checks: fn(&Path, &State)) {
    // A child process of one test can hold the files of the other for a moment, and then the
    // unmount fails with `EBUSY`.
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = ONE_AT_A_TIME.lock().await;

    // A test that fails leaves the directory. Its cleanup could wait for a mount that does not
    // answer.
    let directory = tempfile::tempdir().unwrap().keep();
    let path = directory.canonicalize().unwrap();
    let device = fs::metadata(&path).unwrap().dev();
    let state = Arc::new(State::default());
    let mut handle = Session::new(MountOptions::default())
        .mount_with_unprivileged(TestFs(state.clone()), &path)
        .await
        .unwrap();

    let root = path.clone();
    on_thread(move || checks(&root, &state)).await;

    // This also returns an error that ended the session.
    timeout(WAIT, handle.unmount())
        .await
        .expect("the unmount does not return")
        .unwrap();
    on_thread(move || {
        assert_eq!(fs::metadata(&path).unwrap().dev(), device);
        fs::remove_dir(path).unwrap();
    })
    .await;
}

#[tokio::test]
#[ignore = "requires /dev/fuse and the right to mount; run explicitly with --ignored"]
async fn callbacks_get_the_current_path() {
    with_mount(|root, state| {
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(root.join("a"))
            .unwrap();
        file.write_all_at(b"first", 0).unwrap();
        state.check_read(&file, "first", Some("/a"));
        fs::rename(root.join("a"), root.join("d/b")).unwrap();
        state.check_read(&file, "first", Some("/d/b"));
        drop(file);

        // The path layer gives the new link its own inode number (#116). FreeBSD answers that with
        // `EIO`.
        #[cfg(target_os = "linux")]
        {
            fs::hard_link(root.join("d/b"), root.join("c")).unwrap();
            let link = File::open(root.join("c")).unwrap();
            state.check_read(&link, "first", Some("/c"));
        }

        let old = File::open(root.join("d/b")).unwrap();
        fs::remove_file(root.join("d/b")).unwrap();
        state.check_read(&old, "first", None);
        fs::write(root.join("d/b"), "second").unwrap();
        state.check_read(&old, "first", None);
        let new = File::open(root.join("d/b")).unwrap();
        state.check_read(&new, "second", Some("/d/b"));

        drop(File::open(root.join("d")).unwrap());
        state.wait_for("releasedir", Some("/d"));

        // Linux drops a cached name when its lookup fails. The error is not `ENOENT`, because the
        // path layer then drops the name too and has no path for `forget`.
        #[cfg(target_os = "linux")]
        {
            state
                .lookup_fails
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let error = fs::metadata(root.join("c")).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EIO));
            state.wait_for("forget", Some("/c"));
        }
    })
    .await;
}

/// Linux only: FreeBSD always asks for the statistics of the root.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires /dev/fuse and the right to mount; run explicitly with --ignored"]
async fn statfs_works_on_a_directory_removed_while_open() {
    with_mount(|root, state| {
        let directory = File::open(root.join("d")).unwrap();
        let check_statfs = |path: &str| {
            nix::sys::statfs::fstatfs(&directory).unwrap();
            assert_eq!(state.take("statfs"), Some(Some(path.into())));
        };

        check_statfs("/d");
        fs::remove_dir(root.join("d")).unwrap();
        check_statfs("/");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires /dev/fuse and the right to mount; run explicitly with --ignored"]
async fn a_killed_reader_does_not_end_the_session() {
    with_mount(|root, state| {
        fs::write(root.join("blocked"), "").unwrap();
        fs::write(root.join("file"), "content").unwrap();

        // The shell calls `read`. `cat` can call `splice`, which reads through the page cache, and
        // then Linux sends no interrupt.
        let mut reader = Command::new("sh")
            .args(["-c", "read -r line < \"$0\""])
            .arg(root.join("blocked"))
            .spawn()
            .unwrap();
        state.wait_for("read", Some("/blocked"));
        reader.kill().unwrap();
        wait_until("end of the reader", || reader.try_wait().unwrap().is_some());
        state.wait_for("interrupt", None);

        let file = File::open(root.join("file")).unwrap();
        state.check_read(&file, "content", Some("/file"));
    })
    .await;
}
