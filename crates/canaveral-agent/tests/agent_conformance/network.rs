use super::*;
use canaveral_capability::conformance::network::{self, Duplex};
use std::collections::VecDeque;
use std::net::Ipv4Addr;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};

// The port-only contract requires handing an ephemeral port to the agent.
static PORT_FIXTURES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Stream<'a, R, W> {
    client: &'a mut Client<R, W>,
    id: u64,
    offset: u64,
    data: VecDeque<Vec<u8>>,
    ended: bool,
    write_drained: bool,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Stream<'_, R, W> {
    async fn receive_frame(&mut self) {
        match self.client.receive().await {
            Message::StreamCredit { id, .. } => assert_eq!(id, self.id),
            Message::StreamData { id, data, .. } => {
                assert_eq!(id, self.id);
                self.data.push_back(data.as_slice().to_vec());
            }
            Message::StreamWriteDrained { id } => {
                assert_eq!(id, self.id);
                self.write_drained = true;
            }
            Message::StreamEnd { id } => {
                assert_eq!(id, self.id);
                self.ended = true;
            }
            message => panic!("unexpected network frame {message:?}"),
        }
    }

    async fn wait_until_write_drains(&mut self) {
        while !self.write_drained {
            self.receive_frame().await;
        }
    }
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Duplex for Stream<'_, R, W> {
    async fn send(&mut self, data: &[u8]) {
        while self.client.session.send_credit(self.id) < data.len() as u32 {
            self.receive_frame().await;
        }
        self.client
            .send(Message::StreamData {
                id: self.id,
                offset: self.offset,
                data: Bytes::new(data.to_vec()).unwrap(),
            })
            .await;
        self.offset += data.len() as u64;
        self.client
            .session
            .consumed(self.id, Side::Node, data.len() as u32)
            .unwrap();
    }

    async fn receive(&mut self) -> Option<Vec<u8>> {
        while self.data.is_empty() && !self.ended {
            self.receive_frame().await;
        }
        let data = self.data.pop_front()?;
        let bytes = data.len() as u32;
        self.client
            .session
            .consumed(self.id, Side::Agent, bytes)
            .unwrap();
        if !self.ended {
            self.client
                .send(Message::StreamCredit { id: self.id, bytes })
                .await;
        }
        Some(data)
    }

    async fn half_close(&mut self) {
        self.client.send(Message::StreamEnd { id: self.id }).await;
    }
}

async fn peer(stream: TcpStream, client_closes_first: bool) {
    let (mut reader, mut writer) = stream.into_split();
    let (received, ()) = tokio::join!(
        async {
            let mut received = vec![0; network::BYTES];
            reader.read_exact(&mut received).await.unwrap();
            received
        },
        async {
            writer.write_all(&network::payload(7)).await.unwrap();
        }
    );
    assert_eq!(
        network::digest(&received),
        network::digest(&network::payload(17))
    );
    if client_closes_first {
        assert_eq!(
            reader.read_u8().await.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        writer.write_all(network::TAIL).await.unwrap();
        writer.shutdown().await.unwrap();
    } else {
        writer.shutdown().await.unwrap();
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).await.unwrap();
        assert_eq!(tail, network::TAIL);
    }
}

async fn listener() -> TcpListener {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
}

async fn tunnel(
    client: &mut Client<impl AsyncRead + Unpin, impl AsyncWrite + Unpin>,
    id: u64,
    port: u16,
) {
    let _: Empty = invoke(
        client,
        Operation::NetworkTunnel,
        None,
        NetworkTunnel { port, stream: id },
    )
    .await
    .unwrap();
    client
        .send(Message::StreamOpen {
            id,
            binding: wire::StreamBinding::Tunnel {
                request: client.last,
                port,
            },
        })
        .await;
}

async fn forward(
    client: &mut Client<impl AsyncRead + Unpin, impl AsyncWrite + Unpin>,
    id: u64,
    port: u16,
) {
    let _: Empty = invoke(
        client,
        Operation::NetworkForward,
        None,
        NetworkForward { port, control: id },
    )
    .await
    .unwrap();
    client
        .send(Message::StreamOpen {
            id,
            binding: wire::StreamBinding::ForwardControl {
                request: client.last,
                port,
            },
        })
        .await;
}

