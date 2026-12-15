//! Mount ownership verification and safe OS unmount.
//!
//! Distinguishes three states before detaching a mount:
//! - [`MountProbe::ConfirmedExternalUnmount`]: our mount instance is provably gone; never unmount
//!   the pathname again.
//! - [`MountProbe::StillOurs`]: our mount instance is still attached and safe to target.
//! - [`MountProbe::Unknown`]: ownership cannot be verified (or another mount covers ours); report
//!   a cleanup error without detaching anything.

#[cfg(any(target_os = "linux", test))]
use std::collections::HashMap;
use std::io;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use std::os::fd::BorrowedFd;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
#[cfg(any(all(target_os = "linux", feature = "unprivileged"), test))]
use std::process::ExitStatus;
use std::sync::{Arc, Weak};
#[cfg(target_os = "macos")]
use std::time::Duration;

use crate::raw::connection::FuseConnection;

/// Canonicalizes `path` before mounting, while it is still an ordinary local directory.
pub(crate) fn canonicalize_mount_path(path: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(path)
}

/// Ownership state of our mount instance before attempting OS unmount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MountProbe {
    /// Our mount instance is provably no longer mounted.
    ConfirmedExternalUnmount,
    /// Our mount instance is still attached and safe to target.
    StillOurs,
    /// Ownership cannot be established; do not detach anything.
    Unknown {
        reason: String,
        /// Set when the FUSE device connection is already dead or closed and the OS provides no
        /// non-recyclable mount-instance ID (Linux < 6.8 without `STATX_MNT_ID_UNIQUE`, FreeBSD
        /// and macOS with 16-bit wrapping FSIDs). Explicit `unmount()` still returns an error;
        /// `Drop` logs at debug level for clean external unmounts and warn level after session
        /// failure.
        unverifiable_dead_conn: bool,
    },
}

/// Outcome of one OS unmount attempt.
#[derive(Debug)]
pub(crate) enum UnmountOutcome {
    /// Our OS unmount call succeeded.
    Unmounted,
    /// Our mount was already unmounted externally; nothing was detached.
    ConfirmedExternalUnmount,
    /// Our OS unmount call failed (for example `EBUSY` or a preserved helper failure).
    Refused(io::Error),
    /// Ownership could not be verified; nothing was detached.
    UnknownOwnership {
        err: io::Error,
        unverifiable_dead_conn: bool,
    },
}

/// Connection handle supplied to one [`MountTarget::try_unmount`] attempt.
#[derive(Debug)]
pub(crate) enum UnmountConnection {
    /// Live session unmount: carries a strong handle captured when starting the attempt so a
    /// concurrent runtime drop cannot close `/dev/fuse` before the ownership probe runs, then
    /// releases that handle right after the initial probe (before the OS unmount syscall). That
    /// keeps `Session` as the sole strong owner of `/dev/fuse` during the syscall so a busy
    /// refusal leaves dispatch live, while a successful unmount lets `Session` reply to
    /// `FUSE_DESTROY` right after `destroy` (and still close `/dev/fuse` immediately afterward as
    /// fallback, waking FreeBSD and macOS `FUSE_DESTROY` waiters without waiting for
    /// `daemon_timeout`).
    Live {
        probe: Option<Arc<FuseConnection>>,
        weak: Weak<FuseConnection>,
    },
    /// Drop or runtime-shutdown fallback: holds a strong handle across the ownership probe so a
    /// stopping runtime cannot close `/dev/fuse` prematurely, then drops it at the
    /// platform-appropriate point before or after the OS unmount syscall.
    Owned(Option<Arc<FuseConnection>>),
}

impl UnmountConnection {
    /// Returns a connection handle for the initial ownership probe, consuming any one-shot
    /// `Live::probe` strong reference so it drops before the OS unmount syscall.
    fn take_for_probe(&mut self) -> Option<Arc<FuseConnection>> {
        match self {
            Self::Live { probe, weak } => probe.take().or_else(|| weak.upgrade()),
            Self::Owned(arc) => arc.clone(),
        }
    }

    #[cfg(target_os = "linux")]
    fn upgrade_for_reprobe(&self) -> Option<Arc<FuseConnection>> {
        match self {
            Self::Live { probe, weak } => probe.clone().or_else(|| weak.upgrade()),
            Self::Owned(arc) => arc.clone(),
        }
    }
}

/// Target for OS unmount and ownership verification.
#[derive(Debug)]
pub(crate) enum MountTarget {
    Os(Box<OsMount>),
    #[cfg(test)]
    Mock(Arc<dyn MockMountOps>),
}

impl MountTarget {
    pub(crate) fn path(&self) -> Option<&Path> {
        match self {
            MountTarget::Os(os) => Some(os.path()),
            #[cfg(test)]
            MountTarget::Mock(_) => None,
        }
    }

    pub(crate) fn try_unmount(&self, conn: UnmountConnection) -> UnmountOutcome {
        match self {
            MountTarget::Os(os) => os.try_unmount(conn),
            #[cfg(test)]
            MountTarget::Mock(mock) => {
                drop(conn);
                mock.try_unmount()
            }
        }
    }

    /// Asynchronously waits up to `limit` for macOS mount identity capture to finish.
    #[cfg(target_os = "macos")]
    pub(crate) async fn wait_for_capture(&self, limit: Duration) {
        match self {
            MountTarget::Os(os) => os.wait_for_capture(limit).await,
            #[cfg(test)]
            MountTarget::Mock(_) => {}
        }
    }
}

#[cfg(test)]
pub(crate) trait MockMountOps: std::fmt::Debug + Send + Sync {
    fn try_unmount(&self) -> UnmountOutcome;
}

/// Platform-specific mount identity and unmount implementation.
#[derive(Debug)]
pub(crate) struct OsMount {
    #[cfg(target_os = "linux")]
    inner: linux::LinuxMount,
    #[cfg(target_os = "freebsd")]
    inner: freebsd::FreeBsdMount,
    #[cfg(target_os = "macos")]
    inner: macos::MacOsMount,
}

impl OsMount {
    fn path(&self) -> &Path {
        self.inner.path()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn capture_linux(
        canonical_path: PathBuf,
        pre_mount: LinuxPreMount,
        fuse_fd: BorrowedFd<'_>,
        unprivileged: bool,
    ) -> Self {
        Self {
            inner: linux::LinuxMount::capture(canonical_path, pre_mount, fuse_fd, unprivileged),
        }
    }

    /// Verifies that the recorded Linux mount is still topmost at its path, closes `fuse_fd`,
    /// and lazily detaches it on the calling thread (in its mount namespace). Skips detachment
    /// when ownership is externally unmounted or ambiguous.
    #[cfg(target_os = "linux")]
    pub(crate) fn rollback_failed_direct_mount(&self, fuse_fd: Arc<OwnedFd>) {
        self.inner.rollback_failed_direct_mount(fuse_fd);
    }

    #[cfg(target_os = "freebsd")]
    pub(crate) fn capture_freebsd(
        canonical_path: PathBuf,
        before_fsids: io::Result<Vec<[i32; 2]>>,
        fuse_fd: BorrowedFd<'_>,
        probe_kq: FreeBsdProbeKqueue,
    ) -> Self {
        Self {
            inner: freebsd::FreeBsdMount::capture(canonical_path, before_fsids, fuse_fd, probe_kq),
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn new_macos(
        canonical_path: PathBuf,
        captured: Arc<crate::raw::connection::Slot<MacOsCapturedIdentity>>,
    ) -> Self {
        Self {
            inner: macos::MacOsMount::new(canonical_path, captured),
        }
    }

    fn try_unmount(&self, conn: UnmountConnection) -> UnmountOutcome {
        self.inner.try_unmount(conn)
    }

    #[cfg(target_os = "macos")]
    async fn wait_for_capture(&self, limit: Duration) {
        self.inner.wait_for_capture(limit).await;
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LinuxPreMount {
    dev: (u32, u32),
    strategy: LinuxStatStrategy,
    /// [`LinuxStatStrategy::MountinfoPath`] only: mount ID of the mount that covers the target
    /// directory, which must become the parent of the new FUSE mount. `None` when the covering
    /// mount is not visible (plain `chroot`).
    covering_mnt_id: Option<u64>,
}

#[cfg(target_os = "linux")]
pub(crate) fn snapshot_linux_pre_mount(canonical_path: &Path) -> io::Result<LinuxPreMount> {
    linux::snapshot_pre_mount(canonical_path)
}

#[cfg(target_os = "freebsd")]
pub(crate) use freebsd::FreeBsdProbeKqueue;

#[cfg(target_os = "freebsd")]
pub(crate) fn snapshot_freebsd_fsids(canonical_path: &Path) -> io::Result<Vec<[i32; 2]>> {
    freebsd::snapshot_fsids(canonical_path)
}

#[cfg(target_os = "macos")]
pub(crate) fn snapshot_macos_fsids(canonical_path: &Path) -> io::Result<Vec<[i32; 2]>> {
    macos::snapshot_fsids(canonical_path)
}

#[cfg(target_os = "macos")]
pub(crate) use macos::{MacOsCapturedIdentity, capture_macos_after_helper};

// ---------------------------------------------------------------------------
// Portable decision helpers (unit-tested on all platforms)
// ---------------------------------------------------------------------------

impl MountProbe {
    fn unknown(reason: impl Into<String>) -> Self {
        Self::Unknown {
            reason: reason.into(),
            unverifiable_dead_conn: false,
        }
    }
}

/// Recorded identity for a Linux FUSE mount.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LinuxIdentity {
    dev: (u32, u32),
    /// 64-bit monotonic mount ID from `STATX_MNT_ID_UNIQUE` (Linux >= 6.8).
    unique_mount_id: Option<u64>,
    /// 32-bit recyclable mount ID from `STATX_MNT_ID` (Linux 5.8–6.7).
    /// Used only in the healthy (`!POLLERR`) branch to reject stacked bind mounts;
    /// never used to infer absence or ownership after `POLLERR`.
    legacy_mount_id: Option<u64>,
}

/// Result of `statx` on the mount path.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LinuxPathStat {
    dev: (u32, u32),
    unique_mount_id: Option<u64>,
    legacy_mount_id: Option<u64>,
}

/// Linux ownership decision logic, parameterized for unit testing on all platforms.
///
/// Order of checks matters: `stat_path` MUST be queried before `poll_err`, so that observing
/// `POLLERR == false` proves the superblock was still alive (and its `st_dev` could not be reused)
/// at the moment `stat_path` ran.
#[cfg(any(target_os = "linux", test))]
fn probe_linux_with(
    identity: Option<LinuxIdentity>,
    stat_path: impl FnOnce() -> io::Result<LinuxPathStat>,
    poll_err: impl FnOnce() -> io::Result<bool>,
    statmount: impl FnOnce(u64) -> io::Result<()>,
) -> MountProbe {
    let Some(identity) = identity else {
        return MountProbe::unknown("mount identity was not captured at mount time");
    };

    // Check path st_dev/mnt_id FIRST, then poll `/dev/fuse` for POLLERR.
    let path_stat = stat_path();
    let has_pollerr = match poll_err() {
        Ok(err) => err,
        Err(err) => {
            return MountProbe::unknown(format!(
                "cannot poll fuse device to verify mount ownership: {err}"
            ));
        }
    };

    if !has_pollerr {
        // Our superblock was still alive when `stat_path` ran, so no other mount could hold
        // `identity.dev`. Also require a matching mount-instance ID so a bind mount of the same
        // superblock stacked over our mount is never mistaken for the original mount.
        return match path_stat {
            Ok(ps) if ps.dev == identity.dev => {
                if let Some(expected_uid) = identity.unique_mount_id {
                    if ps.unique_mount_id == Some(expected_uid) {
                        return MountProbe::StillOurs;
                    }
                    return MountProbe::unknown(
                        "topmost mount at path does not match our unique mount ID",
                    );
                }
                if let Some(expected_legacy_id) = identity.legacy_mount_id {
                    if ps.legacy_mount_id == Some(expected_legacy_id) {
                        return MountProbe::StillOurs;
                    }
                    return MountProbe::unknown(
                        "topmost mount at path does not match our mount ID (possible stacked bind mount)",
                    );
                }
                MountProbe::unknown(
                    "cannot verify mount instance without STATX_MNT_ID or STATX_MNT_ID_UNIQUE",
                )
            }
            Ok(_) => MountProbe::unknown("topmost mount at path does not match our mount device"),
            Err(err) => {
                MountProbe::unknown(format!("cannot stat mount path to verify ownership: {err}"))
            }
        };
    }

    // POLLERR is set: the connection is closed or aborted. Only a 64-bit unique mount ID
    // (Linux >= 6.8) can distinguish confirmed external unmount from an aborted-still-mounted
    // session without being fooled by recycled 32-bit mount IDs or anonymous `st_dev`.
    let Some(uid) = identity.unique_mount_id else {
        return MountProbe::Unknown {
            reason:
                "cannot verify mount ownership after POLLERR without unique mount ID (Linux < 6.8)"
                    .into(),
            unverifiable_dead_conn: true,
        };
    };

    match statmount(uid) {
        Err(err) if err.raw_os_error() == Some(libc::ENOENT) => {
            MountProbe::ConfirmedExternalUnmount
        }
        Ok(()) => match path_stat {
            Ok(ps) if ps.unique_mount_id == Some(uid) => MountProbe::StillOurs,
            Ok(_) => {
                MountProbe::unknown("our aborted mount is no longer the topmost mount at path")
            }
            Err(err) => MountProbe::unknown(format!(
                "our aborted mount still exists, but path cannot be verified: {err}"
            )),
        },
        Err(err) => {
            MountProbe::unknown(format!("cannot query unique mount ID via statmount: {err}"))
        }
    }
}

/// How Linux queries a mount point's `(dev, mount_id)` without sending FUSE requests.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinuxStatStrategy {
    /// Linux >= 5.8: `statx(AT_EMPTY_PATH | AT_STATX_DONT_SYNC)` returns a mount ID and FUSE
    /// honors `AT_STATX_DONT_SYNC` without sending `FUSE_GETATTR`.
    Statx,
    /// Linux 3.15–5.7 (or when `statx` is unavailable/blocked): read `mnt_id:` from
    /// `/proc/self/fdinfo/<opath_fd>` and `major:minor` from `/proc/self/mountinfo` without ever
    /// calling `statx` on the FUSE mountpoint.
    FdinfoMountinfo,
    /// Linux < 3.15 (where neither `statx` nor `/proc/self/fdinfo` `mnt_id:` exists): resolve the
    /// canonical mount path through the calling thread's `mountinfo` mount tree without opening
    /// the FUSE mountpoint or calling `statx`/`FUSE_GETATTR`.
    ///
    /// `mountinfo` exists since Linux 2.6.26, but setup opens the target directory with `O_PATH`
    /// (Linux 2.6.39), and a plain `chroot` additionally needs `fstat` on that `O_PATH`
    /// descriptor (Linux 3.6). Verified target: Linux 3.10.
    // ponytail: On Linux < 3.15 without `CONFIG_FHANDLE` (e.g. Synology 3.10), `mountinfo` is the
    // only non-RPC interface exposing `mnt_id`. Two synchronized renames of an ancestor directory
    // around sibling rows under a shared parent during one `mountinfo` read can still hide a
    // pre-existing ancestor overmount + idle replacement without violating parent-prefix checks
    // (on top of Linux's inherent pathname `umount2` TOCTOU). Upgrading to Linux >= 3.15 selects
    // `FdinfoMountinfo` and Linux >= 5.8 selects `Statx`, which resolve `mnt_id` from an `O_PATH`
    // descriptor directly.
    MountinfoPath,
}

/// Selects the Linux mount-stat strategy from the unmounted target directory before calling
/// `mount(2)` or `fusermount3`.
///
/// Running `statx` here on the local directory never touches FUSE. If `statx` returns a mount ID
/// (Linux >= 5.8, where FUSE also honors `AT_STATX_DONT_SYNC`), use [`LinuxStatStrategy::Statx`].
/// If `statx` fails (e.g., Linux 4.9 / glibc 2.28 rejecting `AT_STATX_DONT_SYNC`) or returns no
/// mount ID (Linux 4.11–5.7, where early FUSE kernels ignore `AT_STATX_DONT_SYNC`), fall back to
/// [`LinuxStatStrategy::FdinfoMountinfo`] (Linux >= 3.15) and then
/// [`LinuxStatStrategy::MountinfoPath`] (Linux < 3.15) so post-mount capture and teardown never
/// call `statx` on the FUSE mountpoint. If none provides a mount ID, refuse setup with
/// `ErrorKind::Unsupported`.
#[cfg(any(target_os = "linux", test))]
fn select_linux_pre_mount_with(
    statx: impl FnOnce() -> io::Result<LinuxPathStat>,
    fdinfo_mountinfo: impl FnOnce() -> io::Result<LinuxPathStat>,
    mountinfo_path: impl FnOnce() -> io::Result<LinuxPathStat>,
) -> io::Result<(LinuxPathStat, LinuxStatStrategy)> {
    if let Ok(ps) = statx()
        && (ps.unique_mount_id.is_some() || ps.legacy_mount_id.is_some())
    {
        return Ok((ps, LinuxStatStrategy::Statx));
    }

    if let Ok(ps) = fdinfo_mountinfo()
        && ps.legacy_mount_id.is_some()
    {
        return Ok((ps, LinuxStatStrategy::FdinfoMountinfo));
    }

    // `MountinfoPath` needs no pre-mount mount ID: in a plain `chroot` the covering mount is not
    // visible, and capture then requires the new mount's parent to be invisible too.
    match mountinfo_path() {
        Ok(ps) => Ok((ps, LinuxStatStrategy::MountinfoPath)),
        Err(err) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "kernel provides no statx or /proc/self/fdinfo mount ID and /proc/self/mountinfo fallback failed: {err}"
            ),
        )),
    }
}

/// Queries a newly mounted Linux FUSE path using `preferred` strategy, falling back to
/// [`LinuxStatStrategy::FdinfoMountinfo`] when `statx` fails with `EACCES` (for example a root
/// daemon mounting with explicit `uid`/`gid` and `allow_other` disabled, where Linux v6.12
/// `fuse_getattr` rejects the daemon's credentials before checking `AT_STATX_DONT_SYNC`).
///
/// Returns the sampled stat together with the strategy that succeeded so teardown retains it.
#[cfg(any(target_os = "linux", test))]
fn stat_linux_capture_with(
    preferred: LinuxStatStrategy,
    statx: impl FnOnce() -> io::Result<LinuxPathStat>,
    fdinfo_mountinfo: impl FnOnce() -> io::Result<LinuxPathStat>,
    mountinfo_path: impl FnOnce() -> io::Result<LinuxPathStat>,
) -> io::Result<(LinuxPathStat, LinuxStatStrategy)> {
    match preferred {
        LinuxStatStrategy::Statx => match statx() {
            Ok(ps) => Ok((ps, LinuxStatStrategy::Statx)),
            Err(err) if err.raw_os_error() == Some(libc::EACCES) => fdinfo_mountinfo()
                .map(|ps| (ps, LinuxStatStrategy::FdinfoMountinfo))
                .map_err(|fallback_err| {
                    io::Error::other(format!(
                        "statx failed with EACCES ({err}) and /proc/self/fdinfo + /proc/self/mountinfo fallback failed: {fallback_err}"
                    ))
                }),
            Err(err) => Err(err),
        },
        LinuxStatStrategy::FdinfoMountinfo => {
            fdinfo_mountinfo().map(|ps| (ps, LinuxStatStrategy::FdinfoMountinfo))
        }
        LinuxStatStrategy::MountinfoPath => {
            mountinfo_path().map(|ps| (ps, LinuxStatStrategy::MountinfoPath))
        }
    }
}

