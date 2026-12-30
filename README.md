# infinidysk-fuse

[![Cargo](https://img.shields.io/crates/v/infinidysk-fuse.svg)](https://crates.io/crates/infinidysk-fuse)
[![Documentation](https://docs.rs/infinidysk-fuse/badge.svg)](https://docs.rs/infinidysk-fuse)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

An async FUSE library for Rust. It talks directly to the kernel FUSE device
(`/dev/fuse` on Linux and FreeBSD, or the device descriptor handed off by
`mount_macfuse` on macOS), so it does not link against `libfuse`.

It is a fork of [`fuse3`](https://github.com/Sherlock-Holo/fuse3), maintained
for the FUSE mount in [infinidysk](https://github.com/infinidysk/infinidysk),
a Usenet-backed virtual filesystem that streams media to players. The
streaming read path gets most of the attention here.

## Install

Enable exactly one runtime feature. The quick start uses Tokio.

```toml
[dependencies]
infinidysk-fuse = { version = "0.15", features = ["tokio-runtime", "unprivileged"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

The crate is imported as `infinidysk_fuse`. The quick start needs the direct
`tokio` dependency for `#[tokio::main]`. To use an unreleased checkout, replace
`version = "0.15"` with the path of that checkout, for example
`path = "../infinidysk-fuse"`.

| Feature | What it does |
|---------|--------------|
| `tokio-runtime` | Drive IO and tasks with [tokio](https://docs.rs/tokio). Mounting requires an active Tokio runtime with its I/O driver enabled (`enable_io()` or `enable_all()`). |
| `async-io-runtime` | Drive IO and tasks with [async-io](https://docs.rs/async-io) and [async-global-executor](https://docs.rs/async-global-executor). |
| `unprivileged` | Enable `Session::mount_with_unprivileged` (mounts through `fusermount3` on Linux, delegates to `mount` on FreeBSD, and enables it on `path::Session` on macOS). |
| `file-lock` | Let the filesystem handle POSIX file locks (`FUSE_POSIX_LOCKS`), and add required `getlk` and `setlk` methods to the filesystem traits. On Linux, if one of these returns `ENOSYS`, the `fcntl` caller gets that error, not a local kernel lock. `MountOptions::posix_locks(false)` (Linux) leaves the POSIX locks of a mount to the kernel. |

## Quick start

Implement `raw::Filesystem` (inode-based) or `path::PathFilesystem`
(path-based). `init` and `destroy` are required. When `file-lock` is enabled,
`getlk` and `setlk` are required too. `fsync` and `releasedir` default to
`Ok(())`, `statfs` defaults to `ReplyStatFs::new()`, which reports no free
space, `raw::Filesystem::batch_forget` calls `forget` for each item, and
`forget`, `PathFilesystem::batch_forget`, and `raw::Filesystem::ready` default
to no-ops. Every other method defaults to `ENOSYS`.

This example shows how to start a session and wait for it to end. Create an
empty directory you own and replace `/mnt/myfs` below with its path. `MyFs`
leaves the file operations unimplemented. To mount a filesystem with a
readable file, run the `helloworld` example below.

```rust
use std::num::NonZeroU32;

use infinidysk_fuse::raw::prelude::*;
use infinidysk_fuse::{MountOptions, Result};

struct MyFs;

impl Filesystem for MyFs {
    async fn init(&self, _req: Request) -> Result<ReplyInit> {
        Ok(ReplyInit::new(
            NonZeroU32::new(1024 * 1024).expect("1 MiB is non-zero"),
        ))
    }

    async fn destroy(&self, _req: Request) {}

    // lookup, getattr, readdir, readdirplus, open, read, ...
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let mut options = MountOptions::default();
    options.fs_name("myfs").read_only(true);

    let handle = Session::new(options)
        .mount_with_unprivileged(MyFs, "/mnt/myfs")
        .await?;

    // Waits for session shutdown and automatic cleanup.
    // Bind `let mut handle` and call `handle.unmount().await` to unmount from code
    // or require confirmation that the mount detached.
    handle.await
}
```

Runnable examples are in [`examples/`](examples/src):

| Example | Layer | Shows |
|---------|-------|-------|
| [`helloworld`](examples/src/helloworld/main.rs) | raw | A read-only filesystem with one file. |
| [`memfs`](examples/src/memfs/main.rs) | raw | A writable in-memory filesystem with retryable `Ctrl-C` unmount. |
| [`path_memfs`](examples/src/path_memfs/main.rs) | path | A similar in-memory filesystem on the path layer, without hard links. |
| [`poll`](examples/src/poll/main.rs) | raw | `poll` and `Notify::wakeup` (mounts a temporary directory; takes no path argument). |

`memfs` and `path_memfs` set `force_readdir_plus(true)` and do not implement
`readdir`. Their directory listings fail on FreeBSD and on macOS with FUSE
protocol 7.19.

Run `helloworld` from the repository root. The published crate does not
include the examples.

```sh
mkdir -p /tmp/mnt
cargo run -p infinidysk-fuse-examples --bin helloworld -- /tmp/mnt
```

## Layers

- **`raw`** is close to the kernel protocol. Requests carry inode numbers, and
  you own the inode table and lookup counts. Use it when performance,
  `Filesystem::ready` notifications, `export_support`, or exact kernel
  behavior matters.
- **`path`** sits on top of `raw`. Requests carry paths, and an inode bridge
  maps paths to inode numbers for you. It is simpler, with the limits listed
  below.

## Kernel capabilities and init tuning

### Opt-in kernel capabilities

These `MountOptions` settings default to off. Enable them to include the
corresponding flags in the `FUSE_INIT` reply when the kernel offers them.

| Option | Capability | Effect / requirement |
|--------|------------|----------------------|
| `atomic_o_trunc` | `FUSE_ATOMIC_O_TRUNC` | Truncate in `open` when flags contain `O_TRUNC` instead of expecting a separate `setattr(size = 0)`. |
| `export_support` | `FUSE_EXPORT_SUPPORT` | Answer `lookup` of `.` and `..` and of inodes not handed out in this mount. Raw layer only; the path layer rejects it with `InvalidInput`. |
| `posix_acl` | `FUSE_POSIX_ACL` | Store and return `system.posix_acl_*` extended attributes. On Linux the kernel also enables `default_permissions` checking. `default_permissions(true)` alone does not enable this capability. |
| `cache_symlinks` | `FUSE_CACHE_SYMLINKS` | Keep symlink targets stable, or invalidate them through `Notify`. No effect on macOS. |
| `explicit_inval_data` (Linux) | `FUSE_EXPLICIT_INVAL_DATA` | Replaces the automatic page-cache checks (`FUSE_AUTO_INVAL_DATA`). Call `Notify::invalid_inode` when file content changes outside the mount. See the method docs for extra steps when a file grows. Disable listing caches for directories that change. |
| `case_insensitive` (macOS) | `FUSE_CASE_INSENSITIVE` | Match names in `lookup` without regard to case. |
| `write_back` | `FUSE_WRITEBACK_CACHE` | Enable the kernel writeback cache for buffered writes. When `write_flags` contains `FUSE_WRITE_CACHE`, the file handle may be guessed. |
| `no_open_support` | `FUSE_NO_OPEN_SUPPORT` | Controls only this flag in the `FUSE_INIT` reply. After one `ENOSYS` from `open`, which is the default, Linux sends no more `open` requests for the mount, even with this option off. |
| `no_open_dir_support` | `FUSE_NO_OPENDIR_SUPPORT` | The same for `opendir`. No effect on macOS. |
| `dont_mask` | `FUSE_DONT_MASK` | When negotiated, the filesystem has to apply the `umask` argument of `mknod`, `mkdir` and `create`, or the default ACL of the parent directory. |
| `handle_killpriv` | `FUSE_HANDLE_KILLPRIV` | Clear `suid`/`sgid`/capabilities in the filesystem on write, chown, and truncate. |

By contrast, `FUSE_DO_READDIRPLUS` and `FUSE_READDIRPLUS_AUTO` are negotiated
by default whenever the kernel offers them. The mode decides which callbacks
your filesystem needs on Linux:

| Mode | Implement | Behavior |
|------|-----------|----------|
| default | `readdir` and `readdirplus` | Linux starts each listing with `readdirplus` and can use either callback for the rest, so each must accept the offsets that the other returned. If `readdirplus` fails, Linux does not try `readdir`. |
| `disable_readdir_plus(true)` | `readdir` | Neither flag is negotiated. |
| `force_readdir_plus(true)` | `readdirplus` | Forces `FUSE_DO_READDIRPLUS` without `FUSE_READDIRPLUS_AUTO`. The library answers `readdir` with `ENOSYS`. Wins over `disable_readdir_plus`. |

FreeBSD, and macOS with FUSE protocol 7.19, use only `readdir`. Do not set
`force_readdir_plus(true)` there: every listing fails.

On the raw layer, count one lookup of `attr.ino` for each `readdirplus` entry
the kernel processes. Skip `.`, `..` and entries with `attr.ino == 0`. If you
count lookups as the stream yields entries, call `ReplyDirectoryPlus::on_unsent`
last. Its callback receives the inode numbers whose counts you need to undo,
for example when an entry does not fit in the reply. The path layer handles
omitted entries for you. Neither layer can tell whether the kernel processed
every entry in a reply.

```rust
let mut options = MountOptions::default();
options
    .atomic_o_trunc(true)
    .posix_acl(true)
    .cache_symlinks(true);
```

### `ReplyInit` limits

`ReplyInit` is `#[non_exhaustive]`. Construct it with
`ReplyInit::new(max_write)` and set optional fields as needed:

- `max_write`: Maximum write payload size (`NonZeroU32`).
- `max_background`: Optional `NonZeroU16` cap on pending background requests
  (readahead, async direct IO). Defaults to `12`.
- `congestion_threshold`: Optional `NonZeroU16` threshold where the kernel
  throttles background IO. Defaults to 75% of the effective `max_background`
  (integer floor, minimum `1`). Values above `max_background` are clamped to
  `max_background`.

On Linux, mounts without `CAP_SYS_ADMIN` are capped by the kernel's
`fuse.max_user_bgreq` and `fuse.max_user_congthresh` module parameters.
FreeBSD ignores both background fields.

## Session lifecycle and shutdown

- **Tokio runtime setup**: With `tokio-runtime`, mounting requires an active
  Tokio runtime with its I/O driver (`enable_io()` or `enable_all()`). On Linux,
  `mount` and `mount_with_unprivileged` in both layers panic before creating the
  mount if the driver is disabled. FreeBSD `mount` does the same.
- **Cancelling a Linux helper mount** by dropping the pending
  `mount_with_unprivileged` future starts best-effort cleanup in the background
  if the process keeps running. The caller gets no result. To reuse the path
  without racing cleanup, let the mount finish and call `unmount()` on the handle.
- **`MountHandle::connection_info()`** returns `Option<ConnectionInfo>`. It can
  be `None` right after mounting. The library records the snapshot after writing
  the full `FUSE_INIT` reply and before calling `ready`. The snapshot remains
  available after the session ends.
- **Mutable handle and retryable unmount**: `MountHandle` is `#[must_use]` and
  `MountHandle::unmount(&mut self)` borrows the handle instead of consuming it.
  If the OS refuses an unmount (for example with `EBUSY` while a file is open)
  or mount ownership cannot be verified while the session is still live,
  dispatch and notifications stay live, `destroy` does not run, and you can
  retry `handle.unmount().await` on the same handle. Cancelling a pending
  `unmount()` future does not abandon or duplicate an OS unmount attempt that
  has already started. Calling `unmount()` again joins a pending attempt,
  returns the recorded result if the mount has detached, or starts a new
  attempt if the OS refused the last one. Cleanup checks mount ownership
  before detaching to protect a replacement mount at the same path. On Linux,
  this protection has limits (see
  [Linux `/proc` and seccomp](#linux-proc-and-seccomp)). `unmount()`,
  `unmount_lazy()` and `stop()` can return a session error even when the mount
  was detached.
- **Awaiting the handle**: On normal completion, `handle.await` resolves after
  the session stops, `destroy` runs (if `init` succeeded), and automatic OS
  cleanup finishes. If the session owner is abandoned (for example because the
  mounting runtime shuts down while the handle is still held), `handle.await`
  can wake with an error before `destroy` or fallback OS cleanup finishes.
- **Explicit unmount before executor shutdown**: Dropping `MountHandle` only
  signals the session owner to stop dispatch and attempt a non-lazy best-effort
  unmount without blocking the dropping thread, and requires the owning
  executor to stay alive to finish cleanly. Call `handle.unmount().await`
  before shutting down the runtime when you need confirmed detach or error
  reporting.
- **Persistent `EBUSY` on Linux**: Before starting a new unmount attempt on
  drop, the owner stops dispatch, calls `destroy` once if `init` succeeded,
  and releases the filesystem. The filesystem can drop before OS cleanup
  finishes. If a descriptor in another process or mount namespace keeps the
  mount busy, the owner logs a warning and leaves it attached. Once the last
  `/dev/fuse` descriptor closes, accesses fail with `ENOTCONN`. The mount
  needs external cleanup. `Drop` never falls back to `MNT_DETACH` or
  `fusermount3 -z`. After a session error, the processes that waited for a
  reply can keep the mount busy for a moment. So the first normal unmount after
  the error, usually the automatic one, tries again for about 250 ms and
  verifies the ownership before each attempt.
- **Lazy unmount on Linux**: To avoid such a dead mount, call
  `handle.unmount_lazy().await` when `unmount()` keeps failing with `EBUSY`.
  It verifies the ownership like `unmount()`, then detaches the mount while
  files are still open, and ends the session. New requests on those files
  fail, and data that the kernel has not written back yet is lost. It fails
  with `EBUSY` if another mount is below this one, because a lazy detach would
  take it along. If the session has already failed, it needs unique mount IDs
  (see [Linux `/proc` and seccomp](#linux-proc-and-seccomp)).
- **`handle.stop().await`** consumes the handle and stops the session even if
  the OS refuses to unmount. It waits for the same cleanup that dropping the
  handle starts, including `destroy` if `init` succeeded. Try `unmount()` first
  if you want to keep serving on failure. If the runtime shuts down first,
  `stop()` returns an error and `destroy` may not have finished.
- **Dropping during an unmount**: If a cancelled `unmount()` already started
  an OS attempt, the owner waits up to two seconds after observing the drop
  before requesting dispatch shutdown. The OS attempt can still be running.
  The owner waits for its result before deciding whether to retry.
- **Callback grace period and `destroy`**: During committed shutdown, new
  submissions from retained `Notify` clones are rejected with `ENODEV`.
  In-flight request handlers are given `MountOptions::callback_grace` (10
  seconds by default; `Duration::ZERO` cancels immediately) while accepted
  notifications keep making progress. Remaining handlers are then cancelled,
  joined, and answered with `EINTR` (for requests that expect a reply) so
  kernel locks release. Any still-running notifications are waited on with a
  bounded drain (10 seconds) before `destroy` runs. If the kernel sent
  `FUSE_DESTROY`, the session replies after `destroy` completes. If the grace
  timer cannot start, cancellation begins immediately. The grace period does
  not bound total shutdown time.
- **Shutdown during `init` or `ready`**: The callback gets the same grace period
  and is then dropped. `destroy` runs only if `init` succeeded, and `ready` is not
  called after a stop during `init`. On FreeBSD and macOS, `unmount()` can first
  wait in the kernel for a minute or more, or fail. Use `stop()` or drop the
  handle there. On macOS, both can take 5 seconds longer during `init`, and
  `stop()` can return an error although the session has ended.
- **Panic in a request handler**: The request gets `EIO` if it expects a reply.
  By default the session then ends with an error. With
  `MountOptions::keep_serving_on_handler_panic(true)` the session goes on. This
  includes a panic in a `readdir` or `readdirplus` stream. Enable it only if the
  filesystem still works after a panic.
- **Requests during shutdown (Linux)**: Dispatch stops when the session owner
  sees that the handle was dropped, when an unmount succeeds, or when the
  session fails. From then on until the device closes, new requests are
  answered with `ENOTCONN` and do not reach the filesystem. For buffered reads,
  some kernels report `EIO` to the application instead. This also holds when
  the runtime is dropped while a notification or an unmount is already in
  flight. A refused unmount, for example with `EBUSY`, does not stop dispatch.
  After a stop during `init`, new requests wait until `init` ends or is
  dropped, and the kernel then fails them, usually with `ECONNREFUSED`.

## Notifications

`raw::Filesystem::ready` receives a `notify::Notify` after `init` completes
and before normal request dispatch starts. Store the notifier and return
promptly. Dispatch waits for `ready` to return, so do not access the mount (or
await work that accesses it) inside `ready`. Send invalidations outside locks
and handlers that kernel writeback may need. `poll` also receives `&Notify` on
both layers.

`Notify` is cheaply `Clone`. Every method consumes `self` and returns
`std::io::Result<()>`: `wakeup`, `invalid_inode`, `invalid_entry`,
`expire_entry`, `increment_epoch`, `delete`, `store`, and `retrieve`.

Each call waits for its kernel write. Local kernel rejections return an error
without ending the session. Transport failures and incomplete writes return
an error and signal session teardown. Submissions after committed shutdown
starts return `ENODEV`. `expire_entry` and `increment_epoch` return `ENOSYS`
without sending anything if the kernel does not support them. During shutdown,
such a call can return either error. Notification failures never send an
ordinary error reply with request ID zero.

For changed file bytes, prevent reads from caching old bytes across the
transition: either expose the new bytes to reads before awaiting
`notify.clone().invalid_inode(inode, 0, 0)` (and coordinate older in-flight
reads so their replies cannot refill the cache), or block reads across
invalidation and publication. Check the result before reporting publication
complete. A negative offset invalidates attributes only; a zero length
invalidates all cached data from `offset` onward. On Linux, invalidating data
waits for the reads in flight on those pages, and not even `SIGKILL` interrupts
that wait. Stop dispatch before you end the process: unmount successfully, or
drop the handle, keep the runtime running and wait until `invalid_inode`
returns. A refused unmount does not stop dispatch. For `retrieve`, success
means the request was sent; data arrives later through `notify_reply`. A failed
`store` can leave partially stored data.

### Caching names and listings on Linux

The kernel can answer repeat lookups and listings itself. The raw layer has
these parts for it:

- A long `entry_ttl` in `ReplyEntry` and `DirectoryEntryPlus` for names that
  exist. `attr_ttl` is the separate timeout of the attributes.
- `ReplyEntry::negative(ttl)` from `lookup` for names that do not exist. A plain
  `ENOENT` is not cached.
- `FOPEN_CACHE_DIR` together with `FOPEN_KEEP_CACHE`, both from `raw::flags`, in
  the `opendir` reply. The kernel also caches all listings of the mount after
  one `ENOSYS` from `opendir`, which is the default. To prevent that, reply
  without these flags. Cache listings only with long name timeouts. A
  `readdirplus` renews those timeouts, and a cached listing does not send one.
  With short timeouts, a scan then sends one `lookup` for each name.

With long timeouts, a change that you do not report can stay invisible until
they end. First make the change visible to your handlers, with a new `mtime` for
the directory. Then notify, outside handlers that work in that directory:

| Change | Call |
|--------|------|
| A name was added, removed or replaced | `invalid_entry(dir, name)` |
| The same, and the listing of the directory is cached | also `invalid_inode(dir, 0, 0)` |
| A name may have changed, and mounts at or below it should stay if it is still the same inode | `expire_entry(dir, name)`, Linux 6.2 or newer |
| Many names changed | `increment_epoch()`, Linux 6.16 or newer. Before 7.2 also `invalid_inode(dir, 0, 0)` for each cached listing |
| Only the attributes of a file changed | `invalid_inode(inode, -1, 0)`. For changed bytes, see above |

`ENOENT` from these calls means that the kernel did not cache the target.
Continue with the next call. The new `mtime` matters: without it, a cached
listing without any entry, or an old listing reply in flight, can stay visible.
An old `readdirplus` reply in flight can also bring old names back after
`increment_epoch()`. Use `invalid_entry` for a name that must not stay. The
documentation of each method lists its limits.

With `MountOptions::explicit_inval_data`, a new `mtime` and `invalid_inode` do
not always drop a cached listing. If any directory changes, `opendir` must then
never return `ENOSYS`, and must reply without `FOPEN_CACHE_DIR` for that
directory.

## Platforms

| OS | Kernel side | Mount |
|----|-------------|-------|
| Linux | in-tree `fuse` module | `mount` needs root (or `CAP_SYS_ADMIN`). `mount_with_unprivileged` (with `unprivileged` feature) uses `fusermount3` (from the `fuse3` package). |
| macOS | [macFUSE](https://macfuse.github.io/) | Both `mount` and `mount_with_unprivileged` use `mount_macfuse`; root is not needed. |
| FreeBSD | `fusefs` | `nmount`. Works without root outside a jail when `vfs.usermount=1` and you own the mount point. See [FreeBSD releases and jails](#freebsd-releases-and-jails). `mount_with_unprivileged` (with `unprivileged` feature) delegates to `mount`. |

CI builds and tests all three platforms (including mounted integration tests
on Linux and FreeBSD). The mount point must be empty unless you set
`MountOptions::nonempty(true)`.

### Mount options by platform

Prefer the `MountOptions` setters for the options below.

| Option | Platforms and limits |
|--------|----------------------|
| `noatime`, `noexec`, `sync` | Linux and FreeBSD. |
| `nosuid` | Linux and FreeBSD, on by default. Turn it off with `nosuid(false)`. This needs root for `mount_with_unprivileged` on Linux, and for both mount methods on FreeBSD. |
| `nodev` | Linux, on by default. Turn it off with `nodev(false)`. This needs root for `mount_with_unprivileged`. |
| `nodiratime`, `dirsync`, `subtype` | Linux. For `nodiratime`, the helper must be `fusermount3` 3.14.1 or newer. |
| `intr`, `suiddir` | FreeBSD. |
| `max_read` | Linux and FreeBSD. The setter raises a value below 4096 to 4096, so `0` does not mean "no limit". |
| `uid`, `gid`, `rootmode` | Only a direct Linux `mount` uses them. The `rootmode` setter is Linux-only. Write the mode in octal with the file type, for example `0o40755`. |
| `allow_other` | Opens the mount to all users. On Linux, use `default_permissions(true)` for kernel permission checks. Without root, `fusermount3` needs `user_allow_other` in `/etc/fuse.conf`. FreeBSD requires privileges for `allow_other`. |
| `allow_root` | macOS only. On Linux and FreeBSD, enabling it makes both mount methods fail with `InvalidInput`. |
| `fs_name` | On macOS, a comma in the name makes the mount fail with `InvalidInput`. The volume name is a separate option there, `volname=` in `custom_options`. |

With `nosuid`, the kernel ignores setuid and setgid bits when it runs a program.
Linux also ignores file capabilities. With `nodev`, the kernel refuses to open
device nodes. Disable these flags only if you trust everything the filesystem
serves and need that behavior.

If an unprivileged caller tries to disable either flag, `fusermount3` keeps it
and issues a warning. The library reports the warning through `tracing`.
FreeBSD keeps `nosuid` for unprivileged callers without a warning. For root,
the library enables `nosuid` by default even though `mount_fusefs` leaves it off.

`custom_options` takes a raw, comma-separated list. Omit spaces after commas.

- On Linux, `mount` rejects `noatime`, `nodiratime`, `noexec`, `nosuid` and
  `nodev` in the list. Use their setters. `mount_with_unprivileged` rejects
  `auto_unmount` with `InvalidInput`. It puts the list after the setters, so
  root can override `nosuid` or `nodev` with `suid` or `dev` in the list.
- On macOS, an option in the list wins over its setter. For example, `rw` undoes
  `read_only(true)`.
- On FreeBSD, a `max_read` value that starts with `0` makes the mount fail with
  `InvalidInput`. `suid` in the list does not turn off `nosuid`. Use
  `nosuid(false)`.

### Linux `/proc` and seccomp

On Linux, the calling thread needs access to its `fd` links and `mountinfo`
under `/proc`. The library reads the original directory's descriptor link
before mounting to get the kernel's spelling on case-insensitive filesystems.
The library checks mount ownership there without opening the new mount point
before `FUSE_INIT`. This avoids a startup deadlock when Linux audit requests
file capabilities. Linux 6.8 and later provide `listmount` and `statmount`
so cleanup can distinguish mounts by their unique IDs.

On **all Linux versions**, configure seccomp to allow both calls or return
`ENOSYS`, `EPERM`, or `EACCES`. A kill action can terminate the daemon
after the mount is attached, even on a kernel that lacks these calls.

If `listmount` is unavailable or denied, or no listed mount can be queried
because `statmount` is unavailable or denied, cleanup requires a live FUSE
connection and matching device and legacy mount IDs. If the connection ends
first, for example through `umount -f` on a busy mount, the library does not
detach the mount. If a mount with the same device and mount ID is still at the
path then, `handle.await` returns an error. Usually this is the dead mount,
which needs external cleanup. But Linux reuses both numbers, so it can also be
another FUSE mount that replaced yours. Check that first: access to a dead
mount fails with `ENOTCONN`. The first normal unmount after a session error
checks the live connection once. It then tries again on `EBUSY` only while the
mount table of its namespace does not change.

Linux can reuse a legacy ID. If you keep a bind mount of the same filesystem,
unmount the original, then bind it back at the same path, the old handle can
detach the replacement if Linux reuses that ID. The automatic cleanup after a
session error can do the same.

If some mounts are readable but the FUSE mount cannot be identified,
the library refuses to detach it. This includes a denial specific to
the FUSE mount. Other identity capture errors also require manual cleanup.

### FreeBSD releases and jails

The library finds its mount by filesystem ID and path. If it cannot identify
the mount of a running session, `MountHandle::unmount` returns an error, and
the session keeps running. If no other mount covers it, you can run `umount`;
the session then ends normally. If you drop the handle, this mount stays
attached.

- FreeBSD 15.0, and 14.3 and older, hide the ID from everyone except root
  outside a jail. Use 14.4, 15.1 or newer.
- A jail needs one of these newer releases too. Set `allow.mount`,
  `allow.mount.fusefs` and `enforce_statfs=1`, make `/dev/fuse` visible, and
  mount as root of the jail. With the default `enforce_statfs=2`, the mount
  fails with `EPERM`. With `0`, the jail sees host paths, which can stop the
  library from identifying the mount. Then run `umount` on the host, with the
  host path of the mount.

## Supported

- Unprivileged mounts through `fusermount3` on Linux, `mount_macfuse` on
  macOS, and `vfs.usermount=1` on FreeBSD.
- `readdirplus` (automatic by default, forced with
  `MountOptions::force_readdir_plus`, or off with
  `MountOptions::disable_readdir_plus`) to cut `lookup` round trips when listing
  directories.
- POSIX file locks (`file-lock` feature).
- Extended attributes (`getxattr`, `setxattr`, `listxattr`, `removexattr`),
  `fallocate`, `lseek`, `rename2`, and `copy_file_range`.
- Async direct IO, kernel writeback caching (`MountOptions::write_back`),
  zero-message opens on Linux after an `ENOSYS` from `open` or `opendir`, and
  background request tuning (`ReplyInit::max_background` /
  `congestion_threshold`).
- `MountHandle::connection_info`: the agreed protocol version, the flags and
  limits sent in the `FUSE_INIT` reply, and on Linux the connection id for
  `/sys/fs/fuse/connections/<id>` and `/sys/class/bdi/0:<id>`. The id is `None`
  if the library could not identify its mount.
- Opt-in kernel capabilities: atomic `O_TRUNC`, export support (raw layer),
  POSIX ACLs, symlink caching, `dont_mask`, `handle_killpriv`, the
  `no_open_support` and `no_open_dir_support` reply flags, explicit page-cache
  invalidation (on Linux), and case-insensitive names (on macOS).
- Kernel notifications through `notify::Notify`: invalidate inode or entry,
  expire entry, increment epoch, delete, store, retrieve, and poll wakeup.
- Cached "not found" replies for `lookup` (`ReplyEntry::negative`, raw layer).
- Ownership-verified unmount cleanup and retryable `MountHandle::unmount`.

## Not supported

- `ioctl`.
- `fuseblk` (block-device-backed) mounts (`bmap` is present on the traits,
  but `fuseblk` itself is not supported).
- BSD `flock` locks (`FUSE_FLOCK_LOCKS`).
- DAX mappings (`setupmapping` / `removemapping`) and CUSE.

`poll` and `notify_reply` work, but their API may still change.

## Known limits of the path layer

The path layer (`PathFilesystem` on top of the inode bridge) counts kernel
lookups per inode and keeps an inode number until the kernel forgets it.
These limits apply:

- `MountOptions::export_support` is rejected with `InvalidInput` on mount,
  because the inode bridge cannot resolve inodes it did not hand out.
- `PathFilesystem` has no `ready` callback; only `raw::Filesystem::ready`
  provides a `Notify` at startup (the path layer only receives `&Notify` in
  `poll`, and `Notify` cache methods take inode numbers).
- `link` gives the new name its own inode number instead of the number of the
  linked inode, so the kernel sees two inodes for one file.
- If an open file or directory loses its last name, the bridge passes `/` to
  `statfs` while it still tracks the inode. The filesystem cannot distinguish
  this from a request for the root. Unknown inodes still return `ENOENT`.
- `PathFilesystem::batch_forget` only gets paths, not the `nlookup` of each
  inode, so a path filesystem cannot follow partial forgets.
- If a reply cannot be delivered to the kernel, the lookup counts taken for
  it are not given back, so those inode numbers stay taken until unmount.

## Migration notes

See [`CHANGELOG.md`](CHANGELOG.md) for full release notes.

- **0.15**: Directory offsets are `u64` in both layers: the `offset` argument of
  `readdir`, and the `offset` field of `DirectoryEntry` and
  `DirectoryEntryPlus`. Change your `i64` constants and conversions. If your
  offsets can be negative, set the field with `as u64` and convert the argument
  back with `as i64`, which keeps the bits. The values on the wire do not
  change.
- **0.15**: `ReplyEntry` and `ReplyCreated` (`raw` and `path`) have `entry_ttl`
  for the name and `attr_ttl` for the attributes instead of one `ttl`. Both are
  `#[non_exhaustive]`: use `ReplyEntry::new(entry_ttl, attr_ttl, attr)` and
  `ReplyCreated::new(entry_ttl, attr_ttl, attr, fh, flags)`. Pass the old `ttl`
  for both to keep the old behavior. `generation` is `0` after `new`; a raw
  filesystem that uses generations must set the field.
- **0.15**: All `Reply*` structs are now `#[non_exhaustive]`. Replace struct
  literals with `new(...)`, for example `ReplyAttr::new(ttl, attr)` and
  `ReplyOpen::new(fh, flags)`. `ReplyStatFs::new()` takes no arguments. It
  starts with `bsize` and `frsize` 512, `namelen` 255 and `0` for the rest: set
  every field that differs. `blocks`, `bfree` and `bavail` count in units of
  `frsize`. Add `..` when you match on a reply struct.
- **0.15**: `PathFilesystem::releasedir` and `fsyncdir` take
  `path: Option<&OsStr>`, like `release` and `fsync`. `None` means that the path
  is not known any more, for example because the directory was removed while it
  was open. Before, the filesystem did not get the call in that case. For `None`,
  use `fh`, or, if you keep no state per `fh`, return `Ok(())` from `releasedir`
  and `ENOENT` from `fsyncdir`.
- **0.15**: `mknod` and `create` in both layers have a new last argument,
  `umask: u32`. Add `_umask: u32` if you do not use `MountOptions::dont_mask`.
  If you do, and `FUSE_DONT_MASK` is negotiated, apply the argument yourself,
  normally with `mode & !umask`. The `dont_mask` docs have the details.
- **0.15**: The default `raw::Filesystem::batch_forget` calls `forget` for each
  item of the batch, with the same `Request`. Before, it did nothing, so a
  filesystem with only `forget` lost these lookup counts. Counts can now reach
  zero where they did not before: make sure that you count every lookup that the
  kernel takes, also for entries from `create`, `mkdir` and `readdirplus` (its
  documentation says which entries count). Generic code that calls
  `batch_forget` on an `F: Filesystem` now needs `F: Sync`. Your own
  `batch_forget` does not have to repeat that bound.
- **0.15**: On FreeBSD, `MountOptions::allow_root(true)` makes the mount fail
  with `InvalidInput`. Before, it had no effect. Remove it, or use
  `allow_other(true)`, which gives access to every user and needs privileges.
  Lists and `key=value` options in `custom_options`, such as
  `max_read=65536,intr`, now take effect. Before, only a single option without a
  value did. `max_read=0` is rejected.
- **0.15**: `getxattr` in both layers has a new last argument, `position: u32`,
  like `setxattr`. It is always 0 on Linux and FreeBSD. On macOS it can be
  non-zero only for `com.apple.ResourceFork`, which macOS reads and writes in
  parts. If you never store that attribute on macOS, add `_position: u32`. If
  you do, for example because you store attributes of any name, use `position`
  in both methods. In `getxattr` with a non-zero `size`, return the bytes of
  this attribute from `position` on, as many as fit, and empty
  `ReplyXAttr::Data` at or past the end. With `size` 0, still return the length
  of the whole attribute. In `setxattr`, write `value` at `position`. For all
  other attributes, and on other systems, a value that does not fit in a
  non-zero `size` is still `ERANGE`. Before, `getxattr` did not get the
  position, and `setxattr` always got 0.
- **0.14**: With `tokio-runtime`, direct Linux `raw::Session::mount` and
  `path::Session::mount` now require Tokio's I/O driver (`enable_io()` or
  `enable_all()`), matching `mount_with_unprivileged` and FreeBSD `mount`.
  Setup panics before creating a mount if it is disabled.
- **0.13**: `MountHandle` is `#[must_use]`, `MountHandle::unmount(&mut self)`
  borrows instead of consuming, and awaiting `MountHandle` resolves after
  automatic OS cleanup. `ReplyInit::max_background` and
  `ReplyInit::congestion_threshold` changed from `Option<u16>` to
  `Option<NonZeroU16>` (and unspecified `congestion_threshold` now defaults to
  75% of effective `max_background`, minimum `1`).
- **0.12**: `atomic_o_trunc`, `export_support`, `posix_acl`, `cache_symlinks`,
  and `case_insensitive` (macOS) became opt-in on `MountOptions` (default off),
  and `default_permissions(true)` no longer enables `FUSE_POSIX_ACL`.
- **0.11**: Every `Notify` method returns `std::io::Result<()>`, and the
  temporary `try_invalid_inode` method was replaced by `invalid_inode`.

## Minimum Rust version

This crate requires Rust 1.100 and uses edition 2024. To have Cargo prefer
dependencies compatible with Rust 1.100, set `rust-version = "1.100"` in your
package and use [resolver 3](https://doc.rust-lang.org/edition-guide/rust-2024/cargo-resolver.html)
at the workspace root (the default for edition 2024 packages). If your
lockfile already selects a dependency that requires a newer compiler,
update that dependency to a compatible version.

## License

MIT. See [LICENSE](LICENSE). Original work by Sherlock Holo in
[`fuse3`](https://github.com/Sherlock-Holo/fuse3).
