//! Opt-in Linux checks of the two memory examples on a real mount.
// nix has `renameat2` only for glibc.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::panic;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::fcntl::{fallocate, renameat2, FallocateFlags, RenameFlags, AT_FDCWD};
use nix::unistd::{lseek, Whence};
use tempfile::TempDir;

#[path = "../../tests/common/mod.rs"]
mod common;

const WAIT: Duration = Duration::from_secs(30);

/// A running example and its mount point.
struct Example {
    process: Child,
    directory: TempDir,
}

impl Example {
    fn start(binary: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().canonicalize().unwrap();
        // The examples log every request. A pipe that nobody reads would block them.
        let process = Command::new(binary)
            .arg(&path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut example = Self { process, directory };

        let start = Instant::now();
        while !common::is_mounted(&path) {
            let exit = example.process.try_wait().unwrap();
            assert!(exit.is_none(), "{binary} ended without a mount: {exit:?}");
            assert!(start.elapsed() < WAIT, "{binary} did not mount");
            thread::sleep(Duration::from_millis(10));
        }
        example
    }
}

impl Drop for Example {
    fn drop(&mut self) {
        // The end of the process also ends file calls that still wait for it.
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = Command::new("fusermount3")
            .args(["-u", "-z"])
            .arg(self.directory.path())
            .status();
    }
}

/// Runs the checks on their own thread, so that an example that does not answer fails the test.
fn check(binary: &str) {
    let example = Example::start(binary);
    let root = example.directory.path().to_owned();
    let (done, wait) = mpsc::channel();
    let checks = thread::spawn(move || {
        check_files(&root);
        check_unlinked(&root);
        check_rename2(&root);
        check_rename_onto_directory(&root);
        let _ = done.send(());
    });

    // A panic in the checks closes the channel.
    if wait.recv_timeout(WAIT) == Err(RecvTimeoutError::Timeout) {
        panic!("{binary} does not answer");
    }
    if let Err(err) = checks.join() {
        panic::resume_unwind(err);
    }
}

fn check_unlinked(root: &Path) {
    let path = root.join("unlinked");
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    let first = options.clone().create_new(true).open(&path).unwrap();
    // `try_clone` would share the handle of the example.
    let second = options.open(&path).unwrap();

    assert_eq!(first.write_at(b"hello", 0).unwrap(), 5);
    fs::remove_file(&path).unwrap();
    assert_eq!(first.write_at(b" world", 5).unwrap(), 6);
    assert!(!path.try_exists().unwrap());

    // another file with the same name
    fs::write(&path, b"new").unwrap();
    assert_eq!(first.write_at(b"!", 11).unwrap(), 1);
    assert_eq!(fs::read(&path).unwrap(), b"new");

    // The only read of the old file. The kernel could answer a second one from its cache.
    drop(first);
    let mut content = [0; 16];
    let size = second.read_at(&mut content, 0).unwrap();
    assert_eq!(&content[..size], b"hello world!");
}

fn check_files(root: &Path) {
    let path = root.join("file");
    let file_with = |content: &[u8]| -> File {
        fs::write(&path, content).unwrap();
        let mut options = OpenOptions::new();
        options.read(true).write(true).open(&path).unwrap()
    };
    // Opens the file again, so that the content comes from the example.
    let content = || fs::read(&path).unwrap();

    // inside the file, then across its end
    let file = file_with(b"12345678");
    assert_eq!(file.write_at(b"ab", 2).unwrap(), 2);
    assert_eq!(file.write_at(b"XYZ", 6).unwrap(), 3);
    assert_eq!(content(), b"12ab56XYZ");

    let file = file_with(b"12");
    file.set_len(5).unwrap();
    assert_eq!(content(), b"12\0\0\0");
    file.set_len(1).unwrap();
    assert_eq!(content(), b"1");

    let file = file_with(b"12345678");
    let keep_size = FallocateFlags::FALLOC_FL_KEEP_SIZE;
    let punch_hole = FallocateFlags::FALLOC_FL_PUNCH_HOLE | keep_size;
    fallocate(&file, FallocateFlags::empty(), 0, 4).unwrap();
    fallocate(&file, keep_size, 0, 100).unwrap();
    assert_eq!(fallocate(&file, punch_hole, 0, 4), Err(Errno::EOPNOTSUPP));
    assert_eq!(content(), b"12345678");
    fallocate(&file, FallocateFlags::empty(), 0, 10).unwrap();
    assert_eq!(content(), b"12345678\0\0");

    let file = file_with(b"12345678");
    assert_eq!(lseek(&file, 3, Whence::SeekData), Ok(3));
    assert_eq!(lseek(&file, 3, Whence::SeekHole), Ok(8));
    assert_eq!(lseek(&file, 8, Whence::SeekData), Err(Errno::ENXIO));
    assert_eq!(lseek(&file, 8, Whence::SeekHole), Err(Errno::ENXIO));

    // As mkstemp does. Since Linux 6.9 this fails if the reply has the flags of the request.
    let path = root.join("new");
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    let file = options.open(&path).unwrap();
    // Before the write, because that makes the kernel drop the attributes of the CREATE reply.
    assert_eq!(file.metadata().unwrap().nlink(), 1);
    file.write_all_at(b"new", 0).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new");
}

fn names(directory: &Path) -> Vec<OsString> {
    let entries = fs::read_dir(directory).unwrap();
    let mut names: Vec<OsString> = entries.map(|entry| entry.unwrap().file_name()).collect();
    names.sort();
    names
}

fn check_rename2(root: &Path) {
    let rename = |from: &Path, to: &Path, flags| {
        renameat2(AT_FDCWD, from, AT_FDCWD, to, flags).unwrap();
    };

    let root = root.join("rename");
    let directory = root.join("directory");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&directory).unwrap();
    let [first, a, b] = ["first", "a", "b"].map(|name| root.join(name));
    let c = directory.join("c");
    fs::write(&first, b"one").unwrap();
    fs::write(&b, b"two").unwrap();
    fs::write(&c, b"three").unwrap();

