#[cfg(target_os = "macos")]
use std::ffi::OsStr;
use std::ffi::OsString;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io;
#[cfg(target_os = "freebsd")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::io::RawFd;
#[cfg(target_os = "macos")]
use std::path::Path;
use std::time::Duration;
#[cfg(all(target_os = "linux", feature = "unprivileged"))]
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

#[cfg(target_os = "freebsd")]
use nix::mount::Nmount;
#[cfg(target_os = "linux")]
use nix::unistd;

/// mount options.
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct MountOptions {
    // Options implemented within fuse3
    pub(crate) nonempty: bool,
    pub(crate) callback_grace: Option<Duration>,
    pub(crate) keep_serving_on_handler_panic: bool,

    // mount options
    pub(crate) allow_other: bool,
    pub(crate) allow_root: bool,
    pub(crate) custom_options: Option<OsString>,
    #[cfg(target_os = "linux")]
    pub(crate) dirsync: bool,
    pub(crate) default_permissions: bool,
    pub(crate) fs_name: Option<String>,
    pub(crate) gid: Option<u32>,
    #[cfg(target_os = "freebsd")]
    pub(crate) intr: bool,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub(crate) max_read: Option<u32>,
    #[cfg(target_os = "linux")]
    pub(crate) nodiratime: bool,
    pub(crate) noatime: bool,
    // `None` keeps the platform default, which is on for Linux mounts.
    #[cfg(target_os = "linux")]
    pub(crate) nodev: Option<bool>,
    pub(crate) noexec: bool,
    // `None` keeps the platform default, which is on for Linux and FreeBSD mounts.
    pub(crate) nosuid: Option<bool>,
    pub(crate) read_only: bool,
    #[cfg(target_os = "linux")]
    pub(crate) subtype: Option<String>,
    #[cfg(target_os = "freebsd")]
    pub(crate) suiddir: bool,
    pub(crate) sync: bool,
    pub(crate) uid: Option<u32>,

    // Optional FUSE features
    pub(crate) dont_mask: bool,
    pub(crate) no_open_support: bool,
    pub(crate) no_open_dir_support: bool,
    pub(crate) handle_killpriv: bool,
    pub(crate) write_back: bool,
    pub(crate) force_readdir_plus: bool,
    pub(crate) disable_readdir_plus: bool,
    pub(crate) atomic_o_trunc: bool,
    pub(crate) export_support: bool,
    pub(crate) posix_acl: bool,
    pub(crate) cache_symlinks: bool,
    #[cfg(feature = "file-lock")]
    pub(crate) local_posix_locks: bool,
    #[cfg(target_os = "linux")]
    pub(crate) explicit_inval_data: bool,
    #[cfg(target_os = "macos")]
    pub(crate) case_insensitive: bool,

    // Other FUSE mount options
    // default 0o40000
    pub(crate) rootmode: Option<u32>,
}

impl MountOptions {
    /// set fuse filesystem mount `user_id`, default is current uid.
    ///
    /// Only a direct mount on Linux uses it. `fusermount3` writes its own value, and other platforms
    /// ignore it.
    pub fn uid(&mut self, uid: u32) -> &mut Self {
        self.uid.replace(uid);

        self
    }

    /// set fuse filesystem mount `group_id`, default is current gid.
    ///
    /// Only a direct mount on Linux uses it. `fusermount3` writes its own value, and other platforms
    /// ignore it.
    pub fn gid(&mut self, gid: u32) -> &mut Self {
        self.gid.replace(gid);

        self
    }

    /// set fuse filesystem name, default is **fuse** on Linux.
    ///
    /// On macOS, the default comes from macFUSE, and a name with a comma makes the mount fail with
    /// [`InvalidInput`](std::io::ErrorKind::InvalidInput). This is not the volume name: use
    /// `volname=` in [`custom_options`](Self::custom_options) for that.
    pub fn fs_name(&mut self, name: impl Into<String>) -> &mut Self {
        self.fs_name.replace(name.into());

        self
    }

    /// set fuse filesystem `rootmode`, default is `0o40000`.
    ///
    /// It must include the file type, for example `0o40755` for a directory. The same octal digits
    /// as a decimal number, such as `40755` for `0o40755`, still work for a directory or a regular
    /// file.
    ///
    /// Only a direct mount uses it. `fusermount3` writes its own value.
    #[cfg(target_os = "linux")]
    pub fn rootmode(&mut self, rootmode: u32) -> &mut Self {
        self.rootmode.replace(rootmode);

        self
    }

    /// set fuse filesystem `allow_root` mount option, default is disable.
    ///
    /// The Linux and FreeBSD kernels do not support this option, so leave it off there. For the
    /// errors that a mount returns, see [`raw::Session::mount`](crate::raw::Session::mount) and
    /// [`path::Session::mount`](crate::path::Session::mount).
    ///
    /// [`allow_other`](Self::allow_other) is not a direct replacement: it gives access to all
    /// users, not only to root.
    pub fn allow_root(&mut self, allow_root: bool) -> &mut Self {
        self.allow_root = allow_root;

        self
    }

    /// set fuse filesystem `allow_other` mount option, default is disable.
    ///
    /// Linux does not have [`allow_root`](Self::allow_root). To restrict access through the mount
    /// path to one user and root there, create a directory owned by that user with mode `0700`, and
    /// mount on a directory inside it with `allow_other`. The mode of the mount point itself does
    /// not protect the files, because the mount hides it. A bind mount outside the private directory
    /// bypasses that directory. Without root, `fusermount3` accepts `allow_other` only with
    /// `user_allow_other` in `/etc/fuse.conf`.
    pub fn allow_other(&mut self, allow_other: bool) -> &mut Self {
        self.allow_other = allow_other;

        self
    }

    /// set fuse filesystem `ro` mount option, default is disable.
    pub fn read_only(&mut self, read_only: bool) -> &mut Self {
        self.read_only = read_only;

        self
    }

