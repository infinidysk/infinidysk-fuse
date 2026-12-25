# Changelog

## [0.14.1](https://github.com/infinidysk/infinidysk-fuse/compare/v0.14.0...v0.14.1) (2026-12-25)


### Bug Fixes

* **deps:** bump the cargo-minor-patch group with 4 updates ([#100](https://github.com/infinidysk/infinidysk-fuse/issues/100)) ([@dependabot](https://github.com/dependabot)[bot]) ([f7c413a](https://github.com/infinidysk/infinidysk-fuse/commit/f7c413ab3bae25f99b360b42c4c7d833c8cbc0f6))
* **mount:** a comma or backslash in fs_name works with mount_with_unprivileged ([#150](https://github.com/infinidysk/infinidysk-fuse/issues/150)) ([@hoivikaj](https://github.com/hoivikaj)) ([8d22f46](https://github.com/infinidysk/infinidysk-fuse/commit/8d22f469ad41700cee8c2d8dc5c6d29e1827faff))
* **mount:** a failed session no longer leaves a dead mount behind before Linux 6.8 or with Docker's default seccomp profile ([#154](https://github.com/infinidysk/infinidysk-fuse/issues/154)) ([@hoivikaj](https://github.com/hoivikaj)) ([224eb52](https://github.com/infinidysk/infinidysk-fuse/commit/224eb520eea588c99ddd26cded38e61dd57508f6))
* **mount:** keep a new Linux mount unmountable while other mounts come and go ([#152](https://github.com/infinidysk/infinidysk-fuse/issues/152)) ([@hoivikaj](https://github.com/hoivikaj)) ([4d17092](https://github.com/infinidysk/infinidysk-fuse/commit/4d1709214cde990453913fd7dbc1c9e8ea169d5b))
* **mount:** recognize musl's busy text from fusermount3 ([#147](https://github.com/infinidysk/infinidysk-fuse/issues/147)) ([@hoivikaj](https://github.com/hoivikaj)) ([98e37e7](https://github.com/infinidysk/infinidysk-fuse/commit/98e37e7052a812badebaefbe3de6ac7c86abacf9))
* **mount:** say why fusermount3 refused a mount ([#148](https://github.com/infinidysk/infinidysk-fuse/issues/148)) ([@hoivikaj](https://github.com/hoivikaj)) ([af24602](https://github.com/infinidysk/infinidysk-fuse/commit/af2460250e9ea6fd316e592f8bc1eaad2fb133b9))
* **notify:** log an ENOENT notification rejection at debug level ([#144](https://github.com/infinidysk/infinidysk-fuse/issues/144)) ([@hoivikaj](https://github.com/hoivikaj)) ([e4954b4](https://github.com/infinidysk/infinidysk-fuse/commit/e4954b4de720715eaba7800b6c72d6c23063e2be))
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