/// Validates a Linux post-mount `stat_path` sample against the mount's `/dev/fuse` connection.
///
/// Order matters: `stat_path` runs BEFORE `poll_err`. If our mount was externally unmounted and
/// replaced by B before capture ran, `poll_err` is guaranteed `true`, so B's sample is rejected.
/// On Linux >= 6.16, `fdinfo_conn_minor` additionally binds the sample's anonymous `st_dev`
/// directly to our `fuse_conn` minor number.
#[cfg(any(target_os = "linux", test))]
fn capture_linux_with(
    pre_mount_dev: (u32, u32),
    stat_path: impl FnOnce() -> io::Result<LinuxPathStat>,
    fdinfo_conn_minor: impl FnOnce() -> Option<u32>,
    poll_err: impl FnOnce() -> io::Result<bool>,
) -> Result<LinuxIdentity, String> {
    let ps = stat_path().map_err(|err| format!("failed to query mount path identity: {err}"))?;
    let has_pollerr = poll_err()
        .map_err(|err| format!("poll on fuse device during mount capture failed: {err}"))?;
    if has_pollerr {
        return Err("fuse connection already reported POLLERR during mount capture".into());
    }
    if ps.dev.0 != 0 {
        return Err(format!(
            "mounted path has non-anonymous device {}:{} instead of FUSE",
            ps.dev.0, ps.dev.1
        ));
    }
    if pre_mount_dev == ps.dev {
        return Err("mounted path still has the pre-mount directory device".into());
    }
    if ps.unique_mount_id.is_none() && ps.legacy_mount_id.is_none() {
        return Err(
            "kernel did not provide a mount ID via statx, /proc/self/fdinfo, or /proc/self/mountinfo"
                .into(),
        );
    }
    if let Some(conn_minor) = fdinfo_conn_minor()
        && ps.dev != (0, conn_minor)
    {
        return Err(format!(
            "mounted path device {}:{} does not match fuse_connection 0:{}",
            ps.dev.0, ps.dev.1, conn_minor
        ));
    }
    Ok(LinuxIdentity {
        dev: ps.dev,
        unique_mount_id: ps.unique_mount_id,
        legacy_mount_id: ps.legacy_mount_id,
    })
}

/// Parses `fuse_connection:\t<u32>` from `/proc/self/fdinfo/<fd>` bytes (Linux >= 6.16).
#[cfg(any(target_os = "linux", test))]
fn parse_fdinfo_fuse_connection(content: &[u8]) -> Option<u32> {
    content.split(|&b| b == b'\n').find_map(|line| {
        let rest = line.strip_prefix(b"fuse_connection:")?;
        std::str::from_utf8(rest).ok()?.trim().parse::<u32>().ok()
    })
}

/// Parses `mnt_id:\t<u64>` from `/proc/self/fdinfo/<fd>` bytes (Linux >= 3.15), used as a fallback
/// when `statx` supports neither `STATX_MNT_ID_UNIQUE` (6.8+) nor `STATX_MNT_ID` (5.8+).
#[cfg(any(target_os = "linux", test))]
fn parse_fdinfo_mnt_id(content: &[u8]) -> Option<u64> {
    content.split(|&b| b == b'\n').find_map(|line| {
        let rest = line.strip_prefix(b"mnt_id:")?;
        std::str::from_utf8(rest).ok()?.trim().parse::<u64>().ok()
    })
}

/// Finds the `major:minor` device pair for `mnt_id` in raw `/proc/self/mountinfo` bytes.
///
/// Parses only the leading ASCII numeric fields so non-UTF-8 bytes in unrelated mount pathnames
/// cannot reject the mount table.
#[cfg(any(target_os = "linux", test))]
fn parse_mountinfo_dev_for_mnt_id(content: &[u8], mnt_id: u64) -> Option<(u32, u32)> {
    content.split(|&b| b == b'\n').find_map(|line| {
        let mut fields = line.split(|&b| b == b' ');
        let id = std::str::from_utf8(fields.next()?)
            .ok()?
            .parse::<u64>()
            .ok()?;
        if id != mnt_id {
            return None;
        }
        let _parent_id = fields.next()?;
        let dev = std::str::from_utf8(fields.next()?).ok()?;
        let (major, minor) = dev.split_once(':')?;
        Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?))
    })
}

/// Picks the procfs path of the calling thread's `mountinfo`, or `None` when the calling thread's
/// own table cannot be named safely.
///
/// - `/proc/thread-self/mountinfo` (Linux >= 3.17) always names the calling thread.
/// - When the calling thread is the thread-group leader (`tid == pid`), `/proc/self/mountinfo` is
///   its own table even if `/proc` comes from another PID namespace.
/// - On older kernels with `/proc` from the caller's PID namespace (`readlink("/proc/self") ==
///   pid`), `/proc/self/task/<tid>/mountinfo` names the calling thread.
/// - Otherwise (Linux < 3.17, non-leader thread, `/proc` from another PID namespace), `/proc/self`
///   belongs to the thread-group leader, whose mount namespace or filesystem root can differ from
///   the caller's. Returning `None` lets pathname-based checks fail closed instead of reading
///   another thread's mount table.
#[cfg(any(target_os = "linux", test))]
fn thread_mountinfo_path(
    has_thread_self: bool,
    procfs_pid: Option<u32>,
    pid: u32,
    tid: libc::c_long,
) -> Option<String> {
    if has_thread_self {
        Some("/proc/thread-self/mountinfo".to_owned())
    } else if u32::try_from(tid).ok() == Some(pid) {
        Some("/proc/self/mountinfo".to_owned())
    } else if procfs_pid == Some(pid) && tid > 0 {
        Some(format!("/proc/self/task/{tid}/mountinfo"))
    } else {
        None
    }
}

/// Escapes raw path bytes the same way Linux `fs/proc_namespace.c` (`show_mountinfo`) and
/// `fs/seq_file.c` (`mangle_path`) escape mountpoint paths (`" \t\n\\"` as octal `\NNN`).
#[cfg(any(target_os = "linux", test))]
fn mangle_mountinfo_path(path: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(path.len());
    for &byte in path {
        match byte {
            b' ' => out.extend_from_slice(b"\\040"),
            b'\t' => out.extend_from_slice(b"\\011"),
            b'\n' => out.extend_from_slice(b"\\012"),
            b'\\' => out.extend_from_slice(b"\\134"),
            _ => out.push(byte),
        }
    }
    out
}

/// One validated `mountinfo` row.
///
/// Linux v3.10 `fs/proc_namespace.c` (`show_mountinfo`) prints:
/// `mnt_id parent_id major:minor root mount_point options [optional...] - fstype source super_options`.
#[cfg(any(target_os = "linux", test))]
struct MountinfoEntry<'a> {
    mnt_id: u64,
    parent_id: u64,
    dev: (u32, u32),
    /// Mountpoint as escaped by the kernel (`mangle_path`).
    mount_point: &'a [u8],
    fstype: &'a [u8],
}

/// Parses one `mountinfo` row. Returns `None` when any required field or the `-` separator is
/// missing.
#[cfg(any(target_os = "linux", test))]
fn parse_mountinfo_entry(line: &[u8]) -> Option<MountinfoEntry<'_>> {
    let mut fields = line.split(|&b| b == b' ');
    let mnt_id = std::str::from_utf8(fields.next()?)
        .ok()?
        .parse::<u64>()
        .ok()?;
    let parent_id = std::str::from_utf8(fields.next()?)
        .ok()?
        .parse::<u64>()
        .ok()?;
    let dev = std::str::from_utf8(fields.next()?).ok()?;
    let (major, minor) = dev.split_once(':')?;
    let dev = (major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?);
    let root = fields.next()?;
    let mount_point = fields.next()?;
    let options = fields.next()?;
    if root.is_empty() || options.is_empty() || !mount_point.starts_with(b"/") {
        return None;
    }
    // Optional fields (`shared:N`, `master:N`, ...) run until the `-` separator.
    fields.by_ref().find(|field| *field == b"-")?;
    let fstype = fields.next()?;
    // The source may be empty (`mount(2)` with an empty source string), but must be present.
    let _source = fields.next()?;
    let super_options = fields.next()?;
    if fstype.is_empty() || super_options.is_empty() {
        return None;
    }
    Some(MountinfoEntry {
        mnt_id,
        parent_id,
        dev,
        mount_point,
        fstype,
    })
}

/// A parsed `mountinfo` table with a parent index, so a lookup visits only the children of each
/// mount on the path.
#[cfg(any(target_os = "linux", test))]
struct MountinfoTable<'a> {
    entries: Vec<MountinfoEntry<'a>>,
    /// Map from mount ID to its index in `entries`.
    index_by_id: HashMap<u64, usize>,
    /// Indices into `entries`, keyed by parent mount ID. Self-parented roots are left out.
    children: HashMap<u64, Vec<usize>>,
}

#[cfg(any(target_os = "linux", test))]
impl<'a> MountinfoTable<'a> {
    /// Parses `content`. Returns `None` on any malformed row, duplicate mount ID, or conflicting
    /// visible parent/child mount points.
    ///
    /// In any consistent Linux `mountinfo` snapshot (`fs/proc_namespace.c` `show_mountinfo` ->
    /// `fs/seq_file.c` `seq_path_root` -> `fs/dcache.c` `__d_path`), every mount whose parent is
    /// also visible has a mount point at or beneath its parent's mount point. A directory rename
    /// during a read does not bump the mount namespace event counter, so a parent row can show the
    /// old path while a stacked child shows the new path; rejecting mismatched visible parent/child
    /// paths prevents teardown from skipping the child overmount. Invisible-parent `chroot` roots
    /// have no parent in `index_by_id` and remain accepted.
    fn parse(content: &'a [u8]) -> Option<Self> {
        let mut entries = Vec::new();
        let mut index_by_id = HashMap::new();
        for line in content.split(|&b| b == b'\n') {
            if line.is_empty() {
                continue;
            }
            let entry = parse_mountinfo_entry(line)?;
            let index = entries.len();
            if index_by_id.insert(entry.mnt_id, index).is_some() {
                return None;
            }
            entries.push(entry);
        }

        let mut children: HashMap<u64, Vec<usize>> = HashMap::new();
        for (index, entry) in entries.iter().enumerate() {
            if entry.parent_id == entry.mnt_id {
                continue;
            }
            if let Some(&parent_index) = index_by_id.get(&entry.parent_id) {
                let parent = &entries[parent_index];
                if !is_mountinfo_path_prefix(parent.mount_point, entry.mount_point) {
                    return None;
                }
            }
            children.entry(entry.parent_id).or_default().push(index);
        }
        Some(Self {
            entries,
            index_by_id,
            children,
        })
    }

    fn is_root(&self, entry: &MountinfoEntry<'_>) -> bool {
        entry.parent_id == entry.mnt_id || !self.index_by_id.contains_key(&entry.parent_id)
    }

    fn children_of(&self, mnt_id: u64) -> impl Iterator<Item = &MountinfoEntry<'a>> + Clone {
        self.children
            .get(&mnt_id)
            .into_iter()
            .flatten()
            .filter_map(|&index| self.entries.get(index))
    }
}

/// Retries reading `mountinfo` until a snapshot has no namespace change and passes
/// [`MountinfoTable::parse`] (catching mid-read directory renames that leave conflicting visible
/// parent/child mount points without bumping the mount namespace event counter).
#[cfg(any(target_os = "linux", test))]
fn read_consistent_mountinfo_with(
    attempts: usize,
    mut read_once: impl FnMut() -> io::Result<(Vec<u8>, bool)>,
) -> io::Result<Vec<u8>> {
    for _ in 0..attempts {
        let (content, changed) = read_once()?;
        if !changed && MountinfoTable::parse(&content).is_some() {
            return Ok(content);
        }
    }
    Err(io::Error::other(
        "mount table kept changing or remained inconsistent while reading mountinfo",
    ))
}

#[cfg(any(target_os = "linux", test))]
enum UniquePick<T> {
    None,
    One(T),
    Ambiguous,
}

#[cfg(any(target_os = "linux", test))]
fn pick_unique_shortest<'t, 'a>(
    entries: impl Iterator<Item = &'t MountinfoEntry<'a>>,
) -> UniquePick<&'t MountinfoEntry<'a>>
where
    'a: 't,
{
    let mut best: Option<&'t MountinfoEntry<'a>> = None;
    let mut ambiguous = false;

    for entry in entries {
        match best {
            None => best = Some(entry),
            Some(current) if entry.mount_point.len() < current.mount_point.len() => {
                best = Some(entry);
                ambiguous = false;
            }
            Some(current) if entry.mount_point.len() == current.mount_point.len() => {
                ambiguous = true;
            }
            Some(_) => {}
        }
    }

    if ambiguous {
        UniquePick::Ambiguous
    } else if let Some(entry) = best {
        UniquePick::One(entry)
    } else {
        UniquePick::None
    }
}

#[cfg(any(target_os = "linux", test))]
fn is_mountinfo_path_prefix(prefix: &[u8], target: &[u8]) -> bool {
    if prefix == target {
        return true;
    }
    if prefix == b"/" {
        return target.starts_with(b"/");
    }
    target.starts_with(prefix) && target.get(prefix.len()) == Some(&b'/')
}

/// Topmost mount visible at a path, found in `mountinfo`.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MountinfoMount {
    mnt_id: u64,
    dev: (u32, u32),
    /// Parent mount ID, or `None` when the parent is not in the table (the namespace root, or a
    /// mount above a `chroot` root that `show_mountinfo` skips).
    parent_id: Option<u64>,
    /// Mounted directly at the target path, not at an ancestor directory.
    at_target: bool,
    /// Filesystem type is `fuse` or `fuse.<subtype>`.
    is_fuse: bool,
}

/// Result of [`lookup_mountinfo_path`].
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MountinfoLookup {
    Found(MountinfoMount),
    /// No visible mount covers the path. This happens in a plain `chroot` into a directory that is
    /// not a mountpoint: `show_mountinfo` skips the mount that holds the `chroot` root.
    NotCovered,
    /// Malformed rows, duplicate mount IDs, ambiguous sibling mounts, or a relative path.
    Invalid,
}

/// Resolves the topmost visible mount at canonical `target_path` by walking the `mountinfo` mount
/// tree. The walk mirrors Linux VFS lookup: it follows mounts stacked on the current mount's root
/// (`follow_mount`) before it descends to the shallowest child mount on the path.
///
/// The walk only goes from a mount to its children, starting at a mount whose parent is itself or
/// not visible. A row whose parent chain never reaches such a root (a parent cycle, which the
/// kernel never prints) is therefore never visited and cannot change the result.
#[cfg(any(target_os = "linux", test))]
fn lookup_mountinfo_path(content: &[u8], target_path: &[u8]) -> MountinfoLookup {
    if !target_path.starts_with(b"/") {
        return MountinfoLookup::Invalid;
    }
    let Some(table) = MountinfoTable::parse(content) else {
        return MountinfoLookup::Invalid;
    };
    let target = mangle_mountinfo_path(target_path);

    let roots = table.entries.iter().filter(|entry| {
        table.is_root(entry) && is_mountinfo_path_prefix(entry.mount_point, &target)
    });
    let mut curr = match pick_unique_shortest(roots) {
        UniquePick::One(root) => root,
        UniquePick::None => return MountinfoLookup::NotCovered,
        UniquePick::Ambiguous => return MountinfoLookup::Invalid,
    };

    // Each step moves to a child of `curr`, and mount IDs are unique, so the walk visits each row
    // at most once. The bound is a backstop only.
    let mut steps = 0;
    loop {
        steps += 1;
        if steps > table.entries.len() {
            return MountinfoLookup::Invalid;
        }

        let children = table.children_of(curr.mnt_id);

        // Climb a mount stacked directly on `curr`'s root before descending, matching Linux VFS
        // `follow_mount` (so an overmount on an ancestor hides the mounts below it).
        match pick_unique_shortest(
            children
                .clone()
                .filter(|entry| entry.mount_point == curr.mount_point),
        ) {
            UniquePick::One(overmount) => {
                curr = overmount;
                continue;
            }
            UniquePick::Ambiguous => return MountinfoLookup::Invalid,
            UniquePick::None => {}
        }

        if curr.mount_point == target.as_slice() {
            break;
        }

        // Among child mounts on the way to `target`, enter the shallowest mountpoint first,
        // matching component-by-component VFS lookup (so an ancestor mount hides deeper siblings).
        match pick_unique_shortest(children.filter(|entry| {
            entry.mount_point.len() > curr.mount_point.len()
                && is_mountinfo_path_prefix(curr.mount_point, entry.mount_point)
                && is_mountinfo_path_prefix(entry.mount_point, &target)
        })) {
            UniquePick::One(child) => curr = child,
            UniquePick::Ambiguous => return MountinfoLookup::Invalid,
            UniquePick::None => break,
        }
    }

    MountinfoLookup::Found(MountinfoMount {
        mnt_id: curr.mnt_id,
        dev: curr.dev,
        parent_id: (!table.is_root(curr)).then_some(curr.parent_id),
        at_target: curr.mount_point == target.as_slice(),
        is_fuse: curr.fstype == b"fuse" || curr.fstype.starts_with(b"fuse."),
    })
}

/// Pre-mount sample of the target directory for [`LinuxStatStrategy::MountinfoPath`].
///
/// `legacy_mount_id` is the covering mount, which the new FUSE mount must have as its parent. When
/// no visible mount covers the directory (a plain `chroot`), `dev` comes from `fstat` and
/// `legacy_mount_id` is `None`; the new FUSE mount must then have an invisible parent too.
#[cfg(any(target_os = "linux", test))]
fn mountinfo_pre_mount_stat(
    lookup: MountinfoLookup,
    fstat_dev: impl FnOnce() -> io::Result<(u32, u32)>,
) -> io::Result<LinuxPathStat> {
    match lookup {
        MountinfoLookup::Found(mount) => Ok(LinuxPathStat {
            dev: mount.dev,
            unique_mount_id: None,
            legacy_mount_id: Some(mount.mnt_id),
        }),
        MountinfoLookup::NotCovered => Ok(LinuxPathStat {
            dev: fstat_dev()?,
            unique_mount_id: None,
            legacy_mount_id: None,
        }),
        MountinfoLookup::Invalid => Err(io::Error::other(
            "cannot resolve the mount path unambiguously in mountinfo",
        )),
    }
}

/// Post-mount sample for [`LinuxStatStrategy::MountinfoPath`].
///
/// Accepts only a FUSE mount mounted directly at the path whose parent is the pre-mount covering
/// mount (`expected_parent`, `None` for an invisible parent). A mount stacked on ours before
/// capture has our mount as its parent, so capture refuses it instead of adopting it.
#[cfg(any(target_os = "linux", test))]
fn mountinfo_capture_stat(
    lookup: MountinfoLookup,
    expected_parent: Option<u64>,
) -> io::Result<LinuxPathStat> {
    let mount = match lookup {
        MountinfoLookup::Found(mount) => mount,
        MountinfoLookup::NotCovered | MountinfoLookup::Invalid => {
            return Err(io::Error::other(
                "cannot resolve the mount path unambiguously in mountinfo",
            ));
        }
    };
    if !mount.at_target {
        return Err(io::Error::other(
            "topmost mount in mountinfo is not mounted at the mount path",
        ));
    }
    if !mount.is_fuse {
        return Err(io::Error::other(
            "topmost mount at the mount path is not a FUSE mount",
        ));
    }
    if mount.parent_id != expected_parent {
        return Err(io::Error::other(
            "topmost mount at the mount path is not mounted on the pre-mount directory (possible overmount)",
        ));
    }
    Ok(LinuxPathStat {
        dev: mount.dev,
        unique_mount_id: None,
        legacy_mount_id: Some(mount.mnt_id),
    })
}

/// Teardown sample for [`LinuxStatStrategy::MountinfoPath`]: the topmost mount at the path,
/// compared against the captured identity by [`probe_linux_with`].
#[cfg(any(target_os = "linux", test))]
fn mountinfo_probe_stat(lookup: MountinfoLookup) -> io::Result<LinuxPathStat> {
    match lookup {
        MountinfoLookup::Found(mount) => Ok(LinuxPathStat {
            dev: mount.dev,
            unique_mount_id: None,
            legacy_mount_id: Some(mount.mnt_id),
        }),
        MountinfoLookup::NotCovered | MountinfoLookup::Invalid => Err(io::Error::other(
            "cannot resolve the mount path unambiguously in mountinfo",
        )),
    }
}