    /// set the `noatime` mount flag, default is disable.
    ///
    /// On Linux, this only sets the flag: the filesystem controls the access times that it reports.
    /// On FreeBSD, it stops the kernel from updating access times on reads.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn noatime(&mut self, noatime: bool) -> &mut Self {
        self.noatime = noatime;

        self
    }

    /// set the `nodiratime` mount flag, default is disable.
    ///
    /// This only sets the flag: the filesystem controls the access times that it reports.
    ///
    /// `mount_with_unprivileged` needs `fusermount3` 3.14.1 or newer for this. An older one refuses
    /// the mount.
    #[cfg(target_os = "linux")]
    pub fn nodiratime(&mut self, nodiratime: bool) -> &mut Self {
        self.nodiratime = nodiratime;

        self
    }

    /// set the `noexec` mount flag, default is disable. The kernel then refuses to execute programs
    /// from this filesystem.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn noexec(&mut self, noexec: bool) -> &mut Self {
        self.noexec = noexec;

        self
    }

    /// set the `nosuid` mount flag, default is enable. The kernel then ignores setuid and setgid
    /// bits, and on Linux also file capabilities, when it executes a program from this filesystem.
    ///
    /// Turn it off only if the filesystem needs those bits and you trust everything it serves.
    ///
    /// | Platform | Mount function | Default | `nosuid(false)` |
    /// |---|---|---|---|
    /// | Linux | `mount` | on | turns the flag off |
    /// | Linux | `mount_with_unprivileged` | on | turns the flag off for root only |
    /// | FreeBSD | both | on | turns the flag off for root only |
    ///
    /// On Linux, `mount_with_unprivileged` passes the request to `fusermount3`. The helper always
    /// sets the flag for a user who is not root. It then prints a warning, and the mount succeeds.
    ///
    /// On FreeBSD, the kernel always sets the flag for unprivileged users, without a warning. The
    /// default differs from `mount_fusefs`, which does not set the flag for a mount by root. Use
    /// `nosuid(false)` to get that behavior.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn nosuid(&mut self, nosuid: bool) -> &mut Self {
        self.nosuid = Some(nosuid);

        self
    }

    /// set the `nodev` mount flag, default is enable. The kernel then refuses to open device nodes
    /// on this filesystem.
    ///
    /// Turn it off only if the filesystem needs device nodes and you trust everything it serves.
    ///
    /// `nodev(false)` turns the flag off for `mount`. For `mount_with_unprivileged` it does so for
    /// root only: `fusermount3` always sets the flag for a user who is not root. It then prints a
    /// warning, and the mount succeeds.
    ///
    /// Linux only. FreeBSD never opens device nodes on a FUSE filesystem.
    #[cfg(target_os = "linux")]
    pub fn nodev(&mut self, nodev: bool) -> &mut Self {
        self.nodev = Some(nodev);

        self
    }

    /// set the `sync` mount flag, default is disable.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn sync(&mut self, sync: bool) -> &mut Self {
        self.sync = sync;

        self
    }

    /// set the `dirsync` mount flag, default is disable.
    #[cfg(target_os = "linux")]
    pub fn dirsync(&mut self, dirsync: bool) -> &mut Self {
        self.dirsync = dirsync;

        self
    }

    /// set the `suiddir` mount flag, default is disable. It needs root.
    ///
    /// fusefs does not act on this flag. The filesystem itself must set the owner of new files.
    #[cfg(target_os = "freebsd")]
    pub fn suiddir(&mut self, suiddir: bool) -> &mut Self {
        self.suiddir = suiddir;

        self
    }

    /// set the fusefs `intr` mount option, default is disable. A signal can then interrupt a request
    /// that waits for the filesystem.
    #[cfg(target_os = "freebsd")]
    pub fn intr(&mut self, intr: bool) -> &mut Self {
        self.intr = intr;

        self
    }

    /// ask the kernel to limit read requests to `max_read` bytes, default is no limit from this
    /// option.
    ///
    /// On Linux, this is not a hard limit: a buffered read can still ask for one full page.
    ///
    /// A value below 4096 counts as 4096, so 0 does not mean "no limit". Linux before 5.4 can refuse
    /// the mount if the value is above [`i32::MAX`].
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn max_read(&mut self, max_read: u32) -> &mut Self {
        // Linux does the same. FreeBSD does not, and with 0 its read loop never ends.
        self.max_read = Some(max_read.max(4096));

        self
    }

    /// set the filesystem subtype, default is none. The mount table then shows the type
    /// `fuse.<subtype>`.
    ///
    /// It must not be empty. Do not also set `subtype=` in
    /// [`custom_options`](Self::custom_options): a direct mount then fails.
    #[cfg(target_os = "linux")]
    pub fn subtype(&mut self, subtype: impl Into<String>) -> &mut Self {
        self.subtype = Some(subtype.into());

        self
    }

    /// allow fuse filesystem mount on a non-empty directory, default is not allowed.
    pub fn nonempty(&mut self, nonempty: bool) -> &mut Self {
        self.nonempty = nonempty;

        self
    }

    /// Set how long committed shutdown waits for in-flight request handlers before cancelling and
    /// joining them ahead of `destroy`. Defaults to 10 seconds.
    ///
    /// Passing [`Duration::ZERO`] cancels remaining handlers immediately without waiting.
    ///
    /// An `init` or `ready` that still runs when the session is asked to stop gets the same time,
    /// and is then dropped. `destroy` does not run if `init` did not succeed.
    ///
    /// This is a grace period for filesystem callbacks, not a deadline for total shutdown:
    /// bounded notification drain, OS unmount, and blocking-reader teardown still run after it
    /// expires.
    pub fn callback_grace(&mut self, grace: Duration) -> &mut Self {
        self.callback_grace = Some(grace);

        self
    }

    /// keep the session alive when a request handler panics, default is disable.
    ///
    /// By default such a panic ends the session with an error, because it may leave the filesystem
    /// in a broken state. When this is enabled, only the request that panicked fails: the kernel
    /// gets `EIO` if it waits for a reply, and the session goes on. This includes a panic in the
    /// entry stream of `readdir` or `readdirplus`. The panic is logged as an error either way.
    ///
    /// Nothing is rolled back, so enable this only if the filesystem still works after a panic at
    /// any point of a handler, for example with a poisoned [`Mutex`](std::sync::Mutex).
    ///
    /// A panic in `init`, `ready` or `destroy` is always a session error. With `panic = "abort"`
    /// a panic still ends the process.
    pub fn keep_serving_on_handler_panic(&mut self, keep_serving: bool) -> &mut Self {
        self.keep_serving_on_handler_panic = keep_serving;

        self
    }

    /// set fuse filesystem `default_permissions` mount option, default is disable.
    ///
    /// When `default_permissions` is set, the [`raw::access`] and [`path::access`] is useless.
    ///
    /// [`raw::access`]: crate::raw::Filesystem::access
    /// [`path::access`]: crate::path::PathFilesystem::access
    pub fn default_permissions(&mut self, default_permissions: bool) -> &mut Self {
        self.default_permissions = default_permissions;

        self
    }

    /// don't apply umask to file mode on create operations, default is disable.
    ///
    /// This asks the kernel for `FUSE_DONT_MASK`. Linux supports it. FreeBSD does not, and always
    /// applies the umask. When the flag is negotiated, the filesystem has to apply the `umask`
    /// argument of `mknod`, `mkdir` and `create` itself, normally with `mode & !umask`. If the
    /// filesystem supports default POSIX ACLs and the parent directory has one, it has to use that
    /// ACL instead of the umask.
    ///
    /// Linux still applies the umask itself when a program binds a Unix socket. When the flag is
    /// not negotiated, the kernel has already applied the umask to `mode`, and the `umask` argument
    /// can be 0 although the caller has a umask.
    pub fn dont_mask(&mut self, dont_mask: bool) -> &mut Self {
        self.dont_mask = dont_mask;

        self
    }

    /// make kernel support zero-message opens, default is disable
    pub fn no_open_support(&mut self, no_open_support: bool) -> &mut Self {
        self.no_open_support = no_open_support;

        self
    }

    /// make kernel support zero-message opendir, default is disable
    ///
    /// This has no effect on macOS, where macFUSE uses the flag bit for another feature.
    pub fn no_open_dir_support(&mut self, no_open_dir_support: bool) -> &mut Self {
        self.no_open_dir_support = no_open_dir_support;

        self
    }

    /// fs handle killing `suid`/`sgid`/`cap` on `write`/`chown`/`trunc`, default is disable.
    pub fn handle_killpriv(&mut self, handle_killpriv: bool) -> &mut Self {
        self.handle_killpriv = handle_killpriv;

        self
    }

    /// try to set the `FUSE_WRITEBACK_CACHE` enable write back cache for buffered writes, default
    /// is disable.
    ///
    /// # Notes:
    ///
    /// if enable this feature, when write flags has `FUSE_WRITE_CACHE`, file handle is guessed.
    pub fn write_back(&mut self, write_back: bool) -> &mut Self {
        self.write_back = write_back;

        self
    }

    /// force filesystem use readdirplus only, when kernel use readdir will return `ENOSYS`,
    /// default is disable.
    ///
    /// `false` does not turn `readdirplus` off. Use
    /// [`disable_readdir_plus`](Self::disable_readdir_plus) for that.
    ///
    /// # Notes:
    ///
    /// Every listing fails where the kernel uses only `readdir`, even if the filesystem implements
    /// it: on FreeBSD, on macOS (FUSE protocol 7.19) and on Linux before 3.9.
    pub fn force_readdir_plus(&mut self, force_readdir_plus: bool) -> &mut Self {
        self.force_readdir_plus = force_readdir_plus;

        self
    }

    /// do not negotiate `readdirplus`, so that the kernel uses only `readdir`, default is `false`.
    ///
    /// Enable this if the filesystem implements `readdir` but not `readdirplus`. By default, Linux
    /// starts each listing with `readdirplus`, and the listing fails if that returns `ENOSYS`.
    ///
    /// This has no effect together with
    /// [`force_readdir_plus(true)`](Self::force_readdir_plus).
    pub fn disable_readdir_plus(&mut self, disable_readdir_plus: bool) -> &mut Self {
        self.disable_readdir_plus = disable_readdir_plus;

        self
    }

    /// negotiate `FUSE_ATOMIC_O_TRUNC`, default is disable.
    ///
    /// When enabled, the kernel sends `O_TRUNC` in the `open` flags instead of a separate
    /// `setattr(size = 0)`. The filesystem must then truncate the file in `open` when the flags
    /// contain `O_TRUNC`.
    pub fn atomic_o_trunc(&mut self, atomic_o_trunc: bool) -> &mut Self {
        self.atomic_o_trunc = atomic_o_trunc;

        self
    }

    /// negotiate `FUSE_EXPORT_SUPPORT`, default is disable.
    ///
    /// When enabled, the kernel may send `lookup` for `.` and `..` and may look up inodes it
    /// has not seen in this mount (for example from NFS file handles). The filesystem must keep
    /// inode numbers stable and answer those lookups.
    ///
    /// Only the raw layer supports this. The path layer rejects it with
    /// [`InvalidInput`](std::io::ErrorKind::InvalidInput) when mounting, because its inode
    /// bridge cannot resolve inodes it did not hand out.
    pub fn export_support(&mut self, export_support: bool) -> &mut Self {
        self.export_support = export_support;

        self
    }

    /// negotiate `FUSE_POSIX_ACL`, default is disable.
    ///
    /// When enabled, the kernel enforces POSIX ACLs stored in the `system.posix_acl_access` and
    /// `system.posix_acl_default` extended attributes. The filesystem must store and return those
    /// attributes through `setxattr`/`getxattr`. On Linux the kernel also turns on
    /// `default_permissions` checking for the mount when this is negotiated.
    ///
    /// On Linux, also set [`dont_mask`][Self::dont_mask] if you support default ACLs. Otherwise the
    /// kernel applies the umask before the filesystem can use the ACL.
    pub fn posix_acl(&mut self, posix_acl: bool) -> &mut Self {
        self.posix_acl = posix_acl;

        self
    }

    /// negotiate `FUSE_CACHE_SYMLINKS`, default is disable.
    ///
    /// When enabled, the kernel caches `readlink` results in the page cache. Use it only when
    /// symlink targets do not change, or invalidate them with the notify API when they do.
    ///
    /// This has no effect on macOS, where macFUSE uses the flag bit for another feature.
    pub fn cache_symlinks(&mut self, cache_symlinks: bool) -> &mut Self {
        self.cache_symlinks = cache_symlinks;

        self
    }

    /// negotiate `FUSE_POSIX_LOCKS`, default is enable.
    ///
    /// When enabled, the kernel sends the POSIX lock requests of `fcntl` to `getlk` and `setlk`. It
    /// does not fall back to its own locks: if the filesystem replies with `ENOSYS`, the caller gets
    /// that error.
    ///
    /// Disable it if the filesystem does not implement locks. The kernel then handles them itself, as
    /// it does without the `file-lock` feature, and does not call `getlk` or `setlk`.
    #[cfg(all(target_os = "linux", feature = "file-lock"))]
    pub fn posix_locks(&mut self, posix_locks: bool) -> &mut Self {
        self.local_posix_locks = !posix_locks;

        self
    }

    /// negotiate `FUSE_EXPLICIT_INVAL_DATA` instead of `FUSE_AUTO_INVAL_DATA`, default is disable.
    ///
    /// By default, a buffered read first refreshes expired attributes, and a new size or mtime can
    /// drop all cached pages of the file. When enabled, neither happens, except that a read that
    /// asks for bytes past the known end of the file still refreshes expired attributes.
    ///
    /// The filesystem must then drop stale pages itself. When file content changes other than
    /// through this mount, first let reads return the new content, then call
    /// [`Notify::invalid_inode`] with `(inode, 0, 0)`, or with the old size as the offset if data
    /// was only appended. If the file grows, report the larger size after that call, and then
    /// repeat the call. Otherwise readers can get zeros in place of the new bytes, or keep the old
    /// size.
    ///
    /// The kernel also stops refreshing the attributes of a directory before it uses a cached
    /// listing. It caches listings when `opendir` replies with `ENOSYS`, as the default does, or
    /// with `FOPEN_CACHE_DIR`. If any directory changes, never reply with either, because
    /// `invalid_inode` does not always drop a cached listing.
    ///
    /// The path layer has no inode numbers for `invalid_inode`, so use it there only when file
    /// content never changes.
    ///
    /// Linux before 5.2 does not support this and keeps the default behavior.
    ///
    /// [`Notify::invalid_inode`]: crate::notify::Notify::invalid_inode
    #[cfg(target_os = "linux")]
    pub fn explicit_inval_data(&mut self, explicit_inval_data: bool) -> &mut Self {
        self.explicit_inval_data = explicit_inval_data;

        self
    }

    /// negotiate `FUSE_CASE_INSENSITIVE` (macFUSE), default is disable.
    ///
    /// When enabled, macOS treats names as case-insensitive. The filesystem's `lookup` must
    /// then match names without regard to case.
    #[cfg(target_os = "macos")]
    pub fn case_insensitive(&mut self, case_insensitive: bool) -> &mut Self {
        self.case_insensitive = case_insensitive;

        self
    }

    /// set custom options for fuse filesystem, the custom options will be used in mount
    ///
    /// On Linux, this is a raw, comma-separated option list. It is passed on without escaping.
    /// A direct Linux mount rejects `noatime`, `nodiratime`, `noexec`, `nosuid` and `nodev` here. Use
    /// their setters. `mount_with_unprivileged` on Linux rejects `auto_unmount`, which it does not
    /// support. It puts this list after the options of the setters, and the last option wins: for a
    /// mount by root, `suid` or `dev` here turns off `nosuid` or `nodev`.
    ///
    /// On macOS, this is also a raw, comma-separated option list. Do not put a space after a comma:
    /// macFUSE ignores a name that it does not know, without an error. The form `-o a -o b` works too:
    /// text that starts with `-o` is split at every `-o` that has a space on both sides. An option here
    /// wins over its setter: `rw` undoes [`read_only`](Self::read_only).
    ///
    /// On FreeBSD, this is also a raw, comma-separated option list. Do not put a space after a comma:
    /// fusefs ignores a name that it does not know, without an error. `max_read=0` makes the mount fail
    /// with [`InvalidInput`](std::io::ErrorKind::InvalidInput), because reads would never end. This
    /// includes any value that starts with `0`, such as `0x10000`. `suid` here does not turn off
    /// `nosuid`, only `nosuid(false)` does.
    pub fn custom_options(&mut self, custom_options: impl Into<OsString>) -> &mut Self {
        self.custom_options = Some(custom_options.into());

        self
    }

    /// Rejects options that fusefs accepts without an error, but does not support or cannot handle.
    #[cfg(target_os = "freebsd")]
    pub(crate) fn check_options(&self) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind};

        let custom_options = self.custom_options.as_deref().unwrap_or_default();
        let mut custom_options = split_custom_options(custom_options.as_bytes());
        let error = if self.allow_root {
            "allow_root is not supported on FreeBSD"
        } else if custom_options.any(|option| matches!(option, (b"max_read=", Some([b'0', ..])))) {
            // With 0, the read loop of fusefs never ends. It reads `0x10000` as 0 too. The `max_read`
            // setter raises 0 to 4096.
            "max_read must be a decimal number above 0 on FreeBSD"
        } else {
            return Ok(());
        };

        Err(Error::new(ErrorKind::InvalidInput, error))
    }

    #[cfg(target_os = "freebsd")]
    pub(crate) fn build(&self) -> Nmount<'_> {
        let mut nmount = Nmount::new();
        nmount
            .str_opt(c"fstype", c"fusefs")
            .str_opt(c"from", c"/dev/fuse");
        if self.allow_other {
            nmount.null_opt(c"allow_other");
        }
        if self.default_permissions {
            nmount.null_opt(c"default_permissions");
        }
        if let Some(fs_name) = &self.fs_name {
            nmount.str_opt_owned(c"subtype=", fs_name.as_str());
        }
        if self.intr {
            nmount.null_opt(c"intr");
        }
        if let Some(max_read) = self.max_read {
            nmount.str_opt_owned(c"max_read=", max_read.to_string().as_str());
        }
        if let Some(custom_options) = &self.custom_options {
            for (name, value) in split_custom_options(custom_options.as_bytes()) {
                match value {
                    Some(value) => nmount.str_opt_owned(name, value),
                    None => nmount.null_opt_owned(name),
                };
            }
        }
        // TODO: additional options: push_symlinks_in, timeout=
        nmount
    }

    /// The filesystem type for a direct mount. `subtype=` in the option list needs Linux 5.4.
    #[cfg(target_os = "linux")]
    pub(crate) fn fs_type(&self) -> String {
        match &self.subtype {
            Some(subtype) => format!("fuse.{subtype}"),
            None => "fuse".to_string(),
        }
    }

    /// The `rootmode` option. The kernel reads the value as octal.
    #[cfg(target_os = "linux")]
    fn rootmode_option(&self) -> String {
        match self.rootmode.unwrap_or(0o40000) {
            // Octal digits as a decimal number, which 0.14 and older needed. No mode of a
            // directory or regular file has such a value.
            digits @ (40000..=47777 | 100000..=107777) => format!("rootmode={digits}"),
            mode => format!("rootmode={mode:o}"),
        }
    }

    /// Rejects `allow_root`, which the Linux kernel does not have.
    ///
    /// libfuse mounts with `allow_other` instead and checks the user of most requests. Such a check
    /// does not see what the kernel serves from its caches. Also, after one `ENOSYS` reply to
    /// `open`, the kernel sends no more `open` requests.
    #[cfg(target_os = "linux")]
    pub(crate) fn check_allow_root(&self) -> io::Result<()> {
        if self.allow_root {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "allow_root is not supported on Linux",
            ));
        }

        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn build(&self, fd: RawFd) -> OsString {
        let mut opts = vec![
            format!("fd={fd}"),
            format!(
                "user_id={}",
                self.uid.unwrap_or_else(|| unistd::getuid().as_raw())
            ),
            format!(
                "group_id={}",
                self.gid.unwrap_or_else(|| unistd::getgid().as_raw())
            ),
            self.rootmode_option(),
        ];

        if self.allow_other {
            opts.push("allow_other".to_string());
        }

        if self.default_permissions {
            opts.push("default_permissions".to_string());
        }

        if let Some(max_read) = self.max_read {
            opts.push(format!("max_read={max_read}"));
        }

        let mut options = OsString::from(opts.join(","));

        if let Some(custom_options) = &self.custom_options {
            options.push(",");
            options.push(custom_options);
        }

        options
    }

    /// The arguments for `mount_macfuse`. It ignores an option that it does not know, without an
    /// error.
    #[cfg(target_os = "macos")]
    pub(crate) fn build(&self, mount_path: &Path) -> io::Result<[OsString; 3]> {
        let mut opts: Vec<OsString> = Vec::new();

        if self.allow_root {
            opts.push("allow_root".into());
        }

        if self.allow_other {
            opts.push("allow_other".into());
        }

        if self.read_only {
            opts.push("ro".into());
        }

        if self.default_permissions {
            opts.push("default_permissions".into());
        }

        if let Some(custom_options) = &self.custom_options {
            let text = custom_options.to_string_lossy();
            opts.push(match text.trim_start().strip_prefix("-o") {
                Some(list) => list
                    .split(" -o ")
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join(",")
                    .into(),
                None => custom_options.clone(),
            });
        }

        // After the custom options: for an option such as `volname=`, the helper uses the first match in
        // the list, also inside another value.
        if let Some(fs_name) = &self.fs_name {
            // The helper splits the list at every comma, also at an escaped one.
            if fs_name.contains(',') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "fs_name must not contain a comma on macOS",
                ));
            }
            // It drops a single backslash. libfuse escapes it the same way.
            opts.push(format!("fsname={}", fs_name.replace('\\', r"\\")).into());
        }

        Ok(["-o".into(), opts.join(OsStr::new(",")), mount_path.into()])
    }

    /// Rejects `auto_unmount`. With it, `fusermount3` exits only when its socket closes, but the
    /// mount waits for that exit before it takes the device from the socket.
    #[cfg(all(target_os = "linux", feature = "unprivileged"))]
    pub(crate) fn check_helper_options(&self) -> io::Result<()> {
        // ponytail: refused, not supported. Support must take the device before the helper exits
        // and keep the socket open for the whole session. Then this check can go.
        match &self.custom_options {
            Some(options) if has_auto_unmount(options) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "auto_unmount is not supported by mount_with_unprivileged",
            )),
            _ => Ok(()),
        }
    }

    #[cfg(all(target_os = "linux", feature = "unprivileged"))]
    pub(crate) fn build_with_unprivileged(&self) -> OsString {
        let mut opts = vec![
            format!(
                "user_id={}",
                self.uid.unwrap_or_else(|| unistd::getuid().as_raw())
            ),
            format!(
                "group_id={}",
                self.gid.unwrap_or_else(|| unistd::getgid().as_raw())
            ),
            self.rootmode_option(),
            format!(
                "fsname={}",
                escape_helper_value(self.fs_name.as_deref().unwrap_or("fuse"))
            ),
        ];

        if self.allow_other {
            opts.push("allow_other".to_string());
        }

        if self.read_only {
            opts.push("ro".to_string());
        }

        if self.default_permissions {
            opts.push("default_permissions".to_string());
        }

        // Without an option, `fusermount3` sets `nosuid` and `nodev` itself. It lets only root turn
        // them off.
        for (enabled, option) in [
            (self.noatime, "noatime"),
            (self.nodiratime, "nodiratime"),
            (self.noexec, "noexec"),
            (self.nosuid == Some(true), "nosuid"),
            (self.nosuid == Some(false), "suid"),
            (self.nodev == Some(true), "nodev"),
            (self.nodev == Some(false), "dev"),
            (self.sync, "sync"),
            (self.dirsync, "dirsync"),
        ] {
            if enabled {
                opts.push(option.to_string());
            }
        }

        if let Some(max_read) = self.max_read {
            opts.push(format!("max_read={max_read}"));
        }

        if let Some(subtype) = &self.subtype {
            opts.push(format!("subtype={}", escape_helper_value(subtype)));
        }

        let mut options = OsString::from(opts.join(","));

        if let Some(custom_options) = &self.custom_options {
            options.push(",");
            options.push(custom_options);
        }

        options
    }

    #[cfg(target_os = "freebsd")]
    pub(crate) fn flags(&self) -> nix::mount::MntFlags {
        use nix::mount::MntFlags;

        let mut flags = MntFlags::empty();
        if self.noatime {
            flags.insert(MntFlags::MNT_NOATIME);
        }
        if self.noexec {
            flags.insert(MntFlags::MNT_NOEXEC);
        }
        // On by default, unlike `mount_fusefs`.
        if self.nosuid != Some(false) {
            flags.insert(MntFlags::MNT_NOSUID);
        }
        if self.read_only {
            flags.insert(MntFlags::MNT_RDONLY);
        }
        if self.suiddir {
            flags.insert(MntFlags::MNT_SUIDDIR);
        }
        if self.sync {
            flags.insert(MntFlags::MNT_SYNCHRONOUS);
        }
        flags
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn flags(&self) -> nix::mount::MsFlags {
        use nix::mount::MsFlags;

        let mut flags = MsFlags::empty();
        if self.dirsync {
            flags.insert(MsFlags::MS_DIRSYNC);
        }
        if self.noatime {
            flags.insert(MsFlags::MS_NOATIME);
        }
        // On by default, like libfuse.
        if self.nodev != Some(false) {
            flags.insert(MsFlags::MS_NODEV);
        }
        if self.nodiratime {
            flags.insert(MsFlags::MS_NODIRATIME);
        }
        if self.noexec {
            flags.insert(MsFlags::MS_NOEXEC);
        }
        // On by default, like libfuse.
        if self.nosuid != Some(false) {
            flags.insert(MsFlags::MS_NOSUID);
        }
        if self.read_only {
            flags.insert(MsFlags::MS_RDONLY);
        }
        if self.sync {
            flags.insert(MsFlags::MS_SYNCHRONOUS);
        }
        flags
    }
}