async fn open_listener(
    client: &mut Client<impl AsyncRead + Unpin, impl AsyncWrite + Unpin>,
    next_id: u64,
) -> (u64, std::net::SocketAddr) {
    for id in next_id..next_id + 8 {
        let reserved = listener().await;
        let addr = reserved.local_addr().unwrap();
        drop(reserved);
        forward(client, id, addr.port()).await;
        match client.receive().await {
            Message::StreamReady { id: ready } if ready == id => return (id, addr),
            // The kernel can reuse a port between fixture release and agent bind.
            Message::StreamAbort {
                id: refused,
                error: Error::Conflict,
            } if refused == id => {
                client.send(Message::StreamAborted { id }).await;
            }
            other => panic!("expected listener readiness, got {other:?}"),
        }
    }
    panic!("could not hand an ephemeral port to the listener");
}

async fn refusing_port() -> u16 {
    for _ in 0..8 {
        let reserved = listener().await;
        let addr = reserved.local_addr().unwrap();
        drop(reserved);
        if matches!(
            tokio::time::timeout(Duration::from_millis(200), TcpStream::connect(addr)).await,
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused
        ) {
            return addr.port();
        }
    }
    panic!("no ephemeral port returned TCP connection refused");
}

pub(super) async fn conformance(
    client: &mut Client<impl AsyncRead + Unpin, impl AsyncWrite + Unpin>,
) {
    let _ports = PORT_FIXTURES.lock().await;
    assert!(client.advertisement.supports(Operation::NetworkTunnel));
    assert!(client.advertisement.supports(Operation::NetworkForward));
    assert_eq!(
        client.advertisement.limits.network,
        Some(NetworkLimits::default())
    );

    for (operation, args) in [
        (
            Operation::NetworkTunnel,
            serde_json::json!({"port":0,"stream":1}),
        ),
        (
            Operation::NetworkForward,
            serde_json::json!({"port":0,"control":1}),
        ),
    ] {
        assert_eq!(
            invoke::<Empty>(client, operation, None, args).await,
            Err(Error::InvalidRequest)
        );
    }

    let server = listener().await;
    tunnel(client, 1, server.local_addr().unwrap().port()).await;
    assert_eq!(client.receive().await, Message::StreamReady { id: 1 });
    let accepted = server.accept().await.unwrap().0;
    let guest = tokio::spawn(peer(accepted, true));
    client
        .send(Message::StreamCredit {
            id: 1,
            bytes: 32768,
        })
        .await;
    let mut tunnel_stream = Stream {
        client,
        id: 1,
        offset: 0,
        data: VecDeque::new(),
        ended: false,
        write_drained: false,
    };
    network::duplex(&mut tunnel_stream, true).await;
    tunnel_stream.wait_until_write_drains().await;
    guest.await.unwrap();

    let (control, addr) = open_listener(client, 2).await;
    client
        .send(Message::StreamCredit {
            id: control,
            bytes: wire::CONTROL_EVENT_CREDIT,
        })
        .await;
    let guest = tokio::spawn(peer(TcpStream::connect(addr).await.unwrap(), false));
    let Message::StreamEvent {
        id,
        event,
        notification: wire::StreamEvent::ForwardConnection,
    } = client.receive().await
    else {
        panic!("expected an incoming connection ticket")
    };
    assert_eq!(id, control);
    let stream = control + 1;
    client
        .send(Message::StreamOpen {
            id: stream,
            binding: wire::StreamBinding::ForwardConnection { control, event },
        })
        .await;
    assert_eq!(client.receive().await, Message::StreamReady { id: stream });
    client
        .send(Message::StreamCredit {
            id: stream,
            bytes: 32768,
        })
        .await;
    let mut forwarded = Stream {
        client,
        id: stream,
        offset: 0,
        data: VecDeque::new(),
        ended: false,
        write_drained: false,
    };
    network::duplex(&mut forwarded, false).await;
    forwarded.wait_until_write_drains().await;
    guest.await.unwrap();
    client
        .send(Message::StreamAbort {
            id: control,
            error: Error::Cancelled,
        })
        .await;
    assert_eq!(
        client.receive().await,
        Message::StreamAborted { id: control }
    );

    let refused = stream + 1;
    tunnel(client, refused, refusing_port().await).await;
    assert_eq!(
        client.receive().await,
        Message::StreamAbort {
            id: refused,
            error: Error::Io
        }
    );
    client.send(Message::StreamAborted { id: refused }).await;
}