    rename(&first, &a, RenameFlags::RENAME_NOREPLACE);
    rename(&a, &b, RenameFlags::RENAME_EXCHANGE);
    rename(&a, &c, RenameFlags::RENAME_EXCHANGE);

    // List before reading: the kernel has swapped the names that it caches, so the files look
    // right even if the example lost one. A listing replaces them with the names of the example.
    assert_eq!(names(&root), ["a", "b", "directory"]);
    assert_eq!(names(&directory), ["c"]);
    assert_eq!(fs::read(&a).unwrap(), b"three");
    assert_eq!(fs::read(&b).unwrap(), b"one");
    assert_eq!(fs::read(&c).unwrap(), b"two");
}

/// A plain rename replaces an empty directory, but not one with children.
fn check_rename_onto_directory(root: &Path) {
    // in the same parent, then across parents
    for [parent, new_parent] in [["same", "same"], ["from", "to"]] {
        let [parent, new_parent] = [parent, new_parent].map(|name| root.join(name));
        let [source, target] = [parent.join("source"), new_parent.join("target")];
        let child = target.join("child");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(source.join("own"), b"own").unwrap();
        fs::write(&child, b"child").unwrap();

        let err = fs::rename(&source, &target).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOTEMPTY));

        // List before reading, and not before the rename: the kernel caches names and listings, and
        // keeps both after this error.
        assert!(names(&parent).contains(&"source".into()));
        assert!(names(&new_parent).contains(&"target".into()));
        assert_eq!(names(&source), ["own"]);
        assert_eq!(names(&target), ["child"]);
        assert_eq!(fs::read(source.join("own")).unwrap(), b"own");
        assert_eq!(fs::read(&child).unwrap(), b"child");

        fs::remove_file(&child).unwrap();
        fs::rename(&source, &target).unwrap();
        assert!(!names(&parent).contains(&"source".into()));
        assert!(names(&new_parent).contains(&"target".into()));
        assert_eq!(fs::read(target.join("own")).unwrap(), b"own");
    }
}

#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn memfs() {
    check(env!("CARGO_BIN_EXE_memfs"));
}

#[test]
#[ignore = "requires Linux /dev/fuse and fusermount3; run explicitly with --ignored"]
fn path_memfs() {
    check(env!("CARGO_BIN_EXE_path_memfs"));
}
