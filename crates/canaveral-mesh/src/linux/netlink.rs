#![allow(unsafe_code)]

use super::wire;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};
use tokio::io::{unix::AsyncFd, Interest};

const TRANSACTION_TIMEOUT: Duration = Duration::from_secs(5);
const BATCH_BYTES: usize = 24 * 1024;
const BATCH_ACKS: usize = 64;

/// Multicast notifications are hints only. The worker verifies by unicast dump.
pub struct RouteChanges {
    fd: AsyncFd<OwnedFd>,
    index: u32,
}

impl RouteChanges {
    pub fn bind(interface: &str) -> io::Result<Self> {
        let index = link(interface)?.ok_or(io::ErrorKind::NotFound)?.index;
        // SAFETY: socket returns a new descriptor on success.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_ROUTE,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd was created above and is uniquely owned.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: sockaddr_nl accepts zero initialization and bind copies it.
        let mut subscription: libc::sockaddr_nl = unsafe { zeroed() };
        subscription.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        subscription.nl_groups = libc::RTMGRP_IPV4_ROUTE as u32 | libc::RTMGRP_IPV6_ROUTE as u32;
        result(unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&raw const subscription).cast(),
                size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        })?;
        // SAFETY: AsyncFd owns this nonblocking descriptor and its identity
        // stays fixed until AsyncFd deregisters and closes it.
        let fd = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }?;
        Ok(Self { fd, index })
    }

    pub async fn wait(&self) -> io::Result<bool> {
        self.fd
            .async_io(Interest::READABLE, |fd| self.read(fd))
            .await
    }

    fn read(&self, fd: &OwnedFd) -> io::Result<bool> {
        let mut buffer = [0u8; 8192];
        // SAFETY: the receive buffer is writable for its entire length.
        let bytes = unsafe {
            libc::recv(
                fd.as_raw_fd(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                libc::MSG_TRUNC,
            )
        };
        if bytes < 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(libc::ENOBUFS) {
                Ok(true)
            } else {
                Err(error)
            };
        }
        if bytes as usize > buffer.len() {
            return Ok(true);
        }
        Ok(
            wire::messages(&buffer[..bytes as usize]).map_or(true, |messages| {
                messages.into_iter().any(|message| {
                    matches!(message.kind, wire::NEW_ROUTE | wire::DEL_ROUTE)
                        && wire::attrs(message.data.get(12..).unwrap_or_default()).map_or(
                            true,
                            |fields| {
                                fields.iter().any(|field| {
                                    field.0 == 4
                                        && wire::u32_at(field.1, 0).ok() == Some(self.index)
                                })
                            },
                        )
                })
            }),
        )
    }
}

pub struct Socket {
    fd: OwnedFd,
    protocol: libc::c_int,
    sequence: Cell<u32>,
}

impl Socket {
    fn open(protocol: libc::c_int) -> io::Result<Self> {
        // SAFETY: socket returns a new descriptor on success.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                protocol,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd was created above and is uniquely owned.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let one = 1i32;
        // SAFETY: the option and address are initialized and valid for their sizes.
        let mut kernel: libc::sockaddr_nl = unsafe { zeroed() };
        kernel.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        unsafe {
            for option in [10, 11] {
                // NETLINK_CAP_ACK and NETLINK_EXT_ACK.
                result(libc::setsockopt(
                    fd.as_raw_fd(),
                    libc::SOL_NETLINK,
                    option,
                    (&raw const one).cast(),
                    size_of::<i32>() as libc::socklen_t,
                ))?;
            }
            result(libc::connect(
                fd.as_raw_fd(),
                (&raw const kernel).cast(),
                size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            ))?;
        }
        Ok(Self {
            fd,
            protocol,
            sequence: Cell::new(0),
        })
    }

    pub fn command(&self, kind: u16, flags: u16, body: &[u8]) -> io::Result<()> {
        self.batch([(kind, flags, body)])
    }

    pub fn batch<'a>(
        &self,
        commands: impl IntoIterator<Item = (u16, u16, &'a [u8])>,
    ) -> io::Result<()> {
        let until = Instant::now() + TRANSACTION_TIMEOUT;
        let mut requests = Vec::new();
        let mut expected = BTreeMap::new();
        for (kind, flags, body) in commands {
            let frame = self.frame(kind, flags | wire::ACK, body)?;
            // Route requests are small, but each ACK uses its own receive
            // skb. Bound the outstanding ACKs independently of request bytes.
            if expected.len() == BATCH_ACKS
                || (!requests.is_empty() && requests.len() + frame.len() > BATCH_BYTES)
            {
                self.write(&requests, until)?;
                self.acknowledge(&mut expected, until)?;
                requests.clear();
            }
            expected.insert(wire::u32_at(&frame, 8)?, frame[..16].try_into().unwrap());
            requests.extend(frame);
        }
        if !requests.is_empty() {
            self.write(&requests, until)?;
            self.acknowledge(&mut expected, until)?;
        }
        Ok(())
    }

    fn acknowledge(
        &self,
        expected: &mut BTreeMap<u32, [u8; 16]>,
        until: Instant,
    ) -> io::Result<()> {
        let mut buffer = vec![0; 65536];
        while !expected.is_empty() {
            let size = self.read(&mut buffer, until)?;
            for message in wire::messages(&buffer[..size])? {
                if message.kind != wire::ERROR || message.flags & wire::INTERRUPTED != 0 {
                    return Err(wire::malformed());
                }
                let header = expected
                    .remove(&message.sequence)
                    .ok_or_else(wire::malformed)?;
                accepted(wire::ack(&message, &header)?)?;
            }
        }
        Ok(())
    }

