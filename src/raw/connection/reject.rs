//! Answers kernel requests after the session stopped serving them (Linux).
//!
//! A notification write can wait in the kernel for a page or directory lock that a request holds
//! until its reply. Nothing interrupts that wait, and the write keeps `/dev/fuse` open, so the
//! kernel does not abort the connection either (Linux v6.12 `fuse_reverse_inval_inode` and
//! `fuse_dev_release`). Until the device closes, every request needs an answer.

use std::io::{IoSlice, IoSliceMut};
use std::os::fd::BorrowedFd;
use std::sync::atomic::{AtomicBool, Ordering};

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::uio;
use tracing::{debug, warn};
use zerocopy::{FromBytes, IntoBytes};

use crate::raw::abi::{
    FUSE_IN_HEADER_SIZE, FUSE_OUT_HEADER_SIZE, FUSE_WRITE_IN_SIZE, fuse_in_header, fuse_opcode,
    fuse_out_header,
};

/// How often the loop checks `done` while no request arrives.
const TICK_MS: u16 = 20;

/// First size of the data buffer. It fits the largest write that Linux sends by default.
const DATA_SIZE: usize = (1 << 20) + FUSE_WRITE_IN_SIZE;

/// Linux transfers at most this much in one call (`MAX_RW_COUNT` with 4 KiB pages), so a larger
/// buffer never helps. Twice this size still fits a 32-bit `usize`.
const MAX_DATA_SIZE: usize = 0x7fff_f000;

/// Runs `work` while another thread rejects requests, so `work` cannot wait for one forever.
pub(crate) fn reject_during<T>(fd: BorrowedFd<'_>, work: impl FnOnce() -> T) -> T {
    /// Also ends the thread when `work` panics, because the scope waits for it.
    struct Finish<'a>(&'a AtomicBool);

    impl Drop for Finish<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let finished = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _finish = Finish(&finished);
        let spawned = std::thread::Builder::new()
            .name("fuse-reject".into())
            .spawn_scoped(scope, || {
                reject_requests(fd, || finished.load(Ordering::SeqCst));
            });
        if let Err(err) = spawned {
            warn!(%err, "no thread to answer fuse requests during the unmount");
        }
        work()
    })
}

/// Answers each request with `ENOTCONN`, like the kernel does once the connection is closed.
/// Returns when `done` returns true or the connection has ended. `fd` must be non-blocking.
pub(crate) fn reject_requests(fd: BorrowedFd<'_>, done: impl Fn() -> bool) {
    let mut header = [0; FUSE_IN_HEADER_SIZE];
    let mut data = vec![0; DATA_SIZE];

    while !done() {
        match poll(&mut [PollFd::new(fd, PollFlags::POLLIN)], TICK_MS) {
            Ok(0) | Err(Errno::EINTR) => continue,
            Ok(_) => {}
            Err(err) => {
                warn!(%err, "cannot wait for late fuse requests");
                return;
            }
        }

        let read = uio::readv(
            fd,
            &mut [IoSliceMut::new(&mut header), IoSliceMut::new(&mut data)],
        );
        match read {
            Ok(FUSE_IN_HEADER_SIZE..) => reject(fd, &header),

            // The same errors that the session retries.
            Err(Errno::EINTR | Errno::EAGAIN | Errno::ENOENT) => {}

            // Since v5.4 Linux refuses a read, before it takes a request, when the buffer is too
            // small for the `max_write` that the filesystem chose.
            Err(Errno::EINVAL) if data.len() < MAX_DATA_SIZE => {
                let size = (data.len() * 2).min(MAX_DATA_SIZE);
                // Free the old buffer before the new one exists.
                drop(std::mem::take(&mut data));
                data = vec![0; size];
            }

            // The kernel already ended every request.
            Err(Errno::ENODEV | Errno::ECONNABORTED) => return,

            unexpected => {
                warn!(?unexpected, "cannot read late fuse requests");
                return;
            }
        }
    }
}