/// Escapes the value of a `fusermount3` option, so that it stays one option.
///
/// `fusermount3` splits the list at commas and drops the `\` in front of any character. Since 3.17
/// it first cuts out each option that starts with `x-`, and that step ignores the `\` in front of a
/// comma. So the `x` needs its own.
#[cfg(all(target_os = "linux", feature = "unprivileged"))]
fn escape_helper_value(value: &str) -> String {
    value
        .replace('\\', r"\\")
        .replace(",x-", r",\x-")
        .replace(',', r"\,")
}

/// Whether `fusermount3` can find `auto_unmount` in this option list.
///
/// It splits the list at commas. Only the values of `fsname=` and `subtype=` can hold an escaped
/// comma. Since 3.17 it first cuts out each option that starts with `x-`, which can hide an
/// `auto_unmount` but never adds one. A hidden one counts here, because older versions find it.
#[cfg(all(target_os = "linux", feature = "unprivileged"))]
fn has_auto_unmount(options: &OsStr) -> bool {
    // Set when the comma in front of a piece is escaped, so that the piece is part of a value.
    let mut in_value = false;
    options.as_bytes().split(|&byte| byte == b',').any(|piece| {
        let found = !in_value && piece == b"auto_unmount";
        let has_escapes =
            in_value || piece.starts_with(b"fsname=") || piece.starts_with(b"subtype=");
        let backslashes = piece.iter().rev().take_while(|&&byte| byte == b'\\');
        in_value = has_escapes && backslashes.count() % 2 == 1;
        found
    })
}