    pub fn request(&self, kind: u16, flags: u16, body: &[u8]) -> io::Result<Vec<Vec<u8>>> {
        let dump = flags & wire::DUMP == wire::DUMP && flags & wire::ECHO == 0;
        let flags = if dump { flags } else { flags | wire::ACK };
        let until = Instant::now() + TRANSACTION_TIMEOUT;
        let frame = self.frame(kind, flags, body)?;
        let header = frame[..16].try_into().unwrap();
        let sequence = wire::u32_at(&frame, 8)?;
        let response_kind = match (self.protocol, kind) {
            (libc::NETLINK_ROUTE, wire::GET_LINK | wire::NEW_LINK) => wire::NEW_LINK,
            (libc::NETLINK_ROUTE, wire::GET_ADDR) => wire::NEW_ADDR,
            (libc::NETLINK_ROUTE, wire::GET_ROUTE) => wire::NEW_ROUTE,
            _ => kind,
        };
        self.write(&frame, until)?;
        let mut buffer = vec![0; 65536];
        let mut replies = Vec::new();
        let mut total = 0;
        loop {
            let size = self.read(&mut buffer, until)?;
            total += size;
            if total > 4 * 1024 * 1024 {
                return Err(wire::malformed());
            }
            let messages = wire::messages(&buffer[..size])?;
            let count = messages.len();
            for (position, message) in messages.into_iter().enumerate() {
                if message.sequence != sequence || message.flags & wire::INTERRUPTED != 0 {
                    return Err(wire::malformed());
                }
                match message.kind {
                    wire::ERROR => {
                        accepted(wire::ack(&message, &header)?)?;
                        if dump || position + 1 != count || replies.len() != 1 {
                            return Err(wire::malformed());
                        }
                        return Ok(replies);
                    }
                    wire::DONE if dump && position + 1 == count => {
                        accepted(wire::done(&message)?)?;
                        return Ok(replies);
                    }
                    kind if kind == response_kind => replies.push(message.data.to_vec()),
                    _ => return Err(wire::malformed()),
                }
            }
        }
    }

    fn frame(&self, kind: u16, flags: u16, body: &[u8]) -> io::Result<Vec<u8>> {
        let sequence = self
            .sequence
            .get()
            .checked_add(1)
            .ok_or_else(wire::malformed)?;
        self.sequence.set(sequence);
        Ok(wire::request(kind, flags, sequence, body))
    }

    fn write(&self, request: &[u8], until: Instant) -> io::Result<()> {
        if Instant::now() >= until {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // SAFETY: request points to an initialized byte slice for its length.
        let sent = unsafe {
            libc::send(
                self.fd.as_raw_fd(),
                request.as_ptr().cast(),
                request.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        if sent as usize != request.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(())
    }

    fn read(&self, buffer: &mut [u8], until: Instant) -> io::Result<usize> {
        loop {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let mut fd = libc::pollfd {
                fd: self.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one writable pollfd remains live during poll.
            let ready = unsafe { libc::poll(&mut fd, 1, remaining.as_millis().max(1) as i32) };
            if ready == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            let mut source: libc::sockaddr_nl = unsafe { zeroed() };
            let mut source_size = size_of::<libc::sockaddr_nl>() as libc::socklen_t;
            // SAFETY: recvfrom writes only within the given lengths.
            let size = unsafe {
                libc::recvfrom(
                    self.fd.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    libc::MSG_TRUNC | libc::MSG_DONTWAIT,
                    (&raw mut source).cast(),
                    &mut source_size,
                )
            };
            if size < 0 {
                let error = io::Error::last_os_error();
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) {
                    continue;
                }
                return Err(error);
            }
            if size == 0
                || size as usize > buffer.len()
                || source.nl_pid != 0
                || source_size as usize != size_of::<libc::sockaddr_nl>()
            {
                return Err(wire::malformed());
            }
            return Ok(size as usize);
        }
    }
}

#[derive(Debug)]
struct KernelError {
    code: i32,
    message: String,
}

impl std::fmt::Display for KernelError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            output,
            "{}: {}",
            io::Error::from_raw_os_error(self.code),
            self.message
        )
    }
}

impl std::error::Error for KernelError {}

fn accepted(error: Option<(i32, Option<&str>)>) -> io::Result<()> {
    let Some((code, message)) = error else {
        return Ok(());
    };
    let original = io::Error::from_raw_os_error(code);
    Err(match message {
        Some(message) => io::Error::new(
            original.kind(),
            KernelError {
                code,
                message: message.to_owned(),
            },
        ),
        None => original,
    })
}

pub(super) fn code(error: &io::Error) -> Option<i32> {
    error.raw_os_error().or_else(|| {
        error
            .get_ref()?
            .downcast_ref::<KernelError>()
            .map(|error| error.code)
    })
}

fn result(value: libc::c_int) -> io::Result<()> {
    if value < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn route() -> io::Result<Socket> {
    Socket::open(libc::NETLINK_ROUTE)
}

pub fn generic() -> io::Result<Socket> {
    Socket::open(libc::NETLINK_GENERIC)
}

pub fn link(name: &str) -> io::Result<Option<wire::Link>> {
    match route()?.request(wire::GET_LINK, 0, &wire::named_link(name)) {
        Err(error) if code(&error) == Some(libc::ENODEV) => Ok(None),
        Ok(replies) if replies.len() == 1 => wire::link(&replies[0]).map(Some),
        Ok(_) => Err(wire::malformed()),
        Err(error) => Err(error),
    }
}
