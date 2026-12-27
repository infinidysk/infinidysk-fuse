//! The socket a mount helper (`fusermount3`, `mount_macfuse`) uses to hand back the FUSE
//! device descriptor.
//!
//! Every descriptor here is close-on-exec in this process. Only the helper's child process
//! clears the flag on its socket end, so no other child inherits the socket or the device.
//!
//! On Linux the flag is set atomically, when the socket is created and when the descriptor is
//! received. macOS has no atomic form, so the flag is set right after each call; a child that
//! another thread forks in that short window can still inherit the descriptor.

#[cfg(target_os = "linux")]
use std::ffi::{CStr, CString, OsStr};
#[cfg(target_os = "linux")]
use std::fs::File;
use std::io::{self, IoSliceMut, Read};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(target_os = "macos")]
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
#[cfg(target_os = "linux")]
use std::process::{Child, Stdio};
use std::process::{Command, ExitStatus};

use nix::sys::socket::{self, AddressFamily, ControlMessageOwned, MsgFlags, SockFlag, SockType};

/// The environment variable that tells the helper which descriptor is its socket end.
const COMM_FD_ENV: &str = "_FUSE_COMMFD";

/// A connected socket pair: `(helper end, our end)`, both close-on-exec.
pub(super) fn comm_pair(ty: SockType) -> io::Result<(OwnedFd, OwnedFd)> {
    #[cfg(target_os = "linux")]
    let pair = socket::socketpair(AddressFamily::Unix, ty, None, SockFlag::SOCK_CLOEXEC)?;

    // ponytail: macOS has no SOCK_CLOEXEC, so another thread's fork+exec between these calls
    // can inherit the pair. Closing that window needs a process-wide fork lock.
    #[cfg(not(target_os = "linux"))]
    let pair = {
        let pair = socket::socketpair(AddressFamily::Unix, ty, None, SockFlag::empty())?;
        set_cloexec(&pair.0)?;
        set_cloexec(&pair.1)?;
        pair
    };

    Ok(pair)
}

