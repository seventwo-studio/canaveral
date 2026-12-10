use crate::{serve_with_tick, ServedTarget, Shared};
use canaveral_agent_protocol::{Fault, Result};
use rustix::io::{fcntl_setfd, FdFlags};
use rustix::net::{
    self, sockopt, AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags,
    ReturnFlags, SocketType,
};
use std::io::{self, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, Interest};

fn connected_unix(socket: impl AsFd) -> io::Result<()> {
    if sockopt::socket_type(&socket)? != SocketType::STREAM
        || net::getsockname(&socket)?.address_family() != AddressFamily::UNIX
        || net::getpeername(&socket).is_err()
    {
        return Err(io::Error::other("expected a connected private Unix stream"));
    }
    fcntl_setfd(socket, FdFlags::CLOEXEC)?;
    Ok(())
}

pub fn broker_from_fd(fd: OwnedFd) -> io::Result<UnixStream> {
    connected_unix(&fd)?;
    let socket = UnixStream::from(fd);
    socket.set_nonblocking(true)?;
    Ok(socket)
}

fn receive_fd(socket: impl AsFd) -> io::Result<Option<OwnedFd>> {
    let mut tag = [0];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let received = net::recvmsg(
        socket,
        &mut [IoSliceMut::new(&mut tag)],
        &mut control,
        RecvFlags::empty(),
    )?;
    if received.bytes == 0 {
        return Ok(None);
    }
    let mut descriptor = None;
    for message in control.drain() {
        let RecvAncillaryMessage::ScmRights(fds) = message else {
            return Err(io::Error::other("unexpected broker control message"));
        };
        for fd in fds {
            if descriptor.replace(fd).is_some() {
                return Err(io::Error::other("unexpected descriptor count"));
            }
        }
    }
    if tag != [1] || received.flags.contains(ReturnFlags::CTRUNC) {
        return Err(io::Error::other("invalid broker packet"));
    }
    descriptor
        .map(Some)
        .ok_or_else(|| io::Error::other("missing stream descriptor"))
}

/// The supervisor supplies one connected stream per byte 1 using SCM_RIGHTS.
/// Keep the offered end open until the broker acknowledges it with byte 1.
/// The broker is an inherited, private socketpair endpoint. This opens no listener.
pub async fn serve_broker<T: ServedTarget + Send + 'static>(
    target: &Shared<T>,
    broker: UnixStream,
    generation: u64,
    interval: Duration,
) -> Result<()> {
    if interval.is_zero() {
        return Err(Fault::Limit);
    }
    connected_unix(&broker).map_err(|_| Fault::Io)?;
    broker.set_nonblocking(true).map_err(|_| Fault::Io)?;
    let mut broker = tokio::net::UnixStream::from_std(broker).map_err(|_| Fault::Io)?;
    tokio::time::timeout(
        canaveral_agent_protocol::IO_TIMEOUT,
        broker.write_all(&generation.to_be_bytes()),
    )
    .await
    .map_err(|_| Fault::Deadline)?
    .map_err(|_| Fault::Io)?;
    let mut ticks = tokio::time::interval(interval);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ticks.tick() => target.tick().await?,
            ready = broker.readable() => {
                ready.map_err(|_| Fault::Io)?;
                let packet = match broker.try_io(Interest::READABLE, || receive_fd(&broker)) {
                    Ok(packet) => packet,
                    Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => continue,
                    Err(_) => return Err(Fault::Io),
                };
                let Some(fd) = packet else { return Ok(()) };
                let channel = tokio::net::UnixStream::from_std(broker_from_fd(fd).map_err(|_| Fault::Io)?)
                    .map_err(|_| Fault::Io)?;
                tokio::time::timeout(canaveral_agent_protocol::IO_TIMEOUT, broker.write_u8(1))
                    .await.map_err(|_| Fault::Deadline)?.map_err(|_| Fault::Io)?;
                let (read, write) = channel.into_split();
                // A faulty or stale connection cannot terminate the incarnation.
                let _ = serve_with_tick(target, None, read, write, interval).await;
            }
        }
    }
}