/// Classifies a non-zero `fusermount3 -u` exit (run with `LC_ALL=C`).
///
/// Only an explicit busy error at the end of the C-locale diagnostic (`: Device or resource busy`)
/// maps to `EBUSY`, so a mount path containing that phrase (even with embedded newlines) does not
/// mask another error such as permission denied. All other failures preserve the exit status and
/// stderr message.
#[cfg(any(all(target_os = "linux", feature = "unprivileged"), test))]
fn classify_fusermount3_failure(status: ExitStatus, stderr: &str) -> io::Error {
    let trimmed = stderr.trim();
    if trimmed == "Device or resource busy" || trimmed.ends_with(": Device or resource busy") {
        return io::Error::from_raw_os_error(libc::EBUSY);
    }
    if trimmed.is_empty() {
        io::Error::other(format!("fusermount3 -u failed ({status})"))
    } else {
        io::Error::other(format!("fusermount3 -u failed ({status}): {trimmed}"))
    }
}

/// Given `fsid`s at the mount path before and after mounting, returns the single newly-added
/// `fsid` or `None` if zero or more than one new mount appeared.
#[cfg(any(target_os = "freebsd", target_os = "macos", test))]
fn diff_unique_fsid(before: &[[i32; 2]], after: &[[i32; 2]]) -> Option<[i32; 2]> {
    let mut added = after.iter().copied().filter(|id| !before.contains(id));
    let first = added.next()?;
    if added.next().is_some() {
        return None;
    }
    Some(first)
}

/// Whether `fstype` is FreeBSD `fusefs` (with or without a `.subtype` suffix from `subtype=`).
///
/// FreeBSD `sys/fs/fuse/fuse_vfsops.c` appends `.` + `subtype` to `f_fstypename` whenever
/// `subtype=` (populated from `MountOptions::fs_name`) is set.
#[cfg(any(target_os = "freebsd", test))]
fn is_freebsd_fuse_fstype(fstype: &[u8]) -> bool {
    fstype == b"fusefs" || fstype.starts_with(b"fusefs.")
}

/// Selects the single non-redacted FreeBSD FSID added at the mount path.
///
/// FreeBSD `getfsstat` redacts `f_fsid` to `[0, 0]` for unprivileged users (`PRIV_VFS_GENERATION`).
/// Accepting `[0, 0]` would make `unmount("FSID:0:0", MNT_BYFSID)` fail with `ENOENT` and look
/// like a confirmed external unmount while the mount remains attached.
// ponytail: FreeBSD unprivileged users (`vfs.usermount=1`) receive redacted `[0, 0]` FSIDs from
// `getfsstat` and fail closed to `Unknown`; restoring verified non-root cleanup on FreeBSD needs a
// privileged helper or kernel API that exposes a mount-instance identifier without `PRIV_VFS_GENERATION`.
#[cfg(any(target_os = "freebsd", test))]
fn select_freebsd_fsid(before: &[[i32; 2]], after: &[[i32; 2]]) -> Result<[i32; 2], &'static str> {
    let fsid =
        diff_unique_fsid(before, after).ok_or("cannot uniquely identify FreeBSD mount fsid")?;
    if fsid == [0, 0] {
        return Err("FreeBSD getfsstat returned redacted fsid [0, 0] for unprivileged user");
    }
    Ok(fsid)
}

/// Validates a FreeBSD post-mount FSID sample against the `/dev/fuse` connection.
///
/// Order matters: `after` (`getfsstat`) runs BEFORE `is_dead` (`kevent(EVFILT_READ)` checking
/// `EV_EOF`). Observing `!is_dead` after `after` proves our mount was still live during `after`
/// and could not have been unmounted and replaced before capture ran.
#[cfg(any(target_os = "freebsd", test))]
fn capture_freebsd_with(
    before: io::Result<Vec<[i32; 2]>>,
    after: impl FnOnce() -> io::Result<Vec<[i32; 2]>>,
    is_dead: impl FnOnce() -> io::Result<bool>,
) -> Result<[i32; 2], String> {
    let before = before.map_err(|err| format!("pre-mount getfsstat failed: {err}"))?;
    let after = after().map_err(|err| format!("post-mount getfsstat failed: {err}"))?;
    let dead = is_dead()
        .map_err(|err| format!("check FreeBSD fuse device during mount capture failed: {err}"))?;
    if dead {
        return Err("FreeBSD fuse device already reported dead during mount capture".into());
    }
    select_freebsd_fsid(&before, &after).map_err(str::to_owned)
}

/// Distilled FreeBSD `getfsstat(MNT_NOWAIT)` entry for portable unmount verification.
#[cfg(any(target_os = "freebsd", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct FreeBsdMountEntry {
    fstype: Vec<u8>,
    path: Vec<u8>,
    fsid: [i32; 2],
}

/// Verifies FreeBSD mount ownership before calling `unmount(MNT_BYFSID)`.
///
/// Order of checks matters: `snapshot` (`getfsstat(MNT_NOWAIT)`) MUST run BEFORE `is_dead`
/// (`kevent(EVFILT_READ)` checking `EV_EOF` for `fdata_get_dead`).
///
/// - FreeBSD `vfs_getnewfsid` (`sys/kern/vfs_subr.c`) allocates 16-bit recyclable FSIDs
///   (`uint16_t mntid_base`). Once `/dev/fuse` is dead or closed (`is_dead == true`), a matching
///   `fsid` at the original path can belong to a replacement `fusefs` mount B, and absence from
///   `MNT_NOWAIT` can hide an in-progress `dounmount` that later fails with `EBUSY`. Fail closed
///   without calling `unmount(MNT_BYFSID)`.
/// - Observing `!is_dead` AFTER `snapshot` proves `fuse_vfsop_unmount` has not run
///   `fdata_set_dead` and `dounmount` has not removed our `struct mount` from `mountlist`, so
///   `fsid` cannot have been recycled.
#[cfg(any(target_os = "freebsd", test))]
fn probe_freebsd_with(
    fsid: Option<[i32; 2]>,
    expected_path: &[u8],
    snapshot: impl FnOnce() -> io::Result<Vec<FreeBsdMountEntry>>,
    is_dead: impl FnOnce() -> io::Result<bool>,
) -> Result<[i32; 2], UnmountOutcome> {
    let Some(fsid) = fsid else {
        return Err(UnmountOutcome::UnknownOwnership {
            err: io::Error::other("FreeBSD mount fsid was not captured"),
            unverifiable_dead_conn: false,
        });
    };
    if fsid == [0, 0] {
        return Err(UnmountOutcome::UnknownOwnership {
            err: io::Error::other(
                "FreeBSD mount fsid is redacted ([0, 0]); cannot verify mount ownership",
            ),
            unverifiable_dead_conn: false,
        });
    }

    let mounts = match snapshot() {
        Ok(mounts) => mounts,
        Err(err) => {
            return Err(UnmountOutcome::UnknownOwnership {
                err: io::Error::other(format!("getfsstat failed: {err}")),
                unverifiable_dead_conn: false,
            });
        }
    };

    let dead = match is_dead() {
        Ok(dead) => dead,
        Err(err) => {
            return Err(UnmountOutcome::UnknownOwnership {
                err: io::Error::other(format!(
                    "cannot check FreeBSD fuse device state to verify mount ownership: {err}"
                )),
                unverifiable_dead_conn: false,
            });
        }
    };

    if dead {
        return Err(UnmountOutcome::UnknownOwnership {
            err: io::Error::other(
                "cannot verify FreeBSD mount ownership after device disconnect (16-bit fsid may be recycled)",
            ),
            unverifiable_dead_conn: true,
        });
    }

    let reused_elsewhere = mounts.iter().any(|entry| {
        entry.fsid == fsid
            && (!is_freebsd_fuse_fstype(&entry.fstype) || entry.path != expected_path)
    });
    if reused_elsewhere {
        return Err(UnmountOutcome::UnknownOwnership {
            err: io::Error::other(
                "FreeBSD mount fsid is now mounted at a different path or filesystem type",
            ),
            unverifiable_dead_conn: false,
        });
    }

    Ok(fsid)
}

/// Maps FreeBSD `unmount("FSID:...", MNT_BYFSID)` result to [`UnmountOutcome`].
#[cfg(any(target_os = "freebsd", test))]
fn classify_freebsd_unmount(res: io::Result<()>) -> UnmountOutcome {
    match res {
        Ok(()) => UnmountOutcome::Unmounted,
        Err(err) if err.raw_os_error() == Some(libc::ENOENT) => {
            UnmountOutcome::ConfirmedExternalUnmount
        }
        Err(err) => UnmountOutcome::Refused(err),
    }
}

/// Portable FreeBSD unmount sequence combining [`probe_freebsd_with`], closing `/dev/fuse`
/// (`before_unmount`, so `fuse_vfsop_unmount` skips waiting for `FUSE_DESTROY`), and
/// `unmount(MNT_BYFSID)`.
#[cfg(test)]
fn try_unmount_freebsd_with(
    fsid: Option<[i32; 2]>,
    expected_path: &[u8],
    snapshot: impl FnOnce() -> io::Result<Vec<FreeBsdMountEntry>>,
    is_dead: impl FnOnce() -> io::Result<bool>,
    before_unmount: impl FnOnce(),
    unmount_by_fsid: impl FnOnce([i32; 2]) -> io::Result<()>,
) -> UnmountOutcome {
    let fsid = match probe_freebsd_with(fsid, expected_path, snapshot, is_dead) {
        Ok(fsid) => fsid,
        Err(outcome) => return outcome,
    };
    before_unmount();
    classify_freebsd_unmount(unmount_by_fsid(fsid))
}

/// Distilled macOS `getfsstat(MNT_NOWAIT)` entry for portable unmount verification.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct MacOsMountEntry {
    path: Vec<u8>,
    fsid: [i32; 2],
}

/// macOS ownership decision logic, parameterized for unit testing on all platforms.
///
/// Order of checks matters: `snapshot` (`getfsstat(MNT_NOWAIT)`) MUST run BEFORE `is_dead`.
/// - XNU `getfsstat(MNT_NOWAIT)` iterates with `VFS_ITERATE_NOSKIP_UNMOUNT`, omitting only mounts
///   that have reached `MNT_LDEAD` or left `mountlist`, so absence of `fsid` from a complete
///   snapshot confirms external removal.
/// - XNU `vfs_getnewfsid` (`bsd/vfs/vfs_subr.c`) uses a 16-bit wrapping counter (`u_short
///   mntid_gen`), so when `fsid` is present, observing `!is_dead` AFTER `snapshot` is required to
///   prove our mount still owned `fsid` (and it was not recycled to a replacement mount B).
#[cfg(any(target_os = "macos", test))]
fn probe_macos_with(
    fsid: [i32; 2],
    expected_path: &[u8],
    snapshot: impl FnOnce() -> io::Result<Vec<MacOsMountEntry>>,
    is_dead: impl FnOnce() -> io::Result<bool>,
) -> MountProbe {
    let mounts = match snapshot() {
        Ok(m) => m,
        Err(err) => return MountProbe::unknown(format!("getfsstat failed: {err}")),
    };

    let present = mounts.iter().any(|entry| entry.fsid == fsid);
    if !present {
        return MountProbe::ConfirmedExternalUnmount;
    }

    match is_dead() {
        Ok(false) => {}
        Ok(true) => {
            return MountProbe::Unknown {
                reason: "cannot verify macFUSE mount ownership after device disconnect (16-bit fsid may be recycled)".into(),
                unverifiable_dead_conn: true,
            };
        }
        Err(err) => {
            return MountProbe::unknown(format!(
                "cannot check macFUSE device state to verify mount ownership: {err}"
            ));
        }
    }

    let topmost_at_path = mounts
        .iter()
        .rev()
        .find(|entry| entry.path == expected_path)
        .map(|entry| entry.fsid);

    if topmost_at_path == Some(fsid) {
        MountProbe::StillOurs
    } else {
        MountProbe::unknown("macFUSE mount is no longer the topmost mount at path")
    }
}

/// Outcome of inspecting `getfsstat` after `mount_macfuse` exited with an error.
///
/// Ownership and error reporting stay separate on every branch: neither branch authorizes
/// `unmount(2)`, and both preserve the original `io::Error` (including its raw OS error and
/// `ErrorKind`) for the caller.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug)]
enum MacOsHelperFailureCheck {
    NotMounted {
        helper_err: io::Error,
    },
    Unknown {
        reason: String,
        helper_err: io::Error,
    },
}

/// When `mount_macfuse` exits with an error, confirms whether zero new mounts appeared at the path
/// while preserving `helper_err` on every branch.
#[cfg(any(target_os = "macos", test))]
fn classify_macos_helper_failure(
    before: &[[i32; 2]],
    after: io::Result<Vec<[i32; 2]>>,
    helper_err: io::Error,
) -> MacOsHelperFailureCheck {
    match after {
        Ok(after) if !after.iter().any(|id| !before.contains(id)) => {
            MacOsHelperFailureCheck::NotMounted { helper_err }
        }
        Ok(_) => MacOsHelperFailureCheck::Unknown {
            reason: format!(
                "mount_macfuse failed ({helper_err}), but a new FUSE mount appeared at the path"
            ),
            helper_err,
        },
        Err(err) => MacOsHelperFailureCheck::Unknown {
            reason: format!(
                "mount_macfuse failed ({helper_err}) and getfsstat could not verify the path: {err}"
            ),
            helper_err,
        },
    }
}