/// Spawns `command` with `spawn` so that the child inherits `helper_end` and learns its number
/// from `_FUSE_COMMFD`. `helper_end` is closed in this process once `spawn` returns.
pub(super) fn spawn_helper<T>(
    mut command: Command,
    helper_end: OwnedFd,
    spawn: impl FnOnce(Command) -> io::Result<T>,
) -> io::Result<T> {
    let fd = helper_end.as_raw_fd();
    command.env(COMM_FD_ENV, fd.to_string());

    // SAFETY: the closure runs in the forked child before exec and only calls `fcntl` and
    // `signal`, which are async-signal-safe. `fd` refers to `helper_end`, which this function owns
    // until `spawn` returns, so the number cannot be reused for another descriptor meanwhile.
    unsafe {
        command.pre_exec(move || {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags == -1 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1 {
                return Err(io::Error::last_os_error());
            }
            // When this process is gone, `fusermount3` cannot send the device. Since libfuse 3.15
            // it then reports that on stderr and unmounts. The closed stderr pipe must not kill it
            // before the unmount. The standard library has just set SIGPIPE to its default.
            #[cfg(target_os = "linux")]
            if libc::signal(libc::SIGPIPE, libc::SIG_IGN) == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(target_os = "linux")]
    close_devices_before_exec(&mut command);

    let spawned = spawn(command);
    drop(helper_end);
    spawned
}

/// Makes the child of `command` close its copies of the FUSE devices before `exec`.
///
/// `exec` closes the close-on-exec files. For a file on a FUSE mount, the kernel then sends
/// FUSE_FLUSH and waits for the answer, and no signal ends that wait. When nobody serves the mount
/// any more, the wait ends when the last copy of its device closes. The child must not hold that
/// copy, because it would wait for itself.
#[cfg(target_os = "linux")]
fn close_devices_before_exec(command: &mut Command) {
    // ponytail: two cases remain. The child keeps a device that another thread opens while or
    // after this list is read. A file that the new stdin, stdout or stderr replaces is flushed
    // before the closure runs. To cover both, start the helpers from a process without copies,
    // for example one that starts before the first mount.
    let Ok(entries) = std::fs::read_dir("/proc/thread-self/fd") else {
        return;
    };
    let devices = entries
        .filter_map(|entry| {
            let number = entry.ok()?.file_name();
            let fd: RawFd = number.to_str()?.parse().ok()?;
            let link = CString::new(format!("/proc/thread-self/fd/{fd}")).ok()?;
            is_fuse_device(&link).then_some((fd, link))
        })
        .collect::<Vec<_>>();
    if devices.is_empty() {
        return;
    }

    // SAFETY: the closure runs in the forked child before exec. It allocates nothing, and only
    // calls `readlink` and `close`, which are async-signal-safe. The child has its own descriptor
    // table, so it closes nothing in this process.
    unsafe {
        command.pre_exec(move || {
            for (fd, link) in &devices {
                // The number can have a new use since the list was read.
                if is_fuse_device(link) {
                    libc::close(*fd);
                }
            }
            Ok(())
        });
    }
}

/// Whether `link`, an entry of a descriptor directory in procfs, names the FUSE device. Unlike
/// `fstat`, this sends no request to the filesystem of an open file. Async-signal-safe.
#[cfg(target_os = "linux")]
fn is_fuse_device(link: &CStr) -> bool {
    const DEVICE: &[u8] = b"/dev/fuse";

    // One byte more, so that a longer target does not match.
    let mut target = [0_u8; DEVICE.len() + 1];
    // SAFETY: `link` ends with NUL, and `readlink` writes at most `target.len()` bytes to `target`.
    let len = unsafe { libc::readlink(link.as_ptr(), target.as_mut_ptr().cast(), target.len()) };
    usize::try_from(len).is_ok_and(|len| target.get(..len) == Some(DEVICE))
}

/// Spawns an unmount helper whose child closes the FUSE devices before `exec`.
///
/// Such a child needs a `fork`, which can fail with strict overcommit accounting, and two free
/// descriptors for its error pipe. Without them, the helper starts in the normal way: an unmount
/// that fails is worse than the rare hang.
#[cfg(target_os = "linux")]
pub(crate) fn spawn_without_devices(build: impl Fn() -> Command) -> io::Result<Child> {
    let mut command = build();
    close_devices_before_exec(&mut command);
    match command.spawn() {
        Err(err)
            if matches!(
                err.raw_os_error(),
                Some(libc::ENOMEM | libc::EMFILE | libc::ENFILE)
            ) =>
        {
            build().spawn()
        }
        spawned => spawned,
    }
}

/// Mounts `mount_path` with `fusermount3` and returns the device. Blocks until the helper exits.
#[cfg(target_os = "linux")]
pub(crate) fn mount_with_helper(
    helper: &std::path::Path,
    options: &OsStr,
    mount_path: &std::path::Path,
) -> io::Result<OwnedFd> {
    let (helper_end, our_end) = comm_pair(SockType::SeqPacket)?;
    let (helper_stderr, stderr) = stderr_pipe()?;

    let mut command = Command::new(helper);
    command
        .env("LC_ALL", "C")
        .args([OsStr::new("-o"), options, mount_path.as_os_str()])
        .stderr(helper_stderr)
        // Ctrl-C in a terminal signals the whole process group. It must not stop the helper
        // between the mount and the send, because then nobody unmounts.
        .process_group(0);
    // Our copy of the helper end closes once spawned, so the receive below ends when the
    // helper exits without sending.
    let mut child = spawn_helper(command, helper_end, |mut command| command.spawn())?;

    check_mount_helper(helper, child.wait()?, stderr)?;

    recv_fd(our_end).inspect_err(|_| unmount_unfinished(helper, mount_path.as_os_str()))
}

/// A pipe for the stderr of `fusermount3`: `(helper end, our end)`.
///
/// Both ends are non-blocking, so nobody waits for the other side. A helper that prints more than
/// the pipe holds loses the rest, and [`check_mount_helper`] does not wait for a child of the
/// helper that keeps the pipe open.
#[cfg(target_os = "linux")]
fn stderr_pipe() -> io::Result<(Stdio, File)> {
    use nix::fcntl::OFlag;

    let (ours, helper_end) = nix::unistd::pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)?;
    Ok((helper_end.into(), ours.into()))
}

/// Returns an error with the helper's own message unless `fusermount3` exited with success. Call
/// it after the helper exited, when all its output is in the pipe.
#[cfg(target_os = "linux")]
fn check_mount_helper(
    helper: &std::path::Path,
    status: ExitStatus,
    stderr: File,
) -> io::Result<()> {
    /// What a pipe holds. A child of the helper could go on writing.
    const LIMIT: u64 = 64 * 1024;

    let mut output = Vec::new();
    // `WouldBlock` means that another process still holds the pipe. `output` keeps what came before.
    let _ = stderr.take(LIMIT).read_to_end(&mut output);
    let message = helper_message(helper, &String::from_utf8_lossy(&output));

    if !status.success() {
        let separator = if message.is_empty() { "" } else { ": " };
        return Err(io::Error::other(format!(
            "fusermount3 failed ({status}){separator}{message}"
        )));
    }
    if !message.is_empty() {
        tracing::warn!(%message, "fusermount3 mounted with a warning");
    }
    Ok(())
}

/// Joins the lines of the helper's stderr into one, without the program name in front of each.
/// Keeps the end of a long text, because the reason for a refusal is the last line.
#[cfg(target_os = "linux")]
fn helper_message(helper: &std::path::Path, stderr: &str) -> String {
    const MAX_CHARS: usize = 4096;

    // libfuse 3.18 util/fusermount.c prints `argv[0]`, which is the path that we started.
    let program = format!("{}: ", helper.display());

    let mut message = stderr
        .lines()
        .map(|line| {
            let line = line.strip_prefix(&program).unwrap_or(line);
            // It also quotes any line of /etc/fuse.conf that it does not know. Drop that quote.
            match line.find("unknown parameter in ") {
                Some(start) if line.contains(" at line ") => {
                    line[start..].split(": ").next().unwrap_or_default()
                }
                _ => line,
            }
            .trim()
        })
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    if let Some((last_cut, _)) = message.char_indices().rev().nth(MAX_CHARS) {
        let kept = message.ceil_char_boundary(last_cut + 1);
        message.replace_range(..kept, "...");
    }
    message
}

/// Unmounts `mount_path` after `fusermount3` mounted it but the mount call did not finish.
/// Without this, closing the device aborts the connection but leaves a dead mount behind.
///
/// Lazy, because a retry can be busy with the path, and nobody tries again after an `EBUSY`. The
/// mount never answered FUSE_INIT, so no other mount can be inside it. The output is not read, so
/// that this also works when descriptors ran out.
#[cfg(target_os = "linux")]
pub(crate) fn unmount_unfinished(fusermount: &std::path::Path, mount_path: &OsStr) {
    let helper = || {
        let mut command = Command::new(fusermount);
        command.args([
            OsStr::new("-u"),
            OsStr::new("-z"),
            OsStr::new("--"),
            mount_path,
        ]);
        command
    };
    let status = spawn_without_devices(helper).and_then(|mut child| child.wait());

    let path = mount_path.display();
    match status {
        Ok(status) if status.success() => {}
        Ok(status) => {
            tracing::warn!(%path, ?status, "unmount after an unfinished mount call failed");
        }
        Err(error) => {
            tracing::warn!(%path, %error, "unmount after an unfinished mount call failed");
        }
    }
}

/// Room for every descriptor one message can carry on Linux (`SCM_MAX_FD`), so the control data
/// is never truncated and a faulty helper's extras are all owned here and closed. When the
/// control data is truncated, Linux installs descriptors that nix does not return.
const MAX_FDS: usize = 253;

/// Blocks until the helper sends exactly one descriptor on `sock`, and returns it close-on-exec.
pub(super) fn recv_fd(sock: impl AsFd) -> io::Result<OwnedFd> {
    // The helper sends one byte with the descriptor. Receiving into a non-empty buffer makes
    // a stream socket (macOS) wait for that byte instead of returning at once; it returns empty
    // when the helper exits without sending.
    let mut buf = [0; 1];
    let mut bufs = [IoSliceMut::new(&mut buf)];
    let mut cmsg_buf = nix::cmsg_space!([RawFd; MAX_FDS]);

    #[cfg(target_os = "linux")]
    let flags = MsgFlags::MSG_CMSG_CLOEXEC;
    // ponytail: macOS has no MSG_CMSG_CLOEXEC; the flag is set right after receipt below.
    #[cfg(not(target_os = "linux"))]
    let flags = MsgFlags::empty();

    let msg = socket::recvmsg::<()>(
        sock.as_fd().as_raw_fd(),
        &mut bufs,
        Some(&mut cmsg_buf),
        flags,
    )?;

    let mut received = Vec::new();
    // `cmsgs` fails when the control data was truncated (`MSG_CTRUNC`).
    for cmsg in msg.cmsgs()? {
        if let ControlMessageOwned::ScmRights(fds) = cmsg {
            // SAFETY: the kernel installed each descriptor of SCM_RIGHTS in this process just
            // now, and nothing else refers to it, so it is owned here exactly once.
            received.extend(
                fds.into_iter()
                    .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }),
            );
        }
    }

    // Any unexpected descriptor closes when `received` drops.
    let fd = match <[OwnedFd; 1]>::try_from(received) {
        Ok([fd]) => fd,
        Err(received) if received.is_empty() => {
            return Err(io::Error::other("mount helper sent no fuse fd"));
        }
        Err(received) => {
            return Err(io::Error::other(format!(
                "mount helper sent {} descriptors, expected one fuse fd",
                received.len()
            )));
        }
    };

    #[cfg(not(target_os = "linux"))]
    set_cloexec(&fd)?;

    Ok(fd)
}

