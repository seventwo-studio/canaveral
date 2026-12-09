use crate::server::emit;
use canaveral_agent_protocol::{
    Fault, Message, Session, Side, StreamBinding, StreamEvent, CONTROL_EVENT_CREDIT, MAX_STREAMS,
};
use canaveral_capability::{Bytes, Error, NetworkLimits, CHUNK_BYTES};
use std::collections::{BTreeMap, VecDeque};
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{timeout, Instant};

type Result<T> = canaveral_agent_protocol::Result<T>;

pub(crate) struct Network {
    limits: NetworkLimits,
    streams: BTreeMap<u64, Entry>,
    aborts: BTreeMap<u64, Instant>,
}

struct Entry {
    parent: Option<u64>,
    absolute: Instant,
    endpoint: Endpoint,
}

enum Endpoint {
    Connecting(Connect),
    Listener(Listener),
    Socket(Socket),
}

struct Connect(JoinHandle<Result<TcpStream>>);

impl Drop for Connect {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Listener {
    socket: TcpListener,
    next_ticket: u64,
    ticket: Option<Ticket>,
}

struct Ticket {
    id: u64,
    socket: Option<TcpStream>,
    expires: Instant,
}

struct Socket {
    tcp: TcpStream,
    queue: VecDeque<u8>,
    offset: u64,
    idle: Instant,
    peer_ended: bool,
    shutdown: bool,
    read_eof: bool,
}

impl Socket {
    fn new(tcp: TcpStream) -> Self {
        Self {
            tcp,
            queue: VecDeque::new(),
            offset: 0,
            idle: Instant::now(),
            peer_ended: false,
            shutdown: false,
            read_eof: false,
        }
    }

    async fn pump(
        &mut self,
        id: u64,
        limits: NetworkLimits,
        session: &mut Session,
        writer: &mpsc::Sender<Message>,
    ) -> Result<()> {
        // One nonblocking read and write per stream per turn.
        if !self.queue.is_empty() {
            match self.tcp.try_write(self.queue.as_slices().0) {
                Ok(0) => return Err(Fault::Io),
                Ok(written) => {
                    self.idle = Instant::now();
                    self.queue.drain(..written);
                    let written = written as u32;
                    session.consumed(id, Side::Node, written)?;
                    if !self.peer_ended {
                        emit(
                            session,
                            writer,
                            Message::StreamCredit { id, bytes: written },
                        )
                        .await?;
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(_) => return Err(Fault::Io),
            }
        }
        if self.peer_ended && self.queue.is_empty() && !self.shutdown {
            self.tcp.shutdown().await.map_err(|_| Fault::Io)?;
            emit(session, writer, Message::StreamWriteDrained { id }).await?;
            self.shutdown = true;
        }

        let credit = session.send_credit(id).min(limits.window_bytes) as usize;
        if !self.read_eof && credit > 0 {
            let mut chunk = [0; CHUNK_BYTES];
            match self.tcp.try_read(&mut chunk[..credit]) {
                Ok(0) => {
                    emit(session, writer, Message::StreamEnd { id }).await?;
                    self.read_eof = true;
                }
                Ok(read) => {
                    self.idle = Instant::now();
                    emit(
                        session,
                        writer,
                        Message::StreamData {
                            id,
                            offset: self.offset,
                            data: Bytes::new(chunk[..read].to_vec()).map_err(|_| Fault::Limit)?,
                        },
                    )
                    .await?;
                    self.offset = self.offset.checked_add(read as u64).ok_or(Fault::Flow)?;
                    session.consumed(id, Side::Agent, read as u32)?;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(_) => return Err(Fault::Io),
            }
        }
        Ok(())
    }
}

async fn connect<T>(
    dial: impl std::future::Future<Output = std::io::Result<T>>,
    limit: Duration,
) -> Result<T> {
    timeout(limit, dial)
        .await
        .map_err(|_| Fault::Deadline)?
        .map_err(|_| Fault::Io)
}

fn listen(port: u16, backlog: u8) -> std::io::Result<TcpListener> {
    let socket = TcpSocket::new_v4()?;
    // Allow reopening after previous connections enter TCP TIME_WAIT.
    #[cfg(unix)]
    socket.set_reuseaddr(true)?;
    socket.bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).into())?;
    socket.listen(u32::from(backlog))?.into_std()
}

fn duration(ms: u32) -> Duration {
    Duration::from_millis(u64::from(ms))
}

impl Network {
    pub(crate) fn new(limits: NetworkLimits) -> Self {
        Self {
            limits,
            streams: BTreeMap::new(),
            aborts: BTreeMap::new(),
        }
    }

