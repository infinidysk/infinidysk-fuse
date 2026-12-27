//! Mount ownership verification and safe OS unmount.
//!
//! Distinguishes three states before detaching a mount:
//! - [`MountProbe::ConfirmedExternalUnmount`]: our mount instance is provably gone; never unmount
//!   the pathname again.
//! - [`MountProbe::StillOurs`]: the mount matches the identity the OS could provide.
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
#[cfg(any(target_os = "linux", target_os = "macos", test))]
use std::time::Duration;
#[cfg(any(target_os = "linux", test))]
use std::time::Instant;

use crate::raw::connection::FuseConnection;

#[cfg(target_os = "linux")]
pub(crate) use linux::canonicalize_mount_path;

/// Canonicalizes `path` before mounting, while it is still an ordinary local directory.
#[cfg(not(target_os = "linux"))]
pub(crate) fn canonicalize_mount_path(path: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(path)
}

/// Ownership state of our mount instance before attempting OS unmount.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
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
        /// non-recyclable mount-instance ID (Linux without `listmount` and `statmount`, macOS with
        /// 16-bit wrapping FSIDs). Not set when Linux still shows our device and mount ID at the
        /// path, because the mount can then still be attached. Explicit `unmount()` still returns
        /// an error; `Drop` logs at debug level for clean external unmounts and warn level after
        /// session failure.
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
        /// True only for the first attempt after the session failed. The processes that waited for
        /// a reply have just been woken and keep the mount busy until they leave the kernel, so
        /// the attempt tries again for a moment.
        #[cfg_attr(
            not(target_os = "linux"),
            expect(dead_code, reason = "only Linux tries again")
        )]
        retry_busy: bool,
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
            Self::Live { probe, weak, .. } => probe.take().or_else(|| weak.upgrade()),
            Self::Owned(arc) => arc.clone(),
        }
    }

    #[cfg(target_os = "linux")]
    fn upgrade_for_reprobe(&self) -> Option<Arc<FuseConnection>> {
        match self {
            Self::Live { probe, weak, .. } => probe.clone().or_else(|| weak.upgrade()),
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

    /// With `lazy`, open files do not refuse the unmount. Only Linux has such a detach, and
    /// `MountHandle::unmount_lazy` exists only there.
    pub(crate) fn try_unmount(&self, conn: UnmountConnection, lazy: bool) -> UnmountOutcome {
        match self {
            MountTarget::Os(os) => os.try_unmount(conn, lazy),
            #[cfg(test)]
            MountTarget::Mock(mock) => {
                drop(conn);
                mock.try_unmount(lazy)
            }
        }
    }

    /// Whether only a live connection can prove that the mount is ours, on Linux without a unique
    /// mount ID.
    pub(crate) fn needs_live_connection(&self) -> bool {
        match self {
            #[cfg(target_os = "linux")]
            MountTarget::Os(os) => os.inner.needs_live_connection(),
            #[cfg(not(target_os = "linux"))]
            MountTarget::Os(_) => false,
            #[cfg(test)]
            MountTarget::Mock(_) => false,
        }
    }

    /// The Linux connection id, if the mount was identified.
    pub(crate) fn connection_id(&self) -> Option<u32> {
        match self {
            #[cfg(target_os = "linux")]
            MountTarget::Os(os) => os.inner.connection_id(),
            #[cfg(not(target_os = "linux"))]
            MountTarget::Os(_) => None,
            #[cfg(test)]
            MountTarget::Mock(_) => None,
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
    fn try_unmount(&self, lazy: bool) -> UnmountOutcome;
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
    /// and attempts an unmount in the calling thread's mount namespace.
    #[cfg(target_os = "linux")]
    pub(crate) fn rollback_failed_mount(&self, fuse_fd: Arc<OwnedFd>) {
        self.inner.rollback_failed_mount(fuse_fd);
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

    fn try_unmount(&self, conn: UnmountConnection, lazy: bool) -> UnmountOutcome {
        #[cfg(target_os = "linux")]
        return self.inner.try_unmount(conn, lazy);
        #[cfg(not(target_os = "linux"))]
        {
            let _ = lazy;
            self.inner.try_unmount(conn)
        }
    }

    #[cfg(target_os = "macos")]
    async fn wait_for_capture(&self, limit: Duration) {
        self.inner.wait_for_capture(limit).await;
    }
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LinuxPreMount {
    dev: (u32, u32),
    /// The mount that covers the directory must be the parent of the new FUSE mount.
    /// It can be invisible in a plain `chroot`.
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

#[cfg(any(target_os = "linux", target_os = "macos", test))]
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
    stat: LinuxPathStat,
    /// Monotonic mount ID from `listmount` and `statmount` (Linux >= 6.8).
    unique_mount_id: Option<u64>,
}

/// Mount table entry covering the canonical path.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LinuxPathStat {
    dev: (u32, u32),
    /// Recyclable mount ID from the calling thread's `mountinfo`.
    legacy_mount_id: u64,
}

/// How long an ownership check waits for the connection to end after `statmount` stopped finding
/// the mount. The mount can leave the namespace a little before its connection ends. In stress
/// runs, a retry worked after up to 54 ms.
///
/// The connection can also live on, for example through a private copy of the mount namespace or
/// an open file after a lazy unmount. Then the check fails this much later.
#[cfg(any(target_os = "linux", test))]
const CONNECTION_END_LIMIT: Duration = Duration::from_millis(250);

/// Linux ownership decision logic, parameterized for unit testing on all platforms.
///
/// Order of checks matters: `stat_path` MUST be queried before `poll_err`, so that observing
/// `POLLERR == false` proves the superblock was still alive (and its `st_dev` could not be reused)
/// at the moment `stat_path` ran.
///
/// `poll_err` waits up to the given time for `POLLERR`. Only after `statmount` returned `ENOENT`
/// can it run a second time. That order is safe: Linux never reuses a unique mount ID, and a
/// connection that ended stays ended.
#[cfg(any(target_os = "linux", test))]
fn probe_linux_with(
    identity: Option<LinuxIdentity>,
    stat_path: impl FnOnce() -> io::Result<LinuxPathStat>,
    mut poll_err: impl FnMut(Duration) -> io::Result<bool>,
    statmount: impl FnOnce(u64) -> io::Result<()>,
) -> MountProbe {
    let Some(identity) = identity else {
        return MountProbe::unknown("mount identity was not captured at mount time");
    };

    // Check path st_dev/mnt_id FIRST, then poll `/dev/fuse` for POLLERR.
    let path_stat = stat_path();
    let has_pollerr = match poll_err(Duration::ZERO) {
        Ok(err) => err,
        Err(err) => {
            return MountProbe::unknown(format!(
                "cannot poll fuse device to verify mount ownership: {err}"
            ));
        }
    };

    if let Some(uid) = identity.unique_mount_id {
        // While the original unique ID still exists, its mountinfo ID cannot have been
        // recycled. Check this AFTER sampling the topmost mount, including on a live
        // connection where a bind mount can keep the superblock alive.
        match statmount(uid) {
            Ok(()) => {}
            Err(err)
                if err.raw_os_error() == Some(libc::ENOENT)
                    && (has_pollerr || matches!(poll_err(CONNECTION_END_LIMIT), Ok(true))) =>
            {
                return MountProbe::ConfirmedExternalUnmount;
            }
            Err(err) => {
                return MountProbe::unknown(format!(
                    "cannot query unique mount ID via statmount: {err}"
                ));
            }
        }
    } else if has_pollerr {
        // The device and legacy mount ID can both be recycled after disconnect. A match is good
        // enough to report the mount, but not to detach it.
        if path_stat.is_ok_and(|ps| ps == identity.stat) {
            return MountProbe::unknown(
                "the fuse connection ended, and a mount with our device and mount ID is still at \
                 the path; without a unique mount ID it can be our dead mount or a replacement",
            );
        }
        return MountProbe::Unknown {
            reason: "cannot verify mount ownership after POLLERR without a unique mount ID".into(),
            unverifiable_dead_conn: true,
        };
    }

    // ponytail: A bind can keep the superblock alive while Linux recycles the legacy ID
    // for a new bind at the same path. Allow listmount and statmount to distinguish them.
    match path_stat {
        Ok(ps) if ps == identity.stat => MountProbe::StillOurs,
        Ok(_) => {
            MountProbe::unknown("topmost mount at path does not match our device and mount ID")
        }
        Err(err) => MountProbe::unknown(format!("cannot verify mount path in mountinfo: {err}")),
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
    stat_path: impl FnOnce() -> io::Result<LinuxIdentity>,
    fdinfo_conn_minor: impl FnOnce() -> Option<u32>,
    poll_err: impl FnOnce() -> io::Result<bool>,
) -> Result<LinuxIdentity, String> {
    let identity =
        stat_path().map_err(|err| format!("failed to query mount path identity: {err}"))?;
    let has_pollerr = poll_err()
        .map_err(|err| format!("poll on fuse device during mount capture failed: {err}"))?;
    if has_pollerr {
        return Err("fuse connection already reported POLLERR during mount capture".into());
    }
    let dev = identity.stat.dev;
    if dev.0 != 0 {
        return Err(format!(
            "mounted path has non-anonymous device {}:{} instead of FUSE",
            dev.0, dev.1
        ));
    }
    if pre_mount_dev == dev {
        return Err("mounted path still has the pre-mount directory device".into());
    }
    if let Some(conn_minor) = fdinfo_conn_minor()
        && dev != (0, conn_minor)
    {
        return Err(format!(
            "mounted path device {}:{} does not match fuse_connection 0:{}",
            dev.0, dev.1, conn_minor
        ));
    }
    Ok(identity)
}

/// Parses `fuse_connection:\t<u32>` from `/proc/self/fdinfo/<fd>` bytes (Linux >= 6.16).
#[cfg(any(target_os = "linux", test))]
fn parse_fdinfo_fuse_connection(content: &[u8]) -> Option<u32> {
    content.split(|&b| b == b'\n').find_map(|line| {
        let rest = line.strip_prefix(b"fuse_connection:")?;
        std::str::from_utf8(rest).ok()?.trim().parse::<u32>().ok()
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

/// Reads `mountinfo` at least 8 times, and for up to `limit`, until a snapshot has no namespace
/// change and passes [`MountinfoTable::parse`] (catching mid-read directory renames that leave
/// conflicting visible parent/child mount points without bumping the mount namespace event
/// counter).
///
/// Never uses a sample from a table that changed during the read. Such a table can miss our row
/// (before Linux v5.8), or pair it with the unique ID of a later mount.
///
/// Blocks the calling thread between attempts. An `await` here would let a caller cancel between
/// the mount and the capture of its identity.
#[cfg(any(target_os = "linux", test))]
fn read_consistent_mountinfo_with<T, F: FnOnce() -> io::Result<bool>>(
    limit: Duration,
    mut read_once: impl FnMut() -> io::Result<(Vec<u8>, F)>,
    mut sample: impl FnMut(&MountinfoTable<'_>) -> io::Result<T>,
) -> io::Result<T> {
    /// Frees the CPU between reads. Short next to one read of a large table.
    const PAUSE: Duration = Duration::from_millis(1);
    const MIN_READS: usize = 8;

    let deadline = Instant::now() + limit;
    for reads in 1.. {
        let (content, changed) = read_once()?;
        if let Some(table) = MountinfoTable::parse(&content) {
            // Keep the namespace change check after listmount/statmount too. Otherwise an
            // unmount could recycle a mountinfo ID between the two samples.
            let result = sample(&table);
            if !changed()? {
                return result;
            }
        }
        if reads >= MIN_READS && Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(PAUSE);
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
fn lookup_mountinfo_path(table: &MountinfoTable<'_>, target_path: &[u8]) -> MountinfoLookup {
    if !target_path.starts_with(b"/") {
        return MountinfoLookup::Invalid;
    }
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

/// Pre-mount sample of the target directory.
///
/// `covering_mnt_id` is the covering mount, which the new FUSE mount must have as its parent. When
/// no visible mount covers the directory (a plain `chroot`), `dev` comes from `stat` and
/// `covering_mnt_id` is `None`; the new FUSE mount must then have an invisible parent too.
#[cfg(any(target_os = "linux", test))]
fn mountinfo_pre_mount_stat(
    lookup: MountinfoLookup,
    stat_dev: impl FnOnce() -> io::Result<(u32, u32)>,
) -> io::Result<LinuxPreMount> {
    match lookup {
        MountinfoLookup::Found(mount) => Ok(LinuxPreMount {
            dev: mount.dev,
            covering_mnt_id: Some(mount.mnt_id),
        }),
        MountinfoLookup::NotCovered => Ok(LinuxPreMount {
            dev: stat_dev()?,
            covering_mnt_id: None,
        }),
        MountinfoLookup::Invalid => Err(io::Error::other(
            "cannot resolve the mount path unambiguously in mountinfo",
        )),
    }
}

/// Post-mount sample from the calling thread's mount table.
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
        legacy_mount_id: mount.mnt_id,
    })
}

/// Teardown sample of the topmost mount at the path,
/// compared against the captured identity by [`probe_linux_with`].
#[cfg(any(target_os = "linux", test))]
fn mountinfo_probe_stat(lookup: MountinfoLookup) -> io::Result<LinuxPathStat> {
    match lookup {
        MountinfoLookup::Found(mount) if !mount.at_target => Err(io::Error::other(
            "the saved path is no longer a mount point",
        )),
        MountinfoLookup::Found(mount) => Ok(LinuxPathStat {
            dev: mount.dev,
            legacy_mount_id: mount.mnt_id,
        }),
        MountinfoLookup::NotCovered | MountinfoLookup::Invalid => Err(io::Error::other(
            "cannot resolve the mount path unambiguously in mountinfo",
        )),
    }
}

/// Classifies a non-zero `fusermount3 -u` exit (run with `LC_ALL=C`).
///
/// Only an explicit busy error at the end of the C-locale diagnostic (`: Device or resource busy`
/// with glibc, `: Resource busy` with musl) maps to `EBUSY`, so a mount path containing that phrase
/// (even with embedded newlines) does not mask another error such as permission denied. All other
/// failures preserve the exit status and stderr message.
#[cfg(any(all(target_os = "linux", feature = "unprivileged"), test))]
fn classify_fusermount3_failure(status: ExitStatus, stderr: &str) -> io::Error {
    let trimmed = stderr.trim();
    let last = trimmed
        .rsplit_once(": ")
        .map_or(trimmed, |(_, message)| message);
    if matches!(last, "Device or resource busy" | "Resource busy") {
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
/// On FreeBSD 15.0, and on 14.3 and older, `getfsstat` redacts `f_fsid` to `[0, 0]` for everyone
/// except root outside a jail. FreeBSD 14.4, 15.1 and newer (freebsd-src d4f25d0c7957) show the
/// FSID of our mount, except in a jail with `enforce_statfs` above 1, where the kernel also refuses
/// to mount.
/// Accepting `[0, 0]` would make `unmount("FSID:0:0", MNT_BYFSID)` fail with `ENOENT` and look
/// like a confirmed external unmount while the mount remains attached.
// ponytail: a mount with a redacted FSID fails closed to `UnknownOwnership`. For a verified
// unmount, use FreeBSD 14.4, 15.1 or newer.
#[cfg(any(target_os = "freebsd", test))]
fn select_freebsd_fsid(before: &[[i32; 2]], after: &[[i32; 2]]) -> Result<[i32; 2], &'static str> {
    let fsid =
        diff_unique_fsid(before, after).ok_or("cannot uniquely identify FreeBSD mount fsid")?;
    if fsid == [0, 0] {
        return Err("FreeBSD getfsstat returned redacted fsid [0, 0]");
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
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    #[cfg(feature = "unprivileged")]
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use linux_raw_sys::general::{
        __NR_listmount, __NR_statmount, MNT_ID_REQ_SIZE_VER0, STATMOUNT_MNT_BASIC,
        STATMOUNT_SB_BASIC, mnt_id_req, statmount,
    };
    use tracing::{debug, warn};

    #[cfg(feature = "unprivileged")]
    use super::classify_fusermount3_failure;
    use super::{
        LinuxIdentity, LinuxPathStat, LinuxPreMount, MountProbe, MountinfoTable, UnmountConnection,
        UnmountOutcome, capture_linux_with, lookup_mountinfo_path, mountinfo_capture_stat,
        mountinfo_pre_mount_stat, mountinfo_probe_stat, parse_fdinfo_fuse_connection,
        probe_linux_with, read_consistent_mountinfo_with, thread_mountinfo_path,
    };
    #[cfg(feature = "unprivileged")]
    use crate::find_fusermount3;
    use crate::raw::connection::{FuseConnection, reject_during};
    #[cfg(feature = "unprivileged")]
    use crate::raw::connection::{spawn_without_devices, unmount_unfinished};

    #[derive(Debug)]
    pub(super) struct LinuxMount {
        path: PathBuf,
        #[cfg(feature = "unprivileged")]
        unprivileged: bool,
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
                pre_mount.dev,
                || {
                    read_mountinfo(MOUNTINFO_SETTLE_LIMIT, |table| {
                        capture_from_table(
                            table,
                            &canonical_path,
                            pre_mount,
                            list_mounts,
                            stat_mount,
                        )
                    })
                },
                || read_fdinfo_fuse_connection(fuse_fd),
                || poll_has_err(fuse_fd, Duration::ZERO),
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
                identity,
            }
        }

        pub(super) fn needs_live_connection(&self) -> bool {
            self.identity.is_some_and(|id| id.unique_mount_id.is_none())
        }

        /// Linux names a connection after its device number (`fuse_ctl_add_conn` in
        /// `fs/fuse/control.c`, v6.18). That is the minor, because capture requires major 0.
        pub(super) fn connection_id(&self) -> Option<u32> {
            self.identity.map(|id| id.stat.dev.1)
        }

        fn probe(&self, fuse_fd: Option<BorrowedFd<'_>>) -> MountProbe {
            self.probe_with_children(fuse_fd).0
        }

        /// Also returns whether the topmost mount at the path has other mounts below it. Both
        /// answers come from the same mountinfo sample.
        fn probe_with_children(&self, fuse_fd: Option<BorrowedFd<'_>>) -> (MountProbe, bool) {
            self.probe_with(MOUNTINFO_SETTLE_LIMIT, |limit| {
                connection_ended(fuse_fd, limit)
            })
        }

        fn probe_with(
            &self,
            settle_limit: Duration,
            poll_err: impl FnMut(Duration) -> io::Result<bool>,
        ) -> (MountProbe, bool) {
            let mut has_children = false;
            let probe = probe_linux_with(
                self.identity,
                || {
                    read_mountinfo(settle_limit, |table| {
                        let stat = mountinfo_probe_stat(lookup_mountinfo_path(
                            table,
                            self.path.as_os_str().as_bytes(),
                        ))?;
                        has_children = table.children_of(stat.legacy_mount_id).next().is_some();
                        Ok(stat)
                    })
                },
                poll_err,
                |id| stat_mount(id).map(|_| ()),
            );
            (probe, has_children)
        }

        fn probe_initial(&self, conn: &mut UnmountConnection) -> (MountProbe, bool) {
            let live = conn.take_for_probe();
            let fuse_fd = live.as_deref().and_then(FuseConnection::as_fd_opt);
            self.probe_with_children(fuse_fd)
        }

        fn probe_with_conn(&self, conn: &UnmountConnection) -> MountProbe {
            let live = conn.upgrade_for_reprobe();
            let fuse_fd = live.as_deref().and_then(FuseConnection::as_fd_opt);
            self.probe(fuse_fd)
        }

        pub(super) fn rollback_failed_mount(&self, fuse_fd: Arc<OwnedFd>) {
            let probe = self.probe(Some(fuse_fd.as_fd()));
            drop(fuse_fd);
            match probe {
                #[cfg(feature = "unprivileged")]
                MountProbe::StillOurs if self.unprivileged => match find_fusermount3() {
                    Ok(helper) => unmount_unfinished(&helper, self.path.as_os_str()),
                    Err(err) => warn!(
                        path = %self.path.display(),
                        %err,
                        "unmount after an unfinished mount call failed"
                    ),
                },
                MountProbe::StillOurs => {
                    // A lazy detach could also remove mounts below the verified mount.
                    if let Err(err) =
                        nix::mount::umount2(&self.path, nix::mount::MntFlags::UMOUNT_NOFOLLOW)
                    {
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
                        "skipping rollback unmount after an unfinished mount call; mount ownership could not be verified"
                    );
                }
            }
        }

        pub(super) fn try_unmount(
            &self,
            mut conn: UnmountConnection,
            lazy: bool,
        ) -> UnmountOutcome {
            // Taken before the first check, so that it covers everything after it.
            let retry_proof = match conn {
                UnmountConnection::Live {
                    retry_busy: true, ..
                } if !lazy => self.retry_proof(),
                _ => None,
            };

            let (probe, has_children) = self.probe_initial(&mut conn);
            match probe {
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
                // Linux v6.12 do_umount: a normal unmount fails with EBUSY here, but MNT_DETACH
                // has no such check, and umount_tree takes the mounts below along.
                MountProbe::StillOurs if lazy && has_children => {
                    debug!(
                        path = %self.path.display(),
                        "refusing a lazy unmount because another mount is below this one"
                    );
                    return UnmountOutcome::Refused(io::Error::from_raw_os_error(libc::EBUSY));
                }
                MountProbe::StillOurs => {}
            }

            // `Owned` keeps the device open after the session ended, so nobody else answers. The
            // unmount can wait for an answer: when the forked helper calls `exec`, the kernel
            // flushes files that this process has open on the mount.
            let unserved = match &conn {
                UnmountConnection::Owned(owned) => {
                    owned.as_deref().and_then(FuseConnection::as_fd_opt)
                }
                UnmountConnection::Live { .. } => None,
            };
            let outcome = match unserved {
                Some(fd) => reject_during(fd, || self.unmount(&conn, lazy)),
                None => self.unmount(&conn, lazy),
            };
            match retry_proof {
                Some(proof) => self.retry_while_busy(&conn, &proof, outcome),
                None => outcome,
            }
        }

        /// `None` if nothing can prove the ownership once the device has closed.
        fn retry_proof(&self) -> Option<RetryProof> {
            if !self.needs_live_connection() {
                return Some(RetryProof::UniqueMountId);
            }
            let table = thread_mountinfo().and_then(std::fs::File::open).ok()?;
            Some(RetryProof::MountTable(table))
        }

        /// Repeats a normal unmount that was refused with `EBUSY`. Each repetition needs a new
        /// proof that the mount is ours, because the path can have a replacement by now.
        fn retry_while_busy(
            &self,
            conn: &UnmountConnection,
            proof: &RetryProof,
            mut outcome: UnmountOutcome,
        ) -> UnmountOutcome {
            for pause in BUSY_RETRY_PAUSES_MS {
                if !matches!(
                    &outcome,
                    UnmountOutcome::Refused(err) if err.raw_os_error() == Some(libc::EBUSY)
                ) {
                    break;
                }
                debug!(
                    path = %self.path.display(),
                    "mount still busy after the session failed, trying again"
                );
                std::thread::sleep(Duration::from_millis(pause));

                match self.probe_for_retry(conn, proof) {
                    MountProbe::StillOurs => outcome = self.unmount(conn, false),
                    MountProbe::ConfirmedExternalUnmount => {
                        return UnmountOutcome::ConfirmedExternalUnmount;
                    }
                    // Never go on after this. The kernel reports a changed table only once for each
                    // open file, so the next check could pass with a replacement at the path.
                    MountProbe::Unknown { .. } => break,
                }
            }
            outcome
        }

        /// Releases the device before it returns, so that the next unmount cannot wait for it.
        fn probe_for_retry(&self, conn: &UnmountConnection, proof: &RetryProof) -> MountProbe {
            let live = conn.upgrade_for_reprobe();
            let fuse_fd = live.as_deref().and_then(FuseConnection::as_fd_opt);
            let (probe, _) = self.probe_with(Duration::ZERO, |limit| match proof {
                RetryProof::UniqueMountId => connection_ended(fuse_fd, limit),
                RetryProof::MountTable(table) => mount_table_changed(table.as_fd()),
            });
            probe
        }

        fn unmount(&self, conn: &UnmountConnection, lazy: bool) -> UnmountOutcome {
            #[cfg(feature = "unprivileged")]
            if self.unprivileged {
                return self.unmount_fusermount3(conn, lazy);
            }

            self.unmount_direct(conn, lazy)
        }

        fn unmount_direct(&self, conn: &UnmountConnection, lazy: bool) -> UnmountOutcome {
            let c_path = match CString::new(self.path.as_os_str().as_bytes()) {
                Ok(p) => p,
                Err(err) => {
                    return UnmountOutcome::Refused(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("mount path contains NUL byte: {err}"),
                    ));
                }
            };

            let flags = libc::UMOUNT_NOFOLLOW | if lazy { libc::MNT_DETACH } else { 0 };
            // SAFETY: `c_path` is a valid NUL-terminated path string.
            let res = unsafe { libc::umount2(c_path.as_ptr(), flags) };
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
        fn unmount_fusermount3(&self, conn: &UnmountConnection, lazy: bool) -> UnmountOutcome {
            let binary = match find_fusermount3() {
                Ok(b) => b,
                Err(err) => return UnmountOutcome::Refused(err),
            };

            let helper = || {
                let mut command = Command::new(&binary);
                command
                    .env("LC_ALL", "C")
                    .arg(if lazy { "-uz" } else { "-u" })
                    .args([OsStr::new("--"), self.path.as_os_str()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                command
            };
            let output = match spawn_without_devices(helper).and_then(Child::wait_with_output) {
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

    /// Use the kernel's spelling for bytewise comparisons with mountinfo. On a
    /// case-insensitive filesystem realpath can retain the caller's spelling.
    /// Open only the original target and close it before mounting over it.
    pub(crate) fn canonicalize_mount_path(path: &Path) -> io::Result<PathBuf> {
        use nix::fcntl::{OFlag, open};
        use nix::sys::stat::Mode;

        let fd = open(path, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty())?;
        let dir = thread_mountinfo()?.with_file_name("fd");
        std::fs::read_link(dir.join(fd.as_raw_fd().to_string()))
    }

    pub(super) fn snapshot_pre_mount(canonical_path: &Path) -> io::Result<LinuxPreMount> {
        // Preflight the same mount table that capture and teardown will use. In a plain
        // chroot the covering mount can be invisible. Only then stat the still-local path.
        // Fails fast: nothing is mounted yet, so the caller can try again.
        read_mountinfo(Duration::ZERO, |table| {
            mountinfo_pre_mount_stat(
                lookup_mountinfo_path(table, canonical_path.as_os_str().as_bytes()),
                || {
                    let dev = nix::sys::stat::lstat(canonical_path)?.st_dev;
                    let major = u32::try_from(nix::sys::stat::major(dev))
                        .map_err(|_| io::Error::other("device major number does not fit in u32"))?;
                    let minor = u32::try_from(nix::sys::stat::minor(dev))
                        .map_err(|_| io::Error::other("device minor number does not fit in u32"))?;
                    Ok((major, minor))
                },
            )
        })
        .map_err(|err| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "cannot verify mount ownership using the calling thread's mountinfo: {err}"
                ),
            )
        })
    }

    /// Even O_PATH can trigger FUSE_GETXATTR through Linux audit. Dispatch has not
    /// answered FUSE_INIT yet, so resolve the path only in the supplied mount table.
    fn capture_from_table(
        table: &MountinfoTable<'_>,
        path: &Path,
        pre_mount: LinuxPreMount,
        list_mounts: impl FnOnce(usize) -> io::Result<Vec<u64>>,
        stat_mount: impl Fn(u64) -> io::Result<LinuxPathStat>,
    ) -> io::Result<LinuxIdentity> {
        let stat = mountinfo_capture_stat(
            lookup_mountinfo_path(table, path.as_os_str().as_bytes()),
            pre_mount.covering_mnt_id,
        )?;
        let mut identity = LinuxIdentity {
            stat,
            unique_mount_id: None,
        };
        let ids = match list_mounts(table.entries.len()) {
            Ok(ids) => ids,
            Err(err) if mount_api_unavailable(&err) => return Ok(identity),
            Err(err) => return Err(err),
        };
        // listmount returns ascending IDs. The new mount is usually last. A denial
        // for an unrelated mount must not hide a readable match or weaken verification.
        let mut all_denied = !ids.is_empty();
        for id in ids.into_iter().rev() {
            match stat_mount(id) {
                Ok(candidate) if candidate == stat => {
                    identity.unique_mount_id = Some(id);
                    return Ok(identity);
                }
                Ok(_) => all_denied = false,
                // ENOSYS applies to the syscall. Never downgrade after a successful query.
                Err(err) if all_denied && err.raw_os_error() == Some(libc::ENOSYS) => {
                    return Ok(identity);
                }
                Err(err) if mount_api_unavailable(&err) => continue,
                Err(err) => return Err(err),
            }
        }
        if all_denied {
            return Ok(identity);
        }
        Err(io::Error::other(
            "no unique mount ID matches the mountinfo entry",
        ))
    }

    fn mount_api_unavailable(err: &io::Error) -> bool {
        matches!(
            err.raw_os_error(),
            Some(libc::ENOSYS | libc::EPERM | libc::EACCES)
        )
    }

    fn read_fdinfo_fuse_connection(fd: BorrowedFd<'_>) -> Option<u32> {
        let path = format!("/proc/self/fdinfo/{}", fd.as_raw_fd());
        let content = std::fs::read(path).ok()?;
        parse_fdinfo_fuse_connection(&content)
    }

    /// The pauses before the next attempts while the mount of a failed session is busy, 250 ms in
    /// total. Usually the processes that the failure woke are gone after the first ones, but on an
    /// overloaded machine it took them more than 100 ms.
    const BUSY_RETRY_PAUSES_MS: [u64; 7] = [2, 4, 8, 16, 32, 64, 124];

    /// Proves after the device has closed that a mount with our device and mount ID is ours.
    enum RetryProof {
        /// Linux never reuses it, and `statmount` still finds it.
        UniqueMountId,
        /// `mountinfo`, opened before the first ownership check. While no mount was attached to or
        /// detached from the namespace since then, ours was not detached, so its numbers were not
        /// reused.
        MountTable(std::fs::File),
    }

    /// Without the device, the connection has ended.
    fn connection_ended(fuse_fd: Option<BorrowedFd<'_>>, limit: Duration) -> io::Result<bool> {
        match fuse_fd {
            Some(fd) => poll_has_err(fd, limit),
            None => Ok(true),
        }
    }

    /// How long to wait for a mount table that stays unchanged during one read, once the mount
    /// exists. Without its identity, nothing can unmount it later. For a direct mount, the capture
    /// blocks the caller's executor thread, so this must stay short.
    const MOUNTINFO_SETTLE_LIMIT: Duration = Duration::from_secs(1);

    /// Procfs path of the calling thread's `mountinfo`, or an error if it cannot be named safely.
    /// See [`thread_mountinfo_path`].
    fn thread_mountinfo() -> io::Result<PathBuf> {
        let has_thread_self = Path::new("/proc/thread-self/mountinfo").exists();
        let procfs_pid = std::fs::read_link("/proc/self")
            .ok()
            .and_then(|link| link.to_str()?.parse::<u32>().ok());
        // SAFETY: `SYS_gettid` takes no arguments and cannot fail. It is called through
        // `syscall` because the glibc `gettid` wrapper needs glibc 2.30.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) };
        thread_mountinfo_path(has_thread_self, procfs_pid, std::process::id(), tid)
            .map(PathBuf::from)
            .ok_or_else(|| {
                io::Error::other(
                    "cannot locate calling thread's mountinfo across mismatched /proc PID namespace",
                )
            })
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
    // ponytail: Two synchronized ancestor renames between sibling rows can still hide a
    // covering mount. An atomic kernel mount snapshot would close that gap. Opening the
    // mountpoint to check it would risk deadlock when dispatch is unavailable.
    fn read_mountinfo<T>(
        limit: Duration,
        sample: impl FnMut(&MountinfoTable<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        let path = thread_mountinfo()?;
        read_consistent_mountinfo_with(
            limit,
            || {
                let mut file = std::fs::File::open(&path)?;
                let mut content = Vec::new();
                file.read_to_end(&mut content)?;
                Ok((content, move || mount_table_changed(file.as_fd())))
            },
            sample,
        )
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

    /// Waits up to `limit` for `POLLERR`, which `/dev/fuse` reports once its connection ended.
    fn poll_has_err(fd: BorrowedFd<'_>, limit: Duration) -> io::Result<bool> {
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let left_ms = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
            let mut pfd = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: 0,
                revents: 0,
            };
            // SAFETY: `pfd` points to one valid `pollfd` struct.
            let res = unsafe { libc::poll(&mut pfd, 1, left_ms) };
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

    // Linux v6.8 include/uapi/linux/mount.h. Version 0 works on kernels predating
    // the mount namespace ID field.
    fn mount_request(mnt_id: u64, param: u64) -> mnt_id_req {
        mnt_id_req {
            size: MNT_ID_REQ_SIZE_VER0,
            spare: 0,
            mnt_id,
            param,
            mnt_ns_id: 0,
        }
    }

    fn list_mounts(mount_count: usize) -> io::Result<Vec<u64>> {
        // Linux 6.13 fs/namespace.c limits each listmount request to one million IDs.
        const MAX_IDS: usize = 1_000_000;
        let mut req = mount_request(u64::MAX, 0); // LSMT_ROOT
        let mut ids = vec![0u64; mount_count];
        let mut total = 0;
        for page in ids.chunks_mut(MAX_IDS) {
            // SAFETY: req is a valid v0 mnt_id_req. page has room for page.len() u64s.
            let n = unsafe {
                libc::syscall(
                    __NR_listmount as libc::c_long,
                    &raw const req,
                    page.as_mut_ptr(),
                    page.len(),
                    0 as libc::c_uint,
                )
            };
            let count = usize::try_from(n).map_err(|_| io::Error::last_os_error())?;
            if count > page.len() {
                return Err(io::Error::other("invalid mount count from listmount"));
            }
            total += count;
            if count < page.len() {
                break;
            }
            // A full chunk is nonempty. Resume after its last unique ID.
            req.param = page[count - 1];
        }
        ids.truncate(total);
        Ok(ids)
    }

    fn stat_mount(id: u64) -> io::Result<LinuxPathStat> {
        let mask = u64::from(STATMOUNT_MNT_BASIC | STATMOUNT_SB_BASIC);
        let req = mount_request(id, mask);
        // SAFETY: statmount contains only integers, integer arrays and a zero-length string tail.
        let mut record: statmount = unsafe { std::mem::zeroed() };
        // SAFETY: req is a valid v0 mnt_id_req. record is writable for the supplied size.
        // Neither requested field group requires variable-length string storage.
        let res = unsafe {
            libc::syscall(
                __NR_statmount as libc::c_long,
                &raw const req,
                &raw mut record,
                size_of_val(&record),
                0 as libc::c_uint,
            )
        };
        if res < 0 {
            return Err(io::Error::last_os_error());
        }
        if record.mask & mask != mask || record.mnt_id != id {
            return Err(io::Error::other("incomplete mount identity from statmount"));
        }
        Ok(LinuxPathStat {
            dev: (record.sb_dev_major, record.sb_dev_minor),
            legacy_mount_id: u64::from(record.mnt_id_old),
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::raw::mount_ownership::MountinfoLookup;

        #[test]
        fn capture_before_init_uses_legacy_ids_only_when_mount_apis_are_unavailable() {
            // The mount exists only in the supplied table. Opening or statting this path
            // would fail here and can block on FUSE_GETXATTR on an audited host.
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("absent");
            let mut content = b"1 1 8:1 / / rw - ext4 /dev/root rw\n2 1 0:42 / ".to_vec();
            content.extend(super::super::mangle_mountinfo_path(
                path.as_os_str().as_bytes(),
            ));
            content.extend_from_slice(b" rw - fuse.test test rw\n");
            let table = MountinfoTable::parse(&content).unwrap();
            let before = LinuxPreMount {
                dev: (8, 1),
                covering_mnt_id: Some(1),
            };
            let stat = LinuxPathStat {
                dev: (0, 42),
                legacy_mount_id: 2,
            };
            let denied = || io::Error::from_raw_os_error(libc::EPERM);
            let failed = || io::Error::from_raw_os_error(libc::EIO);
            let list = |_| Ok(vec![101, 102]);
            let legacy =
                capture_from_table(&table, &path, before, |_| Err(denied()), stat_mount).unwrap();
            assert_eq!(
                legacy,
                LinuxIdentity {
                    stat,
                    unique_mount_id: None
                }
            );
            assert_eq!(
                capture_from_table(&table, &path, before, list, |_| Err(denied())).unwrap(),
                legacy
            );
            let unavailable = || io::Error::from_raw_os_error(libc::ENOSYS);
            let missing = capture_from_table(&table, &path, before, list, |id| {
                assert_eq!(id, 102, "do not retry an unavailable syscall");
                Err(unavailable())
            });
            assert_eq!(missing.unwrap(), legacy);

            let identity = capture_from_table(&table, &path, before, list, |id| {
                if id == 102 { Err(denied()) } else { Ok(stat) }
            })
            .unwrap();
            assert_eq!(identity.unique_mount_id, Some(101));

            assert!(
                capture_from_table(&table, &path, before, |_| Err(failed()), stat_mount).is_err()
            );
            assert!(capture_from_table(&table, &path, before, list, |_| Err(failed())).is_err());
            let other = LinuxPathStat {
                legacy_mount_id: 3,
                ..stat
            };
            assert!(capture_from_table(&table, &path, before, list, |_| Ok(other)).is_err());
            let partial = capture_from_table(&table, &path, before, list, |id| {
                if id == 102 {
                    Ok(other)
                } else {
                    Err(unavailable())
                }
            });
            assert!(partial.is_err());
        }

        #[test]
        fn mountinfo_walk_matches_kernel_mount_id() {
            for dir in [
                Path::new("/"),
                &std::env::temp_dir(),
                &std::env::current_dir().unwrap(),
            ] {
                let canonical = canonicalize_mount_path(dir).unwrap();
                let file = std::fs::File::open(&canonical).unwrap();
                let fdinfo =
                    std::fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))
                        .unwrap();
                let Some(kernel) = fdinfo.lines().find_map(|line| line.strip_prefix("mnt_id:"))
                else {
                    return; // Linux < 3.15
                };
                let id = read_mountinfo(
                    MOUNTINFO_SETTLE_LIMIT,
                    |table| match lookup_mountinfo_path(table, canonical.as_os_str().as_bytes()) {
                        MountinfoLookup::Found(mount) => Ok(mount.mnt_id),
                        _ => Err(io::Error::other("expected a covering mount")),
                    },
                )
                .unwrap();
                assert_eq!(
                    id,
                    kernel.trim().parse::<u64>().unwrap(),
                    "{}",
                    canonical.display()
                );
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
    use std::time::Duration;

    use super::{
        CONNECTION_END_LIMIT, FreeBsdMountEntry, LinuxIdentity, LinuxPathStat, LinuxPreMount,
        MacOsHelperFailureCheck, MacOsMountEntry, MountProbe, MountinfoLookup, MountinfoMount,
        MountinfoTable, UnmountOutcome, capture_freebsd_with, capture_linux_with,
        classify_fusermount3_failure, classify_macos_helper_failure, diff_unique_fsid,
        is_freebsd_fuse_fstype, mangle_mountinfo_path, mountinfo_capture_stat,
        mountinfo_pre_mount_stat, mountinfo_probe_stat, parse_fdinfo_fuse_connection,
        probe_linux_with, probe_macos_with, read_consistent_mountinfo_with, select_freebsd_fsid,
        thread_mountinfo_path, try_unmount_freebsd_with,
    };

    /// A test that expects a settled table never waits this long.
    const SETTLE_LIMIT: Duration = Duration::from_secs(10);

    #[test]
    fn namespace_change_during_unique_id_lookup_discards_the_sample() {
        let sampled = std::cell::Cell::new(0);
        let result = read_consistent_mountinfo_with(
            SETTLE_LIMIT,
            || Ok((HOST_MOUNTINFO.to_vec(), || Ok(sampled.get() == 1))),
            |_| {
                sampled.set(sampled.get() + 1);
                Ok(sampled.get())
            },
        );
        assert_eq!(result.unwrap(), 2);
    }

    #[test]
    fn mount_table_may_settle_after_many_reads() {
        let mut reads = 0;
        let read = read_consistent_mountinfo_with(
            SETTLE_LIMIT,
            || {
                reads += 1;
                let changed = reads <= 20;
                Ok((HOST_MOUNTINFO.to_vec(), move || Ok(changed)))
            },
            |_| Ok(()),
        );
        read.expect("the table settles within the limit");
        assert_eq!(reads, 21);
    }

    const TEST_MOUNT: LinuxPathStat = LinuxPathStat {
        dev: (0, 42),
        legacy_mount_id: 77,
    };

    #[test]
    fn linux_probe_stats_path_before_polling_fuse_fd() {
        let order = std::cell::RefCell::new(Vec::new());
        let id = Some(LinuxIdentity {
            stat: TEST_MOUNT,
            unique_mount_id: None,
        });
        let probe = probe_linux_with(
            id,
            || {
                order.borrow_mut().push("stat_path");
                Ok(TEST_MOUNT)
            },
            |_| {
                order.borrow_mut().push("poll_err");
                Ok(false)
            },
            |_| unreachable!("no unique mount ID"),
        );
        assert_eq!(probe, MountProbe::StillOurs);
        assert_eq!(*order.borrow(), ["stat_path", "poll_err"]);
    }

    #[test]
    fn linux_probe_healthy_mount_matches_device_and_legacy_id() {
        let id = Some(LinuxIdentity {
            stat: TEST_MOUNT,
            unique_mount_id: None,
        });
        let probe = probe_linux_with(
            id,
            || Ok(TEST_MOUNT),
            |_| Ok(false),
            |_| unreachable!("no unique mount ID"),
        );
        assert_eq!(probe, MountProbe::StillOurs);
    }

    #[test]
    fn linux_probe_legacy_rejects_stacked_bind_mount_with_same_dev() {
        let id = Some(LinuxIdentity {
            stat: TEST_MOUNT,
            unique_mount_id: None,
        });
        let probe = probe_linux_with(
            id,
            || {
                Ok(LinuxPathStat {
                    dev: (0, 42),
                    legacy_mount_id: 88,
                })
            },
            |_| Ok(false),
            |_| unreachable!("no unique mount ID"),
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
            stat: TEST_MOUNT,
            unique_mount_id: Some(1001),
        });
        let probe = probe_linux_with(
            id,
            || {
                Ok(LinuxPathStat {
                    dev: (0, 99),
                    legacy_mount_id: 78,
                })
            },
            |_| Ok(false),
            |_| Ok(()),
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
            stat: TEST_MOUNT,
            unique_mount_id: None,
        });
        let other = LinuxPathStat {
            legacy_mount_id: TEST_MOUNT.legacy_mount_id + 1,
            ..TEST_MOUNT
        };
        // A mount that is still attached must not pass for one that is gone.
        for (path_stat, gone) in [(TEST_MOUNT, false), (other, true)] {
            let probe = probe_linux_with(
                id,
                || Ok(path_stat),
                |_| Ok(true),
                |_| unreachable!("no unique mount ID"),
            );
            assert!(matches!(
                probe,
                MountProbe::Unknown {
                    unverifiable_dead_conn,
                    ..
                } if unverifiable_dead_conn == gone
            ));
        }
    }

    #[test]
    fn linux_probe_pollerr_with_statmount_enoent_confirms_external_unmount() {
        let id = Some(LinuxIdentity {
            stat: TEST_MOUNT,
            unique_mount_id: Some(1001),
        });
        let probe = probe_linux_with(
            id,
            || {
                Ok(LinuxPathStat {
                    dev: (0, 42),
                    legacy_mount_id: 78,
                })
            },
            |_| Ok(true),
            |_| Err(io::Error::from_raw_os_error(libc::ENOENT)),
        );
        assert_eq!(probe, MountProbe::ConfirmedExternalUnmount);
    }

    #[test]
    fn linux_probe_statmount_enoent_waits_for_the_connection_to_end() {
        let id = Some(LinuxIdentity {
            stat: TEST_MOUNT,
            unique_mount_id: Some(1001),
        });
        let replacement = LinuxPathStat {
            dev: (0, 43),
            legacy_mount_id: 78,
        };
        let calls = std::cell::RefCell::new(Vec::new());
        let probe = probe_linux_with(
            id,
            || Ok(replacement),
            |limit| {
                calls.borrow_mut().push(("poll_err", limit));
                Ok(limit > Duration::ZERO)
            },
            |_| {
                calls.borrow_mut().push(("statmount", Duration::ZERO));
                Err(io::Error::from_raw_os_error(libc::ENOENT))
            },
        );
        assert_eq!(probe, MountProbe::ConfirmedExternalUnmount);
        assert_eq!(
            *calls.borrow(),
            [
                ("poll_err", Duration::ZERO),
                ("statmount", Duration::ZERO),
                ("poll_err", CONNECTION_END_LIMIT),
            ]
        );
    }

    #[test]
    fn linux_probe_pollerr_with_aborted_still_mounted_is_still_ours() {
        let id = Some(LinuxIdentity {
            stat: TEST_MOUNT,
            unique_mount_id: Some(1001),
        });
        let probe = probe_linux_with(id, || Ok(TEST_MOUNT), |_| Ok(true), |_| Ok(()));
        assert_eq!(probe, MountProbe::StillOurs);
    }

    #[test]
    fn linux_probe_pollerr_with_aborted_mount_covered_by_replacement_is_unknown() {
        let id = Some(LinuxIdentity {
            stat: TEST_MOUNT,
            unique_mount_id: Some(1001),
        });
        let probe = probe_linux_with(
            id,
            || {
                Ok(LinuxPathStat {
                    dev: (0, 43),
                    legacy_mount_id: 78,
                })
            },
            |_| Ok(true),
            |_| Ok(()),
        );
        assert!(matches!(probe, MountProbe::Unknown { .. }));
    }

    #[test]
    fn linux_probe_pollerr_with_statmount_enosys_or_eperm_fails_closed() {
        let id = Some(LinuxIdentity {
            stat: TEST_MOUNT,
            unique_mount_id: Some(1001),
        });
        for errno in [libc::ENOSYS, libc::EPERM] {
            let probe = probe_linux_with(
                id,
                || Ok(TEST_MOUNT),
                |_| Ok(true),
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
            |_| unreachable!("should fail before poll"),
            |_| unreachable!("should fail before statmount"),
        );
        assert!(matches!(probe, MountProbe::Unknown { .. }));
    }

    #[test]
    fn linux_probe_rejects_recycled_mount_id_even_with_live_connection() {
        let stat = TEST_MOUNT;
        let identity = LinuxIdentity {
            stat,
            unique_mount_id: Some(1001),
        };
        let probe = probe_linux_with(
            Some(identity),
            || Ok(stat),
            |_| Ok(false),
            |uid| {
                assert_eq!(uid, 1001);
                Err(io::Error::from_raw_os_error(libc::ENOENT))
            },
        );
        assert!(matches!(probe, MountProbe::Unknown { .. }));
    }

    #[test]
    fn linux_capture_binds_to_connection_and_rejects_early_pollerr() {
        let order = std::cell::RefCell::new(Vec::new());
        let ok = capture_linux_with(
            (8, 1),
            || {
                order.borrow_mut().push("stat_path");
                Ok(LinuxIdentity {
                    stat: TEST_MOUNT,
                    unique_mount_id: Some(1001),
                })
            },
            || Some(42),
            || {
                order.borrow_mut().push("poll_err");
                Ok(false)
            },
        )
        .expect("valid capture");
        assert_eq!(ok.stat.dev, (0, 42));
        assert_eq!(ok.unique_mount_id, Some(1001));
        assert_eq!(*order.borrow(), ["stat_path", "poll_err"]);

        // Replacement race: A unmounted before capture, so POLLERR is set.
        assert!(
            capture_linux_with(
                (8, 1),
                || Ok(LinuxIdentity {
                    stat: LinuxPathStat {
                        dev: (0, 99),
                        legacy_mount_id: 78
                    },
                    unique_mount_id: Some(1002)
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
                || Ok(LinuxIdentity {
                    stat: LinuxPathStat {
                        dev: (0, 99),
                        legacy_mount_id: 78
                    },
                    unique_mount_id: Some(1002)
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
                || Ok(LinuxIdentity {
                    stat: LinuxPathStat {
                        dev: (0, 42),
                        legacy_mount_id: 77
                    },
                    unique_mount_id: Some(1001)
                }),
                || None,
                || Ok(false),
            )
            .is_err()
        );
    }

    #[test]
    fn fdinfo_parser_extracts_only_the_fuse_connection() {
        let sample = b"pos:\t0\nflags:\t02004002\nmnt_id:\t23\nfuse_connection:\t42\n";
        assert_eq!(parse_fdinfo_fuse_connection(sample), Some(42));
        assert_eq!(
            parse_fdinfo_fuse_connection(b"pos:\t0\nmnt_id:\t23\n"),
            None
        );
    }

    fn lookup_mountinfo_path(content: &[u8], target: &[u8]) -> MountinfoLookup {
        match MountinfoTable::parse(content) {
            Some(table) => super::lookup_mountinfo_path(&table, target),
            None => MountinfoLookup::Invalid,
        }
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
    fn mountinfo_pre_mount_uses_covering_mount_or_stat_in_a_chroot() {
        let ps = mountinfo_pre_mount_stat(
            lookup_mountinfo_path(HOST_MOUNTINFO, b"/mnt/not_mounted_yet"),
            || unreachable!("stat is not needed when a mount covers the directory"),
        )
        .unwrap();
        assert_eq!(
            ps,
            LinuxPreMount {
                dev: (8, 2),
                covering_mnt_id: Some(25),
            }
        );

        // Plain `chroot` into a directory that is not a mountpoint.
        let ps = mountinfo_pre_mount_stat(MountinfoLookup::NotCovered, || Ok((8, 5))).unwrap();
        assert_eq!(
            ps,
            LinuxPreMount {
                dev: (8, 5),
                covering_mnt_id: None,
            }
        );

        let err = mountinfo_pre_mount_stat(MountinfoLookup::NotCovered, || {
            Err(io::Error::from_raw_os_error(libc::EBADF))
        })
        .expect_err("stat failure must refuse setup");
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));

        mountinfo_pre_mount_stat(MountinfoLookup::Invalid, || {
            unreachable!("an invalid table must not fall back to stat")
        })
        .expect_err("an invalid table must refuse setup");
    }

    #[test]
    fn mountinfo_capture_accepts_only_our_fuse_mount_on_the_pre_mount_directory() {
        let ours = LinuxPathStat {
            dev: (0, 42),
            legacy_mount_id: 26,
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
                legacy_mount_id: 100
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
                legacy_mount_id: 26
            }
        );
        mountinfo_probe_stat(MountinfoLookup::NotCovered)
            .expect_err("an uncovered path cannot verify ownership");
        mountinfo_probe_stat(lookup_mountinfo_path(HOST_MOUNTINFO, b"/mnt/media/child"))
            .expect_err("the same mount at an ancestor cannot verify the saved mount point");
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
            stat: LinuxPathStat {
                dev: (0, 42),
                legacy_mount_id: 26,
            },
            unique_mount_id: None,
        });
        let probe = probe_linux_with(
            our_id,
            || mountinfo_probe_stat(lookup_mountinfo_path(mixed_stacked, b"/p/m")),
            |_| Ok(false),
            |_| unreachable!("no unique mount ID"),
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
        let resampled = read_consistent_mountinfo_with(
            SETTLE_LIMIT,
            || {
                let (content, changed) = samples.next().expect("enough samples for retry");
                Ok((content, move || Ok(changed)))
            },
            |table| Ok(super::lookup_mountinfo_path(table, b"/p/m")),
        )
        .expect("should succeed once a coherent table is read");
        assert_eq!(resampled, lookup_mountinfo_path(coherent_stacked, b"/p/m"));
        assert!(samples.next().is_none());

        // Mixed-path tables fail closed. Without a time limit, that takes 8 reads.
        let mut reads = 0;
        read_consistent_mountinfo_with(
            Duration::ZERO,
            || {
                reads += 1;
                Ok((mixed_stacked.to_vec(), || Ok(false)))
            },
            |_| Ok(()),
        )
        .expect_err("persistent mixed-path snapshots must fail closed");
        assert_eq!(reads, 8);
    }

    #[test]
    fn fusermount3_failure_maps_only_busy_to_ebusy() {
        let status = ExitStatus::from_raw(1 << 8);

        for busy in [
            "fusermount3: failed to unmount /tmp/mnt: Device or resource busy\n",
            "Device or resource busy\n",
            // musl, seen on Alpine with fuse3 3.18.3.
            "fusermount3: failed to unmount /tmp/mnt: Resource busy\n",
            "Resource busy\n",
        ] {
            let err = classify_fusermount3_failure(status, busy);
            assert_eq!(err.raw_os_error(), Some(libc::EBUSY), "{busy}");
        }

        // The mount path ends in the musl text, but the error is another one.
        for other in [
            "fusermount3: failed to unmount /tmp/x: Resource busy: Operation not permitted\n",
            "fusermount3: failed to unmount /tmp/x: Resource busy\nmnt: Operation not permitted\n",
            "fusermount3: entry for /tmp/Resource busy not found in /etc/mtab\n",
            "fusermount3: Not Resource busy\n",
        ] {
            let err = classify_fusermount3_failure(status, other);
            assert_eq!(err.raw_os_error(), None, "{other}");
        }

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
