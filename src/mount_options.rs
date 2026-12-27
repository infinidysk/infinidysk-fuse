use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::os::unix::io::RawFd;
use std::time::Duration;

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
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    pub(crate) intr: bool,
    #[cfg(target_os = "linux")]
    pub(crate) nodiratime: bool,
    pub(crate) noatime: bool,
    #[cfg(target_os = "linux")]
    pub(crate) nodev: bool,
    pub(crate) noexec: bool,
    pub(crate) nosuid: bool,
    pub(crate) read_only: bool,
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
    pub(crate) atomic_o_trunc: bool,
    pub(crate) export_support: bool,
    pub(crate) posix_acl: bool,
    pub(crate) cache_symlinks: bool,
    #[cfg(target_os = "linux")]
    pub(crate) explicit_inval_data: bool,
    #[cfg(target_os = "macos")]
    pub(crate) case_insensitive: bool,

    // Other FUSE mount options
    // default 40000
    pub(crate) rootmode: Option<u32>,
}

impl MountOptions {
    /// set fuse filesystem mount `user_id`, default is current uid.
    pub fn uid(&mut self, uid: u32) -> &mut Self {
        self.uid.replace(uid);

        self
    }

    /// set fuse filesystem mount `group_id`, default is current gid.
    pub fn gid(&mut self, gid: u32) -> &mut Self {
        self.gid.replace(gid);

        self
    }

    /// set fuse filesystem name, default is **fuse**.
    pub fn fs_name(&mut self, name: impl Into<String>) -> &mut Self {
        self.fs_name.replace(name.into());

        self
    }

    /// set fuse filesystem `rootmode`, default is 40000.
    #[cfg(target_os = "linux")]
    pub fn rootmode(&mut self, rootmode: u32) -> &mut Self {
        self.rootmode.replace(rootmode);

        self
    }

    /// set fuse filesystem `allow_root` mount option, default is disable.
    pub fn allow_root(&mut self, allow_root: bool) -> &mut Self {
        self.allow_root = allow_root;

        self
    }

    /// set fuse filesystem `allow_other` mount option, default is disable.
    pub fn allow_other(&mut self, allow_other: bool) -> &mut Self {
        self.allow_other = allow_other;

        self
    }

    /// set fuse filesystem `ro` mount option, default is disable.
    pub fn read_only(&mut self, read_only: bool) -> &mut Self {
        self.read_only = read_only;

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
    /// # Notes:
    /// this may don't work with some old Linux Kernel.
    pub fn force_readdir_plus(&mut self, force_readdir_plus: bool) -> &mut Self {
        self.force_readdir_plus = force_readdir_plus;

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
    pub fn posix_acl(&mut self, posix_acl: bool) -> &mut Self {
        self.posix_acl = posix_acl;

        self
    }

    /// negotiate `FUSE_CACHE_SYMLINKS`, default is disable.
    ///
    /// When enabled, the kernel caches `readlink` results in the page cache. Use it only when
    /// symlink targets do not change, or invalidate them with the notify API when they do.
    pub fn cache_symlinks(&mut self, cache_symlinks: bool) -> &mut Self {
        self.cache_symlinks = cache_symlinks;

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
    pub fn custom_options(&mut self, custom_options: impl Into<OsString>) -> &mut Self {
        self.custom_options = Some(custom_options.into());

        self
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
        if self.allow_root {
            nmount.null_opt(c"allow_root");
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
        if let Some(custom_options) = self.custom_options.as_ref() {
            nmount.null_opt_owned(custom_options.as_os_str());
        }
        // TODO: additional options: push_symlinks_in, max_read=, timeout=
        nmount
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
            format!("rootmode={}", self.rootmode.unwrap_or(40000)),
        ];

        if self.allow_root {
            opts.push("allow_root".to_string());
        }

        if self.allow_other {
            opts.push("allow_other".to_string());
        }

        if self.default_permissions {
            opts.push("default_permissions".to_string());
        }

        let mut options = OsString::from(opts.join(","));

        if let Some(custom_options) = &self.custom_options {
            options.push(",");
            options.push(custom_options);
        }

        options
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn build(&self) -> OsString {
        let mut opts = vec![String::from("-o fsname=ofs")];

        if self.allow_root {
            opts.push("-o allow_root".to_string());
        }

        if self.allow_other {
            opts.push("-o allow_other".to_string());
        }

        let mut options = OsString::from(opts.join(" "));

        if let Some(custom_options) = &self.custom_options {
            options.push(" ");
            options.push(custom_options);
        }

        options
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
            format!("rootmode={}", self.rootmode.unwrap_or(40000)),
            // `fusermount3` splits the list at commas and drops the `\` in front of any character.
            // Since 3.17 it first cuts out each option that starts with `x-`, and that step ignores
            // the `\` in front of a comma. So the `x` needs its own.
            format!(
                "fsname={}",
                self.fs_name
                    .as_deref()
                    .unwrap_or("fuse")
                    .replace('\\', r"\\")
                    .replace(",x-", r",\x-")
                    .replace(',', r"\,")
            ),
        ];

        if self.allow_root {
            opts.push("allow_root".to_string());
        }

        if self.allow_other {
            opts.push("allow_other".to_string());
        }

        if self.read_only {
            opts.push("ro".to_string());
        }

        if self.default_permissions {
            opts.push("default_permissions".to_string());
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
        if self.nosuid {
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

    #[cfg(target_os = "macos")]
    pub(crate) fn flags(&self) -> nix::mount::MntFlags {
        use nix::mount::MntFlags;

        let mut flags = MntFlags::empty();
        if self.noatime {
            flags.insert(MntFlags::MNT_NOATIME);
        }
        if self.noexec {
            flags.insert(MntFlags::MNT_NOEXEC);
        }
        if self.nosuid {
            flags.insert(MntFlags::MNT_NOSUID);
        }
        if self.read_only {
            flags.insert(MntFlags::MNT_RDONLY);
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
        if self.nodev {
            flags.insert(MsFlags::MS_NODEV);
        }
        if self.nodiratime {
            flags.insert(MsFlags::MS_NODIRATIME);
        }
        if self.noexec {
            flags.insert(MsFlags::MS_NOEXEC);
        }
        if self.nosuid {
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

#[cfg(all(test, target_os = "linux", feature = "unprivileged"))]
mod helper_option_tests {
    use super::MountOptions;

    #[test]
    fn fs_name_stays_one_option_for_the_helper() {
        for (name, option) in [
            ("a,b", r"fsname=a\,b"),
            ("a,allow_other", r"fsname=a\,allow_other"),
            (r"a\b", r"fsname=a\\b"),
            (r"a\,b", r"fsname=a\\\,b"),
            ("a,x-b", r"fsname=a\,\x-b"),
        ] {
            let mut options = MountOptions::default();
            options.fs_name(name);
            let options = options.build_with_unprivileged().into_string().unwrap();
            assert!(options.ends_with(&format!(",{option}")), "{options}");
        }
    }
}