fn reject(fd: BorrowedFd<'_>, header: &[u8; FUSE_IN_HEADER_SIZE]) {
    let Ok(in_header) = fuse_in_header::read_from_bytes(header) else {
        return;
    };
    let fuse_in_header { opcode, unique, .. } = in_header;

    // The kernel expects no reply to the first four. A pending FUSE_DESTROY ends when the device
    // closes, which is after `Filesystem::destroy` returned.
    if matches!(
        fuse_opcode::try_from(opcode),
        Ok(fuse_opcode::FUSE_FORGET
            | fuse_opcode::FUSE_BATCH_FORGET
            | fuse_opcode::FUSE_INTERRUPT
            | fuse_opcode::FUSE_NOTIFY_REPLY
            | fuse_opcode::FUSE_DESTROY)
    ) {
        return;
    }

    let reply = fuse_out_header {
        len: FUSE_OUT_HEADER_SIZE as u32,
        error: -libc::ENOTCONN,
        unique,
    };
    // A failed write means that the request or the connection has already ended.
    let result = uio::writev(fd, &[IoSlice::new(reply.as_bytes())]);
    debug!(opcode, unique, ?result, "rejected a late fuse request");
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::os::fd::{AsFd, OwnedFd};

    use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
    use nix::unistd::{read, write};

    use super::*;

    /// A socket pair that keeps message boundaries, like `/dev/fuse`.
    fn device() -> (OwnedFd, OwnedFd) {
        socketpair(
            AddressFamily::Unix,
            SockType::SeqPacket,
            None,
            SockFlag::SOCK_NONBLOCK,
        )
        .expect("create a socket pair")
    }

    fn send(kernel: &OwnedFd, opcode: u32, unique: u64) {
        let mut frame = vec![0; FUSE_IN_HEADER_SIZE + 16];
        let len = frame.len() as u32;
        frame[0..4].copy_from_slice(&len.to_ne_bytes());
        frame[4..8].copy_from_slice(&opcode.to_ne_bytes());
        frame[8..16].copy_from_slice(&unique.to_ne_bytes());
        write(kernel, &frame).expect("queue a request");
    }

    #[test]
    fn only_requests_that_expect_a_reply_get_one() {
        let (session, kernel) = device();
        let silent = [
            fuse_opcode::FUSE_FORGET,
            fuse_opcode::FUSE_BATCH_FORGET,
            fuse_opcode::FUSE_INTERRUPT,
            fuse_opcode::FUSE_NOTIFY_REPLY,
            fuse_opcode::FUSE_DESTROY,
        ];
        for (opcode, unique) in silent.into_iter().zip(10..) {
            send(&kernel, opcode as u32, unique);
        }
        send(&kernel, fuse_opcode::FUSE_READ as u32, 20);
        // An opcode that the crate does not know still blocks its caller.
        send(&kernel, 9999, 21);

        // Take all seven requests, then stop.
        let checks = Cell::new(0);
        let all_taken = || checks.replace(checks.get() + 1) == 7;
        reject_requests(session.as_fd(), all_taken);

        for unique in [20, 21] {
            let mut reply = [0; FUSE_OUT_HEADER_SIZE + 1];
            let n = read(&kernel, &mut reply).expect("the request gets a reply");
            let expected = fuse_out_header {
                len: FUSE_OUT_HEADER_SIZE as u32,
                error: -libc::ENOTCONN,
                unique,
            };
            assert_eq!(&reply[..n], expected.as_bytes());
        }
        assert_eq!(read(&kernel, &mut [0; 64]), Err(Errno::EAGAIN));
    }

    #[test]
    fn a_closed_device_ends_the_loop() {
        let (session, kernel) = device();
        drop(kernel);
        reject_requests(session.as_fd(), || false);
    }

    #[test]
    fn work_that_waits_for_a_reply_gets_one() {
        let (session, kernel) = device();
        let ready = reject_during(session.as_fd(), || {
            send(&kernel, fuse_opcode::FUSE_FLUSH as u32, 7);
            poll(
                &mut [PollFd::new(kernel.as_fd(), PollFlags::POLLIN)],
                10_000_u16,
            )
        });
        assert_eq!(ready, Ok(1));
    }

    #[test]
    fn a_panic_during_the_work_does_not_hang() {
        let (session, _kernel) = device();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            reject_during(session.as_fd(), || panic!("simulated unmount panic"))
        }))
        .expect_err("the panic reaches the caller");
    }
}