    pub(crate) async fn message(
        &mut self,
        message: Message,
        session: &mut Session,
        writer: &mpsc::Sender<Message>,
    ) -> Result<()> {
        match message {
            Message::StreamOpen { id, binding } => self.open(id, binding, session, writer).await?,
            Message::StreamData { id, data, .. } => {
                if let Some(Entry {
                    endpoint: Endpoint::Socket(socket),
                    ..
                }) = self.streams.get_mut(&id)
                {
                    socket.idle = Instant::now();
                    socket.queue.extend(data.as_slice());
                }
            }
            Message::StreamEnd { id } => {
                if let Some(Entry {
                    endpoint: Endpoint::Socket(socket),
                    ..
                }) = self.streams.get_mut(&id)
                {
                    socket.peer_ended = true;
                }
            }
            Message::StreamEventReject { id, event } => {
                let Some(Entry {
                    endpoint: Endpoint::Listener(listener),
                    ..
                }) = self.streams.get_mut(&id)
                else {
                    return Ok(());
                };
                if listener
                    .ticket
                    .as_ref()
                    .is_some_and(|ticket| ticket.id == event)
                {
                    listener.ticket = None;
                }
            }
            Message::StreamAborted { id } => {
                self.aborts.remove(&id);
            }
            _ => {}
        }
        Ok(())
    }

    async fn open(
        &mut self,
        id: u64,
        binding: StreamBinding,
        session: &mut Session,
        writer: &mpsc::Sender<Message>,
    ) -> Result<()> {
        let limits = self.limits;
        let endpoint = if self.streams.len() >= limits.streams as usize {
            Err(Error::LimitExceeded)
        } else {
            match binding {
                StreamBinding::Tunnel { port, .. } if port != 0 => {
                    let task = tokio::spawn(async move {
                        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
                        connect(TcpStream::connect(address), duration(limits.connect_ms)).await
                    });
                    Ok((None, Endpoint::Connecting(Connect(task))))
                }
                StreamBinding::ForwardControl { port, .. } if port != 0 => {
                    if self
                        .streams
                        .values()
                        .filter(|entry| matches!(entry.endpoint, Endpoint::Listener(_)))
                        .count()
                        >= limits.listeners as usize
                    {
                        Err(Error::LimitExceeded)
                    } else {
                        listen(port, limits.streams)
                            .map(|socket| {
                                (
                                    None,
                                    Endpoint::Listener(Listener {
                                        socket,
                                        next_ticket: 0,
                                        ticket: None,
                                    }),
                                )
                            })
                            .map_err(|error| {
                                if error.kind() == ErrorKind::AddrInUse {
                                    Error::Conflict
                                } else {
                                    Error::Io
                                }
                            })
                    }
                }
                StreamBinding::ForwardConnection { control, event } => {
                    match self.streams.get_mut(&control) {
                        Some(Entry {
                            endpoint: Endpoint::Listener(listener),
                            ..
                        }) => match listener.ticket.take() {
                            Some(Ticket {
                                id: ticket,
                                socket: Some(socket),
                                expires,
                            }) if ticket == event && Instant::now() < expires => {
                                Ok((Some(control), Endpoint::Socket(Socket::new(socket))))
                            }
                            _ => Err(Error::NotFound),
                        },
                        _ => Err(Error::NotFound),
                    }
                }
                _ => Err(Error::InvalidRequest),
            }
        };
        match endpoint {
            Ok((parent, endpoint)) => {
                if !matches!(endpoint, Endpoint::Connecting(_)) {
                    self.ready(id, &endpoint, session, writer).await?;
                }
                self.streams.insert(
                    id,
                    Entry {
                        parent,
                        absolute: Instant::now() + duration(limits.lifetime_ms),
                        endpoint,
                    },
                );
            }
            Err(error) => self.send_abort(id, error, session, writer).await?,
        }
        Ok(())
    }

    async fn ready(
        &self,
        id: u64,
        endpoint: &Endpoint,
        session: &mut Session,
        writer: &mpsc::Sender<Message>,
    ) -> Result<()> {
        emit(session, writer, Message::StreamReady { id }).await?;
        if matches!(endpoint, Endpoint::Socket(_)) {
            emit(
                session,
                writer,
                Message::StreamCredit {
                    id,
                    bytes: self.limits.window_bytes,
                },
            )
            .await?;
        }
        Ok(())
    }

    async fn send_abort(
        &mut self,
        id: u64,
        error: Error,
        session: &mut Session,
        writer: &mpsc::Sender<Message>,
    ) -> Result<()> {
        if self.aborts.len() >= MAX_STREAMS {
            return Err(Fault::Limit);
        }
        emit(session, writer, Message::StreamAbort { id, error }).await?;
        self.aborts
            .insert(id, Instant::now() + Duration::from_secs(10));
        Ok(())
    }

