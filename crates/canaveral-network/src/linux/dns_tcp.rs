use crate::{resolver::MAX_QUERY, AttachmentHandle};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::time::{Duration, Instant};

/// One in-flight frame per querier, with one connection available for each
/// attachment the controller can admit. A single querier
/// cannot occupy the other queriers' slots.
const NETWORK_CONNECTIONS: usize = crate::MAX_ENDPOINTS;
const ACCEPT_PER_POLL: usize = 8;
const TIMEOUT: Duration = Duration::from_millis(500);

pub(super) struct Listener {
    socket: TcpListener,
    active: Vec<Connection>,
}

struct Connection {
    stream: TcpStream,
    source: Ipv4Addr,
    client: AttachmentHandle,
    since: Instant,
    buffer: [u8; 2 + MAX_QUERY],
    used: usize,
}

impl Listener {
    pub(super) fn bind(address: SocketAddrV4) -> io::Result<Self> {
        let socket = TcpListener::bind(address)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            active: Vec::new(),
        })
    }

    pub(super) fn poll(
        &mut self,
        mut authenticate: impl FnMut(Ipv4Addr) -> Option<AttachmentHandle>,
        mut lookup: impl FnMut(AttachmentHandle, Ipv4Addr, &[u8]) -> Option<Vec<u8>>,
    ) -> usize {
        let now = Instant::now();
        let mut served = 0;
        self.active.retain_mut(|connection| {
            if now.duration_since(connection.since) >= TIMEOUT
                || authenticate(connection.source) != Some(connection.client)
            {
                return false;
            }
            let (client, source) = (connection.client, connection.source);
            match connection.receive() {
                Ok(Some(query)) => {
                    let Some(reply) = lookup(client, source, query) else {
                        return false;
                    };
                    let mut frame = Vec::with_capacity(reply.len() + 2);
                    frame.extend_from_slice(&(reply.len() as u16).to_be_bytes());
                    frame.extend_from_slice(&reply);
                    // A partial write closes the connection. A later poll
                    // never completes a response based on stale evidence.
                    if connection
                        .stream
                        .write(&frame)
                        .is_ok_and(|written| written == frame.len())
                    {
                        served += 1;
                    }
                    false
                }
                Ok(None) => true,
                Err(_) => false,
            }
        });
        for _ in 0..ACCEPT_PER_POLL {
            let Ok((stream, address)) = self.socket.accept() else {
                break;
            };
            let SocketAddr::V4(address) = address else {
                continue;
            };
            let source = *address.ip();
            let Some(client) = authenticate(source) else {
                continue;
            };
            if self.active.len() == NETWORK_CONNECTIONS
                || self.active.iter().any(|entry| entry.client == client)
                || stream.set_nonblocking(true).is_err()
            {
                continue;
            }
            self.active.push(Connection {
                stream,
                source,
                client,
                since: now,
                buffer: [0; 2 + MAX_QUERY],
                used: 0,
            });
        }
        served
    }
}

impl Connection {
    fn receive(&mut self) -> io::Result<Option<&[u8]>> {
        match self.stream.read(&mut self.buffer[self.used..]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => self.used += read,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error),
        }
        if self.used < 2 {
            return Ok(None);
        }
        let length = usize::from(u16::from_be_bytes([self.buffer[0], self.buffer[1]]));
        if length == 0 || length > MAX_QUERY || self.used > 2 + length {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((self.used == 2 + length).then(|| &self.buffer[2..2 + length]))
    }
}
