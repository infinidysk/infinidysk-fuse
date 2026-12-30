# Changelog

## [0.16.0](https://github.com/infinidysk/infinidysk-fuse/compare/v0.15.0...v0.16.0) (2026-12-30)


### ⚠ BREAKING CHANGES

* **deps:** Building infinidysk-fuse now requires Rust 1.100 or newer.

### Bug Fixes

* **deps:** bump the cargo-minor-patch group with 4 updates ([#224](https://github.com/infinidysk/infinidysk-fuse/issues/224)) ([@dependabot](https://github.com/dependabot)[bot]) ([830fdfe](https://github.com/infinidysk/infinidysk-fuse/commit/830fdfe962d19158c77d4e91cd12dd6d6249b74d))


### Build System

* **deps:** require Rust 1.100 and trim async-io dependencies on Linux and FreeBSD ([#222](https://github.com/infinidysk/infinidysk-fuse/issues/222)) ([@hoivikaj](https://github.com/hoivikaj)) ([5c88e02](https://github.com/infinidysk/infinidysk-fuse/commit/5c88e02a253175d5d7d7954e9b749fb4f7300751))

## [0.15.0](https://github.com/infinidysk/infinidysk-fuse/compare/v0.14.0...v0.15.0) (2026-12-28)


### ⚠ BREAKING CHANGES

* `getxattr` in `raw::Filesystem` and `path::PathFilesystem` has a new last argument, `position: u32`. Add `_position: u32` if you never store `com.apple.ResourceFork` on macOS. If you do, also as one of many names, then for this attribute on macOS and a `size` that is not 0, return the bytes from `position` on, as many as fit in `size`, and empty `ReplyXAttr::Data` at or past the end. For all other attributes nothing changes, and the position is always 0 on Linux and FreeBSD. This replaces the refusal of positional reads from #196, which is also new in this version.
* **mount:** on FreeBSD, `MountOptions::allow_root(true)` and `max_read=0` in `custom_options` make the mount fail with `InvalidInput`.
* **raw:** The default `raw::Filesystem::batch_forget` calls `forget` for each item of the batch, with the same `Request`. Before, it did nothing. If you count lookups, make sure that you count every lookup that the kernel takes, also for entries from `create`, `mkdir` and `readdirplus`. Generic code that calls `batch_forget` on an `F: Filesystem` now needs `F: Sync`. Your own `batch_forget` does not have to repeat that bound.
* `mknod` and `create` in `raw::Filesystem` and `path::PathFilesystem` have a new last argument, `umask: u32`. Add `_umask: u32` to your implementations if you do not use `MountOptions::dont_mask`. If you do, and `FUSE_DONT_MASK` is negotiated, apply it yourself, normally with `mode & !umask`.
* **path:** `PathFilesystem::releasedir` and `PathFilesystem::fsyncdir` take `path: Option<&OsStr>`. `None` means that the path is not known any more, for example because the directory was removed while it was open. For `None`, use `fh`, or, if you keep no state per `fh`, return `Ok(())` from `releasedir` and `ENOENT` from `fsyncdir`.
* All `Reply*` structs in `raw::reply` and `path::reply` are now `#[non_exhaustive]`. Replace struct literals with `new(...)`, for example `ReplyAttr::new(ttl, attr)` and `ReplyOpen::new(fh, flags)`. `ReplyStatFs::new()` takes no arguments. It starts with `bsize` and `frsize` 512, `namelen` 255 and `0` for the rest: set every field that differs. `blocks`, `bfree` and `bavail` count in units of `frsize`. Add `..` when you match on a reply struct.
* Directory offsets are `u64` in both layers: the `offset` argument of `readdir`, and the `offset` field of `DirectoryEntry` and `DirectoryEntryPlus`. Change your `i64` constants and conversions. If your offsets can be negative, set the field with `as u64` and convert the argument back with `as i64`, which keeps the bits. The values on the wire do not change.
* `ReplyEntry` and `ReplyCreated` in `raw::reply` and `path::reply` have `entry_ttl` and `attr_ttl` instead of `ttl`, and are `#[non_exhaustive]`. Use `ReplyEntry::new(entry_ttl, attr_ttl, attr)` and `ReplyCreated::new(entry_ttl, attr_ttl, attr, fh, flags)`, and pass the old `ttl` for both to keep the old behavior. `generation` is `0` after `new`; a raw filesystem that uses generations must set the field.

### Features

* add constructors to all reply structs and make them non-exhaustive ([#169](https://github.com/infinidysk/infinidysk-fuse/issues/169)) ([@hoivikaj](https://github.com/hoivikaj)) ([bff2138](https://github.com/infinidysk/infinidysk-fuse/commit/bff2138a92dd0c0b0398a7cfe4379c6dcc90831f))
* make directory offsets unsigned in both layers ([#168](https://github.com/infinidysk/infinidysk-fuse/issues/168)) ([@hoivikaj](https://github.com/hoivikaj)) ([7c0cc9d](https://github.com/infinidysk/infinidysk-fuse/commit/7c0cc9d10fc133a2cd84cc1e6ac5cfbc606f4a37))
* **mount:** add MountHandle::stop to end a busy session and wait for it ([#172](https://github.com/infinidysk/infinidysk-fuse/issues/172)) ([@hoivikaj](https://github.com/hoivikaj)) ([0157757](https://github.com/infinidysk/infinidysk-fuse/commit/0157757d111a23d1c90af5881314eac757a392b2)), refs [#133](https://github.com/infinidysk/infinidysk-fuse/issues/133)
* **mount:** add MountHandle::unmount_lazy for a busy mount on Linux ([#163](https://github.com/infinidysk/infinidysk-fuse/issues/163)) ([@hoivikaj](https://github.com/hoivikaj)) ([2f0c8ce](https://github.com/infinidysk/infinidysk-fuse/commit/2f0c8cecd98813f17d8b94683659e9f7e94a95f7)), refs [#133](https://github.com/infinidysk/infinidysk-fuse/issues/133)
* **mount:** add MountOptions::disable_readdir_plus ([#187](https://github.com/infinidysk/infinidysk-fuse/issues/187)) ([@hoivikaj](https://github.com/hoivikaj)) ([63f878f](https://github.com/infinidysk/infinidysk-fuse/commit/63f878f75c84bac14d8ceea5356c36186c9418ac)), refs [#19](https://github.com/infinidysk/infinidysk-fuse/issues/19)
* **mount:** add MountOptions::posix_locks ([#186](https://github.com/infinidysk/infinidysk-fuse/issues/186)) ([@hoivikaj](https://github.com/hoivikaj)) ([a8ff2b5](https://github.com/infinidysk/infinidysk-fuse/commit/a8ff2b591b8875df407ad5787ad9cfaada1058ee))
* **mount:** add setters for the common mount options ([#167](https://github.com/infinidysk/infinidysk-fuse/issues/167)) ([@hoivikaj](https://github.com/hoivikaj)) ([d1166f8](https://github.com/infinidysk/infinidysk-fuse/commit/d1166f81b311c4dc2a46d6e39493fae7a06948fb))
* **notify:** add expire_entry, increment_epoch and ReplyEntry::negative ([#164](https://github.com/infinidysk/infinidysk-fuse/issues/164)) ([@hoivikaj](https://github.com/hoivikaj)) ([8721c02](https://github.com/infinidysk/infinidysk-fuse/commit/8721c02926a60c0af49b29a8a0999a95f59a940d)), refs [#142](https://github.com/infinidysk/infinidysk-fuse/issues/142)
* **raw:** add ReplyDirectoryPlus::on_unsent ([#175](https://github.com/infinidysk/infinidysk-fuse/issues/175)) ([@hoivikaj](https://github.com/hoivikaj)) ([0d3c84a](https://github.com/infinidysk/infinidysk-fuse/commit/0d3c84a0263d0461f39ccf6f63f702d9abd1fede)), refs [#123](https://github.com/infinidysk/infinidysk-fuse/issues/123)
* **raw:** export the FOPEN_* flags and document the reply flags ([#161](https://github.com/infinidysk/infinidysk-fuse/issues/161)) ([@hoivikaj](https://github.com/hoivikaj)) ([5224fda](https://github.com/infinidysk/infinidysk-fuse/commit/5224fda182bf2ecc70002c7de4b771b9c821faf8))
* **session:** a filesystem can keep serving after a request handler panics ([#160](https://github.com/infinidysk/infinidysk-fuse/issues/160)) ([@hoivikaj](https://github.com/hoivikaj)) ([8bd7ac5](https://github.com/infinidysk/infinidysk-fuse/commit/8bd7ac5b932058b84a6eee585aadbae1b9a343ff))
* **session:** add an option to turn off automatic page-cache checks on Linux ([#165](https://github.com/infinidysk/infinidysk-fuse/issues/165)) ([@hoivikaj](https://github.com/hoivikaj)) ([0bdf80d](https://github.com/infinidysk/infinidysk-fuse/commit/0bdf80d8558a81b224a71bc1efff9c1770ade463))
* **session:** add MountHandle::connection_info ([#166](https://github.com/infinidysk/infinidysk-fuse/issues/166)) ([@hoivikaj](https://github.com/hoivikaj)) ([42fb5cb](https://github.com/infinidysk/infinidysk-fuse/commit/42fb5cb0ea50b450334de3087585d626758ae3a8))
* set separate name and attribute timeouts in lookup and create replies ([#159](https://github.com/infinidysk/infinidysk-fuse/issues/159)) ([@hoivikaj](https://github.com/hoivikaj)) ([e4fd95c](https://github.com/infinidysk/infinidysk-fuse/commit/e4fd95cf4dcde0da7896ef67ef9aa195a8e878aa)), refs [#136](https://github.com/infinidysk/infinidysk-fuse/issues/136)


### Bug Fixes

* **connection:** open /dev/fuse with O_NONBLOCK for async-io on FreeBSD ([#181](https://github.com/infinidysk/infinidysk-fuse/issues/181)) ([@hoivikaj](https://github.com/hoivikaj)) ([8a6ec35](https://github.com/infinidysk/infinidysk-fuse/commit/8a6ec35571907a5fc2c2d76014142ab30d7298b8))
* convert file times before 1970 to negative timestamps ([#182](https://github.com/infinidysk/infinidysk-fuse/issues/182)) ([@hoivikaj](https://github.com/hoivikaj)) ([f0ceca9](https://github.com/infinidysk/infinidysk-fuse/commit/f0ceca94f34a6dca3095051c9cae94ac426e1200))
* decode the macOS SETATTR times into their own fields ([#193](https://github.com/infinidysk/infinidysk-fuse/issues/193)) ([@hoivikaj](https://github.com/hoivikaj)) ([dd16179](https://github.com/infinidysk/infinidysk-fuse/commit/dd161799207a8dd663318e3762ea413e82f61a37)), refs [#16](https://github.com/infinidysk/infinidysk-fuse/issues/16)
* **deps:** bump the cargo-minor-patch group with 4 updates ([#100](https://github.com/infinidysk/infinidysk-fuse/issues/100)) ([@dependabot](https://github.com/dependabot)[bot]) ([f7c413a](https://github.com/infinidysk/infinidysk-fuse/commit/f7c413ab3bae25f99b360b42c4c7d833c8cbc0f6))
* mask the file type out of perm_from_mode_and_kind ([#184](https://github.com/infinidysk/infinidysk-fuse/issues/184)) ([@hoivikaj](https://github.com/hoivikaj)) ([8b9370a](https://github.com/infinidysk/infinidysk-fuse/commit/8b9370aec4c807865d63c7d8e37b1e3229fc564c))
* **mount:** a comma or backslash in fs_name works with mount_with_unprivileged ([#150](https://github.com/infinidysk/infinidysk-fuse/issues/150)) ([@hoivikaj](https://github.com/hoivikaj)) ([8d22f46](https://github.com/infinidysk/infinidysk-fuse/commit/8d22f469ad41700cee8c2d8dc5c6d29e1827faff))
* **mount:** a failed session no longer leaves a dead mount behind before Linux 6.8 or with Docker's default seccomp profile ([#154](https://github.com/infinidysk/infinidysk-fuse/issues/154)) ([@hoivikaj](https://github.com/hoivikaj)) ([224eb52](https://github.com/infinidysk/infinidysk-fuse/commit/224eb520eea588c99ddd26cded38e61dd57508f6))
* **mount:** allow_root(true) on Linux returns a clear error before mounting ([#197](https://github.com/infinidysk/infinidysk-fuse/issues/197)) ([@hoivikaj](https://github.com/hoivikaj)) ([301a91a](https://github.com/infinidysk/infinidysk-fuse/commit/301a91ac3896230c74cf1201a32da492b8146396))
* **mount:** close the FUSE devices in the fusermount3 child before exec ([#200](https://github.com/infinidysk/infinidysk-fuse/issues/200)) ([@hoivikaj](https://github.com/hoivikaj)) ([758c4ae](https://github.com/infinidysk/infinidysk-fuse/commit/758c4ae1dd1d35e737e212c1ee68363395d22057))
* **mount:** default to nosuid on Linux and FreeBSD and nodev on Linux ([#220](https://github.com/infinidysk/infinidysk-fuse/issues/220)) ([@hoivikaj](https://github.com/hoivikaj)) ([b354579](https://github.com/infinidysk/infinidysk-fuse/commit/b354579fbad45c0c5615c6a13c4f9710bf8515ea))
* **mount:** keep a new Linux mount unmountable while other mounts come and go ([#152](https://github.com/infinidysk/infinidysk-fuse/issues/152)) ([@hoivikaj](https://github.com/hoivikaj)) ([4d17092](https://github.com/infinidysk/infinidysk-fuse/commit/4d1709214cde990453913fd7dbc1c9e8ea169d5b))
* **mount:** keep the macOS helper socket open until mount_macfuse exits ([#185](https://github.com/infinidysk/infinidysk-fuse/issues/185)) ([@hoivikaj](https://github.com/hoivikaj)) ([31fd121](https://github.com/infinidysk/infinidysk-fuse/commit/31fd121a75aacdc7abc7490b2b75f1d08799717f))
* **mount:** on FreeBSD, custom_options accepts lists and values, and allow_root is an error ([#195](https://github.com/infinidysk/infinidysk-fuse/issues/195)) ([@hoivikaj](https://github.com/hoivikaj)) ([4ce7315](https://github.com/infinidysk/infinidysk-fuse/commit/4ce7315d56d47fe8ba738cd56fc17f7765d9dbc2))
* **mount:** pass the macOS mount options as one comma-separated list ([#178](https://github.com/infinidysk/infinidysk-fuse/issues/178)) ([@hoivikaj](https://github.com/hoivikaj)) ([44dd336](https://github.com/infinidysk/infinidysk-fuse/commit/44dd336d97d1d83b6966a3b7d6dcfa457c10e3b4))
* **mount:** recognize musl's busy text from fusermount3 ([#147](https://github.com/infinidysk/infinidysk-fuse/issues/147)) ([@hoivikaj](https://github.com/hoivikaj)) ([98e37e7](https://github.com/infinidysk/infinidysk-fuse/commit/98e37e7052a812badebaefbe3de6ac7c86abacf9))
* **mount:** reject auto_unmount in mount_with_unprivileged on Linux ([#173](https://github.com/infinidysk/infinidysk-fuse/issues/173)) ([@hoivikaj](https://github.com/hoivikaj)) ([bbc3668](https://github.com/infinidysk/infinidysk-fuse/commit/bbc3668d7eb50833d0684f4252404c7123a64fd3)), refs [#108](https://github.com/infinidysk/infinidysk-fuse/issues/108)
* **mount:** retry the first busy unmount after a session failure on Linux ([#216](https://github.com/infinidysk/infinidysk-fuse/issues/216)) ([@hoivikaj](https://github.com/hoivikaj)) ([b4e7af3](https://github.com/infinidysk/infinidysk-fuse/commit/b4e7af3049e7ff8149f8187c4a7b21a4aafa9937))
* **mount:** say why fusermount3 refused a mount ([#148](https://github.com/infinidysk/infinidysk-fuse/issues/148)) ([@hoivikaj](https://github.com/hoivikaj)) ([af24602](https://github.com/infinidysk/infinidysk-fuse/commit/af2460250e9ea6fd316e592f8bc1eaad2fb133b9))
* **mount:** undo a helper mount when the mount call is cancelled ([#194](https://github.com/infinidysk/infinidysk-fuse/issues/194)) ([@hoivikaj](https://github.com/hoivikaj)) ([1bea62d](https://github.com/infinidysk/infinidysk-fuse/commit/1bea62d25f15e713ddf296269690620cd04a7e9f))
* **mount:** wait for the connection to end when statmount reports ENOENT ([#209](https://github.com/infinidysk/infinidysk-fuse/issues/209)) ([@hoivikaj](https://github.com/hoivikaj)) ([ddd4a69](https://github.com/infinidysk/infinidysk-fuse/commit/ddd4a69d15079be0e04c5061d0e9c049918ac03c))
* **mount:** write rootmode as octal text on Linux ([#192](https://github.com/infinidysk/infinidysk-fuse/issues/192)) ([@hoivikaj](https://github.com/hoivikaj)) ([6bd4263](https://github.com/infinidysk/infinidysk-fuse/commit/6bd42634752ca6e18581017a4ee27931d7e3f918)), refs [#28](https://github.com/infinidysk/infinidysk-fuse/issues/28)
* **notify:** log an ENOENT notification rejection at debug level ([#144](https://github.com/infinidysk/infinidysk-fuse/issues/144)) ([@hoivikaj](https://github.com/hoivikaj)) ([e4954b4](https://github.com/infinidysk/infinidysk-fuse/commit/e4954b4de720715eaba7800b6c72d6c23063e2be))
* **notify:** log notify_reply errors instead of replying to the kernel ([#170](https://github.com/infinidysk/infinidysk-fuse/issues/170)) ([@hoivikaj](https://github.com/hoivikaj)) ([ca113b5](https://github.com/infinidysk/infinidysk-fuse/commit/ca113b58950bb893c3474c17374b7d26e39de2af))
* pass the caller's umask to mknod and create ([#190](https://github.com/infinidysk/infinidysk-fuse/issues/190)) ([@hoivikaj](https://github.com/hoivikaj)) ([46d197b](https://github.com/infinidysk/infinidysk-fuse/commit/46d197b91569dbcdec71577658d5dd5ec70d0213))
* pass the macOS read position to getxattr ([#211](https://github.com/infinidysk/infinidysk-fuse/issues/211)) ([@hoivikaj](https://github.com/hoivikaj)) ([f1f34d9](https://github.com/infinidysk/infinidysk-fuse/commit/f1f34d9228be0c0fc8784114227734af5ad21c48))
* **path:** ask for the root statistics when a live inode has no path ([#210](https://github.com/infinidysk/infinidysk-fuse/issues/210)) ([@hoivikaj](https://github.com/hoivikaj)) ([54048b6](https://github.com/infinidysk/infinidysk-fuse/commit/54048b60bbc2d6cdb5c5937bb692f9df7504b7bb))
* **path:** call releasedir and fsyncdir for directories removed while open ([#183](https://github.com/infinidysk/infinidysk-fuse/issues/183)) ([@hoivikaj](https://github.com/hoivikaj)) ([e365dab](https://github.com/infinidysk/infinidysk-fuse/commit/e365dab2f50cd5d46034223ab9407555a47175fe))
* **path:** keep the inode mapping when mkdir or mknod fails with EEXIST ([#177](https://github.com/infinidysk/infinidysk-fuse/issues/177)) ([@hoivikaj](https://github.com/hoivikaj)) ([a642d42](https://github.com/infinidysk/infinidysk-fuse/commit/a642d42db4fdfc2b4f148327f4d67c5bddd9b06c))
* **path:** reserve directory entries from the lower size hint ([#171](https://github.com/infinidysk/infinidysk-fuse/issues/171)) ([@hoivikaj](https://github.com/hoivikaj)) ([5edcf2e](https://github.com/infinidysk/infinidysk-fuse/commit/5edcf2ef8f6e77117ad745e96e98b30eef4f56dc))
* **raw:** forward the default batch_forget to forget ([#191](https://github.com/infinidysk/infinidysk-fuse/issues/191)) ([@hoivikaj](https://github.com/hoivikaj)) ([c793f88](https://github.com/infinidysk/infinidysk-fuse/commit/c793f8888f74573ee14223fd49b15895e09c3273))
* return ReplyStatFs::new() from the default statfs ([#176](https://github.com/infinidysk/infinidysk-fuse/issues/176)) ([@hoivikaj](https://github.com/hoivikaj)) ([6cf28fa](https://github.com/infinidysk/infinidysk-fuse/commit/6cf28fa59380f78aa8f6f2bed02c0fafe0eeec76))
* **session:** apply callback_grace to init and ready on shutdown ([#201](https://github.com/infinidysk/infinidysk-fuse/issues/201)) ([@hoivikaj](https://github.com/hoivikaj)) ([021df5d](https://github.com/infinidysk/infinidysk-fuse/commit/021df5d093c07f074a91998c354f8f663666dc26))
* **session:** decline INIT bits 22 to 24 on macOS ([#198](https://github.com/infinidysk/infinidysk-fuse/issues/198)) ([@hoivikaj](https://github.com/hoivikaj)) ([6af39d6](https://github.com/infinidysk/infinidysk-fuse/commit/6af39d6146548ebf3562809ab6d2183e41b0c87f))
* **session:** do not end a FreeBSD session over an interrupt reply ([#174](https://github.com/infinidysk/infinidysk-fuse/issues/174)) ([@hoivikaj](https://github.com/hoivikaj)) ([af3e512](https://github.com/infinidysk/infinidysk-fuse/commit/af3e512f93f2685d3c027ea9bd2fe13fe4f1b78d))
* **session:** forward macOS xattr write positions and refuse positional reads ([#196](https://github.com/infinidysk/infinidysk-fuse/issues/196)) ([@hoivikaj](https://github.com/hoivikaj)) ([1fb0be5](https://github.com/infinidysk/infinidysk-fuse/commit/1fb0be5cf7bceb7f99203861e1c55c8d37631ef1))
* **session:** reply ENOSYS to SETVOLNAME, GETXTIMES and EXCHANGE on macOS ([#188](https://github.com/infinidysk/infinidysk-fuse/issues/188)) ([@hoivikaj](https://github.com/hoivikaj)) ([db91bc1](https://github.com/infinidysk/infinidysk-fuse/commit/db91bc1c410dbca950846e20647fd3d89608dd75))
* **session:** shutdown no longer hangs on Linux while invalid_inode waits for a read ([#153](https://github.com/infinidysk/infinidysk-fuse/issues/153)) ([@hoivikaj](https://github.com/hoivikaj)) ([bff9b3f](https://github.com/infinidysk/infinidysk-fuse/commit/bff9b3ffb1d51f44dff35836c7763bc41ac53520))

## [0.14.0](https://github.com/infinidysk/infinidysk-fuse/compare/v0.13.0...v0.14.0) (2026-12-16)


### ⚠ BREAKING CHANGES

* **session:** With `tokio-runtime`, direct Linux `raw::Session::mount` and `path::Session::mount` now require Tokio's I/O driver (`enable_io` / `enable_all`), matching `mount_with_unprivileged` and FreeBSD `mount`, and panic before creating a mount if it is disabled.

### Bug Fixes

* **deps:** bump the cargo-minor-patch group with 3 updates ([#95](https://github.com/infinidysk/infinidysk-fuse/issues/95)) ([@dependabot](https://github.com/dependabot)[bot]) ([26f6093](https://github.com/infinidysk/infinidysk-fuse/commit/26f60931bdc0519c83930aaa00a803dada28b4f8))
* **mount:** prevent Linux mounts from hanging when audit is enabled ([#96](https://github.com/infinidysk/infinidysk-fuse/issues/96)) ([@hoivikaj](https://github.com/hoivikaj)) ([46bdf8c](https://github.com/infinidysk/infinidysk-fuse/commit/46bdf8cf2e04662c3729b1e645b4da0e84a80da1))
* **mount:** use the kernel path spelling for Linux mount ownership ([#98](https://github.com/infinidysk/infinidysk-fuse/issues/98)) ([@hoivikaj](https://github.com/hoivikaj)) ([37a7b89](https://github.com/infinidysk/infinidysk-fuse/commit/37a7b899b2eb0b5a179b044fefc86311b46020fe))
* **session:** shut down busy Linux mounts without waiting for another read ([#94](https://github.com/infinidysk/infinidysk-fuse/issues/94)) ([@hoivikaj](https://github.com/hoivikaj)) ([fe44971](https://github.com/infinidysk/infinidysk-fuse/commit/fe449715cdcf87af14c0b69de630b0a73cd73120))

## [0.13.0](https://github.com/infinidysk/infinidysk-fuse/compare/v0.12.0...v0.13.0) (2026-12-10)


### ⚠ BREAKING CHANGES

* **session:** MountHandle is now #[must_use], MountHandle::unmount takes &mut self instead of self, and awaiting a MountHandle resolves after committed shutdown including automatic OS cleanup.
* **session:** raw::reply::ReplyInit and path::reply::ReplyInit now use Option<NonZeroU16> instead of Option<u16> for max_background and congestion_threshold.

### Features

* **session:** drain notifications before destroy and configure callback grace ([#85](https://github.com/infinidysk/infinidysk-fuse/issues/85)) ([2bbde0b](https://github.com/infinidysk/infinidysk-fuse/commit/2bbde0bac4a9c3109482afea60dc059d382082b7))
* **session:** make unmount retryable with a mutable handle ([#84](https://github.com/infinidysk/infinidysk-fuse/issues/84)) ([37b818b](https://github.com/infinidysk/infinidysk-fuse/commit/37b818bc63707d1c3003e96a6cfe2862ac9b9385))


### Bug Fixes

* **connection:** keep FreeBSD mounts progressing when a Tokio worker blocks ([#91](https://github.com/infinidysk/infinidysk-fuse/issues/91)) ([bd73dd2](https://github.com/infinidysk/infinidysk-fuse/commit/bd73dd25325384c3ea598c3e9e1a861bc11027d2)), closes [#76](https://github.com/infinidysk/infinidysk-fuse/issues/76)
* **connection:** keep Linux helper mounts progressing when a Tokio worker blocks ([#83](https://github.com/infinidysk/infinidysk-fuse/issues/83)) ([023c2d9](https://github.com/infinidysk/infinidysk-fuse/commit/023c2d9711ddd3c6fe5eb73a996a1b96c6491de4)), closes [#66](https://github.com/infinidysk/infinidysk-fuse/issues/66)
* **connection:** stop using tokio's deprecated AsyncFd::new and skip which off Linux ([#74](https://github.com/infinidysk/infinidysk-fuse/issues/74)) ([d0a6730](https://github.com/infinidysk/infinidysk-fuse/commit/d0a6730b5bd443eca621e3a072499f7910f4bc11))
* **deps:** bump zerocopy ([#88](https://github.com/infinidysk/infinidysk-fuse/issues/88)) ([de19a11](https://github.com/infinidysk/infinidysk-fuse/commit/de19a11b026e3ea750b4d4b315f4feae987f8532))
* **session:** derive default congestion_threshold from max_background ([#79](https://github.com/infinidysk/infinidysk-fuse/issues/79)) ([27afa5e](https://github.com/infinidysk/infinidysk-fuse/commit/27afa5e331c92b7d60e301d0106c51d4a51c636c)), closes [#35](https://github.com/infinidysk/infinidysk-fuse/issues/35)
* **session:** lower interrupted reply ENOENT log to debug ([#90](https://github.com/infinidysk/infinidysk-fuse/issues/90)) ([545bc8a](https://github.com/infinidysk/infinidysk-fuse/commit/545bc8a330d7d31191c35533019365a1c987aed1)), closes [#81](https://github.com/infinidysk/infinidysk-fuse/issues/81)
* **session:** mounting works on Linux kernels older than 3.15 ([#93](https://github.com/infinidysk/infinidysk-fuse/issues/93)) ([63bb95b](https://github.com/infinidysk/infinidysk-fuse/commit/63bb95b26c73e517528a9475cfaa434ac2a7ad89))
* **session:** prevent cleanup from detaching a replacement mount ([#82](https://github.com/infinidysk/infinidysk-fuse/issues/82)) ([fdd3498](https://github.com/infinidysk/infinidysk-fuse/commit/fdd3498c1538a803b17ac047d3445e0996a75099))
* **session:** reply to FUSE_DESTROY after destroy completes ([#89](https://github.com/infinidysk/infinidysk-fuse/issues/89)) ([9399175](https://github.com/infinidysk/infinidysk-fuse/commit/9399175256247d156ca8cc19e5cb2e2496c768ce))
* **session:** stop emitting INFO-level spans for every FUSE request ([#80](https://github.com/infinidysk/infinidysk-fuse/issues/80)) ([52c02e6](https://github.com/infinidysk/infinidysk-fuse/commit/52c02e6b8c7fc84a13f024661e134ecdd4237262))


### Performance Improvements

* **session:** drop unused mkdir reply buffer and preallocate batch_forget tuples ([#78](https://github.com/infinidysk/infinidysk-fuse/issues/78)) ([54b0d3b](https://github.com/infinidysk/infinidysk-fuse/commit/54b0d3b455bd494c8f3452cc41616fb4f003a853)), closes [#36](https://github.com/infinidysk/infinidysk-fuse/issues/36)

## [0.12.0](https://github.com/infinidysk/infinidysk-fuse/compare/v0.11.0...v0.12.0) (2026-12-01)


### ⚠ BREAKING CHANGES

* **session:** atomic O_TRUNC, export support, POSIX ACLs, symlink caching and macOS case-insensitive names are no longer negotiated by default, and default_permissions(true) no longer enables POSIX ACLs. Enable the matching MountOptions setter to keep a capability.

### Features

* **session:** negotiate INIT capabilities only when opted in ([#69](https://github.com/infinidysk/infinidysk-fuse/issues/69)) ([7779c24](https://github.com/infinidysk/infinidysk-fuse/commit/7779c24bca586e26d14991b576f939af47a12314)), closes [#20](https://github.com/infinidysk/infinidysk-fuse/issues/20)


### Bug Fixes

* **connection:** spawned child processes no longer inherit the fuse device ([#68](https://github.com/infinidysk/infinidysk-fuse/issues/68)) ([5426901](https://github.com/infinidysk/infinidysk-fuse/commit/54269017deaddf7ccae9e5ff5b92f89fcd3a7f6d))
* **deps:** bump nix from 0.31.3 to 0.32.0 ([#72](https://github.com/infinidysk/infinidysk-fuse/issues/72)) ([1e79900](https://github.com/infinidysk/infinidysk-fuse/commit/1e799003a615701b3b1783693e4022afd272ef7e))
* **deps:** bump the cargo-minor-patch group with 4 updates ([#71](https://github.com/infinidysk/infinidysk-fuse/issues/71)) ([c13f47b](https://github.com/infinidysk/infinidysk-fuse/commit/c13f47b2ed2d722ab0a6bd43cdc35d9cba4f521d))
* **deps:** raise libc minimum to 0.2.186 for nix 0.32 ([#73](https://github.com/infinidysk/infinidysk-fuse/issues/73)) ([d092e3b](https://github.com/infinidysk/infinidysk-fuse/commit/d092e3bc69a28834e3e64d470c7085e91b2edd79))

## [0.11.0](https://github.com/infinidysk/infinidysk-fuse/compare/v0.10.1...v0.11.0) (2026-11-19)


### ⚠ BREAKING CHANGES

* **notify:** Every Notify method returns std::io::Result<()>. Callers must handle the result and replace try_invalid_inode with invalid_inode.

### Features

* **notify:** report errors from every kernel notification ([#63](https://github.com/infinidysk/infinidysk-fuse/issues/63)) ([f36b22d](https://github.com/infinidysk/infinidysk-fuse/commit/f36b22da8bea392a3b298e63ce0a7a1cd6cb0056))


### Bug Fixes

* **connection:** blocking device reads no longer outlive their descriptor or stall unmount ([#67](https://github.com/infinidysk/infinidysk-fuse/issues/67)) ([a39fad1](https://github.com/infinidysk/infinidysk-fuse/commit/a39fad14447de447d9dcc935ab2a7aef21570b4f))

## [0.10.1](https://github.com/infinidysk/infinidysk-fuse/compare/v0.10.0...v0.10.1) (2026-11-13)


### Bug Fixes

* **deps:** bump mio from 0.8.11 to 1.1.1 ([7527b5a](https://github.com/infinidysk/infinidysk-fuse/commit/7527b5ab47bded552849d6c6cae813d59e0b6c87))
* **deps:** bump the cargo-minor-patch group across 1 directory with 9 updates ([8f33e63](https://github.com/infinidysk/infinidysk-fuse/commit/8f33e63b24819e90a7dac93c91eb2bd4f6d5e893))
* **deps:** bump the cargo-minor-patch group across 1 directory with 9 updates ([20c075a](https://github.com/infinidysk/infinidysk-fuse/commit/20c075a5ca057a3077e79455a2c602004f5d916f))
* **mount:** enable nix socket support on macOS without unprivileged ([2611176](https://github.com/infinidysk/infinidysk-fuse/commit/26111763db47e22e2b2624d33e73da82078b1b38))
* **mount:** macOS builds without the unprivileged feature; CI runs tests ([52bf89b](https://github.com/infinidysk/infinidysk-fuse/commit/52bf89bdcd0fffc7365e0624c68594c5b5175435))
* **raw:** bound COPY_FILE_RANGE length to the 32-bit reply count ([69dbe61](https://github.com/infinidysk/infinidysk-fuse/commit/69dbe619865ce8288477a496772ef1f702249e27)), closes [#25](https://github.com/infinidysk/infinidysk-fuse/issues/25)
* **raw:** CREATE replies keep sub-second cache lifetimes ([40c487d](https://github.com/infinidysk/infinidysk-fuse/commit/40c487d578ccbe9f15a64674eaf236587f061492))
* **raw:** encode CREATE reply TTL fractions in nanoseconds ([418ce7f](https://github.com/infinidysk/infinidysk-fuse/commit/418ce7ffc7c5c0c4c83b26571e6fa98d87465c86)), closes [#27](https://github.com/infinidysk/infinidysk-fuse/issues/27)
* **raw:** keep the session running when the kernel rejects a notification ([ed86ca1](https://github.com/infinidysk/infinidysk-fuse/commit/ed86ca1bcddd34151c1dbc9bf0ed83aea1fd5ec8))
* **raw:** keep the session running when the kernel rejects a notification ([cc71f97](https://github.com/infinidysk/infinidysk-fuse/commit/cc71f9750546ca030dd6085b79dd12919285a36e)), closes [#9](https://github.com/infinidysk/infinidysk-fuse/issues/9)
* **raw:** large copy_file_range results no longer wrap to a wrong count ([89cadf2](https://github.com/infinidysk/infinidysk-fuse/commit/89cadf2c23c13d300139198b15e89c59155e8d97))
* **raw:** reject kernel requests whose length does not match the read ([bf69cf6](https://github.com/infinidysk/infinidysk-fuse/commit/bf69cf617986435ee84d2982636203b36932aebf))
* **raw:** reject request frames whose length disagrees with the read ([5befffd](https://github.com/infinidysk/infinidysk-fuse/commit/5befffde1befd380f5d3277cdffc7c0abdaa8faa)), closes [#31](https://github.com/infinidysk/infinidysk-fuse/issues/31)
* **raw:** reject xattr replies that do not fit the request ([921cf3a](https://github.com/infinidysk/infinidysk-fuse/commit/921cf3a8729acbb02084d52b2f84d004eb7fbdcb)), closes [#9](https://github.com/infinidysk/infinidysk-fuse/issues/9)
* **raw:** reply EIO for errno values above ELAST on FreeBSD ([e32ca70](https://github.com/infinidysk/infinidysk-fuse/commit/e32ca70c3594ca93b3a3696673f978e4d5ac5c27)), closes [#9](https://github.com/infinidysk/infinidysk-fuse/issues/9)
* **raw:** reply EIO for invalid filesystem errno values ([e711bbc](https://github.com/infinidysk/infinidysk-fuse/commit/e711bbc0f1d45b7e40be6118fcea1ee9196180ae)), closes [#9](https://github.com/infinidysk/infinidysk-fuse/issues/9)
* **raw:** send EIO instead of invalid errno or xattr replies ([709e83d](https://github.com/infinidysk/infinidysk-fuse/commit/709e83d12c18246440837cd57c60c46ed3ed54e7))
* send filenames and data in kernel notifications ([35d62e0](https://github.com/infinidysk/infinidysk-fuse/commit/35d62e080f10217b77adb35d4389b09e5b6bf496))
* send filenames and data in kernel notifications ([e69cef9](https://github.com/infinidysk/infinidysk-fuse/commit/e69cef945229af6bd292980c3a3dd1081bf8c9c2))
* **session:** a failed session no longer leaves a dead mount behind ([2e7a41e](https://github.com/infinidysk/infinidysk-fuse/commit/2e7a41eb7127929e65fee8ff2e77986a36b21f58))
* **session:** answer a rejected reply with EIO on Linux ([e74694b](https://github.com/infinidysk/infinidysk-fuse/commit/e74694b7a5a2c3a8a324a71c38d2079623495f0a)), closes [#9](https://github.com/infinidysk/infinidysk-fuse/issues/9)
* **session:** catch a ready panic raised before its future exists ([62860d9](https://github.com/infinidysk/infinidysk-fuse/commit/62860d9bca154b78f3615b3f1c261f7bad58eb37))
* **session:** destroy waits for running request handlers ([3e1e971](https://github.com/infinidysk/infinidysk-fuse/commit/3e1e9714e4cf2000c04f00088a01d0bb73ce4337))
* **session:** end the session on persistent read errors instead of retrying forever ([55088b8](https://github.com/infinidysk/infinidysk-fuse/commit/55088b87ec8d275ab127f6aeb7a0038b42f5a0e7))
* **session:** keep blocked notifications from holding back replies ([34a674b](https://github.com/infinidysk/infinidysk-fuse/commit/34a674b782f5b59080840b45739ba3441cafd7cb)), closes [#8](https://github.com/infinidysk/infinidysk-fuse/issues/8)
* **session:** keep serving on Linux when the kernel rejects one reply ([07682e7](https://github.com/infinidysk/infinidysk-fuse/commit/07682e7c8cb5dfcfa725e2b3d90f1d718e7b5c95))
* **session:** retry only transient read errors ([155a40f](https://github.com/infinidysk/infinidysk-fuse/commit/155a40fb7f865ef6949cdd3b714d9c7efabfa02b)), closes [#31](https://github.com/infinidysk/infinidysk-fuse/issues/31)
* **session:** settle request handlers before destroy ([49ca1d2](https://github.com/infinidysk/infinidysk-fuse/commit/49ca1d20e05f68b1e546a4861a8f55fc3e7abe1a)), closes [#14](https://github.com/infinidysk/infinidysk-fuse/issues/14) [#15](https://github.com/infinidysk/infinidysk-fuse/issues/15)
* **session:** stop notifications from deadlocking replies on Linux ([603bf20](https://github.com/infinidysk/infinidysk-fuse/commit/603bf200a06a85507f1ea687c2b90adc87bacb66))
* **session:** unmount after a session error ([bf5e8f6](https://github.com/infinidysk/infinidysk-fuse/commit/bf5e8f6032a5aa38cf568f04814e110b28808a33)), closes [#15](https://github.com/infinidysk/infinidysk-fuse/issues/15)


### Refactors

* use IoSlice for vectored writes ([3e3d482](https://github.com/infinidysk/infinidysk-fuse/commit/3e3d482865771fe420ad239a2ac38965d42ab363))


### Build System

* name the problem when zero or two runtimes are enabled ([59e223a](https://github.com/infinidysk/infinidysk-fuse/commit/59e223a0c58cb0d19eb292030106e7e04a244f5e))