// ---------------------------------------------------------------------------
// Linux implementation
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::CString;
    #[cfg(feature = "unprivileged")]
    use std::ffi::OsStr;
    use std::io::{self, Read};
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use tracing::warn;

    #[cfg(feature = "unprivileged")]
    use super::classify_fusermount3_failure;
    use super::{
        LinuxIdentity, LinuxPathStat, LinuxPreMount, LinuxStatStrategy, MountProbe,
        UnmountConnection, UnmountOutcome, capture_linux_with, lookup_mountinfo_path,
        mountinfo_capture_stat, mountinfo_pre_mount_stat, mountinfo_probe_stat,
        parse_fdinfo_fuse_connection, parse_fdinfo_mnt_id, parse_mountinfo_dev_for_mnt_id,
        probe_linux_with, read_consistent_mountinfo_with, select_linux_pre_mount_with,
        stat_linux_capture_with, thread_mountinfo_path,
    };
    #[cfg(feature = "unprivileged")]
    use crate::find_fusermount3;
    use crate::raw::connection::FuseConnection;

    // Linux v5.8 `include/uapi/linux/stat.h`: `STATX_MNT_ID`.
    const STATX_MNT_ID: libc::c_uint = 0x0000_1000;
    // Linux v6.8 `include/uapi/linux/stat.h`: `STATX_MNT_ID_UNIQUE` (absent in libc 0.2.186).
    const STATX_MNT_ID_UNIQUE: libc::c_uint = 0x0000_4000;

    // Linux v6.8 `include/uapi/asm-generic/unistd.h` & `arch/x86/entry/syscalls/syscall_{32,64}.tbl`:
    // `statmount` is syscall 457 on these architectures; other architectures return `ENOSYS`
    // and fail closed to `MountProbe::Unknown`.
    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "riscv32"
    ))]
    const SYS_STATMOUNT: libc::c_long = 457;

    // Linux v6.8 `include/uapi/linux/mount.h`: `MNT_ID_REQ_SIZE_VER0 = 24`.
    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "riscv32"
    ))]
    const MNT_ID_REQ_SIZE_VER0: u32 = 24;

    /// Linux v6.8 `include/uapi/linux/mount.h`: `struct mnt_id_req`.
    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "riscv32"
    ))]
    #[repr(C)]
    struct MntIdReq {
        size: u32,
        spare: u32,
        mnt_id: u64,
        param: u64,
    }

    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "riscv32"
    ))]
    const _: () = assert!(size_of::<MntIdReq>() == MNT_ID_REQ_SIZE_VER0 as usize);

    #[derive(Debug)]
    pub(super) struct LinuxMount {
        path: PathBuf,
        #[cfg(feature = "unprivileged")]
        unprivileged: bool,
        strategy: LinuxStatStrategy,
        identity: Option<LinuxIdentity>,
    }

    impl LinuxMount {
        pub(super) fn path(&self) -> &Path {
            &self.path
        }

        pub(super) fn capture(
            canonical_path: PathBuf,
            pre_mount: LinuxPreMount,
            fuse_fd: BorrowedFd<'_>,
            unprivileged: bool,
        ) -> Self {
            let mut strategy = pre_mount.strategy;
            let identity = match capture_linux_with(
                pre_mount.dev,
                || {
                    let (ps, used) = stat_mount_path_for_capture(&canonical_path, pre_mount)?;
                    strategy = used;
                    Ok(ps)
                },
                || read_fdinfo_fuse_connection(fuse_fd),
                || poll_has_err(fuse_fd),
            ) {
                Ok(id) => Some(id),
                Err(reason) => {
                    warn!(
                        path = %canonical_path.display(),
                        %reason,
                        "failed to bind mount identity to fuse connection; teardown will refuse to unmount"
                    );
                    None
                }
            };
            #[cfg(not(feature = "unprivileged"))]
            let _ = unprivileged;

            Self {
                path: canonical_path,
                #[cfg(feature = "unprivileged")]
                unprivileged,
                strategy,
                identity,
            }
        }

        fn probe(&self, fuse_fd: Option<BorrowedFd<'_>>) -> MountProbe {
            probe_linux_with(
                self.identity,
                || stat_mount_path(&self.path, self.strategy),
                || match fuse_fd {
                    Some(fd) => poll_has_err(fd),
                    None => Ok(true),
                },
                statmount_exists,
            )
        }

        fn probe_initial(&self, conn: &mut UnmountConnection) -> MountProbe {
            let live = conn.take_for_probe();
            let fuse_fd = live.as_deref().and_then(FuseConnection::as_fd_opt);
            self.probe(fuse_fd)
        }

        fn probe_with_conn(&self, conn: &UnmountConnection) -> MountProbe {
            let live = conn.upgrade_for_reprobe();
            let fuse_fd = live.as_deref().and_then(FuseConnection::as_fd_opt);
            self.probe(fuse_fd)
        }

        pub(super) fn rollback_failed_direct_mount(&self, fuse_fd: Arc<OwnedFd>) {
            let probe = self.probe(Some(fuse_fd.as_fd()));
            drop(fuse_fd);
            match probe {
                MountProbe::StillOurs => {
                    if let Err(err) = nix::mount::umount2(
                        &self.path,
                        nix::mount::MntFlags::UMOUNT_NOFOLLOW | nix::mount::MntFlags::MNT_DETACH,
                    ) {
                        warn!(
                            path = %self.path.display(),
                            %err,
                            "unmount after failed direct connection setup failed"
                        );
                    }
                }
                MountProbe::ConfirmedExternalUnmount => {}
                MountProbe::Unknown { reason, .. } => {
                    warn!(
                        path = %self.path.display(),
                        %reason,
                        "skipping rollback unmount after failed direct setup; mount ownership could not be verified"
                    );
                }
            }
        }

        pub(super) fn try_unmount(&self, mut conn: UnmountConnection) -> UnmountOutcome {
            match self.probe_initial(&mut conn) {
                MountProbe::ConfirmedExternalUnmount => {
                    return UnmountOutcome::ConfirmedExternalUnmount;
                }
                MountProbe::Unknown {
                    reason,
                    unverifiable_dead_conn,
                } => {
                    return UnmountOutcome::UnknownOwnership {
                        err: io::Error::other(reason),
                        unverifiable_dead_conn,
                    };
                }
                MountProbe::StillOurs => {}
            }

            #[cfg(feature = "unprivileged")]
            if self.unprivileged {
                return self.unmount_fusermount3(&conn);
            }

            self.unmount_direct(&conn)
        }

        fn unmount_direct(&self, conn: &UnmountConnection) -> UnmountOutcome {
            let c_path = match CString::new(self.path.as_os_str().as_bytes()) {
                Ok(p) => p,
                Err(err) => {
                    return UnmountOutcome::Refused(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("mount path contains NUL byte: {err}"),
                    ));
                }
            };

            // SAFETY: `c_path` is a valid NUL-terminated path string.
            let res = unsafe { libc::umount2(c_path.as_ptr(), libc::UMOUNT_NOFOLLOW) };
            if res == 0 {
                return UnmountOutcome::Unmounted;
            }

            let err = io::Error::last_os_error();
            if matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOENT))
                && self.probe_with_conn(conn) == MountProbe::ConfirmedExternalUnmount
            {
                return UnmountOutcome::ConfirmedExternalUnmount;
            }
            UnmountOutcome::Refused(err)
        }

        #[cfg(feature = "unprivileged")]
        fn unmount_fusermount3(&self, conn: &UnmountConnection) -> UnmountOutcome {
            let binary = match find_fusermount3() {
                Ok(b) => b,
                Err(err) => return UnmountOutcome::Refused(err),
            };

            let output = match std::process::Command::new(binary)
                .env("LC_ALL", "C")
                .args([OsStr::new("-u"), OsStr::new("--"), self.path.as_os_str()])
                .output()
            {
                Ok(output) => output,
                Err(err) => return UnmountOutcome::Refused(err),
            };

            if output.status.success() {
                return UnmountOutcome::Unmounted;
            }

            let stderr = String::from_utf8_lossy(&output.stderr);
            let classified = classify_fusermount3_failure(output.status, &stderr);
            if classified.raw_os_error() != Some(libc::EBUSY)
                && self.probe_with_conn(conn) == MountProbe::ConfirmedExternalUnmount
            {
                return UnmountOutcome::ConfirmedExternalUnmount;
            }
            UnmountOutcome::Refused(classified)
        }
    }

    pub(super) fn snapshot_pre_mount(canonical_path: &Path) -> io::Result<LinuxPreMount> {
        let opath_fd = open_opath_nofollow(canonical_path)?;
        let raw_fd = opath_fd.as_raw_fd();
        let (ps, strategy) = select_linux_pre_mount_with(
            || stat_opath_via_statx(raw_fd),
            || stat_opath_via_fdinfo_mountinfo(raw_fd),
            || {
                let mountinfo = read_mountinfo()?;
                mountinfo_pre_mount_stat(
                    lookup_mountinfo_path(&mountinfo, canonical_path.as_os_str().as_bytes()),
                    || fstat_dev(opath_fd.as_fd()),
                )
            },
        )?;
        drop(opath_fd);
        Ok(LinuxPreMount {
            dev: ps.dev,
            strategy,
            covering_mnt_id: match strategy {
                LinuxStatStrategy::MountinfoPath => ps.legacy_mount_id,
                LinuxStatStrategy::Statx | LinuxStatStrategy::FdinfoMountinfo => None,
            },
        })
    }

    fn read_fdinfo_fuse_connection(fd: BorrowedFd<'_>) -> Option<u32> {
        let path = format!("/proc/self/fdinfo/{}", fd.as_raw_fd());
        let content = std::fs::read(path).ok()?;
        parse_fdinfo_fuse_connection(&content)
    }

    fn open_opath_nofollow(path: &Path) -> io::Result<OwnedFd> {
        let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("mount path contains NUL byte: {err}"),
            )
        })?;

        loop {
            // SAFETY: `c_path` is NUL-terminated. `O_PATH` opens a path reference without
            // requesting FUSE_OPEN or FUSE_GETATTR.
            let raw_fd = unsafe {
                libc::open(
                    c_path.as_ptr(),
                    libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw_fd < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(err);
            }
            // SAFETY: `raw_fd` was just returned by `open` and is owned exclusively here.
            return Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) });
        }
    }

    fn stat_opath_via_statx(raw_fd: libc::c_int) -> io::Result<LinuxPathStat> {
        let flags = libc::AT_EMPTY_PATH | libc::AT_STATX_DONT_SYNC;
        let stx = do_statx(raw_fd, flags, STATX_MNT_ID_UNIQUE | STATX_MNT_ID)?;

        let (unique_mount_id, legacy_mount_id) = if (stx.stx_mask & STATX_MNT_ID_UNIQUE) != 0 {
            (Some(stx.stx_mnt_id), None)
        } else if (stx.stx_mask & STATX_MNT_ID) != 0 {
            (None, Some(stx.stx_mnt_id))
        } else {
            (None, None)
        };

        Ok(LinuxPathStat {
            dev: (stx.stx_dev_major, stx.stx_dev_minor),
            unique_mount_id,
            legacy_mount_id,
        })
    }

    /// Reads `mnt_id` from `/proc/self/fdinfo/<raw_fd>` and looks up its `major:minor` in
    /// `/proc/self/mountinfo`. Both read kernel VFS/mount tables directly as raw bytes without
    /// invoking `FUSE_GETATTR`, so this never deadlocks before `FUSE_INIT` on Linux 3.15–5.7 and
    /// is unaffected by non-UTF-8 pathnames on unrelated mounts.
    fn stat_opath_via_fdinfo_mountinfo(raw_fd: libc::c_int) -> io::Result<LinuxPathStat> {
        let fdinfo_path = format!("/proc/self/fdinfo/{raw_fd}");
        let fdinfo = std::fs::read(&fdinfo_path)?;
        let mnt_id = parse_fdinfo_mnt_id(&fdinfo)
            .ok_or_else(|| io::Error::other(format!("no mnt_id field in {fdinfo_path}")))?;
        let dev = read_mountinfo_dev_for_mnt_id(mnt_id)?;
        Ok(LinuxPathStat {
            dev,
            unique_mount_id: None,
            legacy_mount_id: Some(mnt_id),
        })
    }

    /// Number of attempts to read a `mountinfo` table that did not change during the read, or that
    /// contains a wanted row.
    const MOUNTINFO_READ_ATTEMPTS: usize = 8;

    /// Procfs path of the calling thread's `mountinfo`, or `None` when it cannot be named safely.
    /// See [`thread_mountinfo_path`].
    fn thread_mountinfo() -> Option<String> {
        let has_thread_self = Path::new("/proc/thread-self/mountinfo").exists();
        let procfs_pid = std::fs::read_link("/proc/self")
            .ok()
            .and_then(|link| link.to_str()?.parse::<u32>().ok());
        // SAFETY: `SYS_gettid` takes no arguments and cannot fail. It is called through
        // `syscall` because the glibc `gettid` wrapper needs glibc 2.30.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) };
        thread_mountinfo_path(has_thread_self, procfs_pid, std::process::id(), tid)
    }

    /// Reads the calling thread's `mountinfo` and returns it only if the mount namespace did not
    /// change while it was read and visible parent/child mount points are mutually consistent.
    /// Used to resolve a pathname, which needs the whole table.
    ///
    /// Fails closed when the calling thread's own `mountinfo` path cannot be named (for example a
    /// non-leader thread on Linux < 3.17 with `/proc` from another PID namespace), so pathname
    /// ownership checks never read the thread-group leader's mount namespace or root.
    ///
    /// Before Linux 5.8 (commit `9f6c61f96f`), each `read` resumes the mount list by index, so a
    /// mount removed between two `read` calls can make the next row be skipped. Linux
    /// `mounts_poll` reports `POLLERR | POLLPRI` when the namespace event counter changed since
    /// `open`. Directory renames do not bump that counter, so [`MountinfoTable::parse`] also
    /// rejects snapshots whose visible parent/child mount points conflict, triggering a retry.
    fn read_mountinfo() -> io::Result<Vec<u8>> {
        let path = thread_mountinfo().ok_or_else(|| {
            io::Error::other(
                "cannot locate calling thread's mountinfo across mismatched /proc PID namespace",
            )
        })?;
        read_consistent_mountinfo_with(MOUNTINFO_READ_ATTEMPTS, || {
            let mut file = std::fs::File::open(&path)?;
            let mut content = Vec::new();
            file.read_to_end(&mut content)?;
            let changed = mount_table_changed(file.as_fd())?;
            Ok((content, changed))
        })
    }

    /// Finds `major:minor` for `mnt_id` in the calling thread's `mountinfo`.
    ///
    /// Needs no quiet table: the caller's `O_PATH` descriptor pins `mnt_id`, and the kernel prints
    /// each row in one `show_mountinfo` call, so a torn read can drop the row but never corrupt
    /// it. A missing row is retried. Falling back to `/proc/self/mountinfo` when the thread path
    /// cannot be named is safe here because `mnt_id` is globally unique across all live mount
    /// namespaces (`mnt_id_ida` in Linux `fs/namespace.c`); if the leader is in another mount
    /// namespace, the lookup simply fails closed as not found.
    fn read_mountinfo_dev_for_mnt_id(mnt_id: u64) -> io::Result<(u32, u32)> {
        let path = thread_mountinfo().unwrap_or_else(|| "/proc/self/mountinfo".to_owned());
        for _ in 0..MOUNTINFO_READ_ATTEMPTS {
            let content = std::fs::read(&path)?;
            if let Some(dev) = parse_mountinfo_dev_for_mnt_id(&content, mnt_id) {
                return Ok(dev);
            }
        }
        Err(io::Error::other(format!(
            "mnt_id {mnt_id} not found in {path}"
        )))
    }

    /// Returns whether the mount namespace changed since `mountinfo` was opened.
    fn mount_table_changed(fd: BorrowedFd<'_>) -> io::Result<bool> {
        loop {
            let mut pfd = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLPRI,
                revents: 0,
            };
            // SAFETY: `pfd` points to one valid `pollfd` struct; timeout 0 is non-blocking.
            let res = unsafe { libc::poll(&mut pfd, 1, 0) };
            if res < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(err);
            }
            return Ok(pfd.revents & (libc::POLLERR | libc::POLLPRI) != 0);
        }
    }

    /// `st_dev` of the unmounted target directory through its `O_PATH` descriptor (Linux >= 3.6).
    fn fstat_dev(fd: BorrowedFd<'_>) -> io::Result<(u32, u32)> {
        let st = nix::sys::stat::fstat(fd)?;
        let major = u32::try_from(nix::sys::stat::major(st.st_dev))
            .map_err(|_| io::Error::other("device major number does not fit in u32"))?;
        let minor = u32::try_from(nix::sys::stat::minor(st.st_dev))
            .map_err(|_| io::Error::other("device minor number does not fit in u32"))?;
        Ok((major, minor))
    }

    /// Queries `(dev, mount_id)` using the pre-mount strategy. `Statx` and `FdinfoMountinfo` open
    /// `path` once with `O_PATH | O_NOFOLLOW | O_CLOEXEC`, so the `EACCES` fallback from `statx`
    /// to fdinfo samples the same mount, and close the descriptor before returning.
    /// `MountinfoPath` opens nothing.
    fn stat_mount_path_for_capture(
        path: &Path,
        pre_mount: LinuxPreMount,
    ) -> io::Result<(LinuxPathStat, LinuxStatStrategy)> {
        let mountinfo_capture = || {
            let mountinfo = read_mountinfo()?;
            mountinfo_capture_stat(
                lookup_mountinfo_path(&mountinfo, path.as_os_str().as_bytes()),
                pre_mount.covering_mnt_id,
            )
        };
        if pre_mount.strategy == LinuxStatStrategy::MountinfoPath {
            return stat_linux_capture_with(
                pre_mount.strategy,
                || Err(io::Error::other("statx is not used with MountinfoPath")),
                || Err(io::Error::other("fdinfo is not used with MountinfoPath")),
                mountinfo_capture,
            );
        }

        let opath_fd = open_opath_nofollow(path)?;
        let raw_fd = opath_fd.as_raw_fd();
        let res = stat_linux_capture_with(
            pre_mount.strategy,
            || stat_opath_via_statx(raw_fd),
            || stat_opath_via_fdinfo_mountinfo(raw_fd),
            mountinfo_capture,
        );
        drop(opath_fd);
        res
    }

    /// Queries `(dev, mount_id)` using `strategy` (sending no FUSE request on any supported
    /// kernel), closing any temporary `O_PATH` descriptor before returning so the mount is never
    /// pinned.
    fn stat_mount_path(path: &Path, strategy: LinuxStatStrategy) -> io::Result<LinuxPathStat> {
        match strategy {
            LinuxStatStrategy::Statx => {
                let opath_fd = open_opath_nofollow(path)?;
                stat_opath_via_statx(opath_fd.as_raw_fd())
            }
            LinuxStatStrategy::FdinfoMountinfo => {
                let opath_fd = open_opath_nofollow(path)?;
                stat_opath_via_fdinfo_mountinfo(opath_fd.as_raw_fd())
            }
            LinuxStatStrategy::MountinfoPath => {
                let mountinfo = read_mountinfo()?;
                mountinfo_probe_stat(lookup_mountinfo_path(
                    &mountinfo,
                    path.as_os_str().as_bytes(),
                ))
            }
        }
    }

    fn do_statx(
        fd: libc::c_int,
        flags: libc::c_int,
        mask: libc::c_uint,
    ) -> io::Result<libc::statx> {
        // SAFETY: `libc::statx` is a C POD struct where an all-zero bit pattern is valid.
        let mut stx: libc::statx = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is a valid open descriptor, `c""` is a valid NUL-terminated empty path
        // for `AT_EMPTY_PATH`, and `stx` is a valid writable `libc::statx` buffer.
        let res = unsafe { libc::statx(fd, c"".as_ptr(), flags, mask, &mut stx) };
        if res < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(stx)
    }

    fn poll_has_err(fd: BorrowedFd<'_>) -> io::Result<bool> {
        loop {
            let mut pfd = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: 0,
                revents: 0,
            };
            // SAFETY: `pfd` points to one valid `pollfd` struct; timeout 0 is non-blocking.
            let res = unsafe { libc::poll(&mut pfd, 1, 0) };
            if res < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(err);
            }
            return Ok((pfd.revents & libc::POLLERR) != 0);
        }
    }

    /// Queries `statmount(2)` for `unique_mount_id`.
    /// Returns `Ok(())` if the mount still exists, `Err(ENOENT)` if it was unmounted, or another
    /// OS error (for example `ENOSYS` on Linux < 6.8 or `EPERM` under seccomp).
    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "riscv32"
    ))]
    fn statmount_exists(unique_mount_id: u64) -> io::Result<()> {
        let req = MntIdReq {
            size: MNT_ID_REQ_SIZE_VER0,
            spare: 0,
            mnt_id: unique_mount_id,
            param: 0,
        };
        // 512 bytes is well above Linux v6.8 `sizeof(struct statmount)` (128 bytes) when no
        // variable-length string fields are requested (`param == 0`).
        let mut buf = [0u64; 64];
        // SAFETY: `req` is initialized per Linux v6.8 `struct mnt_id_req` (`size = 24`) and
        // `buf` is a valid writable buffer of `size_of_val(&buf)` bytes.
        let res = unsafe {
            libc::syscall(
                SYS_STATMOUNT,
                &req as *const MntIdReq,
                buf.as_mut_ptr(),
                size_of_val(&buf),
                0 as libc::c_uint,
            )
        };
        if res < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "riscv32"
    )))]
    fn statmount_exists(_unique_mount_id: u64) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::ENOSYS))
    }

    #[cfg(test)]
    mod tests {
        use super::super::MountinfoLookup;
        use super::*;

        /// On the running kernel, the `mountinfo` walk must find the same mount as `statx`
        /// (Linux >= 5.8) or fdinfo (Linux >= 3.15) for real directories.
        #[test]
        fn mountinfo_walk_matches_kernel_mount_id() {
            let mountinfo = read_mountinfo().expect("read this thread's mountinfo");
            for dir in [
                Path::new("/"),
                &std::env::temp_dir(),
                &std::env::current_dir().unwrap(),
            ] {
                let canonical = std::fs::canonicalize(dir).unwrap();
                let opath_fd = open_opath_nofollow(&canonical).unwrap();
                let raw_fd = opath_fd.as_raw_fd();
                let kernel = match stat_opath_via_statx(raw_fd) {
                    Ok(ps) if ps.legacy_mount_id.is_some() => ps.legacy_mount_id,
                    _ => match stat_opath_via_fdinfo_mountinfo(raw_fd) {
                        Ok(ps) => ps.legacy_mount_id,
                        // Linux < 3.15: nothing to compare against.
                        Err(_) => return,
                    },
                };
                let walked =
                    match lookup_mountinfo_path(&mountinfo, canonical.as_os_str().as_bytes()) {
                        MountinfoLookup::Found(mount) => Some(mount.mnt_id),
                        other => panic!("{}: unexpected lookup {other:?}", canonical.display()),
                    };
                assert_eq!(walked, kernel, "{}", canonical.display());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// FreeBSD implementation
// ---------------------------------------------------------------------------

#[cfg(target_os = "freebsd")]
mod freebsd {
    use std::ffi::{CStr, CString, OsStr};
    use std::io;
    use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use tracing::warn;

    use super::{
        FreeBsdMountEntry, UnmountConnection, UnmountOutcome, capture_freebsd_with,
        classify_freebsd_unmount, is_freebsd_fuse_fstype, probe_freebsd_with,
    };
    use crate::raw::connection::FuseConnection;

    const _: () = assert!(size_of::<libc::fsid_t>() == size_of::<[i32; 2]>());

    #[derive(Debug)]
    pub(super) struct FreeBsdMount {
        path: PathBuf,
        fsid: Option<[i32; 2]>,
        probe_kq: FreeBsdProbeKqueue,
    }

    impl FreeBsdMount {
        pub(super) fn path(&self) -> &Path {
            &self.path
        }

        pub(super) fn capture(
            canonical_path: PathBuf,
            before_fsids: io::Result<Vec<[i32; 2]>>,
            fuse_fd: BorrowedFd<'_>,
            probe_kq: FreeBsdProbeKqueue,
        ) -> Self {
            let fsid = match capture_freebsd_with(
                before_fsids,
                || snapshot_fsids(&canonical_path),
                || probe_kq.is_dead(fuse_fd),
            ) {
                Ok(fsid) => Some(fsid),
                Err(reason) => {
                    warn!(
                        path = %canonical_path.display(),
                        %reason,
                        "cannot verify FreeBSD mount fsid; teardown will refuse to unmount"
                    );
                    None
                }
            };
            Self {
                path: canonical_path,
                fsid,
                probe_kq,
            }
        }

        pub(super) fn try_unmount(&self, mut conn: UnmountConnection) -> UnmountOutcome {
            let fsid = {
                let live = conn.take_for_probe();
                match probe_freebsd_with(
                    self.fsid,
                    self.path.as_os_str().as_bytes(),
                    || {
                        all_mounts().map(|mounts| {
                            mounts
                                .into_iter()
                                .map(|entry| FreeBsdMountEntry {
                                    fstype: cstr_bytes(&entry.f_fstypename).to_vec(),
                                    path: cstr_bytes(&entry.f_mntonname).to_vec(),
                                    fsid: fsid_val(entry.f_fsid),
                                })
                                .collect()
                        })
                    },
                    || match live.as_deref().and_then(FuseConnection::as_fd_opt) {
                        Some(fd) => self.probe_kq.is_dead(fd),
                        None => Ok(true),
                    },
                ) {
                    Ok(fsid) => fsid,
                    Err(outcome) => return outcome,
                }
            };

            // Drop our connection handle before `unmount(MNT_BYFSID)`:
            // - For `Live`, only the `Weak` drops so `Session` stays live on `EBUSY`, replies to
            //   `FUSE_DESTROY` after `destroy`, and closes `/dev/fuse` immediately afterward as
            //   fallback.
            // - For `Owned`, dropping the `Arc` closes `/dev/fuse` so `fdata_dtor` marks the
            //   session dead and `fuse_vfsop_unmount` skips waiting `daemon_timeout`.
            drop(conn);

            classify_freebsd_unmount(unmount_by_fsid(fsid))
        }
    }

    /// Reserved `FD_CLOEXEC` kqueue reused for FreeBSD `/dev/fuse` liveness probes across capture
    /// and teardown so `RLIMIT_KQUEUES` exhaustion fails before `nmount(2)`.
    #[derive(Debug)]
    pub(crate) struct FreeBsdProbeKqueue(OwnedFd);

    impl FreeBsdProbeKqueue {
        pub(crate) fn new() -> io::Result<Self> {
            // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
            let kq_raw = unsafe { libc::kqueue() };
            if kq_raw < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `kq_raw` was just returned by `kqueue()` and is owned exclusively here.
            let kq = unsafe { OwnedFd::from_raw_fd(kq_raw) };
            // SAFETY: `kq` is a valid open descriptor; setting `FD_CLOEXEC` avoids fd inheritance.
            let flags = unsafe { libc::fcntl(kq.as_raw_fd(), libc::F_GETFD) };
            if flags < 0
                || unsafe { libc::fcntl(kq.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC) }
                    < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(kq))
        }

        /// Checks whether a FreeBSD `/dev/fuse` descriptor has `fdata_get_dead` set via a
        /// non-blocking `kevent(EVFILT_READ)` on this reserved kqueue.
        ///
        /// FreeBSD `sys/fs/fuse/fuse_device.c` (`fuse_device_filt_read`) sets `EV_EOF` (with
        /// `fflags = ENODEV`) iff `fdata_get_dead(data)` is true, even when messages remain queued.
        pub(super) fn is_dead(&self, fd: BorrowedFd<'_>) -> io::Result<bool> {
            let ident = usize::try_from(fd.as_raw_fd())
                .map_err(|_| io::Error::from_raw_os_error(libc::EBADF))?;

            // SAFETY: `libc::kevent` is a C POD struct where an all-zero bit pattern is valid.
            let mut change: libc::kevent = unsafe { std::mem::zeroed() };
            change.ident = ident;
            change.filter = libc::EVFILT_READ;
            change.flags = libc::EV_ADD | libc::EV_ONESHOT;

            let timeout = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            loop {
                // SAFETY: `libc::kevent` is a C POD struct where an all-zero bit pattern is valid.
                let mut event: libc::kevent = unsafe { std::mem::zeroed() };
                // SAFETY: `self.0` is valid, `change`/`event` each point to one `libc::kevent`,
                // and `timeout` is a valid zero-duration `timespec`.
                let res = unsafe {
                    libc::kevent(self.0.as_raw_fd(), &change, 1, &mut event, 1, &timeout)
                };
                if res < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    self.delete_read_knote(ident);
                    return Err(err);
                }
                if res == 0 {
                    // `EV_ONESHOT` did not fire, so detach the knote to avoid leaving it attached
                    // to `data->ks_rsel.si_note` between probes.
                    self.delete_read_knote(ident);
                    return Ok(false);
                }
                if (event.flags & libc::EV_ERROR) != 0 {
                    let errno = i32::try_from(event.data).unwrap_or(libc::EIO);
                    return Err(io::Error::from_raw_os_error(errno));
                }
                return Ok((event.flags & libc::EV_EOF) != 0);
            }
        }

        fn delete_read_knote(&self, ident: usize) {
            // SAFETY: `libc::kevent` is a C POD struct where an all-zero bit pattern is valid.
            let mut delete: libc::kevent = unsafe { std::mem::zeroed() };
            delete.ident = ident;
            delete.filter = libc::EVFILT_READ;
            delete.flags = libc::EV_DELETE;
            loop {
                // SAFETY: `self.0` is valid and `delete` points to one `libc::kevent`.
                let res = unsafe {
                    libc::kevent(
                        self.0.as_raw_fd(),
                        &delete,
                        1,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null(),
                    )
                };
                if res < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return;
            }
        }
    }

    fn unmount_by_fsid(fsid: [i32; 2]) -> io::Result<()> {
        let target = format!("FSID:{}:{}", fsid[0], fsid[1]);
        let c_target = CString::new(target).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid FSID target: {err}"),
            )
        })?;

        // SAFETY: `c_target` is a NUL-terminated `"FSID:val0:val1"` string as documented by
        // FreeBSD `unmount(2)` for `MNT_BYFSID`.
        let res = unsafe { libc::unmount(c_target.as_ptr(), libc::MNT_BYFSID) };
        if res == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub(super) fn snapshot_fsids(canonical_path: &Path) -> io::Result<Vec<[i32; 2]>> {
        let mounts = all_mounts()?;
        Ok(mounts
            .into_iter()
            .filter(|entry| {
                is_freebsd_fuse_fstype(cstr_bytes(&entry.f_fstypename))
                    && OsStr::from_bytes(cstr_bytes(&entry.f_mntonname))
                        == canonical_path.as_os_str()
            })
            .map(|entry| fsid_val(entry.f_fsid))
            .collect())
    }

    fn all_mounts() -> io::Result<Vec<libc::statfs>> {
        const MAX_ATTEMPTS: usize = 3;
        let mut extra = 8usize;

        for _ in 0..MAX_ATTEMPTS {
            let count = loop {
                // SAFETY: `getfsstat(NULL, 0, MNT_NOWAIT)` queries the mount count without
                // blocking on filesystem callbacks.
                let res = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
                if res < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return Err(err);
                }
                break res;
            };

            let capacity = usize::try_from(count).unwrap_or(0).saturating_add(extra);
            // SAFETY: `libc::statfs` is a C POD struct where an all-zero bit pattern is valid.
            let mut entries: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; capacity];
            let byte_len = entries
                .len()
                .checked_mul(size_of::<libc::statfs>())
                .and_then(|n| libc::c_long::try_from(n).ok())
                .ok_or_else(|| io::Error::other("getfsstat buffer size overflow"))?;

            let n = loop {
                // SAFETY: `entries` has `byte_len` writable bytes of `libc::statfs`.
                let res =
                    unsafe { libc::getfsstat(entries.as_mut_ptr(), byte_len, libc::MNT_NOWAIT) };
                if res < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return Err(err);
                }
                break res;
            };
            let n = usize::try_from(n).unwrap_or(0);
            if n < entries.len() {
                entries.truncate(n);
                return Ok(entries);
            }
            extra = extra.saturating_mul(2);
        }

        Err(io::Error::other(
            "getfsstat buffer filled; mount list may be incomplete",
        ))
    }

    fn fsid_val(fsid: libc::fsid_t) -> [i32; 2] {
        // SAFETY: `libc::fsid_t` on FreeBSD is `#[repr(C)]` containing `[i32; 2]` (asserted above).
        unsafe { std::mem::transmute::<libc::fsid_t, [i32; 2]>(fsid) }
    }

    fn cstr_bytes(buf: &[libc::c_char]) -> &[u8] {
        // SAFETY: `getfsstat` populates `f_fstypename` and `f_mntonname` as NUL-terminated C
        // strings; we fall back to the full slice if no NUL is found.
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len()) };
        CStr::from_bytes_until_nul(bytes)
            .map(CStr::to_bytes)
            .unwrap_or(bytes)
    }
}

