//! The transports a channel may write to.
//!
//! The abort-acknowledgement contract (see [`crate::server`]) holds only on
//! a transport whose writes are non-blocking and cancel-safe: one write
//! call either hands bytes over at once or reports that it would block,
//! and dropping a pending write leaves nothing running in the background.
//! [`Transport`] carries that requirement in the type system. It is sealed
//! and implemented only for the transports this crate ships and has
//! checked, so [`crate::serve`] cannot be given a writer whose writes run
//! on a background thread, such as Tokio's own standard output:
//!
//! - [`crate::stdio::NonBlocking`], a descriptor in `O_NONBLOCK` mode
//!   driven by the reactor (stdio mode, Unix only);
//! - the write half of a Tokio Unix stream socket (broker channels, Unix
//!   only), which is non-blocking and driven by the reactor;
//! - Tokio's in-memory [`DuplexStream`] and its split write half, which
//!   make no system call at all: a write copies into a buffer or returns
//!   pending.
//!
//! Every write goes through [`checked`]: the deadline check comes
//! immediately before each write system call, with nothing in between but
//! the call itself, and an `EINTR` retry checks again first. One call
//! writes at most [`MAX_WRITE_BYTES`].

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncWrite, DuplexStream, WriteHalf};

/// The most bytes one write call on a [`Transport`] passes to the kernel
/// or the in-memory peer. It bounds what a write whose deadline check
/// passed just before the deadline can still deliver after it.
pub const MAX_WRITE_BYTES: usize = 4096;

/// A transport whose writes are non-blocking and cancel-safe, so that the
/// abort-acknowledgement contract holds. Sealed: only the transports listed
/// in this module implement it. None of them buffers, so every byte a write
/// call accepts has already been handed over, and the agent never flushes.
pub trait Transport: sealed::Sealed {}

impl<T: sealed::Sealed> Transport for T {}

pub(crate) mod sealed {
    use std::io;
    use std::task::{Context, Poll};

    pub trait Sealed: Unpin {
        /// Wait until the transport may accept bytes, then make exactly one
        /// write call of at most [`super::MAX_WRITE_BYTES`] from `data`,
        /// immediately preceded by `check`. A failed check makes no call
        /// and is returned as is. An `EINTR` retry runs `check` again.
        fn poll_write_checked(
            &mut self,
            cx: &mut Context<'_>,
            data: &[u8],
            check: &mut dyn FnMut() -> io::Result<()>,
        ) -> Poll<io::Result<usize>>;
    }
}