/// Splits a comma-separated option list into names and values for `nmount(2)`.
///
/// The `=` stays in the name, because fusefs looks for names such as `max_read=`.
#[cfg(any(target_os = "freebsd", test))]
fn split_custom_options(options: &[u8]) -> impl Iterator<Item = (&[u8], Option<&[u8]>)> {
    options
        .split(|&byte| byte == b',')
        .filter(|option| !option.is_empty())
        .map(|option| {
            let Some(equals) = option.iter().position(|&byte| byte == b'=') else {
                return (option, None);
            };
            let (name, value) = option.split_at(equals + 1);
            (name, Some(value))
        })
}

#[cfg(test)]
mod tests {
    use super::split_custom_options;

    #[test]
    fn custom_options_split_into_names_and_values() {
        let options = b"intr,max_read=65536,,fsname=a=b,subtype=,";
        let expected: [(&[u8], Option<&[u8]>); 4] = [
            (b"intr", None),
            (b"max_read=", Some(b"65536")),
            (b"fsname=", Some(b"a=b")),
            (b"subtype=", Some(b"")),
        ];
        assert!(split_custom_options(options).eq(expected));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use nix::mount::MsFlags;

    use super::MountOptions;

    type Setter = fn(&mut MountOptions, bool) -> &mut MountOptions;

    const FLAGS: [(Setter, &str, MsFlags); 7] = [
        (MountOptions::noatime, "noatime", MsFlags::MS_NOATIME),
        (
            MountOptions::nodiratime,
            "nodiratime",
            MsFlags::MS_NODIRATIME,
        ),
        (MountOptions::noexec, "noexec", MsFlags::MS_NOEXEC),
        (MountOptions::nosuid, "nosuid", MsFlags::MS_NOSUID),
        (MountOptions::nodev, "nodev", MsFlags::MS_NODEV),
        (MountOptions::sync, "sync", MsFlags::MS_SYNCHRONOUS),
        (MountOptions::dirsync, "dirsync", MsFlags::MS_DIRSYNC),
    ];

    const DEFAULT_FLAGS: MsFlags = MsFlags::MS_NOSUID.union(MsFlags::MS_NODEV);

    /// Options with fixed IDs, so that the option strings do not depend on the test user.
    fn options() -> MountOptions {
        let mut options = MountOptions::default();
        options.uid(1).gid(2);
        options
    }

    #[test]
    fn direct_mount_gets_flags_as_flags_and_the_rest_as_text() {
        const DEFAULT: &str = "fd=3,user_id=1,group_id=2,rootmode=40000";
        assert_eq!(options().build(3), DEFAULT);
        assert_eq!(options().allow_root(true).build(3), DEFAULT);
        assert_eq!(options().fs_type(), "fuse");

        for (set, name, flag) in FLAGS {
            let mut options = options();
            set(&mut options, true);
            assert_eq!(options.flags(), DEFAULT_FLAGS | flag, "{name}");
            assert_eq!(options.build(3), DEFAULT, "{name}");

            set(&mut options, false);
            assert_eq!(options.flags(), DEFAULT_FLAGS - flag, "{name}");
            assert_eq!(options.build(3), DEFAULT, "{name}");
        }

        let mut options = options();
        options.max_read(65536).subtype("sub").custom_options("a=b");
        assert_eq!(
            options.build(3),
            format!("{DEFAULT},max_read=65536,a=b").as_str()
        );
        assert_eq!(options.fs_type(), "fuse.sub");

        options.max_read(0);
        assert_eq!(
            options.build(3),
            format!("{DEFAULT},max_read=4096,a=b").as_str()
        );
    }

    #[test]
    fn direct_mounts_are_nosuid_and_nodev_unless_turned_off() {
        let mut options = MountOptions::default();
        assert_eq!(options.flags(), DEFAULT_FLAGS);

        assert_eq!(options.nosuid(false).flags(), MsFlags::MS_NODEV);
        assert_eq!(options.nodev(false).flags(), MsFlags::empty());
        assert_eq!(options.nosuid(true).flags(), MsFlags::MS_NOSUID);
        assert_eq!(options.nodev(true).flags(), DEFAULT_FLAGS);

        assert_eq!(
            MountOptions::default().read_only(true).flags(),
            DEFAULT_FLAGS | MsFlags::MS_RDONLY
        );
    }

    #[test]
    fn rootmode_is_sent_as_octal_text() {
        for (mode, text) in [
            (0o40755, "40755"),
            (0o100644, "100644"),
            // The form that 0.14 and older needed.
            (40755, "40755"),
            (100644, "100644"),
        ] {
            let mut options = options();
            options.rootmode(mode);
            assert_eq!(
                options.build(3),
                format!("fd=3,user_id=1,group_id=2,rootmode={text}").as_str()
            );
        }
    }

    #[cfg(feature = "unprivileged")]
    #[test]
    fn helper_gets_every_option_as_text_before_the_custom_options() {
        const DEFAULT: &str = "user_id=1,group_id=2,rootmode=40000,fsname=fuse";
        assert_eq!(options().build_with_unprivileged(), DEFAULT);
        assert_eq!(
            options().allow_root(true).build_with_unprivileged(),
            DEFAULT
        );

        for (set, name, _) in FLAGS {
            let mut options = options();
            set(&mut options, true).custom_options("a=b");
            assert_eq!(
                options.build_with_unprivileged(),
                format!("{DEFAULT},{name},a=b").as_str()
            );
        }

        let mut options = options();
        options.max_read(65536).subtype("sub").custom_options("a=b");
        assert_eq!(
            options.build_with_unprivileged(),
            format!("{DEFAULT},max_read=65536,subtype=sub,a=b").as_str()
        );
    }

    #[cfg(feature = "unprivileged")]
    #[test]
    fn helper_mounts_ask_for_suid_and_dev_only_when_turned_off() {
        type Set = fn(&mut MountOptions) -> &mut MountOptions;
        let cases: [(Set, &str); 7] = [
            (|options| options, "a=b"),
            (|options| options.nosuid(false), "suid,a=b"),
            (|options| options.nodev(false), "dev,a=b"),
            (|options| options.nosuid(false).nodev(false), "suid,dev,a=b"),
            (
                |options| options.nosuid(true).nodev(false),
                "nosuid,dev,a=b",
            ),
            (
                |options| options.nosuid(false).nodev(true),
                "suid,nodev,a=b",
            ),
            // The last call wins, and its option replaces the earlier one.
            (
                |options| options.nosuid(false).nodev(false).nosuid(true).nodev(true),
                "nosuid,nodev,a=b",
            ),
        ];
        let default = options().build_with_unprivileged().into_string().unwrap();
        for (set, expected) in cases {
            let mut options = options();
            set(&mut options).custom_options("a=b");
            assert_eq!(
                options.build_with_unprivileged(),
                format!("{default},{expected}").as_str()
            );
        }
    }

    #[cfg(feature = "unprivileged")]
    #[test]
    fn names_stay_one_option_for_the_helper() {
        for (name, escaped) in [
            ("a,b", r"a\,b"),
            ("a,allow_other", r"a\,allow_other"),
            (r"a\b", r"a\\b"),
            (r"a\,b", r"a\\\,b"),
            ("a,x-b", r"a\,\x-b"),
        ] {
            let mut options = MountOptions::default();
            options.fs_name(name).subtype(name);
            let options = options.build_with_unprivileged().into_string().unwrap();
            assert!(
                options.ends_with(&format!(",fsname={escaped},subtype={escaped}")),
                "{options}"
            );
        }
    }

    #[cfg(feature = "unprivileged")]
    #[test]
    fn only_an_auto_unmount_that_the_helper_can_find_is_rejected() {
        for (custom_options, rejected) in [
            ("max_read=65536,auto_unmount,ro", true),
            // An even number of backslashes does not escape the comma.
            (r"fsname=a\\,auto_unmount", true),
            (r"subtype=a\,b,auto_unmount", true),
            // Only names have escapes.
            (r"x-a\,auto_unmount", true),
            (r"fsname=a\,auto_unmount", false),
            (r"subtype=a\,b\\\,auto_unmount", false),
            ("fsname=auto_unmount", false),
            ("x-auto_unmount", false),
        ] {
            let mut options = MountOptions::default();
            options.custom_options(custom_options);
            assert_eq!(
                options.check_helper_options().is_err(),
                rejected,
                "{custom_options}"
            );
        }
    }
}

#[cfg(all(test, target_os = "freebsd"))]
mod freebsd_tests {
    use std::io::ErrorKind;

