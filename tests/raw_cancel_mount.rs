//! Opt-in Linux check that a cancelled `mount_with_unprivileged` leaves no mount behind.
#![cfg(all(
    target_os = "linux",
    feature = "unprivileged",
    any(
        all(feature = "tokio-runtime", not(feature = "async-io-runtime")),
        all(feature = "async-io-runtime", not(feature = "tokio-runtime")),
    )
))]
use std::num::NonZeroU32;
use std::process::Command;
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use infinidysk_fuse::{MountOptions, Result, raw::prelude::*};

mod common;
use common::is_mounted;

struct Empty;

impl Filesystem for Empty {
    async fn init(&self, _: Request) -> Result<ReplyInit> {
        Ok(ReplyInit::new(NonZeroU32::new(65536).unwrap()))
    }

    async fn destroy(&self, _: Request) {}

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

fn wait_for(condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// The mount is attached before the cancellation, so this does not depend on timing.
#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn cancelled_mount_is_undone_without_the_runtime() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().canonicalize().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let call = loop {
        let mut options = MountOptions::default();
        // Without the check for an empty directory, the first poll starts the helper.
        options
            .fs_name("infinidysk-fuse-cancel-test")
            .nonempty(true);
        let mut call = Box::pin(Session::new(options).mount_with_unprivileged(Empty, &path));
        let _entered = runtime.enter();
        match (&mut call).now_or_never() {
            None => break call,
            // On a busy machine the mount can be ready within the first poll. Try again.
            Some(handle) => runtime
                .block_on(handle.expect("this test needs working FUSE").unmount())
                .expect("unmount"),
        }
    };
    assert!(wait_for(|| is_mounted(&path)), "the helper did not mount");

    drop(runtime);
    drop(call);
    let undone = wait_for(|| !is_mounted(&path));
    if !undone {
        let _ = Command::new("fusermount3")
            .args(["-uz", "--"])
            .arg(&path)
            .status();
    }
    assert!(undone, "the cancelled call left its mount behind");
}
