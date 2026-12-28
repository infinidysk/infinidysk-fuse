//! Opt-in Linux checks that a cancelled `mount_with_unprivileged` leaves no mount behind.
#![cfg(all(
    target_os = "linux",
    feature = "unprivileged",
    any(
        all(feature = "tokio-runtime", not(feature = "async-io-runtime")),
        all(feature = "async-io-runtime", not(feature = "tokio-runtime")),
    )
))]
use std::fs::{self, Permissions};
use std::io;
use std::num::NonZeroU32;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use futures_util::future::LocalBoxFuture;
use infinidysk_fuse::{
    MountOptions, Result,
    raw::{MountHandle, prelude::*},
};
use tokio::runtime::Runtime;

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

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Set when something wakes the mount call.
#[derive(Default)]
struct Woken(AtomicBool);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

/// Polls a mount call once and returns it while it waits for its result.
fn start_mount(
    runtime: &Runtime,
    path: &Path,
) -> (LocalBoxFuture<'static, io::Result<MountHandle>>, Arc<Woken>) {
    let _entered = runtime.enter();
    for _ in 0..100 {
        let mut options = MountOptions::default();
        // Without the check for an empty directory, the first poll starts the helper.
        options
            .fs_name("infinidysk-fuse-cancel-test")
            .nonempty(true);
        let mut call =
            Box::pin(Session::new(options).mount_with_unprivileged(Empty, path.to_owned()));
        let woken = Arc::new(Woken::default());
        let waker = Waker::from(woken.clone());
        match call.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Pending => return (call, woken),
            // On a busy machine the mount can be ready within the first poll. Try again.
            Poll::Ready(handle) => runtime
                .block_on(handle.expect("this test needs working FUSE").unmount())
                .expect("unmount"),
        }
    }
    panic!("every mount was ready within the first poll");
}

fn assert_undone(path: &Path) {
    let undone = wait_for(|| !is_mounted(path));
    if !undone {
        let _ = Command::new("fusermount3")
            .args(["-uz", "--"])
            .arg(path)
            .status();
    }
    assert!(undone, "the cancelled call left its mount behind");
}

const CHILD_DIR_ENV: &str = "INFINIDYSK_FUSE_CANCEL_MOUNT_DIR";

/// Comes before the real helper in `PATH`. A mount waits until the test cancelled its call, and
/// gives up when that does not happen. An unmount goes on at once.
const WAITING_HELPER: &str = r#"#!/bin/sh
[ "$1" = -o ] || exec "$REAL_FUSERMOUNT3" "$@"
dir=${0%/*}
: > "$dir/held"
tries=0
until [ -e "$dir/cancelled" ]; do
    [ $((tries += 1)) -lt 1000 ] || exit 1
    sleep 0.01
done
"$REAL_FUSERMOUNT3" "$@" && : > "$dir/mounted"
"#;

#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn mount_cancelled_while_the_helper_runs_is_undone() {
    if let Some(directory) = std::env::var_os(CHILD_DIR_ENV) {
        return cancel_while_the_helper_runs(Path::new(&directory));
    }

    // The library finds the helper through PATH, which only a new process can change safely.
    let temporary = tempfile::tempdir().unwrap();
    let directory = temporary.path().canonicalize().unwrap();
    let path = format!("{}:{}", directory.display(), std::env::var("PATH").unwrap());
    let status = Command::new("timeout")
        .arg("60")
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "mount_cancelled_while_the_helper_runs_is_undone",
            "--ignored",
            "--nocapture",
        ])
        .env("PATH", path)
        .env("REAL_FUSERMOUNT3", which::which("fusermount3").unwrap())
        .env(CHILD_DIR_ENV, &directory)
        .status()
        .unwrap();

    assert_undone(&directory.join("mount"));
    assert!(status.success(), "the child failed: {status}");
    // With a wrong test name, the child runs nothing and succeeds.
    assert!(directory.join("mounted").exists(), "the child ran no test");
}

fn cancel_while_the_helper_runs(directory: &Path) {
    // Written here, because no other test of this process can fork while the file is open. A copy
    // of the open file in a child would make the start of the script fail with ETXTBSY.
    let helper = directory.join("fusermount3");
    fs::write(&helper, WAITING_HELPER).unwrap();
    fs::set_permissions(&helper, Permissions::from_mode(0o755)).unwrap();
    let path = directory.join("mount");
    fs::create_dir(&path).unwrap();
    let runtime = runtime();

    let (call, _) = start_mount(&runtime, &path);
    let held = wait_for(|| directory.join("held").exists());
    assert!(held, "the helper did not start");
    assert!(!is_mounted(&path), "the helper did not wait");

    drop(call);
    fs::write(directory.join("cancelled"), "").unwrap();
    // The library cannot undo the mount before the script ends, so this shows that there was one.
    let mounted = wait_for(|| directory.join("mounted").exists());
    assert!(mounted, "the helper did not succeed");
    assert_undone(&path);
}

/// The mount is attached before the cancellation. The mount thread can be at any later step.
#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn cancelled_mount_is_undone_without_the_runtime() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().canonicalize().unwrap();
    let runtime = runtime();

    let (call, _) = start_mount(&runtime, &path);
    assert!(wait_for(|| is_mounted(&path)), "the helper did not mount");

    drop(runtime);
    drop(call);
    assert_undone(&path);
}

#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn mount_cancelled_before_its_result_is_taken_is_undone() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().canonicalize().unwrap();
    let runtime = runtime();

    let (call, woken) = start_mount(&runtime, &path);
    // The library stores the result before it wakes the call. Only another poll could take it.
    let stored = wait_for(|| woken.0.load(Ordering::Acquire));
    assert!(stored, "the call got no result");
    assert!(is_mounted(&path), "the result is not a mount");

    drop(call);
    assert_undone(&path);
}