    pub(crate) async fn close(
        &mut self,
        id: u64,
        remote: bool,
        error: Error,
        session: &mut Session,
        writer: &mpsc::Sender<Message>,
    ) -> Result<()> {
        let children: Vec<_> = self
            .streams
            .iter()
            .filter_map(|(&child, entry)| (entry.parent == Some(id)).then_some(child))
            .collect();
        for stream in std::iter::once(id).chain(children) {
            if let Some(entry) = self.streams.remove(&stream) {
                let queued = match &entry.endpoint {
                    Endpoint::Socket(socket) => socket.queue.len() as u32,
                    _ => 0,
                };
                drop(entry);
                if !remote || stream != id {
                    self.send_abort(stream, error, session, writer).await?;
                }
                if queued != 0 {
                    session.consumed(stream, Side::Node, queued)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn tick(
        &mut self,
        session: &mut Session,
        writer: &mpsc::Sender<Message>,
    ) -> Result<()> {
        let now = Instant::now();
        if self.aborts.values().any(|&until| now >= until) {
            return Err(Fault::Deadline);
        }
        let ids: Vec<_> = self.streams.keys().copied().collect();
        for id in ids {
            let Some(mut entry) = self.streams.remove(&id) else {
                continue;
            };
            let mut failure = (now >= entry.absolute).then_some(Error::DeadlineExceeded);
            if failure.is_none() {
                match &mut entry.endpoint {
                    Endpoint::Connecting(connect) if connect.0.is_finished() => {
                        match (&mut connect.0).await {
                            Ok(Ok(socket)) => {
                                entry.endpoint = Endpoint::Socket(Socket::new(socket));
                                self.ready(id, &entry.endpoint, session, writer).await?;
                            }
                            Ok(Err(Fault::Deadline)) => failure = Some(Error::DeadlineExceeded),
                            _ => failure = Some(Error::Io),
                        }
                    }
                    Endpoint::Connecting(_) => {}
                    Endpoint::Socket(socket) => {
                        if now.duration_since(socket.idle) >= duration(self.limits.idle_ms) {
                            failure = Some(Error::DeadlineExceeded);
                        } else {
                            match socket.pump(id, self.limits, session, writer).await {
                                Ok(()) if socket.read_eof && socket.shutdown => continue,
                                Ok(()) => {}
                                Err(Fault::Io) => failure = Some(Error::Io),
                                Err(error) => return Err(error),
                            }
                        }
                    }
                    Endpoint::Listener(listener) => {
                        if let Some(ticket) = &mut listener.ticket {
                            if now >= ticket.expires {
                                ticket.socket = None;
                            }
                        } else if session.send_credit(id) >= CONTROL_EVENT_CREDIT {
                            match listener.socket.accept() {
                                Ok((socket, _)) => {
                                    socket.set_nonblocking(true).map_err(|_| Fault::Io)?;
                                    let socket =
                                        TcpStream::from_std(socket).map_err(|_| Fault::Io)?;
                                    let event = listener.next_ticket;
                                    listener.next_ticket =
                                        event.checked_add(1).ok_or(Fault::Flow)?;
                                    listener.ticket = Some(Ticket {
                                        id: event,
                                        socket: Some(socket),
                                        expires: now + duration(self.limits.accept_ms),
                                    });
                                    emit(
                                        session,
                                        writer,
                                        Message::StreamEvent {
                                            id,
                                            event,
                                            notification: StreamEvent::ForwardConnection,
                                        },
                                    )
                                    .await?;
                                }
                                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                                Err(_) => failure = Some(Error::Io),
                            }
                        }
                    }
                }
            }
            self.streams.insert(id, entry);
            if let Some(error) = failure {
                self.close(id, false, error, session, writer).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn network_connect_timeout_is_distinct_from_refusal() {
        let start = Instant::now();
        let limit = Duration::from_secs(5);
        assert_eq!(
            connect(std::future::pending::<std::io::Result<()>>(), limit).await,
            Err(Fault::Deadline)
        );
        assert_eq!(start.elapsed(), limit);
        assert_eq!(
            connect(
                async { Err::<(), _>(ErrorKind::ConnectionRefused.into()) },
                limit
            )
            .await,
            Err(Fault::Io)
        );
    }
}

#[cfg(all(test, unix))]
mod tcp_tests {
    use super::*;
    use canaveral_agent_protocol::{Binding, VERSION};
    use canaveral_capability::{Advertisement, Limits, NetworkTunnel, Operation, Reply, Request};

    fn session_with_tunnel() -> Session {
        let binding = Binding {
            target: uuid::Uuid::from_u128(1),
            generation: 1,
            session: uuid::Uuid::from_u128(2),
        };
        let mut session = Session::new(Side::Agent, binding.clone()).unwrap();
        session
            .incoming(&Message::Hello {
                versions: vec![VERSION],
                contract_versions: vec![canaveral_capability::VERSION],
                binding: binding.clone(),
            })
            .unwrap();
        session
            .outgoing(&Message::Ready {
                version: VERSION,
                binding,
                advertisement: Advertisement {
                    managed_staging: false,
                    version: canaveral_capability::VERSION,
                    operations: vec![Operation::NetworkTunnel],
                    limits: Limits {
                        network: Some(NetworkLimits::default()),
                        ..Limits::default()
                    },
                },
            })
            .unwrap();
        session
            .incoming(&Message::Request {
                id: 1,
                request: Request::new(
                    Operation::NetworkTunnel,
                    None,
                    NetworkTunnel { port: 1, stream: 1 },
                )
                .unwrap(),
            })
            .unwrap();
        session
            .outgoing(&Message::Reply {
                id: 1,
                reply: Reply::Ok(serde_json::json!({})),
            })
            .unwrap();
        session
            .incoming(&Message::StreamOpen {
                id: 1,
                binding: StreamBinding::Tunnel {
                    request: 1,
                    port: 1,
                },
            })
            .unwrap();
        session.outgoing(&Message::StreamReady { id: 1 }).unwrap();
        session
            .outgoing(&Message::StreamCredit {
                id: 1,
                bytes: CHUNK_BYTES as u32,
            })
            .unwrap();
        session
            .incoming(&Message::StreamCredit {
                id: 1,
                bytes: CHUNK_BYTES as u32,
            })
            .unwrap();
        session
    }

    #[tokio::test]
    async fn tcp_eof_while_guest_writes_are_blocked_can_end_in_io_error() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let service = TcpSocket::new_v4().unwrap();
            service.set_recv_buffer_size(4096).unwrap();
            service
                .bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0).into())
                .unwrap();
            let listener = service.listen(1).unwrap();
            let dial = TcpSocket::new_v4().unwrap();
            dial.set_send_buffer_size(4096).unwrap();
            let (tcp, (mut peer, _)) = tokio::try_join!(
                dial.connect(listener.local_addr().unwrap()),
                listener.accept(),
            )
            .unwrap();

            let payload = vec![42; CHUNK_BYTES];
            let limits = NetworkLimits::default();
            let mut network = Network::new(limits);
            network.streams.insert(
                1,
                Entry {
                    parent: None,
                    absolute: Instant::now() + duration(limits.lifetime_ms),
                    endpoint: Endpoint::Socket(Socket::new(tcp)),
                },
            );
            let mut session = session_with_tunnel();
            let (output, mut frames) = mpsc::channel(8);

            let data = Message::StreamData {
                id: 1,
                offset: 0,
                data: Bytes::new(payload.clone()).unwrap(),
            };
            for message in [data, Message::StreamEnd { id: 1 }] {
                session.incoming(&message).unwrap();
                network
                    .message(message, &mut session, &output)
                    .await
                    .unwrap();
            }
            peer.shutdown().await.unwrap();
            let Endpoint::Socket(socket) = &network.streams.get(&1).unwrap().endpoint else {
                panic!("expected TCP socket");
            };
            socket.tcp.readable().await.unwrap();
            socket.tcp.writable().await.unwrap();
            let mut blocked = false;
            for _ in 0..256 {
                match socket.tcp.try_write(&payload) {
                    Ok(_) => {}
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        blocked = true;
                        break;
                    }
                    Err(error) => panic!("unexpected TCP write error {error}"),
                }
            }
            assert!(blocked, "the loopback TCP send buffer did not fill");
            // No reactor poll occurs between WouldBlock and the pump. The
            // socket remains read-ready for EOF, with its write readiness reset.
            network.tick(&mut session, &output).await.unwrap();
            assert_eq!(frames.recv().await, Some(Message::StreamEnd { id: 1 }));
            assert!(frames.try_recv().is_err());

            // Force the next real TCP write to fail without racing a
            // peer reset against the local kernel's send buffer.
            let Endpoint::Socket(socket) = &mut network.streams.get_mut(&1).unwrap().endpoint
            else {
                panic!("expected TCP socket awaiting a write");
            };
            socket.tcp.shutdown().await.unwrap();
            while frames.is_empty() {
                let Endpoint::Socket(socket) = &network.streams.get(&1).unwrap().endpoint else {
                    panic!("expected TCP socket awaiting a write");
                };
                socket.tcp.writable().await.unwrap();
                network.tick(&mut session, &output).await.unwrap();
            }
            assert_eq!(
                frames.recv().await,
                Some(Message::StreamAbort {
                    id: 1,
                    error: Error::Io
                })
            );
        })
        .await
        .unwrap();
    }
}