/// Run `check`, then one write `call` of at most [`MAX_WRITE_BYTES`] of
/// `data`, with nothing in between. A call interrupted by a signal is
/// retried only after `check` passes again, so after the deadline the only
/// write that can still start is one whose check passed before it.
// Only the Unix transports make write system calls.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn checked(
    check: &mut dyn FnMut() -> io::Result<()>,
    data: &[u8],
    mut call: impl FnMut(&[u8]) -> io::Result<usize>,
) -> io::Result<usize> {
    let data = &data[..data.len().min(MAX_WRITE_BYTES)];
    loop {
        check()?;
        match call(data) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// In memory: the check precedes the copy, which either takes bytes at once
/// or returns pending; a pending write is checked again when polled anew.
fn poll_memory(
    writer: Pin<&mut impl AsyncWrite>,
    cx: &mut Context<'_>,
    data: &[u8],
    check: &mut dyn FnMut() -> io::Result<()>,
) -> Poll<io::Result<usize>> {
    check()?;
    writer.poll_write(cx, &data[..data.len().min(MAX_WRITE_BYTES)])
}

impl sealed::Sealed for DuplexStream {
    fn poll_write_checked(
        &mut self,
        cx: &mut Context<'_>,
        data: &[u8],
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> Poll<io::Result<usize>> {
        poll_memory(Pin::new(self), cx, data, check)
    }
}

impl sealed::Sealed for WriteHalf<DuplexStream> {
    fn poll_write_checked(
        &mut self,
        cx: &mut Context<'_>,
        data: &[u8],
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> Poll<io::Result<usize>> {
        poll_memory(Pin::new(self), cx, data, check)
    }
}

/// A broker channel. `try_write` reads the reactor's readiness and then
/// makes one `write(2)` on the non-blocking socket, or none when the socket
/// is known not to be writable.
#[cfg(unix)]
impl sealed::Sealed for tokio::net::unix::OwnedWriteHalf {
    fn poll_write_checked(
        &mut self,
        cx: &mut Context<'_>,
        data: &[u8],
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> Poll<io::Result<usize>> {
        loop {
            std::task::ready!(self.as_ref().poll_write_ready(cx))?;
            match checked(check, data, |data| self.try_write(data)) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return Poll::Ready(result),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interrupted() -> io::Error {
        io::ErrorKind::Interrupted.into()
    }

    /// A failed check makes no write call.
    #[test]
    fn no_write_call_when_the_check_fails() {
        let mut calls = 0;
        let result = checked(
            &mut || Err(io::ErrorKind::TimedOut.into()),
            b"frame",
            |_| {
                calls += 1;
                Ok(1)
            },
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(calls, 0);
    }

    /// An `EINTR` at or after expiry writes nothing more: the retry checks
    /// the deadline again and stops there. Before expiry the retry runs.
    #[test]
    fn an_interrupted_write_is_retried_only_after_a_fresh_check() {
        // The deadline passes while the first call is interrupted.
        let mut checks = 0;
        let mut calls = Vec::new();
        let result = checked(
            &mut || {
                checks += 1;
                if checks == 1 {
                    Ok(())
                } else {
                    Err(io::ErrorKind::TimedOut.into())
                }
            },
            b"frame",
            |data| {
                calls.push(data.len());
                // Interrupted once; a retry would succeed.
                if calls.len() == 1 {
                    Err(interrupted())
                } else {
                    Ok(data.len())
                }
            },
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!((checks, calls.as_slice()), (2, &[5][..]));
        // Still before the deadline: the interrupted call is retried.
        let mut calls = 0;
        let result = checked(&mut || Ok(()), b"frame", |data| {
            calls += 1;
            if calls == 1 {
                Err(interrupted())
            } else {
                Ok(data.len())
            }
        });
        assert_eq!((result.unwrap(), calls), (5, 2));
    }

    /// One write call is handed at most `MAX_WRITE_BYTES`, on every
    /// transport.
    #[tokio::test]
    async fn one_write_call_is_capped() {
        let frame = vec![7; 3 * MAX_WRITE_BYTES];
        let mut seen = 0;
        let written = checked(&mut || Ok(()), &frame, |data| {
            seen = data.len();
            Ok(data.len())
        })
        .unwrap();
        assert_eq!((seen, written), (MAX_WRITE_BYTES, MAX_WRITE_BYTES));
        let (mut writer, _reader) = tokio::io::duplex(8 * MAX_WRITE_BYTES);
        let written = std::future::poll_fn(|cx| {
            sealed::Sealed::poll_write_checked(&mut writer, cx, &frame, &mut || Ok(()))
        })
        .await
        .unwrap();
        assert_eq!(written, MAX_WRITE_BYTES);
    }

    /// A broker socket makes no write when the check fails, and one capped
    /// write when it passes.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_socket_write_is_checked_and_capped() {
        use tokio::io::AsyncReadExt;
        let (agent, mut node) = tokio::net::UnixStream::pair().unwrap();
        let (_read, mut write) = agent.into_split();
        let frame = vec![7; 3 * MAX_WRITE_BYTES];
        let refused = std::future::poll_fn(|cx| {
            sealed::Sealed::poll_write_checked(&mut write, cx, &frame, &mut || {
                Err(io::ErrorKind::TimedOut.into())
            })
        })
        .await;
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::TimedOut);
        let written = std::future::poll_fn(|cx| {
            sealed::Sealed::poll_write_checked(&mut write, cx, &frame, &mut || Ok(()))
        })
        .await
        .unwrap();
        assert!(written > 0 && written <= MAX_WRITE_BYTES);
        drop(write);
        let mut received = Vec::new();
        node.read_to_end(&mut received).await.unwrap();
        assert_eq!(received.len(), written, "only the checked write arrived");
    }
}