    use nix::mount::MntFlags;

    use super::MountOptions;

    type Setter = fn(&mut MountOptions, bool) -> &mut MountOptions;

    #[test]
    fn each_flag_setter_sets_its_flag() {
        let setters: [(Setter, MntFlags); 5] = [
            (MountOptions::noatime, MntFlags::MNT_NOATIME),
            (MountOptions::noexec, MntFlags::MNT_NOEXEC),
            (MountOptions::nosuid, MntFlags::MNT_NOSUID),
            (MountOptions::suiddir, MntFlags::MNT_SUIDDIR),
            (MountOptions::sync, MntFlags::MNT_SYNCHRONOUS),
        ];
        for (set, flag) in setters {
            let mut options = MountOptions::default();
            set(&mut options, true);
            assert_eq!(options.flags(), MntFlags::MNT_NOSUID | flag);

            set(&mut options, false);
            assert_eq!(options.flags(), MntFlags::MNT_NOSUID - flag);
        }
    }

    #[test]
    fn mounts_are_nosuid_unless_turned_off() {
        let mut options = MountOptions::default();
        assert_eq!(options.flags(), MntFlags::MNT_NOSUID);
        assert_eq!(options.nosuid(false).flags(), MntFlags::empty());
        assert_eq!(options.nosuid(true).flags(), MntFlags::MNT_NOSUID);
    }

