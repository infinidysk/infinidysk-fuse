//! Mount ownership verification and safe OS unmount.
//!
//! Distinguishes three states before detaching a mount:
//! - [`MountProbe::ConfirmedExternalUnmount`]: our mount instance is provably gone; never unmount
//!   the pathname again.
//! - [`MountProbe::StillOurs`]: our mount instance is still attached and safe to target.
//! - [`MountProbe::Unknown`]: ownership cannot be verified (or another mount covers ours); report
//!   a cleanup error without detaching anything.

use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
#[cfg(any(all(target_os = "linux", feature = "unprivileged"), test))]
use std::process::ExitStatus;
#[cfg(test)]
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::time::Duration;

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
        /// Set on Linux < 6.8 when `POLLERR` is active without a 64-bit unique mount ID.
        /// Explicit `unmount()` still returns an error; `Drop` logs this at debug level so
        /// external unmounts on older kernels do not spam warnings.
        legacy_pollerr: bool,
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
        legacy_pollerr: bool,
    },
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

    #[cfg(target_os = "linux")]
    pub(crate) fn try_unmount(&self, fuse_fd: Option<BorrowedFd<'_>>) -> UnmountOutcome {
        match self {
            MountTarget::Os(os) => os.try_unmount(fuse_fd),
            #[cfg(test)]
            MountTarget::Mock(mock) => mock.try_unmount(),
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn try_unmount(&self) -> UnmountOutcome {
        match self {
            MountTarget::Os(os) => os.try_unmount(),
            #[cfg(test)]
            MountTarget::Mock(mock) => mock.try_unmount(),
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

    #[cfg(target_os = "freebsd")]
    pub(crate) fn capture_freebsd(
        canonical_path: PathBuf,
        before_fsids: io::Result<Vec<[i32; 2]>>,
    ) -> Self {
        Self {
            inner: freebsd::FreeBsdMount::capture(canonical_path, before_fsids),
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn new_macos(
        canonical_path: PathBuf,
        captured: std::sync::Arc<crate::raw::connection::Slot<MacOsCapturedIdentity>>,
    ) -> Self {
        Self {
            inner: macos::MacOsMount::new(canonical_path, captured),
        }
    }

    #[cfg(target_os = "linux")]
    fn try_unmount(&self, fuse_fd: Option<BorrowedFd<'_>>) -> UnmountOutcome {
        self.inner.try_unmount(fuse_fd)
    }

    #[cfg(not(target_os = "linux"))]
    fn try_unmount(&self) -> UnmountOutcome {
        self.inner.try_unmount()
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
}

#[cfg(target_os = "linux")]
pub(crate) fn snapshot_linux_pre_mount(canonical_path: &Path) -> io::Result<LinuxPreMount> {
    linux::snapshot_pre_mount(canonical_path)
}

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
            legacy_pollerr: false,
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
            legacy_pollerr: true,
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
}

/// Selects the Linux mount-stat strategy from the unmounted target directory before calling
/// `mount(2)` or `fusermount3`.
///
/// Running `statx` here on the local directory never touches FUSE. If `statx` returns a mount ID
/// (Linux >= 5.8, where FUSE also honors `AT_STATX_DONT_SYNC`), use [`LinuxStatStrategy::Statx`].
/// If `statx` fails (e.g., Linux 4.9 / glibc 2.28 rejecting `AT_STATX_DONT_SYNC`) or returns no
/// mount ID (Linux 4.11–5.7, where early FUSE kernels ignore `AT_STATX_DONT_SYNC`), fall back to
/// [`LinuxStatStrategy::FdinfoMountinfo`] so post-mount capture and teardown never call `statx` on
/// the FUSE mountpoint. If neither provides a mount ID, refuse setup with `ErrorKind::Unsupported`.
#[cfg(any(target_os = "linux", test))]
fn select_linux_pre_mount_with(
    statx: impl FnOnce() -> io::Result<LinuxPathStat>,
    fdinfo_mountinfo: impl FnOnce() -> io::Result<LinuxPathStat>,
) -> io::Result<(LinuxPathStat, LinuxStatStrategy)> {
    if let Ok(ps) = statx()
        && (ps.unique_mount_id.is_some() || ps.legacy_mount_id.is_some())
    {
        return Ok((ps, LinuxStatStrategy::Statx));
    }

    match fdinfo_mountinfo() {
        Ok(ps) if ps.legacy_mount_id.is_some() => Ok((ps, LinuxStatStrategy::FdinfoMountinfo)),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "kernel provides neither STATX_MNT_ID_UNIQUE, STATX_MNT_ID, nor /proc/self/fdinfo mnt_id; cannot verify mount ownership",
        )),
        Err(err) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "kernel provides no statx mount ID and /proc/self/fdinfo + /proc/self/mountinfo fallback failed: {err}"
            ),
        )),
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
    pre_mount_dev: Option<(u32, u32)>,
    stat_path: impl FnOnce() -> io::Result<LinuxPathStat>,
    fdinfo_conn_minor: impl FnOnce() -> Option<u32>,
    poll_err: impl FnOnce() -> io::Result<bool>,
) -> Result<LinuxIdentity, String> {
    let ps = stat_path().map_err(|err| format!("statx on mount path failed: {err}"))?;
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
    if pre_mount_dev == Some(ps.dev) {
        return Err("mounted path still has the pre-mount directory device".into());
    }
    if ps.unique_mount_id.is_none() && ps.legacy_mount_id.is_none() {
        return Err("kernel did not provide a mount ID via statx or /proc/self/fdinfo".into());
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

/// Parses `fuse_connection:\t<u32>` from `/proc/self/fdinfo/<fd>` (Linux >= 6.16).
#[cfg(any(target_os = "linux", test))]
fn parse_fdinfo_fuse_connection(content: &str) -> Option<u32> {
    content.lines().find_map(|line| {
        let rest = line.strip_prefix("fuse_connection:")?;
        rest.trim().parse::<u32>().ok()
    })
}

/// Parses `mnt_id:\t<u64>` from `/proc/self/fdinfo/<fd>` (Linux >= 3.15), used as a fallback when
/// `statx` supports neither `STATX_MNT_ID_UNIQUE` (6.8+) nor `STATX_MNT_ID` (5.8+).
#[cfg(any(target_os = "linux", test))]
fn parse_fdinfo_mnt_id(content: &str) -> Option<u64> {
    content.lines().find_map(|line| {
        let rest = line.strip_prefix("mnt_id:")?;
        rest.trim().parse::<u64>().ok()
    })
}

/// Finds the `major:minor` device pair for `mnt_id` in `/proc/self/mountinfo`.
#[cfg(any(target_os = "linux", test))]
fn parse_mountinfo_dev_for_mnt_id(content: &str, mnt_id: u64) -> Option<(u32, u32)> {
    content.lines().find_map(|line| {
        let mut fields = line.split(' ');
        let id = fields.next()?.parse::<u64>().ok()?;
        if id != mnt_id {
            return None;
        }
        let _parent_id = fields.next()?;
        let dev = fields.next()?;
        let (major, minor) = dev.split_once(':')?;
        Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?))
    })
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

/// Distilled FreeBSD `getfsstat(MNT_NOWAIT)` entry for portable unmount verification.
#[cfg(any(target_os = "freebsd", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct FreeBsdMountEntry {
    fstype: Vec<u8>,
    path: Vec<u8>,
    fsid: [i32; 2],
}

/// FreeBSD unmount decision logic, parameterized for unit testing on all platforms.
///
/// `getfsstat(MNT_NOWAIT)` can omit a mount while a competing `dounmount` is in progress (which
/// may subsequently fail with `EBUSY`), so absence from `MNT_NOWAIT` never directly yields
/// `ConfirmedExternalUnmount`. Instead, `MNT_NOWAIT` screens out FSID reuse at another path or
/// filesystem type, and `unmount(MNT_BYFSID)` authoritatively checks `mountlist` under kernel
/// locking (`ENOENT` confirms external removal; `EBUSY` and other errors are preserved).
#[cfg(any(target_os = "freebsd", test))]
fn try_unmount_freebsd_with(
    fsid: Option<[i32; 2]>,
    expected_path: &[u8],
    snapshot: impl FnOnce() -> io::Result<Vec<FreeBsdMountEntry>>,
    unmount_by_fsid: impl FnOnce([i32; 2]) -> io::Result<()>,
) -> UnmountOutcome {
    let Some(fsid) = fsid else {
        return UnmountOutcome::UnknownOwnership {
            err: io::Error::other("FreeBSD mount fsid was not captured"),
            legacy_pollerr: false,
        };
    };
    if fsid == [0, 0] {
        return UnmountOutcome::UnknownOwnership {
            err: io::Error::other(
                "FreeBSD mount fsid is redacted ([0, 0]); cannot verify mount ownership",
            ),
            legacy_pollerr: false,
        };
    }

    let mounts = match snapshot() {
        Ok(mounts) => mounts,
        Err(err) => {
            return UnmountOutcome::UnknownOwnership {
                err: io::Error::other(format!("getfsstat failed: {err}")),
                legacy_pollerr: false,
            };
        }
    };

    let reused_elsewhere = mounts.iter().any(|entry| {
        entry.fsid == fsid && (entry.fstype.as_slice() != b"fusefs" || entry.path != expected_path)
    });
    if reused_elsewhere {
        return UnmountOutcome::UnknownOwnership {
            err: io::Error::other(
                "FreeBSD mount fsid is now mounted at a different path or filesystem type",
            ),
            legacy_pollerr: false,
        };
    }

    match unmount_by_fsid(fsid) {
        Ok(()) => UnmountOutcome::Unmounted,
        Err(err) if err.raw_os_error() == Some(libc::ENOENT) => {
            UnmountOutcome::ConfirmedExternalUnmount
        }
        Err(err) => UnmountOutcome::Refused(err),
    }
}

/// Outcome of inspecting `getfsstat` after `mount_macfuse` exited with an error.
///
/// Ownership and error reporting stay separate: zero new FSIDs proves nothing was attached (so
/// teardown must not call `unmount(2)`), while still preserving `helper_err` for the caller.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum MacOsHelperFailureCheck {
    NotMounted { helper_err: String },
    Unknown(String),
}