/// The result of `mount_macfuse` once it exited. `sock` is our end, if it received the descriptor.
///
/// With `_FUSE_COMMVERS=2` the helper sends the descriptor, calls `mount(2)`, and then sends 0 or
/// the errno as 4 bytes (macFUSE 5.4.0; `fuse_mount_core_wait` in macfuse/library reads them).
/// Keep our end open until the helper exits: without it, SIGPIPE kills the helper after the mount
/// is attached, and the failed helper makes every unmount fail.
#[cfg(target_os = "macos")]
pub(super) fn helper_outcome(exit: ExitStatus, sock: Option<OwnedFd>) -> io::Result<()> {
    match sock.and_then(mount_status) {
        // No raw errno: `unmount` returns this error, and a raw `EBUSY` there means "try again".
        Some(errno) if errno != 0 => {
            let err = io::Error::from_raw_os_error(errno);
            Err(io::Error::new(
                err.kind(),
                format!("mount_macfuse failed to mount: {err}"),
            ))
        }
        _ if exit.success() => Ok(()),
        _ => Err(io::Error::other(format!(
            "mount_macfuse exited with {exit}"
        ))),
    }
}

/// The mount status that the helper sent before it exited, if any.
#[cfg(target_os = "macos")]
fn mount_status(sock: OwnedFd) -> Option<i32> {
    let mut sock = UnixStream::from(sock);
    let mut status = [0; 4];
    // A child of the helper can still hold the other end, so do not wait for more.
    sock.set_nonblocking(true).ok()?;
    sock.read_exact(&mut status).ok()?;
    Some(i32::from_ne_bytes(status))
}

