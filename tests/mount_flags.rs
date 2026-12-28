//! Opt-in Linux checks of the `nosuid` and `nodev` flags that a mount gets.
//!
//! They mount through the path layer, which mounts through the raw layer.
#![cfg(target_os = "linux")]
#[cfg(feature = "file-lock")]
use std::ffi::OsStr;
use std::num::NonZeroU32;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

use infinidysk_fuse::path::prelude::*;
use infinidysk_fuse::{MountOptions, Result};
use tokio::time::timeout;

#[expect(
    dead_code,
    reason = "this test needs only the path escaping, not the mount checks"
)]
mod common;
use common::escape_mountinfo_path;

const WAIT: Duration = Duration::from_secs(10);

struct Empty;

impl PathFilesystem for Empty {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        Ok(ReplyInit::new(
            NonZeroU32::new(16 * 1024).expect("16 KiB is non-zero"),
        ))
    }

    async fn destroy(&self, _: Request) {}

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

#[derive(Clone, Copy, Debug)]
enum Mount {
    Direct,
    #[cfg(feature = "unprivileged")]
    Helper,
}

/// Mounts with `options` and returns whether the mount has `nosuid` and `nodev`.
async fn mounted_flags(options: &MountOptions, mount: Mount) -> (bool, bool) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().canonicalize().unwrap();
    let session = Session::new(options.clone());
    let mut handle = match mount {
        Mount::Direct => session.mount(Empty, &path).await,
        #[cfg(feature = "unprivileged")]
        Mount::Helper => session.mount_with_unprivileged(Empty, &path).await,
    }
    .unwrap_or_else(|error| panic!("{mount:?} mount with {options:?}: {error}"));

    let mountinfo = std::fs::read("/proc/self/mountinfo");
    timeout(WAIT, handle.unmount())
        .await
        .expect("unmount within the timeout")
        .expect("unmount");

    let mountinfo = mountinfo.expect("read /proc/self/mountinfo");
    let expected = escape_mountinfo_path(path.as_os_str().as_bytes());
    let flags = mountinfo
        .split(|&b| b == b'\n')
        .find_map(|line| {
            let mut fields = line.split(|&b| b == b' ');
            if fields.nth(4)? != expected {
                return None;
            }
            fields.next()
        })
        .expect("the mount is in the mount table");
    let has = |flag: &[u8]| flags.split(|&b| b == b',').any(|part| part == flag);
    (has(b"nosuid"), has(b"nodev"))
}

#[tokio::test]
#[ignore = "requires root and Linux /dev/fuse; run explicitly with --ignored"]
async fn direct_mounts_are_nosuid_and_nodev_unless_turned_off() {
    if !nix::unistd::geteuid().is_root() || !Path::new("/dev/fuse").exists() {
        eprintln!("skipped: needs root and /dev/fuse");
        return;
    }
    let mut options = MountOptions::default();
    assert_eq!(mounted_flags(&options, Mount::Direct).await, (true, true));

    options.nosuid(false);
    assert_eq!(mounted_flags(&options, Mount::Direct).await, (false, true));

    options.nosuid(true).nodev(false);
    assert_eq!(mounted_flags(&options, Mount::Direct).await, (true, false));
}

#[cfg(feature = "unprivileged")]
fn helper_is_available() -> bool {
    let available = Path::new("/dev/fuse").exists() && which::which("fusermount3").is_ok();
    if !available {
        eprintln!("skipped: needs /dev/fuse and fusermount3");
    }
    available
}

#[cfg(feature = "unprivileged")]
#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn helper_mounts_are_nosuid_and_nodev_by_default() {
    if !helper_is_available() {
        return;
    }
    let options = MountOptions::default();
    assert_eq!(mounted_flags(&options, Mount::Helper).await, (true, true));
}

/// As root, this needs a system that lets `fusermount3` mount without the flags.
#[cfg(feature = "unprivileged")]
#[tokio::test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
async fn only_root_turns_off_nosuid_and_nodev_for_helper_mounts() {
    if !helper_is_available() {
        return;
    }
    // `fusermount3` decides by the real user ID.
    let forced = !nix::unistd::getuid().is_root();
    let mut options = MountOptions::default();
    options.nosuid(false);
    assert_eq!(mounted_flags(&options, Mount::Helper).await, (forced, true));

    options.nosuid(true).nodev(false);
    assert_eq!(mounted_flags(&options, Mount::Helper).await, (true, forced));
}
