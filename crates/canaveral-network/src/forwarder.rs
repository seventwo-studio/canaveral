use crate::resolver::matching_response;
use std::io;
#[cfg(target_os = "linux")]
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

const MAX_PENDING: usize = 64;
const FORWARD_WINDOW: Duration = Duration::from_millis(300);

pub(crate) struct Forwarder<T, S> {
    pending: Vec<Request<T, S>>,
}

struct Request<T, S> {
    client: T,
    socket: S,
    query: Vec<u8>,
    end: Instant,
}

impl<T, S> Default for Forwarder<T, S> {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
        }
    }
}

#[cfg(target_os = "linux")]
impl<T> Forwarder<T, UdpSocket> {
    pub(crate) fn start(
        &mut self,
        upstream: SocketAddrV4,
        query: &[u8],
        client: T,
        now: Instant,
    ) -> io::Result<bool> {
        self.enqueue(query, client, now, || {
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
            socket.set_nonblocking(true)?;
            socket.connect(upstream)?;
            socket.send(query)?;
            Ok(socket)
        })
    }

    pub(crate) fn poll(&mut self, now: Instant) -> Vec<(T, Vec<u8>)> {
        self.receive(now, UdpSocket::recv)
    }
}

impl<T, S> Forwarder<T, S> {
    fn enqueue(
        &mut self,
        query: &[u8],
        client: T,
        now: Instant,
        start: impl FnOnce() -> io::Result<S>,
    ) -> io::Result<bool> {
        if self.pending.len() >= MAX_PENDING {
            return Ok(false);
        }
        self.pending.push(Request {
            client,
            socket: start()?,
            query: query.to_vec(),
            end: now + FORWARD_WINDOW,
        });
        Ok(true)
    }

    fn receive(
        &mut self,
        now: Instant,
        recv: impl Fn(&S, &mut [u8]) -> io::Result<usize>,
    ) -> Vec<(T, Vec<u8>)> {
        let mut replies = Vec::new();
        let mut index = 0;
        while index < self.pending.len() {
            let request = &self.pending[index];
            if now >= request.end {
                self.pending.swap_remove(index);
                continue;
            }
            let mut answer = [0; 513];
            match recv(&request.socket, &mut answer) {
                Ok(length) if matching_response(&request.query, &answer[..length]) => {
                    let request = self.pending.swap_remove(index);
                    replies.push((request.client, answer[..length].to_vec()));
                }
                Ok(_) => index += 1,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => index += 1,
                Err(_) => {
                    self.pending.swap_remove(index);
                }
            }
        }
        replies
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn slow_upstream_does_not_block_replies_for_other_clients() {
        let request = [
            0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 1, b'a', 0, 0, 1, 0, 1,
        ];
        let now = Instant::now();
        let mut forwarder = Forwarder::default();
        for client in 1..MAX_PENDING {
            assert!(forwarder
                .enqueue(&request, client, now, || Ok(false))
                .unwrap());
        }
        assert!(forwarder.enqueue(&request, 0, now, || Ok(true)).unwrap());
        assert!(!forwarder
            .enqueue(&request, MAX_PENDING, now, || unreachable!())
            .unwrap());
        let mut reply = request;
        reply[2] = 0x81;
        let wrong_id = Cell::new(true);
        let recv = |ready: &bool, buffer: &mut [u8]| {
            if !ready {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            buffer[..reply.len()].copy_from_slice(&reply);
            if wrong_id.replace(false) {
                buffer[0] = 0;
            }
            Ok(reply.len())
        };
        assert!(forwarder.receive(now, recv).is_empty());
        assert_eq!(forwarder.receive(now, recv), [(0, reply.to_vec())]);
        assert_eq!(forwarder.pending.len(), MAX_PENDING - 1);
        assert!(forwarder
            .receive(now + FORWARD_WINDOW, |_, _| unreachable!())
            .is_empty());
        assert!(forwarder.pending.is_empty());
    }
}