// ---------------------------------------------------------------------------
// macOS implementation
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CStr, OsStr};
    use std::io;
    use std::os::fd::{AsRawFd, BorrowedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, PoisonError, Weak};
    use std::time::Duration;

    use nix::mount::{self, MntFlags};
    use tracing::warn;

    use super::{
        MacOsHelperFailureCheck, MacOsMountEntry, MountProbe, UnmountConnection, UnmountOutcome,
        classify_macos_helper_failure, diff_unique_fsid, probe_macos_with,
    };
    use crate::raw::connection::{FuseConnection, Slot, wait_slot_timeout};

    const _: () = assert!(size_of::<libc::fsid_t>() == size_of::<[i32; 2]>());

    #[derive(Debug)]
    pub(crate) enum MacOsCapturedIdentity {
        Established([i32; 2]),
        ConfirmedNotMounted {
            helper_err: io::Error,
        },
        Unknown {
            reason: String,
            helper_err: Option<io::Error>,
        },
    }

    impl MacOsCapturedIdentity {
        fn unknown(reason: impl Into<String>) -> Self {
            Self::Unknown {
                reason: reason.into(),
                helper_err: None,
            }
        }
    }

    #[derive(Debug)]
    pub(super) enum MacOsIdentity {
        Pending,
        Established([i32; 2]),
        /// `helper_err` is taken on the first `try_unmount` so its original `raw_os_error()` and
        /// `ErrorKind` reach the caller; `fallback_msg` backs any repeat inspection.
        ConfirmedNotMounted {
            helper_err: Option<io::Error>,
            fallback_msg: String,
        },
        Unknown {
            reason: String,
            helper_err: Option<io::Error>,
        },
    }

    impl MacOsIdentity {
        fn from_captured(captured: MacOsCapturedIdentity) -> Self {
            match captured {
                MacOsCapturedIdentity::Established(fsid) => Self::Established(fsid),
                MacOsCapturedIdentity::ConfirmedNotMounted { helper_err } => {
                    let fallback_msg = helper_err.to_string();
                    Self::ConfirmedNotMounted {
                        helper_err: Some(helper_err),
                        fallback_msg,
                    }
                }
                MacOsCapturedIdentity::Unknown { reason, helper_err } => {
                    Self::Unknown { reason, helper_err }
                }
            }
        }
    }

    #[derive(Debug)]
    pub(super) enum MacOsResolution {
        StillOurs([i32; 2]),
        Probe(MountProbe),
        HelperFailedNotMounted(io::Error),
        UnknownWithHelperError(io::Error),
    }

    /// Captures macOS mount identity immediately when `mount_macfuse` exits, before teardown.
    /// Verifies that the pre-mount baseline succeeded and that the macFUSE descriptor is still
    /// live immediately after sampling `getfsstat`, so a late replacement mount is never adopted
    /// as ours.
    pub(crate) fn capture_macos_after_helper(
        canonical_path: &Path,
        before_fsids: io::Result<Vec<[i32; 2]>>,
        helper_result: io::Result<()>,
        connection: &Weak<FuseConnection>,
    ) -> MacOsCapturedIdentity {
        let before = match before_fsids {
            Ok(before) => before,
            Err(err) => {
                warn!(
                    path = %canonical_path.display(),
                    %err,
                    "pre-mount getfsstat failed; teardown will refuse to unmount"
                );
                return match helper_result {
                    Err(helper_err) => MacOsCapturedIdentity::Unknown {
                        reason: format!(
                            "mount_macfuse failed ({helper_err}) and pre-mount getfsstat failed: {err}"
                        ),
                        helper_err: Some(helper_err),
                    },
                    Ok(()) => {
                        MacOsCapturedIdentity::unknown(format!("pre-mount getfsstat failed: {err}"))
                    }
                };
            }
        };

        if let Err(helper_err) = helper_result {
            return match classify_macos_helper_failure(
                &before,
                snapshot_fsids(canonical_path),
                helper_err,
            ) {
                MacOsHelperFailureCheck::NotMounted { helper_err } => {
                    MacOsCapturedIdentity::ConfirmedNotMounted { helper_err }
                }
                MacOsHelperFailureCheck::Unknown { reason, helper_err } => {
                    MacOsCapturedIdentity::Unknown {
                        reason,
                        helper_err: Some(helper_err),
                    }
                }
            };
        }

        let after = match snapshot_fsids(canonical_path) {
            Ok(after) => after,
            Err(err) => {
                warn!(
                    path = %canonical_path.display(),
                    %err,
                    "post-mount getfsstat failed; teardown will refuse to unmount"
                );
                return MacOsCapturedIdentity::unknown(format!("getfsstat failed: {err}"));
            }
        };

        // Check device liveness AFTER `snapshot_fsids`: if A was already unmounted before
        // `snapshot_fsids` ran, the descriptor reports dead (or is already closed), preventing us
        // from adopting a replacement mount B's FSID.
        let Some(conn) = connection.upgrade() else {
            return MacOsCapturedIdentity::unknown(
                "macFUSE connection closed before mount identity capture finished",
            );
        };
        let Some(fd) = conn.as_fd_opt() else {
            return MacOsCapturedIdentity::unknown(
                "macFUSE connection has no OS device descriptor",
            );
        };
        match is_macos_device_dead(fd) {
            Ok(false) => {}
            Ok(true) => {
                return MacOsCapturedIdentity::unknown(
                    "macFUSE connection reported dead during mount capture",
                );
            }
            Err(err) => {
                return MacOsCapturedIdentity::unknown(format!(
                    "cannot check macFUSE device state during mount capture: {err}"
                ));
            }
        }

        match diff_unique_fsid(&before, &after) {
            Some(fsid) => MacOsCapturedIdentity::Established(fsid),
            None => {
                warn!(
                    path = %canonical_path.display(),
                    "cannot uniquely identify macFUSE mount fsid; teardown will refuse to unmount"
                );
                MacOsCapturedIdentity::unknown("cannot uniquely identify macFUSE mount fsid")
            }
        }
    }

    /// Checks whether a macOS FUSE descriptor is dead (unmounted or disconnected).
    ///
    /// - For character devices (`/dev/macfuse*`), calls `select(2)` on `exceptfds` with a zero
    ///   timeout, which invokes `fuse_device_select(dev, 0, ...)` and reports ready iff
    ///   `fdata_dead_get(data)` is true. (`poll(2)` with `events = 0` is ignored by XNU, and
    ///   `POLLPRI` via XNU `kqueue`/`filt_spec_common` fails when `case 0` does not call
    ///   `selrecord`.)
    /// - For non-character descriptors (for example sockets or pipes), calls `poll(2)` with
    ///   `events = POLLHUP` and checks `POLLERR | POLLHUP | POLLNVAL`.
    // ponytail: macOS `libc::select` is bounded by `FD_SETSIZE` (1024); character-device
    // descriptors >= 1024 fail closed. Lifting that ceiling requires `_DARWIN_UNLIMITED_SELECT`
    // bitset allocation or a macFUSE ioctl.
    pub(super) fn is_macos_device_dead(fd: BorrowedFd<'_>) -> io::Result<bool> {
        let raw_fd = fd.as_raw_fd();
        // SAFETY: `libc::stat` is a C POD struct where an all-zero bit pattern is valid.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `raw_fd` is a valid borrowed descriptor and `st` is writable.
        if unsafe { libc::fstat(raw_fd, &mut st) } < 0 {
            return Err(io::Error::last_os_error());
        }

        if (st.st_mode & libc::S_IFMT) == libc::S_IFCHR {
            let Ok(fd_idx) = usize::try_from(raw_fd) else {
                return Err(io::Error::from_raw_os_error(libc::EBADF));
            };
            if fd_idx >= libc::FD_SETSIZE {
                return Err(io::Error::other(format!(
                    "macFUSE descriptor {raw_fd} exceeds FD_SETSIZE ({})",
                    libc::FD_SETSIZE
                )));
            }

            loop {
                // SAFETY: `libc::fd_set` is a C POD struct where an all-zero bit pattern is valid.
                let mut exceptfds: libc::fd_set = unsafe { std::mem::zeroed() };
                // SAFETY: `0 <= raw_fd < FD_SETSIZE` was verified above and `exceptfds` is valid.
                unsafe {
                    libc::FD_ZERO(&mut exceptfds);
                    libc::FD_SET(raw_fd, &mut exceptfds);
                }
                let mut timeout = libc::timeval {
                    tv_sec: 0,
                    tv_usec: 0,
                };
                // SAFETY: `raw_fd + 1 <= FD_SETSIZE`, `exceptfds` and `timeout` are valid.
                let res = unsafe {
                    libc::select(
                        raw_fd + 1,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        &mut exceptfds,
                        &mut timeout,
                    )
                };
                if res < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return Err(err);
                }
                // SAFETY: `0 <= raw_fd < FD_SETSIZE` was verified above and `exceptfds` is valid.
                return Ok(res > 0 && unsafe { libc::FD_ISSET(raw_fd, &exceptfds) });
            }
        }

        loop {
            let mut pfd = libc::pollfd {
                fd: raw_fd,
                events: libc::POLLHUP,
                revents: 0,
            };
            // SAFETY: `pfd` points to one valid `pollfd` struct; timeout 0 is non-blocking.
            let res = unsafe { libc::poll(&mut pfd, 1, 0) };
            if res < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(err);
            }
            return Ok((pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0);
        }
    }

    #[derive(Debug)]
    pub(super) struct MacOsMount {
        path: PathBuf,
        captured: Arc<Slot<MacOsCapturedIdentity>>,
        identity: Mutex<MacOsIdentity>,
    }

    impl MacOsMount {
        pub(super) fn path(&self) -> &Path {
            &self.path
        }

        pub(super) fn new(
            canonical_path: PathBuf,
            captured: Arc<Slot<MacOsCapturedIdentity>>,
        ) -> Self {
            Self {
                path: canonical_path,
                captured,
                identity: Mutex::new(MacOsIdentity::Pending),
            }
        }

        #[cfg(test)]
        pub(super) fn is_resolved(&self) -> bool {
            !matches!(
                *self.identity.lock().unwrap_or_else(PoisonError::into_inner),
                MacOsIdentity::Pending
            )
        }

        /// Asynchronously waits up to `limit` for the eager identity capture task to finish.
        /// Never blocks the executor; if the deadline expires, `resolve_identity` sees `Pending`
        /// and fails closed with `MountProbe::Unknown`.
        pub(super) async fn wait_for_capture(&self, limit: Duration) {
            if !matches!(
                *self.identity.lock().unwrap_or_else(PoisonError::into_inner),
                MacOsIdentity::Pending
            ) {
                return;
            }
            if let Some(resolved) = wait_slot_timeout(&self.captured, limit).await {
                *self.identity.lock().unwrap_or_else(PoisonError::into_inner) =
                    MacOsIdentity::from_captured(resolved);
            }
        }

        pub(super) fn resolve_identity(&self, fuse_fd: Option<BorrowedFd<'_>>) -> MacOsResolution {
            let mut guard = self.identity.lock().unwrap_or_else(PoisonError::into_inner);

            if matches!(*guard, MacOsIdentity::Pending) {
                match self.captured.try_take() {
                    Some(resolved) => *guard = MacOsIdentity::from_captured(resolved),
                    None => {
                        return MacOsResolution::Probe(MountProbe::unknown(
                            "mount_macfuse helper has not finished mounting",
                        ));
                    }
                }
            }

            let fsid = match &mut *guard {
                MacOsIdentity::Established(fsid) => *fsid,
                MacOsIdentity::ConfirmedNotMounted {
                    helper_err,
                    fallback_msg,
                } => {
                    let err = helper_err
                        .take()
                        .unwrap_or_else(|| io::Error::other(fallback_msg.clone()));
                    return MacOsResolution::HelperFailedNotMounted(err);
                }
                MacOsIdentity::Unknown { reason, helper_err } => {
                    if let Some(err) = helper_err.take() {
                        warn!(
                            path = %self.path.display(),
                            %reason,
                            %err,
                            "macFUSE mount ownership unknown after helper failure; refusing to unmount"
                        );
                        return MacOsResolution::UnknownWithHelperError(err);
                    }
                    return MacOsResolution::Probe(MountProbe::unknown(reason.clone()));
                }
                MacOsIdentity::Pending => {
                    return MacOsResolution::Probe(MountProbe::unknown(
                        "macFUSE identity is still pending",
                    ));
                }
            };
            drop(guard);

            match probe_macos_with(
                fsid,
                self.path.as_os_str().as_bytes(),
                || {
                    all_mounts().map(|mounts| {
                        mounts
                            .into_iter()
                            .map(|entry| MacOsMountEntry {
                                path: cstr_bytes(&entry.f_mntonname).to_vec(),
                                fsid: fsid_val(entry.f_fsid),
                            })
                            .collect()
                    })
                },
                || match fuse_fd {
                    Some(fd) => is_macos_device_dead(fd),
                    None => Ok(true),
                },
            ) {
                MountProbe::StillOurs => MacOsResolution::StillOurs(fsid),
                other => MacOsResolution::Probe(other),
            }
        }

        pub(super) fn try_unmount(&self, mut conn: UnmountConnection) -> UnmountOutcome {
            let fsid = {
                let live = conn.take_for_probe();
                let fuse_fd = live.as_deref().and_then(FuseConnection::as_fd_opt);
                match self.resolve_identity(fuse_fd) {
                    MacOsResolution::HelperFailedNotMounted(helper_err) => {
                        return UnmountOutcome::Refused(helper_err);
                    }
                    MacOsResolution::UnknownWithHelperError(helper_err) => {
                        return UnmountOutcome::UnknownOwnership {
                            err: helper_err,
                            unverifiable_dead_conn: false,
                        };
                    }
                    MacOsResolution::Probe(MountProbe::ConfirmedExternalUnmount) => {
                        return UnmountOutcome::ConfirmedExternalUnmount;
                    }
                    MacOsResolution::Probe(MountProbe::Unknown {
                        reason,
                        unverifiable_dead_conn,
                    }) => {
                        return UnmountOutcome::UnknownOwnership {
                            err: io::Error::other(reason),
                            unverifiable_dead_conn,
                        };
                    }
                    MacOsResolution::Probe(MountProbe::StillOurs) => {
                        return UnmountOutcome::UnknownOwnership {
                            err: io::Error::other("unexpected macFUSE probe state"),
                            unverifiable_dead_conn: false,
                        };
                    }
                    MacOsResolution::StillOurs(fsid) => fsid,
                }
            };

            // Drop our connection handle before `unmount(2)` so `Session` stays live on `EBUSY`,
            // replies to `FUSE_DESTROY` once `destroy` finishes, and closes `/dev/macfuse*`
            // without delay afterward (or immediately on drop fallback).
            drop(conn);

            match mount::unmount(&self.path, MntFlags::empty()) {
                Ok(()) => UnmountOutcome::Unmounted,
                Err(errno) => {
                    let err = io::Error::from(errno);
                    if matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOENT))
                        && fsid_is_absent(fsid)
                    {
                        return UnmountOutcome::ConfirmedExternalUnmount;
                    }
                    UnmountOutcome::Refused(err)
                }
            }
        }
    }

    fn fsid_is_absent(fsid: [i32; 2]) -> bool {
        all_mounts().is_ok_and(|mounts| !mounts.iter().any(|entry| fsid_val(entry.f_fsid) == fsid))
    }

    pub(super) fn snapshot_fsids(canonical_path: &Path) -> io::Result<Vec<[i32; 2]>> {
        let mounts = all_mounts()?;
        Ok(mounts
            .into_iter()
            .filter(|entry| {
                let fstype = cstr_bytes(&entry.f_fstypename);
                let is_fuse = fstype.starts_with(b"macfuse")
                    || fstype.starts_with(b"osxfuse")
                    || fstype == b"fuse"
                    || fstype.starts_with(b"fuse.")
                    || fstype.starts_with(b"fuse_");
                is_fuse
                    && OsStr::from_bytes(cstr_bytes(&entry.f_mntonname))
                        == canonical_path.as_os_str()
            })
            .map(|entry| fsid_val(entry.f_fsid))
            .collect())
    }

    fn all_mounts() -> io::Result<Vec<libc::statfs>> {
        const MAX_ATTEMPTS: usize = 3;
        let mut extra = 8usize;

        for _ in 0..MAX_ATTEMPTS {
            let count = loop {
                // SAFETY: `getfsstat(NULL, 0, MNT_NOWAIT)` queries the mount count without
                // blocking on filesystem callbacks.
                let res = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
                if res < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return Err(err);
                }
                break res;
            };

            let capacity = usize::try_from(count).unwrap_or(0).saturating_add(extra);
            // SAFETY: `libc::statfs` is a C POD struct where an all-zero bit pattern is valid.
            let mut entries: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; capacity];
            let byte_len = entries
                .len()
                .checked_mul(size_of::<libc::statfs>())
                .and_then(|n| libc::c_int::try_from(n).ok())
                .ok_or_else(|| io::Error::other("getfsstat buffer size overflow"))?;

            let n = loop {
                // SAFETY: `entries` has `byte_len` writable bytes of `libc::statfs`.
                let res =
                    unsafe { libc::getfsstat(entries.as_mut_ptr(), byte_len, libc::MNT_NOWAIT) };
                if res < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return Err(err);
                }
                break res;
            };
            let n = usize::try_from(n).unwrap_or(0);
            if n < entries.len() {
                entries.truncate(n);
                return Ok(entries);
            }
            extra = extra.saturating_mul(2);
        }

        Err(io::Error::other(
            "getfsstat buffer filled; mount list may be incomplete",
        ))
    }

    fn fsid_val(fsid: libc::fsid_t) -> [i32; 2] {
        // SAFETY: `libc::fsid_t` on macOS is `#[repr(C)]` containing `[i32; 2]` (asserted above).
        unsafe { std::mem::transmute::<libc::fsid_t, [i32; 2]>(fsid) }
    }

    fn cstr_bytes(buf: &[libc::c_char]) -> &[u8] {
        // SAFETY: `getfsstat` populates `f_fstypename` and `f_mntonname` as NUL-terminated C
        // strings; we fall back to the full slice if no NUL is found.
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len()) };
        CStr::from_bytes_until_nul(bytes)
            .map(CStr::to_bytes)
            .unwrap_or(bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    use super::{
        FreeBsdMountEntry, LinuxIdentity, LinuxPathStat, LinuxStatStrategy,
        MacOsHelperFailureCheck, MacOsMountEntry, MountProbe, MountinfoLookup, MountinfoMount,
        UnmountOutcome, capture_freebsd_with, capture_linux_with, classify_fusermount3_failure,
        classify_macos_helper_failure, diff_unique_fsid, is_freebsd_fuse_fstype,
        lookup_mountinfo_path, mangle_mountinfo_path, mountinfo_capture_stat,
        mountinfo_pre_mount_stat, mountinfo_probe_stat, parse_fdinfo_fuse_connection,
        parse_fdinfo_mnt_id, parse_mountinfo_dev_for_mnt_id, probe_linux_with, probe_macos_with,
        read_consistent_mountinfo_with, select_freebsd_fsid, select_linux_pre_mount_with,
        stat_linux_capture_with, thread_mountinfo_path, try_unmount_freebsd_with,
    };

    #[test]
    fn linux_probe_stats_path_before_polling_fuse_fd() {
        let order = std::cell::RefCell::new(Vec::new());
        let id = Some(LinuxIdentity {
            dev: (0, 42),
            unique_mount_id: None,
            legacy_mount_id: Some(77),
        });
        let probe = probe_linux_with(
            id,
            || {
                order.borrow_mut().push("stat_path");
                Ok(LinuxPathStat {
                    dev: (0, 42),
                    unique_mount_id: None,
                    legacy_mount_id: Some(77),
                })
            },
            || {
                order.borrow_mut().push("poll_err");
                Ok(false)
            },
            |_| unreachable!("statmount is not needed when POLLERR is unset"),
        );
        assert_eq!(probe, MountProbe::StillOurs);
        assert_eq!(*order.borrow(), ["stat_path", "poll_err"]);
    }

    #[test]
    fn linux_probe_healthy_mount_matches_st_dev_without_unique_id() {
        let id = Some(LinuxIdentity {
            dev: (0, 42),
            unique_mount_id: None,
            legacy_mount_id: Some(77),
        });
        let probe = probe_linux_with(
            id,
            || {
                Ok(LinuxPathStat {
                    dev: (0, 42),
                    unique_mount_id: None,
                    legacy_mount_id: Some(77),
                })
            },
            || Ok(false),
            |_| unreachable!("statmount is not needed when POLLERR is unset"),
        );
        assert_eq!(probe, MountProbe::StillOurs);
    }

    #[test]
    fn linux_probe_legacy_rejects_stacked_bind_mount_with_same_dev() {
        let id = Some(LinuxIdentity {
            dev: (0, 42),
            unique_mount_id: None,
            legacy_mount_id: Some(77),
        });
        let probe = probe_linux_with(
            id,
            || {
                Ok(LinuxPathStat {
                    dev: (0, 42),
                    unique_mount_id: None,
                    legacy_mount_id: Some(88),
                })
            },
            || Ok(false),
            |_| unreachable!("statmount is not needed when POLLERR is unset"),
        );
        assert!(matches!(
            probe,
            MountProbe::Unknown {
                unverifiable_dead_conn: false,
                ..
            }
        ));
    }

    #[test]
    fn linux_probe_healthy_mount_detects_overmount() {
        let id = Some(LinuxIdentity {
            dev: (0, 42),
            unique_mount_id: Some(1001),
            legacy_mount_id: None,
        });
        let probe = probe_linux_with(
            id,
            || {
                Ok(LinuxPathStat {
                    dev: (0, 99),
                    unique_mount_id: Some(1002),
                    legacy_mount_id: None,
                })
            },
            || Ok(false),
            |_| unreachable!("statmount is not needed when POLLERR is unset"),
        );
        assert!(matches!(
            probe,
            MountProbe::Unknown {
                unverifiable_dead_conn: false,
                ..
            }
        ));
    }

    #[test]
    fn linux_probe_pollerr_without_unique_id_fails_closed() {
        let id = Some(LinuxIdentity {
            dev: (0, 42),
            unique_mount_id: None,
            legacy_mount_id: Some(77),
        });
        let probe = probe_linux_with(
            id,
            || {
                Ok(LinuxPathStat {
                    dev: (0, 42),
                    unique_mount_id: None,
                    legacy_mount_id: Some(77),
                })
            },
            || Ok(true),
            |_| unreachable!("no unique mount ID"),
        );
        assert!(matches!(
            probe,
            MountProbe::Unknown {
                unverifiable_dead_conn: true,
                ..
            }
        ));
    }

    #[test]
    fn linux_probe_pollerr_with_statmount_enoent_confirms_external_unmount() {
        let id = Some(LinuxIdentity {
            dev: (0, 42),
            unique_mount_id: Some(1001),
            legacy_mount_id: None,
        });
        let probe = probe_linux_with(
            id,
            || {
                Ok(LinuxPathStat {
                    dev: (0, 42),
                    unique_mount_id: Some(1002),
                    legacy_mount_id: None,
                })
            },
            || Ok(true),
            |_| Err(io::Error::from_raw_os_error(libc::ENOENT)),
        );
        assert_eq!(probe, MountProbe::ConfirmedExternalUnmount);
    }

    #[test]
    fn linux_probe_pollerr_with_aborted_still_mounted_is_still_ours() {
        let id = Some(LinuxIdentity {
            dev: (0, 42),
            unique_mount_id: Some(1001),
            legacy_mount_id: None,
        });
        let probe = probe_linux_with(
            id,
            || {
                Ok(LinuxPathStat {
                    dev: (0, 42),
                    unique_mount_id: Some(1001),
                    legacy_mount_id: None,
                })
            },
            || Ok(true),
            |_| Ok(()),
        );
        assert_eq!(probe, MountProbe::StillOurs);
    }

    #[test]
    fn linux_probe_pollerr_with_aborted_mount_covered_by_replacement_is_unknown() {
        let id = Some(LinuxIdentity {
            dev: (0, 42),
            unique_mount_id: Some(1001),
            legacy_mount_id: None,
        });
        let probe = probe_linux_with(
            id,
            || {
                Ok(LinuxPathStat {
                    dev: (0, 43),
                    unique_mount_id: Some(1002),
                    legacy_mount_id: None,
                })
            },
            || Ok(true),
            |_| Ok(()),
        );
        assert!(matches!(probe, MountProbe::Unknown { .. }));
    }

    #[test]
    fn linux_probe_pollerr_with_statmount_enosys_or_eperm_fails_closed() {
        let id = Some(LinuxIdentity {
            dev: (0, 42),
            unique_mount_id: Some(1001),
            legacy_mount_id: None,
        });
        for errno in [libc::ENOSYS, libc::EPERM] {
            let probe = probe_linux_with(
                id,
                || {
                    Ok(LinuxPathStat {
                        dev: (0, 42),
                        unique_mount_id: Some(1001),
                        legacy_mount_id: None,
                    })
                },
                || Ok(true),
                |_| Err(io::Error::from_raw_os_error(errno)),
            );
            assert!(
                matches!(probe, MountProbe::Unknown { .. }),
                "errno {errno} must fail closed"
            );
        }
    }

    #[test]
    fn linux_probe_missing_identity_fails_closed() {
        let probe = probe_linux_with(
            None,
            || unreachable!("should fail before stat_path"),
            || unreachable!("should fail before poll"),
            |_| unreachable!("should fail before statmount"),
        );
        assert!(matches!(probe, MountProbe::Unknown { .. }));
    }

    #[test]
    fn linux_probe_rejects_dev_only_without_any_mount_id() {
        let id = Some(LinuxIdentity {
            dev: (0, 42),
            unique_mount_id: None,
            legacy_mount_id: None,
        });
        let probe = probe_linux_with(
            id,
            || {
                Ok(LinuxPathStat {
                    dev: (0, 42),
                    unique_mount_id: None,
                    legacy_mount_id: None,
                })
            },
            || Ok(false),
            |_| unreachable!("statmount is not called when POLLERR is unset"),
        );
        assert!(matches!(
            probe,
            MountProbe::Unknown {
                unverifiable_dead_conn: false,
                ..
            }
        ));
    }

    #[test]
    fn linux_capture_binds_to_connection_and_rejects_early_pollerr() {
        let order = std::cell::RefCell::new(Vec::new());
        let ok = capture_linux_with(
            (8, 1),
            || {
                order.borrow_mut().push("stat_path");
                Ok(LinuxPathStat {
                    dev: (0, 42),
                    unique_mount_id: Some(1001),
                    legacy_mount_id: None,
                })
            },
            || Some(42),
            || {
                order.borrow_mut().push("poll_err");
                Ok(false)
            },
        )
        .expect("valid capture");
        assert_eq!(ok.dev, (0, 42));
        assert_eq!(ok.unique_mount_id, Some(1001));
        assert_eq!(*order.borrow(), ["stat_path", "poll_err"]);

        // Replacement race: A unmounted before capture, so POLLERR is set.
        assert!(
            capture_linux_with(
                (8, 1),
                || Ok(LinuxPathStat {
                    dev: (0, 99),
                    unique_mount_id: Some(1002),
                    legacy_mount_id: None,
                }),
                || None,
                || Ok(true),
            )
            .is_err()
        );

        // Overmount mismatch caught by Linux 6.16 fdinfo `fuse_connection`.
        assert!(
            capture_linux_with(
                (8, 1),
                || Ok(LinuxPathStat {
                    dev: (0, 99),
                    unique_mount_id: Some(1002),
                    legacy_mount_id: None,
                }),
                || Some(42),
                || Ok(false),
            )
            .is_err()
        );

        // Pre-mount directory device unchanged.
        assert!(
            capture_linux_with(
                (0, 42),
                || Ok(LinuxPathStat {
                    dev: (0, 42),
                    unique_mount_id: Some(1001),
                    legacy_mount_id: None,
                }),
                || None,
                || Ok(false),
            )
            .is_err()
        );

        // Neither STATX_MNT_ID_UNIQUE nor STATX_MNT_ID / fdinfo mnt_id available.
        assert!(
            capture_linux_with(
                (8, 1),
                || Ok(LinuxPathStat {
                    dev: (0, 42),
                    unique_mount_id: None,
                    legacy_mount_id: None,
                }),
                || None,
                || Ok(false),
            )
            .is_err()
        );
    }

    #[test]
    fn linux_pre_mount_selects_statx_fdinfo_or_mountinfo_fallback_and_refuses_when_none_work() {
        // Linux >= 6.8: statx returns unique_mount_id -> Statx strategy.
        let (ps, strategy) = select_linux_pre_mount_with(
            || {
                Ok(LinuxPathStat {
                    dev: (8, 1),
                    unique_mount_id: Some(1001),
                    legacy_mount_id: None,
                })
            },
            || unreachable!("fdinfo fallback is not needed when statx has unique mount ID"),
            || unreachable!("mountinfo fallback is not needed when statx has unique mount ID"),
        )
        .unwrap();
        assert_eq!(ps.dev, (8, 1));
        assert_eq!(strategy, LinuxStatStrategy::Statx);

        // Linux 5.8-6.7: statx returns legacy_mount_id -> Statx strategy.
        let (_, strategy) = select_linux_pre_mount_with(
            || {
                Ok(LinuxPathStat {
                    dev: (8, 1),
                    unique_mount_id: None,
                    legacy_mount_id: Some(23),
                })
            },
            || unreachable!("fdinfo fallback is not needed when statx has legacy mount ID"),
            || unreachable!("mountinfo fallback is not needed when statx has legacy mount ID"),
        )
        .unwrap();
        assert_eq!(strategy, LinuxStatStrategy::Statx);

        // Linux 4.11-5.7: statx succeeds without mount ID -> switches to FdinfoMountinfo so
        // post-mount capture never calls statx (which would block before INIT on Linux 4.11).
        let (ps, strategy) = select_linux_pre_mount_with(
            || {
                Ok(LinuxPathStat {
                    dev: (8, 1),
                    unique_mount_id: None,
                    legacy_mount_id: None,
                })
            },
            || {
                Ok(LinuxPathStat {
                    dev: (8, 1),
                    unique_mount_id: None,
                    legacy_mount_id: Some(23),
                })
            },
            || unreachable!("mountinfo path fallback is not needed when fdinfo works"),
        )
        .unwrap();
        assert_eq!(ps.legacy_mount_id, Some(23));
        assert_eq!(strategy, LinuxStatStrategy::FdinfoMountinfo);

        // Linux 4.9 / glibc 2.28: statx fails with EINVAL/ENOSYS -> switches to FdinfoMountinfo.
        for errno in [libc::EINVAL, libc::ENOSYS] {
            let (ps, strategy) = select_linux_pre_mount_with(
                || Err(io::Error::from_raw_os_error(errno)),
                || {
                    Ok(LinuxPathStat {
                        dev: (8, 1),
                        unique_mount_id: None,
                        legacy_mount_id: Some(23),
                    })
                },
                || unreachable!("mountinfo path fallback is not needed when fdinfo works"),
            )
            .unwrap();
            assert_eq!(ps.dev, (8, 1));
            assert_eq!(strategy, LinuxStatStrategy::FdinfoMountinfo);
        }

        // Linux < 3.15 (e.g. Synology 3.10): statx fails with ENOSYS and fdinfo lacks `mnt_id:`
        // -> switches to MountinfoPath.
        let (ps, strategy) = select_linux_pre_mount_with(
            || Err(io::Error::from_raw_os_error(libc::ENOSYS)),
            || Err(io::Error::other("no mnt_id field in /proc/self/fdinfo/3")),
            || {
                Ok(LinuxPathStat {
                    dev: (8, 1),
                    unique_mount_id: None,
                    legacy_mount_id: Some(22),
                })
            },
        )
        .unwrap();
        assert_eq!(ps.dev, (8, 1));
        assert_eq!(ps.legacy_mount_id, Some(22));
        assert_eq!(strategy, LinuxStatStrategy::MountinfoPath);

        // None of statx, fdinfo/mountinfo, or mountinfo path works -> Unsupported before mount.
        let err = select_linux_pre_mount_with(
            || Err(io::Error::from_raw_os_error(libc::ENOSYS)),
            || Err(io::Error::from_raw_os_error(libc::ENOENT)),
            || Err(io::Error::from_raw_os_error(libc::ENOENT)),
        )
        .expect_err("must refuse mount when no mount-ID strategy works");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[test]
    fn linux_capture_falls_back_to_fdinfo_when_statx_returns_eacces() {
        // When statx succeeds on the FUSE mount, retain Statx and its unique mount ID.
        let (ps, strategy) = stat_linux_capture_with(
            LinuxStatStrategy::Statx,
            || {
                Ok(LinuxPathStat {
                    dev: (0, 42),
                    unique_mount_id: Some(1001),
                    legacy_mount_id: None,
                })
            },
            || unreachable!("fdinfo fallback must not run when statx succeeds"),
            || unreachable!("mountinfo path fallback must not run when statx succeeds"),
        )
        .unwrap();
        assert_eq!(strategy, LinuxStatStrategy::Statx);
        assert_eq!(ps.unique_mount_id, Some(1001));

        // Direct mount with explicit uid/gid and allow_other=false: statx returns EACCES from
        // fuse_getattr; fall back to fdinfo/mountinfo and retain FdinfoMountinfo for teardown.
        let (ps, strategy) = stat_linux_capture_with(
            LinuxStatStrategy::Statx,
            || Err(io::Error::from_raw_os_error(libc::EACCES)),
            || {
                Ok(LinuxPathStat {
                    dev: (0, 42),
                    unique_mount_id: None,
                    legacy_mount_id: Some(77),
                })
            },
            || unreachable!("mountinfo path fallback must not run for Statx EACCES"),
        )
        .unwrap();
        assert_eq!(strategy, LinuxStatStrategy::FdinfoMountinfo);
        assert_eq!(ps.dev, (0, 42));
        assert_eq!(ps.legacy_mount_id, Some(77));

        // Non-EACCES statx errors do not silently downgrade the strategy.
        let err = stat_linux_capture_with(
            LinuxStatStrategy::Statx,
            || Err(io::Error::from_raw_os_error(libc::EIO)),
            || unreachable!("non-EACCES error should not invoke fallback"),
            || unreachable!("non-EACCES error should not invoke fallback"),
        )
        .expect_err("EIO must propagate");
        assert_eq!(err.raw_os_error(), Some(libc::EIO));

        // When pre-mount already selected FdinfoMountinfo (Linux 3.15-5.7), never call statx.
        let (ps, strategy) = stat_linux_capture_with(
            LinuxStatStrategy::FdinfoMountinfo,
            || unreachable!("statx must not run when FdinfoMountinfo was pre-selected"),
            || {
                Ok(LinuxPathStat {
                    dev: (0, 42),
                    unique_mount_id: None,
                    legacy_mount_id: Some(77),
                })
            },
            || unreachable!("mountinfo path must not run when FdinfoMountinfo was pre-selected"),
        )
        .unwrap();
        assert_eq!(strategy, LinuxStatStrategy::FdinfoMountinfo);
        assert_eq!(ps.legacy_mount_id, Some(77));

        // When pre-mount selected MountinfoPath (Linux < 3.15), never call statx or fdinfo.
        let (ps, strategy) = stat_linux_capture_with(
            LinuxStatStrategy::MountinfoPath,
            || unreachable!("statx must not run when MountinfoPath was pre-selected"),
            || unreachable!("fdinfo must not run when MountinfoPath was pre-selected"),
            || {
                Ok(LinuxPathStat {
                    dev: (0, 42),
                    unique_mount_id: None,
                    legacy_mount_id: Some(88),
                })
            },
        )
        .unwrap();
        assert_eq!(strategy, LinuxStatStrategy::MountinfoPath);
        assert_eq!(ps.legacy_mount_id, Some(88));
    }

    #[test]
    fn fdinfo_and_mountinfo_parsers_extract_ids_and_dev_with_non_utf8_paths() {
        let sample = b"pos:\t0\nflags:\t02004002\nmnt_id:\t23\nfuse_connection:\t42\n";
        assert_eq!(parse_fdinfo_fuse_connection(sample), Some(42));
        assert_eq!(parse_fdinfo_mnt_id(sample), Some(23));
        assert_eq!(
            parse_fdinfo_fuse_connection(b"pos:\t0\nmnt_id:\t23\n"),
            None
        );
        assert_eq!(parse_fdinfo_mnt_id(b"pos:\t0\nflags:\t02004002\n"), None);

        // Unrelated mount entry contains raw non-UTF-8 bytes in its mountpoint pathname.
        let mountinfo: &[u8] = b"\
21 1 8:0 / /mnt/non\xffutf8 rw,relatime - ext4 /dev/sda0 rw\n\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw\n\
23 22 0:42 / /tmp/my\\040mount rw,nosuid,nodev - fuse.infinidysk infinidysk rw\n";
        assert_eq!(parse_mountinfo_dev_for_mnt_id(mountinfo, 21), Some((8, 0)));
        assert_eq!(parse_mountinfo_dev_for_mnt_id(mountinfo, 22), Some((8, 1)));
        assert_eq!(parse_mountinfo_dev_for_mnt_id(mountinfo, 23), Some((0, 42)));
        assert_eq!(parse_mountinfo_dev_for_mnt_id(mountinfo, 99), None);
    }

    fn mountinfo_found(
        mnt_id: u64,
        dev: (u32, u32),
        parent_id: Option<u64>,
        at_target: bool,
        is_fuse: bool,
    ) -> MountinfoLookup {
        MountinfoLookup::Found(MountinfoMount {
            mnt_id,
            dev,
            parent_id,
            at_target,
            is_fuse,
        })
    }

    // Typical host with rootfs (1) overmounted by real root (22), plus escaped/non-UTF-8 paths and
    // sibling prefix names.
    const HOST_MOUNTINFO: &[u8] = b"\
1 1 0:1 / / rw - rootfs rootfs rw\n\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw\n\
25 22 8:2 / /mnt rw,relatime shared:2 master:7 - ext4 /dev/sdb1 rw\n\
26 25 0:42 / /mnt/media rw,nosuid,nodev - fuse.infinidysk infinidysk rw\n\
27 25 0:43 / /mnt/media2 rw,nosuid,nodev - fuse other rw\n\
28 22 0:44 / /tmp/my\\040mount\\134dir rw,nosuid - fuse.infinidysk infinidysk rw\n\
29 25 8:3 / /mnt/non\xffutf8 rw - ext4 /dev/sdc1 rw\n";

    #[test]
    fn mountinfo_lookup_walks_trees_overmounts_and_escaped_paths() {
        assert_eq!(
            mangle_mountinfo_path(b"/tmp/a b\tc\nd\\e"),
            b"/tmp/a\\040b\\011c\\012d\\134e"
        );

        // An unmounted directory inside `/mnt` resolves to the `/mnt` mount.
        assert_eq!(
            lookup_mountinfo_path(HOST_MOUNTINFO, b"/mnt/not_mounted_yet"),
            mountinfo_found(25, (8, 2), Some(22), false, false)
        );
        // Exact mountpoints, with `/mnt/media` and `/mnt/media2` kept apart.
        assert_eq!(
            lookup_mountinfo_path(HOST_MOUNTINFO, b"/mnt/media"),
            mountinfo_found(26, (0, 42), Some(25), true, true)
        );
        assert_eq!(
            lookup_mountinfo_path(HOST_MOUNTINFO, b"/mnt/media2"),
            mountinfo_found(27, (0, 43), Some(25), true, true)
        );
        // Escaped space/backslash and non-UTF-8 mountpoints.
        assert_eq!(
            lookup_mountinfo_path(HOST_MOUNTINFO, b"/tmp/my mount\\dir"),
            mountinfo_found(28, (0, 44), Some(22), true, true)
        );
        assert_eq!(
            lookup_mountinfo_path(HOST_MOUNTINFO, b"/mnt/non\xffutf8"),
            mountinfo_found(29, (8, 3), Some(25), true, false)
        );

        // A bind mount of the same FUSE superblock stacked on `/mnt/media` is the topmost mount.
        let stacked_bind: &[u8] = b"\
22 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
26 22 0:42 / /mnt/media rw - fuse.infinidysk infinidysk rw\n\
30 26 0:42 / /mnt/media rw - fuse.infinidysk infinidysk rw\n";
        assert_eq!(
            lookup_mountinfo_path(stacked_bind, b"/mnt/media"),
            mountinfo_found(30, (0, 42), Some(26), true, true)
        );

        // An overmount directly on `/mnt` hides `/mnt/media` below it.
        let ancestor_overmount: &[u8] = b"\
22 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
25 22 8:2 / /mnt rw - ext4 /dev/sdb1 rw\n\
26 25 0:42 / /mnt/media rw - fuse.infinidysk infinidysk rw\n\
40 25 0:99 / /mnt rw - tmpfs tmpfs rw\n";
        assert_eq!(
            lookup_mountinfo_path(ancestor_overmount, b"/mnt/media"),
            mountinfo_found(40, (0, 99), Some(25), false, false)
        );

        // `/mnt` mounted on `/` after `/mnt/media` was mounted on `/`: component-by-component
        // lookup enters `/mnt` first, which hides `/mnt/media`.
        let ancestor_sibling_hides_deeper: &[u8] = b"\
22 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
26 22 0:42 / /mnt/media rw - fuse.infinidysk infinidysk rw\n\
40 22 0:99 / /mnt rw - tmpfs tmpfs rw\n";
        assert_eq!(
            lookup_mountinfo_path(ancestor_sibling_hides_deeper, b"/mnt/media"),
            mountinfo_found(40, (0, 99), Some(22), false, false)
        );

        // Docker (`pivot_root`): the container root's parent (522) is not in the table.
        let docker_table: &[u8] = b"\
523 522 0:30 / / rw - overlay overlay rw\n\
550 523 8:1 /volume1/mnt /mnt rw shared:10 - ext4 /dev/md0 rw\n\
600 550 0:42 / /mnt/infinidysk rw,nosuid,nodev shared:11 - fuse.infinidysk infinidysk rw\n";
        assert_eq!(
            lookup_mountinfo_path(docker_table, b"/mnt/infinidysk"),
            mountinfo_found(600, (0, 42), Some(550), true, true)
        );
        assert_eq!(
            lookup_mountinfo_path(docker_table, b"/work"),
            mountinfo_found(523, (0, 30), None, false, false)
        );

        // Plain `chroot`: `show_mountinfo` skips the mount that holds the `chroot` root.
        let chroot_table: &[u8] = b"\
50 20 8:2 / /mnt rw - ext4 /dev/sdb1 rw\n\
100 50 0:42 / /mnt/media rw - fuse.infinidysk infinidysk rw\n";
        assert_eq!(
            lookup_mountinfo_path(chroot_table, b"/mnt/media"),
            mountinfo_found(100, (0, 42), Some(50), true, true)
        );
        assert_eq!(
            lookup_mountinfo_path(chroot_table, b"/local/dir"),
            MountinfoLookup::NotCovered
        );

        // A deleted mountpoint (` (deleted)`) does not match the live path.
        let deleted_table: &[u8] = b"\
22 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
26 22 0:42 / /mnt/media\\040(deleted) rw - fuse.infinidysk infinidysk rw\n";
        assert_eq!(
            lookup_mountinfo_path(deleted_table, b"/mnt/media"),
            mountinfo_found(22, (8, 1), None, false, false)
        );

        // A row with an empty source still has all fields.
        let empty_source: &[u8] = b"\
22 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
26 22 0:42 / /mnt/media rw - fuse  rw\n";
        assert_eq!(
            lookup_mountinfo_path(empty_source, b"/mnt/media"),
            mountinfo_found(26, (0, 42), Some(22), true, true)
        );

        // Rows whose parents form a cycle are never reachable from a root, so they cannot hide
        // or replace the mount the walk finds (the kernel never prints such rows).
        let detached_cycle: &[u8] = b"\
22 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
30 31 0:42 / /mnt rw - fuse a rw\n\
31 30 0:43 / /mnt rw - fuse b rw\n";
        assert_eq!(
            lookup_mountinfo_path(detached_cycle, b"/mnt/media"),
            mountinfo_found(22, (8, 1), None, false, false)
        );
    }

    #[test]
    fn mountinfo_lookup_fails_closed_on_malformed_or_ambiguous_tables() {
        for (name, table) in [
            ("ends after the mountpoint", &b"22 1 8:1 / /\n"[..]),
            ("ends after the options", b"22 1 8:1 / / rw\n"),
            (
                "no separator",
                b"22 1 8:1 / / rw shared:1 ext4 /dev/sda1 rw\n",
            ),
            ("no source", b"22 1 8:1 / / rw - ext4\n"),
            ("no super options", b"22 1 8:1 / / rw - ext4 /dev/sda1\n"),
            (
                "relative mountpoint",
                b"22 1 8:1 / mnt rw - ext4 /dev/sda1 rw\n",
            ),
            ("bad device", b"22 1 8-1 / / rw - ext4 /dev/sda1 rw\n"),
            (
                "valid row then bad row",
                b"22 1 8:1 / / rw - ext4 /dev/sda1 rw\nbad line\n",
            ),
            (
                "duplicate mount ID",
                b"22 1 8:1 / / rw - ext4 /dev/sda1 rw\n22 1 8:1 / / rw - ext4 /dev/sda1 rw\n",
            ),
            (
                "ambiguous children",
                b"22 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
26 22 0:42 / /mnt/media rw - fuse a rw\n\
27 22 0:43 / /mnt/media rw - fuse b rw\n",
            ),
            (
                "ambiguous overmounts",
                b"22 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
26 22 0:42 / /mnt/media rw - fuse a rw\n\
27 26 0:43 / /mnt/media rw - fuse b rw\n\
28 26 0:44 / /mnt/media rw - fuse c rw\n",
            ),
            (
                "ambiguous roots",
                b"22 20 8:1 / / rw - ext4 /dev/sda1 rw\n23 21 8:2 / / rw - ext4 /dev/sdb1 rw\n",
            ),
        ] {
            assert_eq!(
                lookup_mountinfo_path(table, b"/mnt/media"),
                MountinfoLookup::Invalid,
                "{name}"
            );
        }

        assert_eq!(
            lookup_mountinfo_path(HOST_MOUNTINFO, b"relative/path"),
            MountinfoLookup::Invalid
        );
    }

    #[test]
    fn mountinfo_pre_mount_uses_covering_mount_or_fstat_in_a_chroot() {
        let ps = mountinfo_pre_mount_stat(
            lookup_mountinfo_path(HOST_MOUNTINFO, b"/mnt/not_mounted_yet"),
            || unreachable!("fstat is not needed when a mount covers the directory"),
        )
        .unwrap();
        assert_eq!(
            ps,
            LinuxPathStat {
                dev: (8, 2),
                unique_mount_id: None,
                legacy_mount_id: Some(25),
            }
        );

        // Plain `chroot` into a directory that is not a mountpoint.
        let ps = mountinfo_pre_mount_stat(MountinfoLookup::NotCovered, || Ok((8, 5))).unwrap();
        assert_eq!(
            ps,
            LinuxPathStat {
                dev: (8, 5),
                unique_mount_id: None,
                legacy_mount_id: None,
            }
        );

        let err = mountinfo_pre_mount_stat(MountinfoLookup::NotCovered, || {
            Err(io::Error::from_raw_os_error(libc::EBADF))
        })
        .expect_err("fstat failure must refuse setup");
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));

        mountinfo_pre_mount_stat(MountinfoLookup::Invalid, || {
            unreachable!("an invalid table must not fall back to fstat")
        })
        .expect_err("an invalid table must refuse setup");

        // A chroot pre-mount sample selects MountinfoPath without a covering mount ID.
        let (ps, strategy) = select_linux_pre_mount_with(
            || Err(io::Error::from_raw_os_error(libc::ENOSYS)),
            || Err(io::Error::other("no mnt_id field in /proc/self/fdinfo/3")),
            || mountinfo_pre_mount_stat(MountinfoLookup::NotCovered, || Ok((8, 5))),
        )
        .unwrap();
        assert_eq!(strategy, LinuxStatStrategy::MountinfoPath);
        assert_eq!(ps.legacy_mount_id, None);
    }

    #[test]
    fn mountinfo_capture_accepts_only_our_fuse_mount_on_the_pre_mount_directory() {
        let ours = LinuxPathStat {
            dev: (0, 42),
            unique_mount_id: None,
            legacy_mount_id: Some(26),
        };
        assert_eq!(
            mountinfo_capture_stat(
                lookup_mountinfo_path(HOST_MOUNTINFO, b"/mnt/media"),
                Some(25)
            )
            .unwrap(),
            ours
        );

        // The parent must be the mount that covered the directory before mounting.
        mountinfo_capture_stat(
            lookup_mountinfo_path(HOST_MOUNTINFO, b"/mnt/media"),
            Some(22),
        )
        .expect_err("a different parent must refuse capture");

        // The mount did not appear at the path.
        mountinfo_capture_stat(
            lookup_mountinfo_path(HOST_MOUNTINFO, b"/mnt/not_mounted_yet"),
            Some(25),
        )
        .expect_err("an ancestor mount must refuse capture");

        // A non-FUSE mount at the path.
        mountinfo_capture_stat(
            lookup_mountinfo_path(HOST_MOUNTINFO, b"/mnt/non\xffutf8"),
            Some(25),
        )
        .expect_err("a non-FUSE mount must refuse capture");

        // Something was mounted over our new mount before capture: an anonymous-device tmpfs, or
        // another FUSE mount. Either has our mount as its parent, so capture refuses it.
        for overmount in [
            &b"42 26 0:99 / /mnt/media rw - tmpfs tmpfs rw\n"[..],
            b"42 26 0:99 / /mnt/media rw - fuse.other other rw\n",
        ] {
            let table = [HOST_MOUNTINFO, overmount].concat();
            mountinfo_capture_stat(lookup_mountinfo_path(&table, b"/mnt/media"), Some(25))
                .expect_err("an overmount must refuse capture");
        }

        // Plain `chroot`: the pre-mount directory had no visible mount, so our mount's parent
        // must be invisible too.
        let chroot_table: &[u8] = b"\
50 20 8:2 / /mnt rw - ext4 /dev/sdb1 rw\n\
100 20 0:42 / /work rw - fuse.infinidysk infinidysk rw\n";
        assert_eq!(
            mountinfo_capture_stat(lookup_mountinfo_path(chroot_table, b"/work"), None).unwrap(),
            LinuxPathStat {
                dev: (0, 42),
                unique_mount_id: None,
                legacy_mount_id: Some(100),
            }
        );
        let chroot_overmount = [
            chroot_table,
            b"101 100 0:42 / /work rw - fuse.infinidysk infinidysk rw\n",
        ]
        .concat();
        mountinfo_capture_stat(lookup_mountinfo_path(&chroot_overmount, b"/work"), None)
            .expect_err("an overmount in a chroot must refuse capture");
    }

    #[test]
    fn thread_mountinfo_path_needs_a_matching_procfs_pid_namespace() {
        // Linux >= 3.17.
        assert_eq!(
            thread_mountinfo_path(true, None, 100, 101).as_deref(),
            Some("/proc/thread-self/mountinfo")
        );
        // Older kernel, calling thread is the thread-group leader: `/proc/self` is its own table
        // even when `/proc` belongs to another PID namespace.
        assert_eq!(
            thread_mountinfo_path(false, Some(4100), 100, 100).as_deref(),
            Some("/proc/self/mountinfo")
        );
        // Older kernel, non-leader thread, `/proc` from the caller's PID namespace.
        assert_eq!(
            thread_mountinfo_path(false, Some(100), 100, 101).as_deref(),
            Some("/proc/self/task/101/mountinfo")
        );
        // Older kernel, non-leader thread, `/proc` from another PID namespace: `/proc/self` is the
        // thread-group leader (which may have another mount namespace or root) and `tid` is not
        // valid in that `/proc`, so pathname checks must fail closed.
        assert_eq!(thread_mountinfo_path(false, Some(4100), 100, 101), None);
        assert_eq!(thread_mountinfo_path(false, None, 100, 101), None);
        assert_eq!(thread_mountinfo_path(false, Some(100), 100, 0), None);
    }

    #[test]
    fn mountinfo_probe_reports_the_topmost_mount_or_an_error() {
        assert_eq!(
            mountinfo_probe_stat(lookup_mountinfo_path(HOST_MOUNTINFO, b"/mnt/media")).unwrap(),
            LinuxPathStat {
                dev: (0, 42),
                unique_mount_id: None,
                legacy_mount_id: Some(26),
            }
        );
        mountinfo_probe_stat(MountinfoLookup::NotCovered)
            .expect_err("an uncovered path cannot verify ownership");
        mountinfo_probe_stat(MountinfoLookup::Invalid)
            .expect_err("an invalid table cannot verify ownership");
    }

    #[test]
    fn mountinfo_rejects_and_resamples_mixed_path_rename_tables() {
        // Ancestor `/p` renamed to `/q` mid-read while mount B (30) is stacked on our mount A (26):
        // A shows `/p/m`, B shows `/q/m`. Namespace polling reports no change, so the table itself
        // must be rejected instead of skipping B and returning `StillOurs` for A.
        let mixed_stacked: &[u8] = b"\
22 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
26 22 0:42 / /p/m rw - fuse.infinidysk infinidysk rw\n\
30 26 0:99 / /q/m rw - tmpfs tmpfs rw\n";
        assert_eq!(
            lookup_mountinfo_path(mixed_stacked, b"/p/m"),
            MountinfoLookup::Invalid
        );

        let our_id = Some(LinuxIdentity {
            dev: (0, 42),
            unique_mount_id: None,
            legacy_mount_id: Some(26),
        });
        let probe = probe_linux_with(
            our_id,
            || mountinfo_probe_stat(lookup_mountinfo_path(mixed_stacked, b"/p/m")),
            || Ok(false),
            |_| unreachable!("statmount is not called when POLLERR is unset"),
        );
        assert!(matches!(
            probe,
            MountProbe::Unknown {
                unverifiable_dead_conn: false,
                ..
            }
        ));

        // Ancestor mount `/p` (25) with a stacked overmount (40) showing `/q` after rename.
        let mixed_ancestor: &[u8] = b"\
22 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
25 22 8:2 / /p rw - ext4 /dev/sdb1 rw\n\
26 25 0:42 / /p/m rw - fuse.infinidysk infinidysk rw\n\
40 25 0:99 / /q rw - tmpfs tmpfs rw\n";
        assert_eq!(
            lookup_mountinfo_path(mixed_ancestor, b"/p/m"),
            MountinfoLookup::Invalid
        );

        // Coherent stacked mount at `/p/m` stays accepted and resolves to the topmost overmount B.
        let coherent_stacked: &[u8] = b"\
22 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
26 22 0:42 / /p/m rw - fuse.infinidysk infinidysk rw\n\
30 26 0:99 / /p/m rw - tmpfs tmpfs rw\n";
        assert_eq!(
            lookup_mountinfo_path(coherent_stacked, b"/p/m"),
            mountinfo_found(30, (0, 99), Some(26), true, false)
        );

        // Invisible-parent chroot roots stay accepted, while a mixed-path child beneath one fails.
        let chroot_coherent: &[u8] = b"\
50 20 8:2 / /p rw - ext4 /dev/sdb1 rw\n\
100 50 0:42 / /p/m rw - fuse.infinidysk infinidysk rw\n";
        assert_eq!(
            lookup_mountinfo_path(chroot_coherent, b"/p/m"),
            mountinfo_found(100, (0, 42), Some(50), true, true)
        );
        let chroot_mixed: &[u8] = b"\
50 20 8:2 / /p rw - ext4 /dev/sdb1 rw\n\
100 50 0:42 / /p/m rw - fuse.infinidysk infinidysk rw\n\
101 100 0:99 / /q/m rw - tmpfs tmpfs rw\n";
        assert_eq!(
            lookup_mountinfo_path(chroot_mixed, b"/p/m"),
            MountinfoLookup::Invalid
        );

        // `read_consistent_mountinfo_with` re-samples past both namespace changes and mixed-path
        // snapshots until a coherent table is read.
        let mut samples = [
            (coherent_stacked.to_vec(), true),
            (mixed_stacked.to_vec(), false),
            (coherent_stacked.to_vec(), false),
        ]
        .into_iter();
        let resampled = read_consistent_mountinfo_with(4, || {
            Ok(samples.next().expect("enough samples for retry"))
        })
        .expect("should succeed once a coherent table is read");
        assert_eq!(resampled, coherent_stacked);
        assert!(samples.next().is_none());

        // Exhausting attempts on mixed-path tables fails closed.
        read_consistent_mountinfo_with(3, || Ok((mixed_stacked.to_vec(), false)))
            .expect_err("persistent mixed-path snapshots must fail closed");
    }

    #[test]
    fn fusermount3_failure_maps_only_busy_to_ebusy() {
        let status = ExitStatus::from_raw(1 << 8);

        let busy = classify_fusermount3_failure(
            status,
            "fusermount3: failed to unmount /tmp/mnt: Device or resource busy\n",
        );
        assert_eq!(busy.raw_os_error(), Some(libc::EBUSY));

        let perm = classify_fusermount3_failure(
            status,
            "fusermount3: failed to unmount /tmp/mnt: Operation not permitted\n",
        );
        assert_eq!(perm.raw_os_error(), None);
        assert!(perm.to_string().contains("Operation not permitted"));

        let path_with_busy = classify_fusermount3_failure(
            status,
            "fusermount3: failed to unmount /tmp/Device or resource busy/mnt: Operation not permitted\n",
        );
        assert_eq!(path_with_busy.raw_os_error(), None);
        assert!(
            path_with_busy
                .to_string()
                .contains("Operation not permitted")
        );

        let path_with_newline_busy = classify_fusermount3_failure(
            status,
            "fusermount3: failed to unmount /tmp/x: Device or resource busy\nmnt: Operation not permitted\n",
        );
        assert_eq!(path_with_newline_busy.raw_os_error(), None);
        assert!(
            path_with_newline_busy
                .to_string()
                .contains("Operation not permitted")
        );

        let missing = classify_fusermount3_failure(
            status,
            "fusermount3: entry for /tmp/mnt not found in /etc/mtab\n",
        );
        assert_eq!(missing.raw_os_error(), None);
        assert!(missing.to_string().contains("not found in /etc/mtab"));

        let empty = classify_fusermount3_failure(status, "");
        assert_eq!(empty.raw_os_error(), None);
        assert!(empty.to_string().contains("fusermount3 -u failed"));
    }

    #[test]
    fn diff_unique_fsid_requires_exactly_one_new_mount() {
        assert_eq!(diff_unique_fsid(&[[1, 2]], &[[1, 2], [3, 4]]), Some([3, 4]));
        assert_eq!(diff_unique_fsid(&[[1, 2]], &[[1, 2]]), None);
        assert_eq!(diff_unique_fsid(&[[1, 2]], &[[1, 2], [3, 4], [5, 6]]), None);
    }

    #[test]
    fn freebsd_capture_rejects_redacted_or_dead_and_checks_order() {
        assert_eq!(select_freebsd_fsid(&[], &[[10, 20]]), Ok([10, 20]));
        assert!(select_freebsd_fsid(&[], &[[0, 0]]).is_err());
        assert!(select_freebsd_fsid(&[[1, 2]], &[[1, 2], [0, 0]]).is_err());

        assert!(is_freebsd_fuse_fstype(b"fusefs"));
        assert!(is_freebsd_fuse_fstype(b"fusefs.infinidysk"));
        assert!(!is_freebsd_fuse_fstype(b"fusefs_other"));
        assert!(!is_freebsd_fuse_fstype(b"ufs"));

        let order = std::cell::RefCell::new(Vec::new());
        let captured = capture_freebsd_with(
            Ok(vec![[1, 2]]),
            || {
                order.borrow_mut().push("after");
                Ok(vec![[1, 2], [10, 20]])
            },
            || {
                order.borrow_mut().push("is_dead");
                Ok(false)
            },
        )
        .expect("live capture succeeds");
        assert_eq!(captured, [10, 20]);
        assert_eq!(*order.borrow(), ["after", "is_dead"]);

        // Dead device during capture rejects the sample (prevents adopting replacement B).
        assert!(capture_freebsd_with(Ok(vec![]), || Ok(vec![[10, 20]]), || Ok(true)).is_err());
    }

    #[test]
    fn freebsd_unmount_verifies_liveness_and_rejects_recycled_or_redacted_fsid() {
        // Redacted [0, 0] refuses without calling getfsstat or unmount(MNT_BYFSID).
        let redacted = try_unmount_freebsd_with(
            Some([0, 0]),
            b"/mnt/a",
            || unreachable!("should fail before getfsstat"),
            || unreachable!("should fail before kevent"),
            || unreachable!("must never drop/unmount FSID:0:0"),
            |_| unreachable!("must never unmount FSID:0:0"),
        );
        assert!(matches!(redacted, UnmountOutcome::UnknownOwnership { .. }));

        // Recycled 16-bit FSID at the EXACT original path with dead device MUST fail closed
        // without calling unmount(MNT_BYFSID) so replacement mount B is never detached.
        let recycled_at_same_path = try_unmount_freebsd_with(
            Some([10, 20]),
            b"/mnt/a",
            || {
                Ok(vec![FreeBsdMountEntry {
                    fstype: b"fusefs".to_vec(),
                    path: b"/mnt/a".to_vec(),
                    fsid: [10, 20],
                }])
            },
            || Ok(true),
            || unreachable!("must never unmount recycled FSID after disconnect"),
            |_| unreachable!("must never unmount recycled FSID after disconnect"),
        );
        assert!(matches!(
            recycled_at_same_path,
            UnmountOutcome::UnknownOwnership {
                unverifiable_dead_conn: true,
                ..
            }
        ));

        // Dead device with absent MNT_NOWAIT entry also fails closed (cannot distinguish
        // completed external unmount from an in-progress competing dounmount).
        let dead_absent = try_unmount_freebsd_with(
            Some([10, 20]),
            b"/mnt/a",
            || Ok(Vec::new()),
            || Ok(true),
            || unreachable!("must not unmount when device is dead"),
            |_| unreachable!("must not unmount when device is dead"),
        );
        assert!(matches!(
            dead_absent,
            UnmountOutcome::UnknownOwnership {
                unverifiable_dead_conn: true,
                ..
            }
        ));

        // FSID reused at another path refuses without calling unmount(MNT_BYFSID).
        let reused = try_unmount_freebsd_with(
            Some([10, 20]),
            b"/mnt/a",
            || {
                Ok(vec![FreeBsdMountEntry {
                    fstype: b"fusefs".to_vec(),
                    path: b"/mnt/other".to_vec(),
                    fsid: [10, 20],
                }])
            },
            || Ok(false),
            || unreachable!("must never unmount reused FSID at another path"),
            |_| unreachable!("must never unmount reused FSID at another path"),
        );
        assert!(matches!(reused, UnmountOutcome::UnknownOwnership { .. }));

        // Absent from MNT_NOWAIT while device is still alive (competing dounmount in progress):
        // must still check MNT_BYFSID authoritatively and preserve EBUSY.
        let busy_in_progress = try_unmount_freebsd_with(
            Some([10, 20]),
            b"/mnt/a",
            || Ok(Vec::new()),
            || Ok(false),
            || {},
            |_| Err(io::Error::from_raw_os_error(libc::EBUSY)),
        );
        assert!(matches!(
            busy_in_progress,
            UnmountOutcome::Refused(err) if err.raw_os_error() == Some(libc::EBUSY)
        ));

        // Absent from MNT_NOWAIT while alive, then authoritative ENOENT confirms external unmount.
        let confirmed = try_unmount_freebsd_with(
            Some([10, 20]),
            b"/mnt/a",
            || Ok(Vec::new()),
            || Ok(false),
            || {},
            |_| Err(io::Error::from_raw_os_error(libc::ENOENT)),
        );
        assert!(matches!(
            confirmed,
            UnmountOutcome::ConfirmedExternalUnmount
        ));

        // Live mount with `fusefs.<subtype>` verifies order: snapshot -> is_dead -> close fd -> unmount.
        let order = std::cell::RefCell::new(Vec::new());
        let ok = try_unmount_freebsd_with(
            Some([10, 20]),
            b"/mnt/a",
            || {
                order.borrow_mut().push("snapshot");
                Ok(vec![FreeBsdMountEntry {
                    fstype: b"fusefs.infinidysk".to_vec(),
                    path: b"/mnt/a".to_vec(),
                    fsid: [10, 20],
                }])
            },
            || {
                order.borrow_mut().push("is_dead");
                Ok(false)
            },
            || order.borrow_mut().push("before_unmount"),
            |fsid| {
                order.borrow_mut().push("unmount");
                assert_eq!(fsid, [10, 20]);
                Ok(())
            },
        );
        assert!(matches!(ok, UnmountOutcome::Unmounted));
        assert_eq!(
            *order.borrow(),
            ["snapshot", "is_dead", "before_unmount", "unmount"]
        );
    }

    #[test]
    fn macos_probe_verifies_liveness_and_rejects_recycled_fsid() {
        // Absent FSID in XNU getfsstat(VFS_ITERATE_NOSKIP_UNMOUNT) confirms external unmount.
        let absent = probe_macos_with(
            [10, 20],
            b"/Volumes/a",
            || {
                Ok(vec![MacOsMountEntry {
                    path: b"/Volumes/a".to_vec(),
                    fsid: [30, 40],
                }])
            },
            || unreachable!("absent FSID confirms external unmount without device check"),
        );
        assert_eq!(absent, MountProbe::ConfirmedExternalUnmount);

        // Recycled 16-bit FSID at original path with dead device fails closed (never detaches B).
        let recycled = probe_macos_with(
            [10, 20],
            b"/Volumes/a",
            || {
                Ok(vec![MacOsMountEntry {
                    path: b"/Volumes/a".to_vec(),
                    fsid: [10, 20],
                }])
            },
            || Ok(true),
        );
        assert!(matches!(
            recycled,
            MountProbe::Unknown {
                unverifiable_dead_conn: true,
                ..
            }
        ));

        // Live device checks snapshot before is_dead and verifies topmost mount at path.
        let order = std::cell::RefCell::new(Vec::new());
        let ours = probe_macos_with(
            [10, 20],
            b"/Volumes/a",
            || {
                order.borrow_mut().push("snapshot");
                Ok(vec![MacOsMountEntry {
                    path: b"/Volumes/a".to_vec(),
                    fsid: [10, 20],
                }])
            },
            || {
                order.borrow_mut().push("is_dead");
                Ok(false)
            },
        );
        assert_eq!(ours, MountProbe::StillOurs);
        assert_eq!(*order.borrow(), ["snapshot", "is_dead"]);

        // Live mount covered by a newer overmount at the same path fails closed.
        let overmounted = probe_macos_with(
            [10, 20],
            b"/Volumes/a",
            || {
                Ok(vec![
                    MacOsMountEntry {
                        path: b"/Volumes/a".to_vec(),
                        fsid: [10, 20],
                    },
                    MacOsMountEntry {
                        path: b"/Volumes/a".to_vec(),
                        fsid: [30, 40],
                    },
                ])
            },
            || Ok(false),
        );
        assert!(matches!(
            overmounted,
            MountProbe::Unknown {
                unverifiable_dead_conn: false,
                ..
            }
        ));
    }

    #[test]
    fn macos_helper_failure_preserves_original_io_error_separately_from_ownership() {
        let wait_err = io::Error::from_raw_os_error(libc::ECHILD);
        match classify_macos_helper_failure(&[[1, 2]], Ok(vec![[1, 2]]), wait_err) {
            MacOsHelperFailureCheck::NotMounted { helper_err } => {
                assert_eq!(helper_err.raw_os_error(), Some(libc::ECHILD));
            }
            other => panic!("expected NotMounted preserving raw errno, got {other:?}"),
        }

        match classify_macos_helper_failure(
            &[[1, 2]],
            Ok(vec![[1, 2], [3, 4]]),
            io::Error::from_raw_os_error(libc::ECHILD),
        ) {
            MacOsHelperFailureCheck::Unknown { reason, helper_err } => {
                assert_eq!(helper_err.raw_os_error(), Some(libc::ECHILD));
                assert!(reason.contains("a new FUSE mount appeared"));
            }
            other => panic!("expected Unknown preserving raw errno, got {other:?}"),
        }

        match classify_macos_helper_failure(
            &[[1, 2]],
            Err(io::Error::from_raw_os_error(libc::EIO)),
            io::Error::from_raw_os_error(libc::ECHILD),
        ) {
            MacOsHelperFailureCheck::Unknown { reason, helper_err } => {
                assert_eq!(helper_err.raw_os_error(), Some(libc::ECHILD));
                assert!(reason.contains("getfsstat could not verify"));
            }
            other => panic!("expected Unknown preserving raw errno, got {other:?}"),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_wait_for_capture_preserves_raw_helper_error_and_times_out_cleanly() {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use super::macos::{MacOsCapturedIdentity, MacOsMount, MacOsResolution};
        use crate::raw::connection::Slot;

        // Delayed capture finishes before the deadline and stores the resolved identity inside
        // `wait_for_capture` itself (verified BEFORE joining the writer or calling resolve_identity),
        // preserving the raw OS error on ConfirmedNotMounted.
        let slot = Arc::new(Slot::default());
        let slot_writer = slot.clone();
        let mount = MacOsMount::new(PathBuf::from("/tmp/nonexistent-fuse-test"), slot);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            slot_writer.put(MacOsCapturedIdentity::ConfirmedNotMounted {
                helper_err: io::Error::from_raw_os_error(libc::ECHILD),
            });
        });
        crate::raw::session::block_on(mount.wait_for_capture(Duration::from_secs(2)));
        assert!(
            mount.is_resolved(),
            "wait_for_capture must populate MacOsIdentity before returning"
        );
        handle.join().expect("writer thread");
        match mount.try_unmount(super::UnmountConnection::Owned(None)) {
            UnmountOutcome::Refused(err) => {
                assert_eq!(err.raw_os_error(), Some(libc::ECHILD), "{err}");
            }
            other => panic!("expected Refused(ECHILD), got {other:?}"),
        }

        // Unknown-ownership outcome after helper wait error also preserves raw errno without
        // authorizing unmount(2).
        let unknown_slot = Arc::new(Slot::default());
        unknown_slot.put(MacOsCapturedIdentity::Unknown {
            reason: "mount_macfuse failed, but a new FUSE mount appeared at the path".into(),
            helper_err: Some(io::Error::from_raw_os_error(libc::ECHILD)),
        });
        let unknown_mount =
            MacOsMount::new(PathBuf::from("/tmp/nonexistent-fuse-test"), unknown_slot);
        match unknown_mount.try_unmount(super::UnmountConnection::Owned(None)) {
            UnmountOutcome::UnknownOwnership {
                err,
                unverifiable_dead_conn: false,
            } => {
                assert_eq!(err.raw_os_error(), Some(libc::ECHILD), "{err}");
            }
            other => panic!("expected UnknownOwnership(ECHILD), got {other:?}"),
        }

        // Unfilled capture waits until the bounded deadline and fails closed as Unknown.
        let never_filled = Arc::new(Slot::default());
        let mount_timeout =
            MacOsMount::new(PathBuf::from("/tmp/nonexistent-fuse-test"), never_filled);
        let started = Instant::now();
        crate::raw::session::block_on(mount_timeout.wait_for_capture(Duration::from_millis(40)));
        assert!(
            started.elapsed() >= Duration::from_millis(30),
            "wait_for_capture must actually wait until the deadline"
        );
        assert!(
            !mount_timeout.is_resolved(),
            "timed-out wait_for_capture must leave identity pending"
        );
        assert!(matches!(
            mount_timeout.resolve_identity(None),
            MacOsResolution::Probe(MountProbe::Unknown { .. })
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_device_dead_check_handles_char_device_and_socket() {
        use std::fs::File;
        use std::io::Write;
        use std::os::fd::AsFd;
        use std::os::unix::net::UnixStream;

        use super::macos::is_macos_device_dead;

        // Character device (`/dev/null`, whose XNU `d_select` is `seltrue`) exercises the
        // `select(exceptfds)` path and reports ready; `poll(events = 0)` would ignore it.
        let dev_null = File::open("/dev/null").expect("open /dev/null");
        assert!(is_macos_device_dead(dev_null.as_fd()).expect("select /dev/null"));

        // Non-character descriptor exercises the `poll(POLLHUP)` path: unread data is still alive,
        // closing the peer marks it dead.
        let (ours, mut peer) = UnixStream::pair().expect("socketpair");
        peer.write_all(b"ping").expect("write ping");
        assert!(!is_macos_device_dead(ours.as_fd()).expect("poll alive socket"));
        // Shut down explicitly before drop so a concurrent test's `fork()` before `exec()`
        // cannot temporarily keep `peer` open across `FD_CLOEXEC`.
        let _ = peer.shutdown(std::net::Shutdown::Both);
        drop(peer);
        assert!(is_macos_device_dead(ours.as_fd()).expect("poll closed socket"));
    }

    #[cfg(target_os = "freebsd")]
    #[test]
    fn freebsd_probe_kqueue_reuses_descriptor_and_detects_eof() {
        use std::io::{Read, Write};
        use std::os::fd::AsFd;
        use std::os::unix::net::UnixStream;

        use super::FreeBsdProbeKqueue;

        let probe = FreeBsdProbeKqueue::new().expect("reserve probe kqueue");
        let (mut ours, mut peer) = UnixStream::pair().expect("socketpair");

        // Idle socket is alive (and EV_DELETE detaches the knote cleanly).
        assert!(!probe.is_dead(ours.as_fd()).expect("probe idle socket"));

        // Readable socket without peer close is still alive.
        peer.write_all(b"ping").expect("write ping");
        assert!(!probe.is_dead(ours.as_fd()).expect("probe readable socket"));

        // Draining and re-probing on the same kqueue stays alive.
        let mut buf = [0u8; 4];
        ours.read_exact(&mut buf).expect("read ping");
        assert!(!probe.is_dead(ours.as_fd()).expect("probe drained socket"));

        // Closing the peer sets EV_EOF.
        let _ = peer.shutdown(std::net::Shutdown::Both);
        drop(peer);
        assert!(probe.is_dead(ours.as_fd()).expect("probe closed socket"));
    }
}