#[tokio::test]
async fn network_refuses_caller_selected_addresses() {
    let root = workspace();
    let (mut client, task) = memory(agent(root.path(), Limits::default()), binding()).await;
    for (operation, stream_key) in [
        (Operation::NetworkTunnel, "stream"),
        (Operation::NetworkForward, "control"),
    ] {
        for (key, address) in [
            ("address", "127.0.0.2"),
            ("address", "::1"),
            ("address", "::ffff:127.0.0.1"),
            ("host", "refused.invalid"),
            ("redirect", "tcp://127.0.0.2:30000"),
            ("transport", "udp"),
        ] {
            let mut args = serde_json::json!({"port": 30000});
            args[stream_key] = 1.into();
            args[key] = address.into();
            assert_eq!(
                invoke::<Empty>(&mut client, operation, None, args).await,
                Err(Error::InvalidRequest)
            );
        }
    }
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn network_window_stalls_only_the_uncredited_stream() {
    let _ports = PORT_FIXTURES.lock().await;
    let root = workspace();
    let (mut client, task) = memory(agent(root.path(), Limits::default()), binding()).await;
    let service = listener().await;
    let port = service.local_addr().unwrap().port();
    tunnel(&mut client, 1, port).await;
    assert_eq!(client.receive().await, Message::StreamReady { id: 1 });
    assert_eq!(
        client.receive().await,
        Message::StreamCredit {
            id: 1,
            bytes: 32768
        }
    );
    let mut slow = service.accept().await.unwrap().0;
    let window = 32768u32;
    client
        .send(Message::StreamCredit {
            id: 1,
            bytes: window,
        })
        .await;
    let fast_writer = tokio::spawn(async move { slow.write_all(&vec![5; 8 * 1024 * 1024]).await });
    let mut withheld = 0;
    while withheld < window {
        let Message::StreamData {
            id: 1,
            offset,
            data,
        } = client.receive().await
        else {
            panic!("expected data on the slow stream");
        };
        assert_eq!(offset, u64::from(withheld));
        withheld += data.as_slice().len() as u32;
    }
    assert_eq!(withheld, window);
    assert!(!fast_writer.is_finished());

    tunnel(&mut client, 2, port).await;
    assert_eq!(client.receive().await, Message::StreamReady { id: 2 });
    assert_eq!(
        client.receive().await,
        Message::StreamCredit {
            id: 2,
            bytes: 32768
        }
    );
    let mut fast = service.accept().await.unwrap().0;
    let mut duplex = Stream {
        client: &mut client,
        id: 2,
        offset: 0,
        data: VecDeque::new(),
        ended: false,
        write_drained: false,
    };
    duplex
        .client
        .send(Message::StreamCredit {
            id: 2,
            bytes: 32768,
        })
        .await;
    duplex.send(b"independent").await;
    let mut bytes = [0; 11];
    tokio::time::timeout(OBSERVE, fast.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&bytes, b"independent");
    fast.write_all(&bytes).await.unwrap();
    let echoed = duplex.receive().await.unwrap();
    assert_eq!(echoed, bytes);

    client.session.consumed(1, Side::Agent, 1).unwrap();
    client.send(Message::StreamCredit { id: 1, bytes: 1 }).await;
    loop {
        match client.receive().await {
            Message::StreamData {
                id: 1,
                offset,
                data,
            } => {
                assert_eq!(offset, u64::from(window));
                assert_eq!(data.as_slice(), [5]);
                break;
            }
            Message::StreamCredit { id: 2, .. } => {}
            other => panic!("unexpected frame {other:?}"),
        }
    }
    client.progress().await;
    drop(client);
    task.await.unwrap();
    assert!(tokio::time::timeout(OBSERVE, fast_writer)
        .await
        .unwrap()
        .unwrap()
        .is_err());
}

#[tokio::test]
async fn network_listener_and_channel_stream_bounds() {
    let _ports = PORT_FIXTURES.lock().await;
    tokio::time::timeout(OBSERVE, async {
        let root = workspace();
        let (mut client, task) = memory(agent(root.path(), Limits::default()), binding()).await;
        let mut listeners = Vec::new();
        let mut next = 1;
        for _ in 0..4 {
            let (id, addr) = open_listener(&mut client, next).await;
            listeners.push(addr);
            next = id + 1;
        }
        let reserved = listener().await;
        let port = reserved.local_addr().unwrap().port();
        drop(reserved);
        forward(&mut client, next, port).await;
        assert_eq!(
            client.receive().await,
            Message::StreamAbort {
                id: next,
                error: Error::LimitExceeded
            }
        );
        client.send(Message::StreamAborted { id: next }).await;
        let service = listener().await;
        let port = service.local_addr().unwrap().port();
        let mut peers = Vec::new();
        for id in next + 1..=next + 12 {
            tunnel(&mut client, id, port).await;
            assert_eq!(client.receive().await, Message::StreamReady { id });
            assert_eq!(
                client.receive().await,
                Message::StreamCredit { id, bytes: 32768 }
            );
            peers.push(service.accept().await.unwrap().0);
        }
        let excessive = Message::Request {
            id: client.last + 1,
            request: Request::new(
                Operation::NetworkTunnel,
                None,
                NetworkTunnel {
                    port,
                    stream: next + 13,
                },
            )
            .unwrap(),
        };
        assert_eq!(client.session.outgoing(&excessive), Err(Fault::Limit));
        drop(client);
        task.await.unwrap();
        for mut peer in peers {
            assert_eq!(peer.read(&mut [0u8; 1]).await.unwrap(), 0);
        }
        for addr in listeners {
            assert!(TcpListener::bind(addr).await.is_ok());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn network_tickets_idle_and_absolute_lifetimes() {
    let _ports = PORT_FIXTURES.lock().await;
    let root = workspace();
    let network = NetworkLimits {
        connect_ms: 100,
        accept_ms: 150,
        idle_ms: 250,
        lifetime_ms: 2000,
        ..NetworkLimits::default()
    };
    let limits = Limits {
        network: Some(network),
        ..Limits::default()
    };
    let (mut client, task) = memory(agent(root.path(), limits), binding()).await;
    assert_eq!(client.advertisement.limits.network, Some(network));

    let service = listener().await;
    tunnel(&mut client, 1, service.local_addr().unwrap().port()).await;
    assert_eq!(client.receive().await, Message::StreamReady { id: 1 });
    assert_eq!(
        client.receive().await,
        Message::StreamCredit {
            id: 1,
            bytes: 32768
        }
    );
    let mut peer = service.accept().await.unwrap().0;
    tokio::time::pause();
    let idle_start = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_millis(251)).await;
    assert_eq!(
        client.receive().await,
        Message::StreamAbort {
            id: 1,
            error: Error::DeadlineExceeded
        }
    );
    assert!(
        idle_start.elapsed() < Duration::from_millis(500),
        "idle deadline waited for the absolute lifetime"
    );
    client.send(Message::StreamAborted { id: 1 }).await;
    tokio::time::resume();
    assert_eq!(peer.read(&mut [0u8; 1]).await.unwrap(), 0);

    let (control, addr) = open_listener(&mut client, 2).await;
    client
        .send(Message::StreamCredit {
            id: control,
            bytes: wire::CONTROL_EVENT_CREDIT,
        })
        .await;
    let mut first = TcpStream::connect(addr).await.unwrap();
    let Message::StreamEvent { id, event, .. } = client.receive().await else {
        panic!("ticket missing")
    };
    assert_eq!(id, control);
    let expired = control + 1;
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(151)).await;
    assert_eq!(
        tokio::time::timeout(Duration::from_millis(100), first.read(&mut [0u8; 1]))
            .await
            .unwrap()
            .unwrap(),
        0,
    );
    client
        .send(Message::StreamOpen {
            id: expired,
            binding: wire::StreamBinding::ForwardConnection { control, event },
        })
        .await;
    assert_eq!(
        client.receive().await,
        Message::StreamAbort {
            id: expired,
            error: Error::NotFound
        }
    );
    client.send(Message::StreamAborted { id: expired }).await;
    tokio::time::resume();

    client
        .send(Message::StreamCredit {
            id: control,
            bytes: wire::CONTROL_EVENT_CREDIT,
        })
        .await;
    let mut second = TcpStream::connect(addr).await.unwrap();
    let Message::StreamEvent {
        id, event: next, ..
    } = client.receive().await
    else {
        panic!("next ticket missing")
    };
    assert_eq!(id, control);
    assert!(next > event);
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(2001)).await;
    assert_eq!(
        client.receive().await,
        Message::StreamAbort {
            id: control,
            error: Error::DeadlineExceeded
        }
    );
    client.send(Message::StreamAborted { id: control }).await;
    tokio::time::resume();
    assert_eq!(second.read(&mut [0u8; 1]).await.unwrap(), 0);
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn queued_file_request_dispatches_during_network_burst() {
    let _ports = PORT_FIXTURES.lock().await;
    let root = workspace();
    let (mut client, task) = memory(agent(root.path(), Limits::default()), binding()).await;
    let service = listener().await;
    tunnel(&mut client, 1, service.local_addr().unwrap().port()).await;
    assert_eq!(client.receive().await, Message::StreamReady { id: 1 });
    assert!(matches!(
        client.receive().await,
        Message::StreamCredit { id: 1, .. }
    ));
    let _peer = service.accept().await.unwrap().0;
    let id = client.last + 1;
    let request = Message::Request {
        id,
        request: Request::new(
            Operation::FilesWrite,
            Some(1),
            Write {
                path: "dispatch-proof".into(),
                data: Bytes::new(vec![42]).unwrap(),
                replace: false,
                mode: 0o600,
            },
        )
        .unwrap(),
    };
    let messages = std::iter::once(request)
        .chain((0..8).map(|offset| Message::StreamData {
            id: 1,
            offset,
            data: Bytes::new(vec![42]).unwrap(),
        }))
        .chain([Message::Cancel { id }]);
    let mut batch = Vec::new();
    for message in messages {
        client.session.outgoing(&message).unwrap();
        batch.extend(wire::encode(&message).unwrap());
    }
    client.session.consumed(1, Side::Node, 8).unwrap();
    client.writer.write_all(&batch).await.unwrap();
    loop {
        match client.receive().await {
            Message::Reply {
                id: reply,
                reply: Reply::Ok(_),
            } if reply == id => break,
            Message::StreamCredit { id: 1, .. } => {}
            other => panic!("file request failed during the burst: {other:?}"),
        }
    }
    assert_eq!(
        std::fs::read(root.path().join("dispatch-proof")).unwrap(),
        [42]
    );
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn channel_eof_closes_tcp_with_blocked_protocol_output() {
    let _ports = PORT_FIXTURES.lock().await;
    let depth = wire::MAX_PENDING + wire::MAX_STREAMS * 3;
    // One partial Pong parks the request loop on its write. The input queue
    // takes `depth` more frames; then the reader either sees EOF or stalls.
    for (pings, expected) in [
        (depth + 1, Fault::Disconnected),
        (depth + 2, Fault::Deadline),
    ] {
        let root = workspace();
        let (mut client, task) = memory_with_buffer(
            agent(root.path(), Limits::default()),
            binding(),
            1,
            expected,
        )
        .await;
        let service = listener().await;
        tunnel(&mut client, 1, service.local_addr().unwrap().port()).await;
        assert_eq!(client.receive().await, Message::StreamReady { id: 1 });
        assert!(matches!(
            client.receive().await,
            Message::StreamCredit { id: 1, .. }
        ));
        let (mut peer, _) = service.accept().await.unwrap();

        // In the second case the input queue overflows while the link stays
        // open, and the stall bound closes the channel.
        let batch: Vec<_> = (1..=pings as u64)
            .flat_map(|nonce| wire::encode(&Message::Ping { nonce }).unwrap())
            .collect();
        tokio::time::timeout(Duration::from_secs(3), async {
            client.writer.write_all(&batch).await.unwrap();
            if expected == Fault::Disconnected {
                client.writer.shutdown().await.unwrap();
            }
            assert_eq!(peer.read(&mut [0u8; 1]).await.unwrap(), 0);
            task.await.unwrap();
        })
        .await
        .expect("guest socket did not close while protocol output was blocked");
    }
}
