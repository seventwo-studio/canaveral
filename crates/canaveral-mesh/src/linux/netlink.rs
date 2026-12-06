#![allow(unsafe_code)]

use super::wire;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

pub struct Socket {
    fd: OwnedFd,
}

impl Socket {
    pub fn open(protocol: libc::c_int) -> io::Result<Self> {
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
        let timeout = libc::timeval {
            tv_sec: 5,
            tv_usec: 0,
        };
        // SAFETY: timeout and address are initialized and valid for their sizes.
        let mut kernel: libc::sockaddr_nl = unsafe { zeroed() };
        kernel.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        unsafe {
            result(libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&raw const timeout).cast(),
                size_of::<libc::timeval>() as libc::socklen_t,
            ))?;
            result(libc::connect(
                fd.as_raw_fd(),
                (&raw const kernel).cast(),
                size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            ))?;
        }
        Ok(Self { fd })
    }

    pub fn command(&self, kind: u16, flags: u16, body: &[u8]) -> io::Result<()> {
        self.exchange(kind, flags | wire::ACK, body).map(|_| ())
    }

    pub fn request(&self, kind: u16, flags: u16, body: &[u8]) -> io::Result<Vec<Vec<u8>>> {
        self.exchange(kind, if flags == 0 { wire::ACK } else { flags }, body)
    }

    fn exchange(&self, kind: u16, flags: u16, body: &[u8]) -> io::Result<Vec<Vec<u8>>> {
        // Only one transaction per connection. Discard the connection after any
        // error in the caller, so late output cannot be mistaken for another reply.
        let request = wire::request(kind, flags, 1, body);
        // SAFETY: request points to an initialized byte slice for its length.
        let sent = unsafe {
            libc::send(
                self.fd.as_raw_fd(),
                request.as_ptr().cast(),
                request.len(),
                0,
            )
        };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        if sent as usize != request.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        let mut buffer = vec![0; 65536];
        let mut replies = Vec::new();
        let mut total = 0;
        loop {
            let mut source: libc::sockaddr_nl = unsafe { zeroed() };
            let mut source_size = size_of::<libc::sockaddr_nl>() as libc::socklen_t;
            // SAFETY: recvfrom writes only within the given buffer and sockaddr lengths.
            let size = unsafe {
                libc::recvfrom(
                    self.fd.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    libc::MSG_TRUNC,
                    (&raw mut source).cast(),
                    &mut source_size,
                )
            };
            if size < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if size == 0 || size as usize > buffer.len() || source.nl_pid != 0 {
                return Err(wire::malformed());
            }
            total += size as usize;
            if total > 4 * 1024 * 1024 {
                return Err(wire::malformed());
            }
            for message in wire::messages(&buffer[..size as usize])? {
                if message.sequence != 1 || message.flags & wire::INTERRUPTED != 0 {
                    return Err(wire::malformed());
                }
                match message.kind {
                    wire::ERROR | wire::DONE => {
                        let error = wire::u32_at(message.data, 0)? as i32;
                        if error == 0 {
                            return Ok(replies);
                        }
                        return Err(io::Error::from_raw_os_error(
                            error.checked_neg().ok_or_else(wire::malformed)?,
                        ));
                    }
                    _ => replies.push(message.data.to_vec()),
                }
            }
        }
    }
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
        Err(error) if error.raw_os_error() == Some(libc::ENODEV) => Ok(None),
        Ok(replies) if replies.len() == 1 => wire::link(&replies[0]).map(Some),
        Ok(_) => Err(wire::malformed()),
        Err(error) => Err(error),
    }
}