/// When `mount_macfuse` exits with an error, confirms whether zero new mounts appeared at the path
/// while preserving `helper_err` on every branch.
#[cfg(any(target_os = "macos", test))]
fn classify_macos_helper_failure(
    before: &[[i32; 2]],
    after: io::Result<Vec<[i32; 2]>>,
    helper_err: &io::Error,
) -> MacOsHelperFailureCheck {
    match after {
        Ok(after) if !after.iter().any(|id| !before.contains(id)) => {
            MacOsHelperFailureCheck::NotMounted {
                helper_err: helper_err.to_string(),
            }
        }
        Ok(_) => MacOsHelperFailureCheck::Unknown(format!(
            "mount_macfuse failed ({helper_err}), but a new FUSE mount appeared at the path"
        )),
        Err(err) => MacOsHelperFailureCheck::Unknown(format!(
            "mount_macfuse failed ({helper_err}) and getfsstat could not verify the path: {err}"
        )),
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
    use std::io;
    use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use tracing::warn;

    #[cfg(feature = "unprivileged")]
    use super::classify_fusermount3_failure;
    use super::{
        LinuxIdentity, LinuxPathStat, LinuxPreMount, LinuxStatStrategy, MountProbe, UnmountOutcome,
        capture_linux_with, parse_fdinfo_fuse_connection, parse_fdinfo_mnt_id,
        parse_mountinfo_dev_for_mnt_id, probe_linux_with, select_linux_pre_mount_with,
    };
    #[cfg(feature = "unprivileged")]
    use crate::find_fusermount3;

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
            let identity = match capture_linux_with(
                Some(pre_mount.dev),
                || stat_mount_path(&canonical_path, pre_mount.strategy),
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
                strategy: pre_mount.strategy,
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

        pub(super) fn try_unmount(&self, fuse_fd: Option<BorrowedFd<'_>>) -> UnmountOutcome {
            match self.probe(fuse_fd) {
                MountProbe::ConfirmedExternalUnmount => {
                    return UnmountOutcome::ConfirmedExternalUnmount;
                }
                MountProbe::Unknown {
                    reason,
                    legacy_pollerr,
                } => {
                    return UnmountOutcome::UnknownOwnership {
                        err: io::Error::other(reason),
                        legacy_pollerr,
                    };
                }
                MountProbe::StillOurs => {}
            }

            #[cfg(feature = "unprivileged")]
            if self.unprivileged {
                return self.unmount_fusermount3(fuse_fd);
            }

            self.unmount_direct(fuse_fd)
        }

        fn unmount_direct(&self, fuse_fd: Option<BorrowedFd<'_>>) -> UnmountOutcome {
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
                && self.probe(fuse_fd) == MountProbe::ConfirmedExternalUnmount
            {
                return UnmountOutcome::ConfirmedExternalUnmount;
            }
            UnmountOutcome::Refused(err)
        }

        #[cfg(feature = "unprivileged")]
        fn unmount_fusermount3(&self, fuse_fd: Option<BorrowedFd<'_>>) -> UnmountOutcome {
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
                && self.probe(fuse_fd) == MountProbe::ConfirmedExternalUnmount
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
        )?;
        drop(opath_fd);
        Ok(LinuxPreMount {
            dev: ps.dev,
            strategy,
        })
    }

    fn read_fdinfo_fuse_connection(fd: BorrowedFd<'_>) -> Option<u32> {
        let path = format!("/proc/self/fdinfo/{}", fd.as_raw_fd());
        let content = std::fs::read_to_string(path).ok()?;
        parse_fdinfo_fuse_connection(&content)
    }

    fn open_opath_nofollow(path: &Path) -> io::Result<OwnedFd> {
        let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("mount path contains NUL byte: {err}"),
            )
        })?;

        // SAFETY: `c_path` is NUL-terminated. `O_PATH` opens a path reference without
        // requesting FUSE_OPEN or FUSE_GETATTR.
        let raw_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_fd` was just returned by `open` and is owned exclusively here.
        Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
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
    /// `/proc/self/mountinfo`. Both read kernel VFS/mount tables directly without invoking
    /// `FUSE_GETATTR`, so this never deadlocks before `FUSE_INIT` on Linux 3.15–5.7.
    fn stat_opath_via_fdinfo_mountinfo(raw_fd: libc::c_int) -> io::Result<LinuxPathStat> {
        let fdinfo_path = format!("/proc/self/fdinfo/{raw_fd}");
        let fdinfo = std::fs::read_to_string(&fdinfo_path)?;
        let mnt_id = parse_fdinfo_mnt_id(&fdinfo)
            .ok_or_else(|| io::Error::other(format!("no mnt_id field in {fdinfo_path}")))?;
        let mountinfo = std::fs::read_to_string("/proc/self/mountinfo")?;
        let dev = parse_mountinfo_dev_for_mnt_id(&mountinfo, mnt_id).ok_or_else(|| {
            io::Error::other(format!("mnt_id {mnt_id} not found in /proc/self/mountinfo"))
        })?;
        Ok(LinuxPathStat {
            dev,
            unique_mount_id: None,
            legacy_mount_id: Some(mnt_id),
        })
    }

    /// Opens `path` with `O_PATH | O_NOFOLLOW | O_CLOEXEC`, queries `(dev, mount_id)` using
    /// `strategy` (sending no FUSE request on any supported kernel), and closes the fd before
    /// returning so the mount is never pinned.
    fn stat_mount_path(path: &Path, strategy: LinuxStatStrategy) -> io::Result<LinuxPathStat> {
        let opath_fd = open_opath_nofollow(path)?;
        let res = match strategy {
            LinuxStatStrategy::Statx => stat_opath_via_statx(opath_fd.as_raw_fd()),
            LinuxStatStrategy::FdinfoMountinfo => {
                stat_opath_via_fdinfo_mountinfo(opath_fd.as_raw_fd())
            }
        };
        drop(opath_fd);
        res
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
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        // SAFETY: `pfd` points to one valid `pollfd` struct; timeout 0 is non-blocking.
        let res = unsafe { libc::poll(&mut pfd, 1, 0) };
        if res < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((pfd.revents & libc::POLLERR) != 0)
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
}

// ---------------------------------------------------------------------------
// FreeBSD implementation
// ---------------------------------------------------------------------------

#[cfg(target_os = "freebsd")]
mod freebsd {
    use std::ffi::{CStr, CString, OsStr};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use tracing::warn;

    use super::{FreeBsdMountEntry, UnmountOutcome, select_freebsd_fsid, try_unmount_freebsd_with};

    const _: () = assert!(size_of::<libc::fsid_t>() == size_of::<[i32; 2]>());

    #[derive(Debug)]
    pub(super) struct FreeBsdMount {
        path: PathBuf,
        fsid: Option<[i32; 2]>,
    }

    impl FreeBsdMount {
        pub(super) fn path(&self) -> &Path {
            &self.path
        }

        pub(super) fn capture(
            canonical_path: PathBuf,
            before_fsids: io::Result<Vec<[i32; 2]>>,
        ) -> Self {
            let fsid = match before_fsids {
                Ok(before) => match snapshot_fsids(&canonical_path) {
                    Ok(after) => match select_freebsd_fsid(&before, &after) {
                        Ok(fsid) => Some(fsid),
                        Err(reason) => {
                            warn!(
                                path = %canonical_path.display(),
                                %reason,
                                "cannot verify FreeBSD mount fsid; teardown will refuse to unmount"
                            );
                            None
                        }
                    },
                    Err(err) => {
                        warn!(
                            path = %canonical_path.display(),
                            %err,
                            "post-mount getfsstat failed; teardown will refuse to unmount"
                        );
                        None
                    }
                },
                Err(err) => {
                    warn!(
                        path = %canonical_path.display(),
                        %err,
                        "pre-mount getfsstat failed; teardown will refuse to unmount"
                    );
                    None
                }
            };
            Self {
                path: canonical_path,
                fsid,
            }
        }

        pub(super) fn try_unmount(&self) -> UnmountOutcome {
            try_unmount_freebsd_with(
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
                unmount_by_fsid,
            )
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
                cstr_bytes(&entry.f_fstypename) == b"fusefs"
                    && OsStr::from_bytes(cstr_bytes(&entry.f_mntonname))
                        == canonical_path.as_os_str()
            })
            .map(|entry| fsid_val(entry.f_fsid))
            .collect())
    }

    fn all_mounts() -> io::Result<Vec<libc::statfs>> {
        // SAFETY: `getfsstat(NULL, 0, MNT_NOWAIT)` queries the mount count without blocking on
        // filesystem callbacks.
        let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let capacity = usize::try_from(count).unwrap_or(0).saturating_add(8);
        // SAFETY: `libc::statfs` is a C POD struct where an all-zero bit pattern is valid.
        let mut entries: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; capacity];
        let byte_len = entries
            .len()
            .checked_mul(size_of::<libc::statfs>())
            .and_then(|n| libc::c_long::try_from(n).ok())
            .ok_or_else(|| io::Error::other("getfsstat buffer size overflow"))?;

        // SAFETY: `entries` has `byte_len` writable bytes of `libc::statfs`.
        let n = unsafe { libc::getfsstat(entries.as_mut_ptr(), byte_len, libc::MNT_NOWAIT) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = usize::try_from(n).unwrap_or(0);
        if n >= entries.len() {
            return Err(io::Error::other(
                "getfsstat buffer filled; mount list may be incomplete",
            ));
        }
        entries.truncate(n);
        Ok(entries)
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
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::pin::pin;
    use std::sync::{Arc, Mutex, PoisonError, Weak};
    use std::time::Duration;

    use futures_util::future::{self, Either};
    use nix::mount::{self, MntFlags};
    use tracing::warn;

    use super::{
        MacOsHelperFailureCheck, MountProbe, UnmountOutcome, classify_macos_helper_failure,
        diff_unique_fsid,
    };
    use crate::raw::connection::{FuseConnection, Slot};

    const _: () = assert!(size_of::<libc::fsid_t>() == size_of::<[i32; 2]>());

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum MacOsCapturedIdentity {
        Established([i32; 2]),
        ConfirmedNotMounted { helper_err: String },
        Unknown(String),
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum MacOsIdentity {
        Pending,
        Resolved(MacOsCapturedIdentity),
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum MacOsResolution {
        Probe(MountProbe),
        HelperFailedNotMounted(String),
    }

    /// Captures macOS mount identity immediately when `mount_macfuse` exits, before teardown.
    /// Verifies that the pre-mount baseline succeeded and that the `/dev/macfuse*` descriptor is
    /// still live (`!(POLLERR | POLLHUP)`) immediately after sampling `getfsstat`, so a late
    /// replacement mount is never adopted as ours.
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
                    Err(helper_err) => MacOsCapturedIdentity::Unknown(format!(
                        "mount_macfuse failed ({helper_err}) and pre-mount getfsstat failed: {err}"
                    )),
                    Ok(()) => {
                        MacOsCapturedIdentity::Unknown(format!("pre-mount getfsstat failed: {err}"))
                    }
                };
            }
        };

        if let Err(helper_err) = helper_result {
            return match classify_macos_helper_failure(
                &before,
                snapshot_fsids(canonical_path),
                &helper_err,
            ) {
                MacOsHelperFailureCheck::NotMounted { helper_err } => {
                    MacOsCapturedIdentity::ConfirmedNotMounted { helper_err }
                }
                MacOsHelperFailureCheck::Unknown(reason) => MacOsCapturedIdentity::Unknown(reason),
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
                return MacOsCapturedIdentity::Unknown(format!("getfsstat failed: {err}"));
            }
        };

        // Check device liveness AFTER `snapshot_fsids`: if A was already unmounted before
        // `snapshot_fsids` ran, the descriptor reports POLLERR/POLLHUP (or is already closed),
        // preventing us from adopting a replacement mount B's FSID.
        let Some(conn) = connection.upgrade() else {
            return MacOsCapturedIdentity::Unknown(
                "macFUSE connection closed before mount identity capture finished".into(),
            );
        };
        match poll_is_dead(conn.as_fd()) {
            Ok(false) => {}
            Ok(true) => {
                return MacOsCapturedIdentity::Unknown(
                    "macFUSE connection reported POLLERR/POLLHUP during mount capture".into(),
                );
            }
            Err(err) => {
                return MacOsCapturedIdentity::Unknown(format!(
                    "cannot poll macFUSE device during mount capture: {err}"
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
                MacOsCapturedIdentity::Unknown("cannot uniquely identify macFUSE mount fsid".into())
            }
        }
    }

    fn poll_is_dead(fd: BorrowedFd<'_>) -> io::Result<bool> {
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        // SAFETY: `pfd` points to one valid `pollfd` struct; timeout 0 is non-blocking.
        let res = unsafe { libc::poll(&mut pfd, 1, 0) };
        if res < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((pfd.revents & (libc::POLLERR | libc::POLLHUP)) != 0)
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
            matches!(
                *self.identity.lock().unwrap_or_else(PoisonError::into_inner),
                MacOsIdentity::Resolved(_)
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
            if let Some(resolved) = self.captured.try_take() {
                *self.identity.lock().unwrap_or_else(PoisonError::into_inner) =
                    MacOsIdentity::Resolved(resolved);
                return;
            }

            let expired = Arc::new(async_notify::Notify::new());
            let notify = expired.clone();
            let Ok(_) = std::thread::Builder::new()
                .name("fuse-capture-deadline".into())
                .spawn(move || {
                    std::thread::sleep(limit);
                    notify.notify();
                })
            else {
                return;
            };

            let take = pin!(self.captured.take());
            let deadline = pin!(expired.notified());
            if let Either::Left((resolved, _)) = future::select(take, deadline).await {
                *self.identity.lock().unwrap_or_else(PoisonError::into_inner) =
                    MacOsIdentity::Resolved(resolved);
            }
        }

        pub(super) fn resolve_identity(&self) -> MacOsResolution {
            let mut guard = self.identity.lock().unwrap_or_else(PoisonError::into_inner);

            if matches!(*guard, MacOsIdentity::Pending) {
                match self.captured.try_take() {
                    Some(resolved) => *guard = MacOsIdentity::Resolved(resolved),
                    None => {
                        return MacOsResolution::Probe(MountProbe::unknown(
                            "mount_macfuse helper has not finished mounting",
                        ));
                    }
                }
            }

            let fsid = match &*guard {
                MacOsIdentity::Resolved(MacOsCapturedIdentity::Established(fsid)) => *fsid,
                MacOsIdentity::Resolved(MacOsCapturedIdentity::ConfirmedNotMounted {
                    helper_err,
                }) => {
                    return MacOsResolution::HelperFailedNotMounted(helper_err.clone());
                }
                MacOsIdentity::Resolved(MacOsCapturedIdentity::Unknown(reason)) => {
                    return MacOsResolution::Probe(MountProbe::unknown(reason.clone()));
                }
                MacOsIdentity::Pending => {
                    return MacOsResolution::Probe(MountProbe::unknown(
                        "macFUSE identity is still pending",
                    ));
                }
            };
            drop(guard);

            MacOsResolution::Probe(self.probe_fsid(fsid))
        }

        fn probe_fsid(&self, fsid: [i32; 2]) -> MountProbe {
            let mounts = match all_mounts() {
                Ok(m) => m,
                Err(err) => return MountProbe::unknown(format!("getfsstat failed: {err}")),
            };

            let present = mounts.iter().any(|entry| fsid_val(entry.f_fsid) == fsid);
            if !present {
                return MountProbe::ConfirmedExternalUnmount;
            }

            let topmost_at_path = mounts
                .iter()
                .rev()
                .find(|entry| {
                    OsStr::from_bytes(cstr_bytes(&entry.f_mntonname)) == self.path.as_os_str()
                })
                .map(|entry| fsid_val(entry.f_fsid));

            if topmost_at_path == Some(fsid) {
                MountProbe::StillOurs
            } else {
                MountProbe::unknown("macFUSE mount is no longer the topmost mount at path")
            }
        }

        pub(super) fn try_unmount(&self) -> UnmountOutcome {
            match self.resolve_identity() {
                MacOsResolution::HelperFailedNotMounted(helper_err) => {
                    return UnmountOutcome::Refused(io::Error::other(helper_err));
                }
                MacOsResolution::Probe(MountProbe::ConfirmedExternalUnmount) => {
                    return UnmountOutcome::ConfirmedExternalUnmount;
                }
                MacOsResolution::Probe(MountProbe::Unknown {
                    reason,
                    legacy_pollerr,
                }) => {
                    return UnmountOutcome::UnknownOwnership {
                        err: io::Error::other(reason),
                        legacy_pollerr,
                    };
                }
                MacOsResolution::Probe(MountProbe::StillOurs) => {}
            }

            match mount::unmount(&self.path, MntFlags::empty()) {
                Ok(()) => UnmountOutcome::Unmounted,
                Err(errno) => {
                    let err = io::Error::from(errno);
                    if matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOENT))
                        && self.resolve_identity()
                            == MacOsResolution::Probe(MountProbe::ConfirmedExternalUnmount)
                    {
                        return UnmountOutcome::ConfirmedExternalUnmount;
                    }
                    UnmountOutcome::Refused(err)
                }
            }
        }
    }

    pub(super) fn snapshot_fsids(canonical_path: &Path) -> io::Result<Vec<[i32; 2]>> {
        let mounts = all_mounts()?;
        Ok(mounts
            .into_iter()
            .filter(|entry| {
                let fstype = cstr_bytes(&entry.f_fstypename);
                let is_fuse = fstype.starts_with(b"macfuse")
                    || fstype.starts_with(b"osxfuse")
                    || fstype == b"fuse";
                is_fuse
                    && OsStr::from_bytes(cstr_bytes(&entry.f_mntonname))
                        == canonical_path.as_os_str()
            })
            .map(|entry| fsid_val(entry.f_fsid))
            .collect())
    }

    fn all_mounts() -> io::Result<Vec<libc::statfs>> {
        // SAFETY: `getfsstat(NULL, 0, MNT_NOWAIT)` queries the mount count without blocking on
        // filesystem callbacks.
        let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let capacity = usize::try_from(count).unwrap_or(0).saturating_add(8);
        // SAFETY: `libc::statfs` is a C POD struct where an all-zero bit pattern is valid.
        let mut entries: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; capacity];
        let byte_len = entries
            .len()
            .checked_mul(size_of::<libc::statfs>())
            .and_then(|n| libc::c_int::try_from(n).ok())
            .ok_or_else(|| io::Error::other("getfsstat buffer size overflow"))?;

        // SAFETY: `entries` has `byte_len` writable bytes of `libc::statfs`.
        let n = unsafe { libc::getfsstat(entries.as_mut_ptr(), byte_len, libc::MNT_NOWAIT) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = usize::try_from(n).unwrap_or(0);
        if n >= entries.len() {
            return Err(io::Error::other(
                "getfsstat buffer filled; mount list may be incomplete",
            ));
        }
        entries.truncate(n);
        Ok(entries)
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
        MacOsHelperFailureCheck, MountProbe, UnmountOutcome, capture_linux_with,
        classify_fusermount3_failure, classify_macos_helper_failure, diff_unique_fsid,
        parse_fdinfo_fuse_connection, parse_fdinfo_mnt_id, parse_mountinfo_dev_for_mnt_id,
        probe_linux_with, select_freebsd_fsid, select_linux_pre_mount_with,
        try_unmount_freebsd_with,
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
                legacy_pollerr: false,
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
                legacy_pollerr: false,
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
                legacy_pollerr: true,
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
                legacy_pollerr: false,
                ..
            }
        ));
    }

    #[test]
    fn linux_capture_binds_to_connection_and_rejects_early_pollerr() {
        let order = std::cell::RefCell::new(Vec::new());
        let ok = capture_linux_with(
            Some((8, 1)),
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
                Some((8, 1)),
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
                Some((8, 1)),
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
                Some((0, 42)),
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
                Some((8, 1)),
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
    fn linux_pre_mount_selects_statx_or_fdinfo_fallback_and_refuses_when_neither_works() {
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
            )
            .unwrap();
            assert_eq!(ps.dev, (8, 1));
            assert_eq!(strategy, LinuxStatStrategy::FdinfoMountinfo);
        }

        // Neither statx mount ID nor fdinfo/mountinfo available -> Unsupported before mount.
        let err = select_linux_pre_mount_with(
            || Err(io::Error::from_raw_os_error(libc::ENOSYS)),
            || Err(io::Error::from_raw_os_error(libc::ENOENT)),
        )
        .expect_err("must refuse mount when neither statx nor fdinfo/mountinfo works");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[test]
    fn fdinfo_and_mountinfo_parsers_extract_ids_and_dev() {
        let sample = "pos:\t0\nflags:\t02004002\nmnt_id:\t23\nfuse_connection:\t42\n";
        assert_eq!(parse_fdinfo_fuse_connection(sample), Some(42));
        assert_eq!(parse_fdinfo_mnt_id(sample), Some(23));
        assert_eq!(parse_fdinfo_fuse_connection("pos:\t0\nmnt_id:\t23\n"), None);
        assert_eq!(parse_fdinfo_mnt_id("pos:\t0\nflags:\t02004002\n"), None);

        let mountinfo = "\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw\n\
23 22 0:42 / /tmp/my\\040mount rw,nosuid,nodev - fuse.infinidysk infinidysk rw\n";
        assert_eq!(parse_mountinfo_dev_for_mnt_id(mountinfo, 22), Some((8, 1)));
        assert_eq!(parse_mountinfo_dev_for_mnt_id(mountinfo, 23), Some((0, 42)));
        assert_eq!(parse_mountinfo_dev_for_mnt_id(mountinfo, 99), None);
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
    fn freebsd_capture_rejects_redacted_zero_fsid() {
        assert_eq!(select_freebsd_fsid(&[], &[[10, 20]]), Ok([10, 20]));
        assert!(select_freebsd_fsid(&[], &[[0, 0]]).is_err());
        assert!(select_freebsd_fsid(&[[1, 2]], &[[1, 2], [0, 0]]).is_err());
    }

    #[test]
    fn freebsd_unmount_verifies_authoritatively_and_rejects_reuse_or_redacted_fsid() {
        // Redacted [0, 0] refuses without calling unmount(MNT_BYFSID).
        let redacted = try_unmount_freebsd_with(
            Some([0, 0]),
            b"/mnt/a",
            || unreachable!("should fail before getfsstat"),
            |_| unreachable!("must never unmount FSID:0:0"),
        );
        assert!(matches!(redacted, UnmountOutcome::UnknownOwnership { .. }));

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
            |_| unreachable!("must never unmount reused FSID at another path"),
        );
        assert!(matches!(reused, UnmountOutcome::UnknownOwnership { .. }));

        // Absent from MNT_NOWAIT (competing dounmount in progress): must still check MNT_BYFSID
        // authoritatively and preserve EBUSY instead of reporting false ConfirmedExternalUnmount.
        let busy_in_progress = try_unmount_freebsd_with(
            Some([10, 20]),
            b"/mnt/a",
            || Ok(Vec::new()),
            |_| Err(io::Error::from_raw_os_error(libc::EBUSY)),
        );
        assert!(matches!(
            busy_in_progress,
            UnmountOutcome::Refused(err) if err.raw_os_error() == Some(libc::EBUSY)
        ));

        // Absent from MNT_NOWAIT and authoritative ENOENT confirms external unmount.
        let confirmed = try_unmount_freebsd_with(
            Some([10, 20]),
            b"/mnt/a",
            || Ok(Vec::new()),
            |_| Err(io::Error::from_raw_os_error(libc::ENOENT)),
        );
        assert!(matches!(
            confirmed,
            UnmountOutcome::ConfirmedExternalUnmount
        ));

        // Matching entry at path unmounts cleanly.
        let ok = try_unmount_freebsd_with(
            Some([10, 20]),
            b"/mnt/a",
            || {
                Ok(vec![FreeBsdMountEntry {
                    fstype: b"fusefs".to_vec(),
                    path: b"/mnt/a".to_vec(),
                    fsid: [10, 20],
                }])
            },
            |fsid| {
                assert_eq!(fsid, [10, 20]);
                Ok(())
            },
        );
        assert!(matches!(ok, UnmountOutcome::Unmounted));
    }

    #[test]
    fn macos_helper_failure_preserves_helper_error_separately_from_ownership() {
        let helper_err = io::Error::other("mount_macfuse exited with status 1");
        assert_eq!(
            classify_macos_helper_failure(&[[1, 2]], Ok(vec![[1, 2]]), &helper_err),
            MacOsHelperFailureCheck::NotMounted {
                helper_err: "mount_macfuse exited with status 1".into(),
            }
        );

        let new_mount =
            classify_macos_helper_failure(&[[1, 2]], Ok(vec![[1, 2], [3, 4]]), &helper_err);
        assert!(matches!(
            new_mount,
            MacOsHelperFailureCheck::Unknown(ref reason)
                if reason.contains("mount_macfuse exited with status 1")
        ));

        let stat_err = classify_macos_helper_failure(
            &[[1, 2]],
            Err(io::Error::from_raw_os_error(libc::EIO)),
            &helper_err,
        );
        assert!(matches!(
            stat_err,
            MacOsHelperFailureCheck::Unknown(ref reason)
                if reason.contains("mount_macfuse exited with status 1")
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_wait_for_capture_resolves_delayed_identity_and_times_out_cleanly() {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use super::macos::{MacOsCapturedIdentity, MacOsMount, MacOsResolution};
        use crate::raw::connection::Slot;

        // Delayed capture finishes before the deadline and stores the resolved identity inside
        // `wait_for_capture` itself (verified BEFORE joining the writer or calling resolve_identity).
        let slot = Arc::new(Slot::default());
        let slot_writer = slot.clone();
        let mount = MacOsMount::new(PathBuf::from("/tmp/nonexistent-fuse-test"), slot);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            slot_writer.put(MacOsCapturedIdentity::ConfirmedNotMounted {
                helper_err: "mount_macfuse exited with status 1".into(),
            });
        });
        crate::raw::session::block_on(mount.wait_for_capture(Duration::from_secs(2)));
        assert!(
            mount.is_resolved(),
            "wait_for_capture must populate MacOsIdentity::Resolved before returning"
        );
        handle.join().expect("writer thread");
        assert_eq!(
            mount.resolve_identity(),
            MacOsResolution::HelperFailedNotMounted("mount_macfuse exited with status 1".into())
        );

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
            mount_timeout.resolve_identity(),
            MacOsResolution::Probe(MountProbe::Unknown { .. })
        ));
    }
}
