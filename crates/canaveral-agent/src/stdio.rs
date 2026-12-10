//! Cancellable descriptor I/O for the stdio transport.
//!
//! Tokio's own standard output hands each write to a blocking thread. When
//! the future is dropped that `write(2)` keeps running, so a frame blocked
//! on a full pipe could still complete after the abort-acknowledgement
//! deadline. [`NonBlocking`] instead sets `O_NONBLOCK` and drives the
//! descriptor from the reactor: every `write(2)` either transfers bytes at
//! once or fails with `EAGAIN`, and no system call is left running when the
//! future is dropped. Cancelling at the deadline therefore really stops
//! writing.
//!
//! `O_NONBLOCK` is a file status flag of the open file description, not of
//! the descriptor, so duplicating a descriptor does not isolate it: every
//! holder of the same description sees the flag. [`standard`] therefore
//! records, per description, whether the flag was already set and clears
//! it again only where it set it, when its [`Restore`] guard is dropped
//! after the channel has closed. The agent's own children never inherit
//! its standard input or output (commands get pipes or `/dev/null`,
//! terminals their pseudo-terminal), but another process holding the same
//! description sees non-blocking mode while the agent serves. The
//! supervisor must not share stdio-mode descriptors with anything that
//! relies on blocking mode.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::pin::Pin;
use std::task::{ready, Context, Poll};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// A descriptor in non-blocking mode, driven by the Tokio reactor. Dropping
/// a read or write future never leaves a system call running. The
/// descriptor must refer to something the reactor can poll: a pipe, a
/// socket or a terminal, not a regular file.
pub struct NonBlocking(AsyncFd<OwnedFd>);

impl NonBlocking {
    /// Take ownership of `fd` and set `O_NONBLOCK` on its open file
    /// description, which every holder of that description shares. Must be
    /// called within a Tokio runtime with I/O enabled.
    pub fn new(fd: OwnedFd) -> io::Result<Self> {
        set_nonblocking(&fd)?;
        // SAFETY: the `OwnedFd` is open, owned by the `AsyncFd` for its whole
        // life and always reports the same descriptor.
        Ok(Self(unsafe { AsyncFd::register(fd) }?))
    }
}

/// Set `O_NONBLOCK` and report whether it was clear before.
fn set_nonblocking(fd: impl AsFd) -> io::Result<bool> {
    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
    let flags = fcntl_getfl(&fd)?;
    if flags.contains(OFlags::NONBLOCK) {
        return Ok(false);
    }
    fcntl_setfl(&fd, flags | OFlags::NONBLOCK)?;
    Ok(true)
}

impl AsyncRead for NonBlocking {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let mut guard = ready!(self.0.poll_read_ready(cx))?;
            let unfilled = buf.initialize_unfilled();
            match guard
                .try_io(|fd| rustix::io::read(fd.get_ref(), &mut *unfilled).map_err(Into::into))
            {
                Ok(Ok(bytes)) => {
                    buf.advance(bytes);
                    return Poll::Ready(Ok(()));
                }
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                Ok(Err(error)) => return Poll::Ready(Err(error)),
                Err(_would_block) => {}
            }
        }
    }
}

impl AsyncWrite for NonBlocking {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            let mut guard = ready!(self.0.poll_write_ready(cx))?;
            match guard.try_io(|fd| rustix::io::write(fd.get_ref(), data).map_err(Into::into)) {
                Ok(Ok(bytes)) => return Poll::Ready(Ok(bytes)),
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                Ok(Err(error)) => return Poll::Ready(Err(error)),
                Err(_would_block) => {}
            }
        }
    }

    /// Nothing is buffered: every accepted byte was written.
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Clears `O_NONBLOCK` again, when dropped, on the standard input and
/// output descriptions where [`standard`] set it.
pub struct Restore {
    input: bool,
    output: bool,
}

impl Drop for Restore {
    fn drop(&mut self) {
        use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
        for (restore, raw) in [(self.input, 0), (self.output, 1)] {
            if !restore {
                continue;
            }
            // SAFETY: standard input and output stay open for the life of
            // the process; the agent never closes descriptors 0 and 1.
            let fd = unsafe { BorrowedFd::borrow_raw(raw) };
            if let Ok(flags) = fcntl_getfl(fd) {
                let _ = fcntl_setfl(fd, flags - OFlags::NONBLOCK);
            }
        }
    }
}

/// Duplicates of standard input and output in non-blocking mode, and the
/// guard that restores blocking mode where this set it. Keep the guard
/// until both duplicates are dropped. Fails when either descriptor cannot
/// be driven by the reactor, such as a regular file; stdio mode then
/// refuses to serve.
pub fn standard() -> io::Result<(NonBlocking, NonBlocking, Restore)> {
    use rustix::io::fcntl_dupfd_cloexec;
    // SAFETY: descriptors 0 and 1 are open for the life of the process;
    // each is only duplicated here.
    let (input, output) = unsafe { (BorrowedFd::borrow_raw(0), BorrowedFd::borrow_raw(1)) };
    let input = fcntl_dupfd_cloexec(input, 3)?;
    let output = fcntl_dupfd_cloexec(output, 3)?;
    // Record each description's mode before anything changes it. When both
    // are one description, the second sees the flag the first set, so only
    // the first restores it.
    let mut restore = Restore {
        input: false,
        output: false,
    };
    restore.input = set_nonblocking(&input)?;
    restore.output = set_nonblocking(&output)?;
    Ok((NonBlocking::new(input)?, NonBlocking::new(output)?, restore))
}