#[cfg(not(target_os = "linux"))]
fn set_cloexec(fd: &OwnedFd) -> io::Result<()> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};

    let flags = FdFlag::from_bits_retain(fcntl(fd, FcntlArg::F_GETFD)?);
    fcntl(fd, FcntlArg::F_SETFD(flags | FdFlag::FD_CLOEXEC))?;
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use std::io::{ErrorKind, IoSlice, Read};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    use nix::sys::socket::ControlMessage;

    use std::sync::{Mutex, MutexGuard, PoisonError};

    use super::*;

    /// Serializes tests that create descriptors or spawn children. Without atomic
    /// close-on-exec (macOS), a child spawned by one test can inherit another test's descriptor.
    static SPAWN: Mutex<()> = Mutex::new(());

    pub(crate) fn serialize() -> MutexGuard<'static, ()> {
        SPAWN.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The socket type each platform's helper uses.
    #[cfg(target_os = "linux")]
    const TY: SockType = SockType::SeqPacket;
    #[cfg(not(target_os = "linux"))]
    const TY: SockType = SockType::Stream;

    fn is_cloexec(fd: impl AsFd) -> bool {
        let flags = fcntl(fd.as_fd(), FcntlArg::F_GETFD).expect("F_GETFD");
        FdFlag::from_bits_retain(flags).contains(FdFlag::FD_CLOEXEC)
    }

    fn send_fds(sock: &OwnedFd, fds: &[RawFd]) {
        let iov = [IoSlice::new(b"\0")];
        let cmsgs: &[ControlMessage] = if fds.is_empty() {
            &[]
        } else {
            &[ControlMessage::ScmRights(fds)]
        };
        socket::sendmsg::<()>(sock.as_raw_fd(), &iov, cmsgs, MsgFlags::empty(), None)
            .expect("sendmsg");
    }

    /// A pipe whose write end is sent through a helper pair and received back.
    fn received_pipe_writer() -> (UnixStream, OwnedFd) {
        let (reader, writer) = UnixStream::pair().expect("pair");
        let (helper, ours) = comm_pair(TY).expect("comm pair");
        send_fds(&helper, &[writer.as_raw_fd()]);
        drop(writer);
        (reader, recv_fd(ours).expect("receive fd"))
    }

    /// True once every copy of the peer of `reader` is closed. Waits, because a new child still
    /// holds copies for a moment: `spawn` can return before the kernel closes them on exec.
    fn peer_closed(mut reader: &UnixStream) -> bool {
        reader.set_nonblocking(true).expect("nonblocking");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match reader.read(&mut [0; 1]) {
                Ok(0) => return true,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {}
                other => panic!("unexpected read result {other:?}"),
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn comm_pair_is_close_on_exec() {
        let _serial = serialize();
        let (helper, ours) = comm_pair(TY).expect("comm pair");
        assert!(is_cloexec(&helper));
        assert!(is_cloexec(&ours));
    }

    #[test]
    fn received_fd_is_close_on_exec() {
        let _serial = serialize();
        let (_reader, received) = received_pipe_writer();
        assert!(is_cloexec(&received));
    }

    #[test]
    fn unrelated_child_cannot_keep_received_fd() {
        let _serial = serialize();
        let (reader, received) = received_pipe_writer();
        // `cat` waits on stdin, so the child is alive while the check runs.
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawn cat");

        drop(received);
        let closed = peer_closed(&reader);
        drop(child.stdin.take());
        child.wait().expect("wait cat");

        assert!(closed, "the child inherited the received descriptor");
    }

    #[test]
    fn helper_inherits_only_its_end() {
        let _serial = serialize();
        let (helper, ours) = comm_pair(TY).expect("comm pair");
        let script = format!(
            "test -e /dev/fd/${COMM_FD_ENV} && ! test -e /dev/fd/{}",
            ours.as_raw_fd()
        );
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        let mut child =
            spawn_helper(command, helper, |mut command| command.spawn()).expect("run sh");
        assert!(
            child.wait().expect("wait sh").success(),
            "helper saw the wrong descriptors"
        );

        // The helper exited and the parent's copy was closed by spawn_helper.
        let ours = UnixStream::from(ours);
        assert!(peer_closed(&ours), "spawn_helper kept the helper end open");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn helper_message_is_one_line_without_program_names_or_config_contents() {
        let helper = std::path::Path::new("/usr/bin/fusermount3");
        let stderr = "/usr/bin/fusermount3: unknown parameter in /etc/fuse.conf at line 3: 'pw: x'\n\
            \n\
            /usr/bin/fusermount3: mount failed: Operation not permitted\n";
        assert_eq!(
            helper_message(helper, stderr),
            "unknown parameter in /etc/fuse.conf at line 3; mount failed: Operation not permitted"
        );
        assert_eq!(helper_message(helper, "\n"), "");
        let folder = "user has no write access to mountpoint /unknown parameter in x";
        assert_eq!(helper_message(helper, folder), folder);

        // The helper's own path can contain its name.
        let odd = std::path::Path::new("/x/fusermount3: y/fusermount3");
        let refused = "/x/fusermount3: y/fusermount3: mount failed: Operation not permitted\n";
        assert_eq!(
            helper_message(odd, refused),
            "mount failed: Operation not permitted"
        );

        // Many warnings can come first, also from a program with another name.
        let quote = "unknown parameter in /etc/fuse.conf at line 3: 'fusermount3: pw: x'\n";
        let message = helper_message(odd, &(quote.repeat(200) + refused));
        assert!(!message.contains("pw"), "{message}");
        assert!(message.starts_with("..."), "{message}");
        assert!(
            message.ends_with("; mount failed: Operation not permitted"),
            "{message}"
        );
    }

    #[test]
    fn missing_fd_is_an_error() {
        let _serial = serialize();
        let (helper, ours) = comm_pair(TY).expect("comm pair");
        send_fds(&helper, &[]);
        assert!(recv_fd(ours).is_err());
    }

    #[test]
    fn closed_helper_is_an_error() {
        let _serial = serialize();
        let (helper, ours) = comm_pair(TY).expect("comm pair");
        drop(helper);
        assert!(recv_fd(ours).is_err());
    }

    #[test]
    fn receive_waits_for_a_late_send() {
        let _serial = serialize();
        let (reader, writer) = UnixStream::pair().expect("pair");
        let (helper, ours) = comm_pair(TY).expect("comm pair");
        let sender = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            send_fds(&helper, &[writer.as_raw_fd()]);
        });

        let received = recv_fd(ours).expect("receive the late fd");
        sender.join().expect("sender thread");
        drop(received);
        assert!(peer_closed(&reader));
    }

    #[test]
    fn many_extra_fds_are_closed_and_rejected() {
        let _serial = serialize();
        let (reader, writer) = UnixStream::pair().expect("pair");
        let (helper, ours) = comm_pair(TY).expect("comm pair");
        send_fds(&helper, &[writer.as_raw_fd(); 64]);
        drop(writer);

        assert!(recv_fd(ours).is_err());
        assert!(peer_closed(&reader), "rejected descriptors were leaked");
    }

    #[test]
    fn extra_fds_are_closed_and_rejected() {
        let _serial = serialize();
        let (reader, writer) = UnixStream::pair().expect("pair");
        let (helper, ours) = comm_pair(TY).expect("comm pair");
        send_fds(&helper, &[writer.as_raw_fd(), writer.as_raw_fd()]);
        drop(writer);

        assert!(recv_fd(ours).is_err());
        assert!(peer_closed(&reader), "rejected descriptors were leaked");
    }
}