    #[test]
    fn options_that_fusefs_cannot_honor_are_rejected() {
        type Set = fn(&mut MountOptions) -> &mut MountOptions;
        let cases: [(Set, bool); 4] = [
            (|options| options.allow_root(true), true),
            (|options| options.custom_options("intr,max_read=0"), true),
            (|options| options.custom_options("max_read=0x10000"), true),
            (
                |options| options.custom_options("intr,max_read=8192"),
                false,
            ),
        ];
        for (set, rejected) in cases {
            let mut options = MountOptions::default();
            set(&mut options);
            let error = options.check_options().err().map(|err| err.kind());
            assert_eq!(
                error,
                rejected.then_some(ErrorKind::InvalidInput),
                "{options:?}"
            );
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use std::io::ErrorKind;
    use std::path::Path;

    use super::MountOptions;

    /// The option list that `mount_macfuse` gets after `-o`.
    fn list(options: &MountOptions) -> String {
        let [_, list, _] = options.build(Path::new("/mnt")).expect("valid options");
        list.into_string().expect("UTF-8")
    }

    #[test]
    fn helper_gets_one_option_list_and_the_mount_path_as_separate_arguments() {
        let mut options = MountOptions::default();
        options
            .allow_root(true)
            .allow_other(true)
            .read_only(true)
            .default_permissions(true)
            .fs_name("my fs")
            .custom_options("volname=My Disk,local");
        assert_eq!(
            options.build(Path::new("/tmp/my disk")).unwrap(),
            [
                "-o",
                "allow_root,allow_other,ro,default_permissions,volname=My Disk,local,fsname=my fs",
                "/tmp/my disk",
            ]
        );
    }

    #[test]
    fn each_setter_adds_only_its_own_option() {
        type Set = fn(&mut MountOptions) -> &mut MountOptions;
        let cases: [(Set, &str); 6] = [
            (|options| options, ""),
            (|options| options.allow_root(true), "allow_root"),
            (|options| options.allow_other(true), "allow_other"),
            (|options| options.read_only(true), "ro"),
            (
                |options| options.default_permissions(true),
                "default_permissions",
            ),
            (|options| options.fs_name(r"a\b"), r"fsname=a\\b"),
        ];
        for (set, expected) in cases {
            assert_eq!(list(set(&mut MountOptions::default())), expected);
        }
    }

    #[test]
    fn a_comma_in_the_name_is_an_error() {
        let mut options = MountOptions::default();
        options.fs_name("a,allow_other");
        let error = options.build(Path::new("/mnt")).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn custom_options_can_have_the_older_form_with_dash_o() {
        for custom_options in [
            "-o volname=My Disk,local",
            "-ovolname=My Disk,local",
            "-o volname=My Disk -o local",
            " -o volname=My Disk  -o  local ",
        ] {
            let mut options = MountOptions::default();
            options.read_only(true).custom_options(custom_options);
            assert_eq!(
                list(&options),
                "ro,volname=My Disk,local",
                "{custom_options:?}"
            );
        }
    }
}
