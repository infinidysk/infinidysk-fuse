//! Opt-in Linux checks that the mount options reach the kernel.
#![cfg(all(
    target_os = "linux",
    feature = "tokio-runtime",
    not(feature = "async-io-runtime")
))]
use std::ffi::OsStr;
use std::num::NonZeroU32;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use infinidysk_fuse::raw::MountHandle;
use infinidysk_fuse::{FileType, MountOptions, Result, raw::prelude::*};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);

/// Every name is an empty file. There are no locks.
struct Empty;

impl Filesystem for Empty {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        Ok(ReplyInit::new(NonZeroU32::new(65536).unwrap()))
    }

    async fn destroy(&self, _: Request) {}

    async fn lookup(&self, _: Request, _: u64, _: &OsStr) -> Result<ReplyEntry> {
        let attr = FileAttr {
            ino: 2,
            size: 0,
            blocks: 0,
            atime: UNIX_EPOCH.into(),
            mtime: UNIX_EPOCH.into(),
            ctime: UNIX_EPOCH.into(),
            kind: FileType::RegularFile,
            perm: 0o644,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 4096,
        };
        Ok(ReplyEntry::new(WAIT, WAIT, attr))
    }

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
}

/// A session with every Linux mount option that has a setter for it.
fn session() -> Session<Empty> {
    let mut options = MountOptions::default();
    options
        .fs_name("infinidysk-fuse-mount-options-test")
        .noatime(true)
        .nodiratime(true)
        .noexec(true)
        .nosuid(true)
        .nodev(true)
        .sync(true)
        .dirsync(true)
        .max_read(65536)
        .subtype("sub")
        .rootmode(0o40755);
    Session::new(options)
}

/// Unmounts `path`, then checks the options that the kernel showed for the mount.
async fn check_and_unmount(mut handle: MountHandle, path: &Path) {
    let mountinfo = std::fs::read("/proc/self/mountinfo");
    timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within the timeout")
        .expect("unmount");

    let mountinfo = String::from_utf8_lossy(&mountinfo.unwrap()).into_owned();
    // The directory name is unique. The kernel resolves and escapes the path in front of it.
    let name = path.file_name().unwrap().to_str().unwrap();
    let line = mountinfo
        .lines()
        .find(|line| line.split(' ').nth(4).unwrap().ends_with(name))
        .expect("the mount is in mountinfo");
    let (mount, filesystem) = line.split_once(" - ").unwrap();
    let mount_options: Vec<_> = mount.split(' ').nth(5).unwrap().split(',').collect();
    let mut filesystem = filesystem.split(' ');
    assert_eq!(filesystem.next(), Some("fuse.sub"), "{line}");
    let super_options: Vec<_> = filesystem.nth(1).unwrap().split(',').collect();

    for option in ["noatime", "nodiratime", "noexec", "nosuid", "nodev"] {
        assert!(mount_options.contains(&option), "no {option}: {line}");
    }
    for option in ["sync", "dirsync", "max_read=65536"] {
        assert!(super_options.contains(&option), "no {option}: {line}");
    }
}

#[cfg(feature = "unprivileged")]
#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3 3.14.1; run explicitly with --ignored"]
async fn helper_mount_honors_the_options() {
    if !Path::new("/dev/fuse").exists() || which::which("fusermount3").is_err() {
        eprintln!("skipped: needs /dev/fuse and fusermount3");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let handle = session()
        .mount_with_unprivileged(Empty, directory.path())
        .await
        .expect("explicitly requested kernel test requires working FUSE");
    check_and_unmount(handle, directory.path()).await;
}

#[tokio::test]
#[ignore = "requires root and Linux /dev/fuse; run explicitly with --ignored"]
async fn direct_mount_honors_the_options() {
    if !nix::unistd::geteuid().is_root() || !Path::new("/dev/fuse").exists() {
        eprintln!("skipped: needs root and /dev/fuse");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let handle = session()
        .mount(Empty, directory.path())
        .await
        .expect("explicitly requested kernel test requires working FUSE");
    check_and_unmount(handle, directory.path()).await;
}

#[cfg(all(feature = "file-lock", feature = "unprivileged"))]
#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn posix_locks_can_stay_in_the_kernel() {
    use nix::errno::Errno;
    use nix::fcntl::{FcntlArg, fcntl};

    if !Path::new("/dev/fuse").exists() || which::which("fusermount3").is_err() {
        eprintln!("skipped: needs /dev/fuse and fusermount3");
        return;
    }
    let mut local = MountOptions::default();
    local.posix_locks(false);
    for (options, expected) in [
        (MountOptions::default(), Err(Errno::ENOSYS)),
        (local, Ok(0)),
    ] {
        // Kept: after a failed unmount, an automatic removal would wait for this same thread.
        let directory = tempfile::tempdir().unwrap().keep();
        let mut handle = Session::new(options)
            .mount_with_unprivileged(Empty, &directory)
            .await
            .expect("explicitly requested kernel test requires working FUSE");

        // This thread serves the mount. A thread of Tokio would hold up the end of a failed test.
        let path = directory.join("file");
        let (sender, locked) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let file = std::fs::File::open(path).expect("open the file");
            let lock = libc::flock {
                l_type: libc::F_RDLCK as _,
                l_whence: libc::SEEK_SET as _,
                l_start: 0,
                l_len: 0,
                l_pid: 0,
            };
            let _ = sender.send(fcntl(&file, FcntlArg::F_SETLK(&lock)));
        });
        let locked = timeout(WAIT, locked).await;

        // Lazy, because a lock call that hangs keeps the file open.
        timeout(WAIT, handle.unmount_lazy())
            .await
            .expect("unmount within the timeout")
            .expect("unmount");
        std::fs::remove_dir(directory).unwrap();
        let locked = locked
            .expect("lock within the timeout")
            .expect("the thread opened the file");
        assert_eq!(locked, expected);
    }
}
