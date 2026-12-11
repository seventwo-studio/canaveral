use canaveral_agent_protocol::*;
use canaveral_capability::{
    Advertisement, Bytes, ContractVersion, Error, Limits, Manifest, Operation, Reply, Request,
    TransferId,
};
use serde_json::json;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};
use uuid::Uuid;

type Driver = NodeDriver<ReadHalf<DuplexStream>, WriteHalf<DuplexStream>>;

fn binding() -> Binding {
    Binding {
        target: Uuid::from_u128(1),
        generation: 1,
        session: Uuid::from_u128(2),
    }
}

fn offer(version: u16) -> Advertisement {
    Advertisement {
        managed_staging: false,
        version,
        operations: vec![Operation::FilesDownload],
        limits: Limits::default(),
    }
}

async fn connect(policy: Deadlines) -> (Driver, DuplexStream) {
    let (node, mut peer) = tokio::io::duplex(MAX_FRAME_BYTES);
    let (reader, writer) = tokio::io::split(node);
    let (node, ()) = tokio::join!(
        NodeDriver::connect(reader, writer, binding(), vec![1], policy),
        async {
            assert!(matches!(
                receive(&mut peer, IO_TIMEOUT).await.unwrap(),
                Message::Hello { .. }
            ));
            send(
                &mut peer,
                &Message::Ready {
                    version: VERSION,
                    binding: binding(),
                    advertisement: offer(1),
                },
                IO_TIMEOUT,
            )
            .await
            .unwrap();
        }
    );
    (node.unwrap(), peer)
}

fn request(id: u64) -> Message {
    Message::Request {
        id,
        request: Request::new(
            Operation::FilesDownload,
            Some(id),
            canaveral_capability::Download::Close(TransferId { transfer: id }),
        )
        .unwrap(),
    }
}

fn transfer(id: u64, source: Side, manifest: Option<Manifest>) -> Message {
    Message::StreamOpen {
        id,
        binding: StreamBinding::Transfer {
            transfer: id,
            source,
            manifest,
        },
    }
}

fn tunnel(id: u64) -> Message {
    Message::StreamOpen {
        id,
        binding: StreamBinding::Tunnel {
            request: id,
            port: 443,
        },
    }
}

async fn open_tunnel(driver: &mut Driver, peer: &mut DuplexStream, id: u64) {
    let request = Message::Request {
        id,
        request: Request::new(
            Operation::NetworkTunnel,
            None,
            canaveral_capability::NetworkTunnel {
                port: 443,
                stream: id,
            },
        )
        .unwrap(),
    };
    driver.send(request.clone()).await.unwrap();
    assert_eq!(receive(peer, IO_TIMEOUT).await.unwrap(), request);
    let reply = Message::Reply {
        id,
        reply: Reply::Ok(json!({})),
    };
    send(peer, &reply, IO_TIMEOUT).await.unwrap();
    assert_eq!(driver.next().await.unwrap(), reply);
    driver.send(tunnel(id)).await.unwrap();
    assert_eq!(receive(peer, IO_TIMEOUT).await.unwrap(), tunnel(id));
}

#[tokio::test(start_paused = true)]
async fn unanswered_requests_cancel_then_close_despite_heartbeats() {
    let (mut driver, mut peer) = connect(Deadlines {
        request: Duration::from_secs(2),
        cancellation_grace: Duration::from_secs(1),
        ..Deadlines::default()
    })
    .await;
    for id in 1..=MAX_PENDING as u64 {
        driver.send(request(id)).await.unwrap();
        assert_eq!(receive(&mut peer, IO_TIMEOUT).await.unwrap(), request(id));
    }
    let (closed, ()) = tokio::join!(driver.next(), async {
        send(&mut peer, &Message::Ping { nonce: 1 }, IO_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(
            receive(&mut peer, IO_TIMEOUT).await.unwrap(),
            Message::Pong { nonce: 1 }
        );
        for id in 1..=MAX_PENDING as u64 {
            assert_eq!(
                receive(&mut peer, IO_TIMEOUT).await.unwrap(),
                Message::Cancel { id }
            );
        }
        send(&mut peer, &Message::Ping { nonce: 2 }, IO_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(
            receive(&mut peer, IO_TIMEOUT).await.unwrap(),
            Message::Pong { nonce: 2 }
        );
        assert_eq!(
            receive(&mut peer, IO_TIMEOUT).await,
            Err(Fault::Disconnected)
        );
    });
    assert_eq!(
        closed,
        Err(Fault::PeerDeadline(DeadlineKind::CancellationGrace))
    );
    assert_eq!(driver.next().await, Err(Fault::Disconnected));
}

#[tokio::test(start_paused = true)]
async fn cancellation_grace_accepts_reply_and_releases_slot() {
    let (mut driver, mut peer) = connect(Deadlines {
        request: Duration::from_secs(1),
        ..Deadlines::default()
    })
    .await;
    driver.send(request(1)).await.unwrap();
    assert_eq!(receive(&mut peer, IO_TIMEOUT).await.unwrap(), request(1));
    let reply = Message::Reply {
        id: 1,
        reply: Reply::Error(Error::Cancelled),
    };
    let (received, ()) = tokio::join!(driver.next(), async {
        assert_eq!(
            receive(&mut peer, IO_TIMEOUT).await.unwrap(),
            Message::Cancel { id: 1 }
        );
        send(&mut peer, &reply, IO_TIMEOUT).await.unwrap();
    });
    assert_eq!(received.unwrap(), reply);
    driver.send(request(2)).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn stream_ready_credit_and_lifetime_are_independent() {
    let policy = Deadlines {
        stream_ready: Duration::from_secs(1),
        stream_credit: Duration::from_secs(1),
        stream_data: Duration::from_secs(1),
        network_lifetime: Duration::from_secs(3),
        terminal_lifetime: Duration::from_secs(3),
        ..Deadlines::default()
    };
    let (mut driver, mut peer) = connect(policy.clone()).await;
    open_tunnel(&mut driver, &mut peer, 1).await;
    assert_eq!(
        driver.next().await,
        Err(Fault::PeerDeadline(DeadlineKind::StreamReady))
    );

    for reason in [
        DeadlineKind::StreamCredit,
        DeadlineKind::StreamData,
        DeadlineKind::StreamLifetime,
    ] {
        let (mut driver, mut peer) = connect(policy.clone()).await;
        if reason == DeadlineKind::StreamCredit {
            driver.send(transfer(1, Side::Node, None)).await.unwrap();
            receive(&mut peer, IO_TIMEOUT).await.unwrap();
        } else {
            driver
                .send(Message::StreamOpen {
                    id: 1,
                    binding: StreamBinding::Terminal {
                        terminal: canaveral_capability::TerminalRead {
                            session: 7,
                            cursor: 0,
                        },
                    },
                })
                .await
                .unwrap();
            receive(&mut peer, IO_TIMEOUT).await.unwrap();
        }
        send(&mut peer, &Message::StreamReady { id: 1 }, IO_TIMEOUT)
            .await
            .unwrap();
        driver.next().await.unwrap();
        if reason == DeadlineKind::StreamData {
            driver
                .send(Message::StreamCredit { id: 1, bytes: 4 })
                .await
                .unwrap();
            receive(&mut peer, IO_TIMEOUT).await.unwrap();
        }
        driver.send(request(2)).await.unwrap();
        assert_eq!(receive(&mut peer, IO_TIMEOUT).await.unwrap(), request(2));
        assert!(
            matches!(driver.next_with(std::future::pending()).await.unwrap(),
            DriverEvent::StreamExpired { id: 1, reason: actual } if actual == reason)
        );
        assert_eq!(
            receive(&mut peer, IO_TIMEOUT).await.unwrap(),
            Message::StreamAbort {
                id: 1,
                error: Error::DeadlineExceeded
            }
        );
        if reason == DeadlineKind::StreamData {
            // The producer can have data in flight before seeing Abort.
            send(
                &mut peer,
                &Message::StreamData {
                    id: 1,
                    offset: 0,
                    data: Bytes::new(vec![1]).unwrap(),
                },
                IO_TIMEOUT,
            )
            .await
            .unwrap();
        }
        send(&mut peer, &Message::StreamAborted { id: 1 }, IO_TIMEOUT)
            .await
            .unwrap();
        let reply = Message::Reply {
            id: 2,
            reply: Reply::Ok(json!({})),
        };
        send(&mut peer, &reply, IO_TIMEOUT).await.unwrap();
        assert_eq!(driver.next().await.unwrap(), reply);
    }
}

#[tokio::test]
async fn driver_faults_close_peer_and_reject_malformed_results_and_uploads() {
    let (mut driver, mut peer) = connect(Deadlines::default()).await;
    peer.write_all(&((MAX_FRAME_BYTES + 1) as u32).to_be_bytes())
        .await
        .unwrap();
    assert_eq!(driver.next().await, Err(Fault::FrameSize));
    assert_eq!(
        receive(&mut peer, IO_TIMEOUT).await,
        Err(Fault::Disconnected)
    );
    for (correlated, reply, fault) in [
        (false, Reply::Error(Error::NotFound), Fault::Unexpected),
        (true, Reply::Ok(json!({"invalid":true})), Fault::PeerReply),
        (true, Reply::Error(Error::Unknown), Fault::PeerReply),
    ] {
        let (mut driver, mut peer) = connect(Deadlines::default()).await;
        if correlated {
            driver.send(request(1)).await.unwrap();
        }
        send(&mut peer, &Message::Reply { id: 1, reply }, IO_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(driver.next().await, Err(fault));
    }

    let (mut driver, mut peer) = connect(Deadlines::default()).await;
    driver
        .send(transfer(1, Side::Agent, Some(Manifest::of(b"abc"))))
        .await
        .unwrap();
    send(&mut peer, &Message::StreamReady { id: 1 }, IO_TIMEOUT)
        .await
        .unwrap();
    driver.next().await.unwrap();
    driver
        .send(Message::StreamCredit { id: 1, bytes: 3 })
        .await
        .unwrap();
    send(
        &mut peer,
        &Message::StreamData {
            id: 1,
            offset: 0,
            data: Bytes::new(b"xyz".to_vec()).unwrap(),
        },
        IO_TIMEOUT,
    )
    .await
    .unwrap();
    driver.next().await.unwrap();
    send(&mut peer, &Message::StreamEnd { id: 1 }, IO_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(driver.next().await, Err(Fault::Integrity));
}

#[tokio::test]
async fn network_has_independent_directions_and_half_closes() {
    let (mut driver, mut peer) = connect(Deadlines::default()).await;
    open_tunnel(&mut driver, &mut peer, 1).await;
    send(&mut peer, &Message::StreamReady { id: 1 }, IO_TIMEOUT)
        .await
        .unwrap();
    driver.next().await.unwrap();
    let grant = Message::StreamCredit { id: 1, bytes: 4 };
    send(&mut peer, &grant, IO_TIMEOUT).await.unwrap();
    driver.next().await.unwrap();
    driver.send(grant).await.unwrap();
    let data = Message::StreamData {
        id: 1,
        offset: 0,
        data: Bytes::new(b"abcd".to_vec()).unwrap(),
    };
    driver.send(data.clone()).await.unwrap();
    driver.send(Message::StreamEnd { id: 1 }).await.unwrap();
    send(&mut peer, &data, IO_TIMEOUT).await.unwrap();
    assert_eq!(driver.next().await.unwrap(), data);
    driver.consumed(1, Side::Agent, 4).unwrap();
    send(&mut peer, &Message::StreamEnd { id: 1 }, IO_TIMEOUT)
        .await
        .unwrap();
    driver.next().await.unwrap();
    assert!(driver.has_stream(1));

    let ack = Message::StreamWriteDrained { id: 1 };
    send(&mut peer, &ack, IO_TIMEOUT).await.unwrap();
    assert_eq!(driver.next().await.unwrap(), ack);
    assert!(!driver.has_stream(1));
}

/// A network stream closed in both directions on the wire while the node
/// still holds unread bytes is kept only for that accounting. It is no
/// longer admitted, so it cannot be aborted; consuming the bytes retires it.
#[tokio::test]
async fn closed_stream_with_unread_bytes_is_not_admitted() {
    let (mut driver, mut peer) = connect(Deadlines::default()).await;
    open_tunnel(&mut driver, &mut peer, 1).await;
    send(&mut peer, &Message::StreamReady { id: 1 }, IO_TIMEOUT)
        .await
        .unwrap();
    driver.next().await.unwrap();
    driver
        .send(Message::StreamCredit { id: 1, bytes: 4 })
        .await
        .unwrap();
    assert!(driver.stream_admitted(1));
    let data = Message::StreamData {
        id: 1,
        offset: 0,
        data: Bytes::new(b"abcd".to_vec()).unwrap(),
    };
    send(&mut peer, &data, IO_TIMEOUT).await.unwrap();
    assert_eq!(driver.next().await.unwrap(), data);
    let end = Message::StreamEnd { id: 1 };
    send(&mut peer, &end, IO_TIMEOUT).await.unwrap();
    assert_eq!(driver.next().await.unwrap(), end);
    driver.send(Message::StreamEnd { id: 1 }).await.unwrap();
    let drained = Message::StreamWriteDrained { id: 1 };
    send(&mut peer, &drained, IO_TIMEOUT).await.unwrap();
    assert_eq!(driver.next().await.unwrap(), drained);

    assert!(driver.has_stream(1));
    assert!(!driver.stream_admitted(1));
    // The session refuses the abort locally, before any byte is written.
    assert_eq!(
        driver
            .send(Message::StreamAbort {
                id: 1,
                error: Error::Cancelled,
            })
            .await,
        Err(Fault::Unexpected)
    );
    driver.consumed(1, Side::Agent, 4).unwrap();
    assert!(!driver.has_stream(1));
}

#[test]
fn handshake_offers_and_accepts_only_implemented_contract_versions() {
    let newer = Message::Hello {
        versions: vec![VERSION],
        contract_versions: vec![2, 1],
        binding: binding(),
    };
    // A node cannot offer a contract version it does not implement.
    let mut node = Session::new(Side::Node, binding()).unwrap();
    assert_eq!(node.outgoing(&newer), Err(Fault::Version));
    assert!(!node.active());

    // An agent may hear a newer node's offer, but selects only a version it
    // implements, and the selected version decides validation.
    let mut agent = Session::new(Side::Agent, binding()).unwrap();
    agent.incoming(&newer).unwrap();
    let ready = |version| Message::Ready {
        version: VERSION,
        binding: binding(),
        advertisement: offer(version),
    };
    assert_eq!(agent.outgoing(&ready(2)), Err(Fault::Version));
    agent.outgoing(&ready(1)).unwrap();
    assert_eq!(agent.contract_version(), Some(ContractVersion::V1));

    let current = Message::Hello {
        versions: vec![VERSION],
        contract_versions: vec![1],
        binding: binding(),
    };
    for unoffered in [2, 3, 0] {
        let mut node = Session::new(Side::Node, binding()).unwrap();
        node.outgoing(&current).unwrap();
        assert_eq!(node.incoming(&ready(unoffered)), Err(Fault::Version));
    }
    assert!(serde_json::from_value::<Message>(
        json!({"type":"ping","nonce":1,"v2_only_field":true})
    )
    .is_err());

    let mut node = Session::new(Side::Node, binding()).unwrap();
    node.outgoing(&current).unwrap();
    node.incoming(&ready(1)).unwrap();
    assert_eq!(node.contract_version(), Some(ContractVersion::V1));
    let Message::Request { mut request, .. } = request(1) else {
        unreachable!()
    };
    request.version = 2;
    assert_eq!(
        node.outgoing(&Message::Request { id: 1, request }),
        Err(Fault::Version)
    );
    node.outgoing(&transfer(1, Side::Agent, None)).unwrap();
    assert_eq!(
        node.incoming(&Message::StreamAbort {
            id: 1,
            error: Error::Unknown
        }),
        Err(Fault::PeerReply)
    );
}

#[tokio::test]
async fn driver_refuses_an_agent_selecting_frame_v1() {
    let (node, mut peer) = tokio::io::duplex(8192);
    let (reader, writer) = tokio::io::split(node);
    let predecessor = async {
        let hello = receive(&mut peer, IO_TIMEOUT).await.unwrap();
        assert!(matches!(hello, Message::Hello { versions, .. } if !versions.contains(&1)));
        send(
            &mut peer,
            &Message::Ready {
                version: 1,
                binding: binding(),
                advertisement: offer(1),
            },
            IO_TIMEOUT,
        )
        .await
        .unwrap();
    };
    let (driver, ()) = tokio::join!(
        NodeDriver::connect(reader, writer, binding(), vec![1], Deadlines::default()),
        predecessor,
    );
    assert!(matches!(driver, Err(Fault::Version)));
}

#[tokio::test]
async fn driver_refuses_to_offer_unimplemented_contract_versions() {
    let (node, _agent) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(node);
    assert!(matches!(
        NodeDriver::connect(read, write, binding(), vec![2, 1], Deadlines::default()).await,
        Err(Fault::Version)
    ));
}

#[tokio::test(start_paused = true)]
async fn slow_reader_and_credit_flood_reach_driver_faults() {
    let (mut driver, mut peer) = connect(Deadlines::default()).await;
    open_tunnel(&mut driver, &mut peer, 1).await;
    send(&mut peer, &Message::StreamReady { id: 1 }, IO_TIMEOUT)
        .await
        .unwrap();
    driver.next().await.unwrap();
    send(
        &mut peer,
        &Message::StreamCredit {
            id: 1,
            bytes: MAX_STREAM_CREDIT + 1,
        },
        IO_TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(driver.next().await, Err(Fault::Flow));

    let (node, mut peer) = tokio::io::duplex(16);
    let (reader, writer) = tokio::io::split(node);
    let (driver, ()) = tokio::join!(
        NodeDriver::connect(reader, writer, binding(), vec![1], Deadlines::default()),
        async {
            receive(&mut peer, IO_TIMEOUT).await.unwrap();
            send(
                &mut peer,
                &Message::Ready {
                    version: VERSION,
                    binding: binding(),
                    advertisement: offer(1),
                },
                IO_TIMEOUT,
            )
            .await
            .unwrap();
        }
    );
    let mut driver = driver.unwrap();
    let mut req = request(1);
    let Message::Request { request, .. } = &mut req else {
        unreachable!()
    };
    request.arguments = json!({"blob":"x".repeat(8192)});
    assert!(matches!(
        driver.send(req).await,
        Err(Fault::Deadline | Fault::PeerDeadline(DeadlineKind::RequestCancel))
    ));
    assert_eq!(driver.next().await, Err(Fault::Disconnected));
}

#[tokio::test]
async fn driver_interleaves_outbound_work_with_a_partial_incoming_frame() {
    let (mut driver, mut peer) = connect(Deadlines::default()).await;
    driver.send(request(1)).await.unwrap();
    receive(&mut peer, IO_TIMEOUT).await.unwrap();
    let reply = Message::Reply {
        id: 1,
        reply: Reply::Ok(json!({})),
    };
    let frame = encode(&reply).unwrap();
    peer.write_all(&frame[..5]).await.unwrap();
    // An event release gives the reader a chance to acquire the partial frame
    // before submitting local outbound work.
    let outbound = async {
        tokio::task::yield_now().await;
        Message::Ping { nonce: 5 }
    };
    assert!(matches!(
        driver.next_with(outbound).await.unwrap(),
        DriverEvent::Sent
    ));
    assert_eq!(
        receive(&mut peer, IO_TIMEOUT).await.unwrap(),
        Message::Ping { nonce: 5 }
    );
    peer.write_all(&frame[5..]).await.unwrap();
    assert_eq!(driver.next().await.unwrap(), reply);
}

#[tokio::test(start_paused = true)]
async fn local_refusals_and_duplicate_cancel_keep_the_driver_connected() {
    let (mut driver, mut peer) = connect(Deadlines {
        request: Duration::from_secs(2),
        ..Deadlines::default()
    })
    .await;
    for id in 1..=MAX_PENDING as u64 {
        driver.send(request(id)).await.unwrap();
        receive(&mut peer, IO_TIMEOUT).await.unwrap();
    }
    let next = MAX_PENDING as u64 + 1;
    assert_eq!(driver.pending_capacity(), 0);
    assert_eq!(driver.send(request(next)).await, Err(Fault::Limit));
    assert!(matches!(
        driver
            .next_with(std::future::ready(request(next)))
            .await
            .unwrap(),
        DriverEvent::Refused(Fault::Limit)
    ));
    let (event, ()) = tokio::join!(driver.next(), async {
        for id in 1..=MAX_PENDING as u64 {
            assert_eq!(
                receive(&mut peer, IO_TIMEOUT).await.unwrap(),
                Message::Cancel { id }
            );
        }
        send(
            &mut peer,
            &Message::Reply {
                id: 2,
                reply: Reply::Error(Error::Cancelled),
            },
            IO_TIMEOUT,
        )
        .await
        .unwrap();
    });
    assert!(matches!(event, Ok(Message::Reply { id: 2, .. })));
    assert_eq!(driver.pending_capacity(), 1);
    driver.send(Message::Cancel { id: 1 }).await.unwrap();
    driver.send(request(next)).await.unwrap();
    assert_eq!(receive(&mut peer, IO_TIMEOUT).await.unwrap(), request(next));
}

#[tokio::test(start_paused = true)]
async fn keepalive_and_first_byte_idle_have_distinct_deadlines() {
    let (mut driver, mut peer) = connect(Deadlines::default()).await;
    let start = tokio::time::Instant::now();
    for index in 1..=4 {
        let (reply, ()) = tokio::join!(driver.next(), async {
            let now = tokio::time::Instant::now();
            let Message::Ping { nonce } = receive(&mut peer, IO_TIMEOUT).await.unwrap() else {
                panic!("expected heartbeat")
            };
            assert!(now.elapsed() >= KEEPALIVE_INTERVAL - Duration::from_millis(1));
            send(&mut peer, &Message::Pong { nonce }, IO_TIMEOUT)
                .await
                .unwrap();
        });
        assert!(matches!(reply, Ok(Message::Pong { .. })));
        assert!(start.elapsed() >= KEEPALIVE_INTERVAL * index);
    }
    assert_eq!(driver.next().await, Err(Fault::Idle));

    let (mut driver, mut peer) = connect(Deadlines::default()).await;
    peer.write_all(&[0, 0, 0, 42, b'{']).await.unwrap();
    assert_eq!(driver.next().await, Err(Fault::Deadline));

    let (_peer, mut reader) = tokio::io::duplex(16);
    assert_eq!(
        receive_active(&mut reader, tokio::time::Instant::now()).await,
        Err(Fault::Idle)
    );
}

#[tokio::test(start_paused = true)]
async fn streaming_peer_must_ack_abort_after_data_starvation() {
    let (mut driver, mut peer) = connect(Deadlines {
        stream_data: Duration::from_secs(2),
        stream_abort_ack: Duration::from_secs(3),
        ..Deadlines::default()
    })
    .await;
    driver.send(transfer(1, Side::Agent, None)).await.unwrap();
    receive(&mut peer, IO_TIMEOUT).await.unwrap();
    send(&mut peer, &Message::StreamReady { id: 1 }, IO_TIMEOUT)
        .await
        .unwrap();
    driver.next().await.unwrap();
    driver
        .send(Message::StreamCredit { id: 1, bytes: 4 })
        .await
        .unwrap();
    receive(&mut peer, IO_TIMEOUT).await.unwrap();
    let (event, ()) = tokio::join!(driver.next_with(std::future::pending()), async {
        tokio::time::advance(Duration::from_secs(1)).await;
        send(&mut peer, &Message::Ping { nonce: 42 }, IO_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(
            receive(&mut peer, IO_TIMEOUT).await.unwrap(),
            Message::Pong { nonce: 42 }
        );
    });
    assert!(matches!(
        event.unwrap(),
        DriverEvent::StreamExpired {
            id: 1,
            reason: DeadlineKind::StreamData
        }
    ));
    assert_eq!(
        receive(&mut peer, IO_TIMEOUT).await.unwrap(),
        Message::StreamAbort {
            id: 1,
            error: Error::DeadlineExceeded
        }
    );
    assert_eq!(
        driver.next().await,
        Err(Fault::PeerDeadline(DeadlineKind::AbortAck))
    );
}

async fn tunnel_survives_quiet_windows(backpressure: bool) {
    let (mut driver, mut peer) = connect(Deadlines::default()).await;
    open_tunnel(&mut driver, &mut peer, 1).await;
    send(&mut peer, &Message::StreamReady { id: 1 }, IO_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(driver.next().await.unwrap(), Message::StreamReady { id: 1 });
    let grant = Message::StreamCredit { id: 1, bytes: 1 };
    send(&mut peer, &grant, IO_TIMEOUT).await.unwrap();
    assert_eq!(driver.next().await.unwrap(), grant);
    if backpressure {
        driver
            .send(Message::StreamData {
                id: 1,
                offset: 0,
                data: Bytes::new(vec![b'x']).unwrap(),
            })
            .await
            .unwrap();
        assert!(matches!(
            receive(&mut peer, IO_TIMEOUT).await.unwrap(),
            Message::StreamData { id: 1, .. }
        ));
        assert_eq!(driver.send_credit(1), 0);
    } else {
        driver.send(grant.clone()).await.unwrap();
        assert_eq!(receive(&mut peer, IO_TIMEOUT).await.unwrap(), grant);
    }
    let progress = if backpressure {
        grant
    } else {
        Message::StreamData {
            id: 1,
            offset: 0,
            data: Bytes::new(vec![b'x']).unwrap(),
        }
    };
    let start = tokio::time::Instant::now();
    tokio::join!(
        async {
            loop {
                match driver.next().await.unwrap() {
                    Message::Pong { .. } => {}
                    message => {
                        assert_eq!(message, progress);
                        break;
                    }
                }
            }
        },
        async {
            for _ in 0..4 {
                let Message::Ping { nonce } = receive(&mut peer, IO_TIMEOUT).await.unwrap() else {
                    panic!("expected heartbeat while the tunnel is quiet")
                };
                send(&mut peer, &Message::Pong { nonce }, IO_TIMEOUT)
                    .await
                    .unwrap();
            }
            send(&mut peer, &progress, IO_TIMEOUT).await.unwrap();
        }
    );
    assert!(start.elapsed() > Duration::from_secs(30));
}

#[tokio::test(start_paused = true)]
async fn idle_tunnel_survives_granted_receive_credit_without_data() {
    tunnel_survives_quiet_windows(false).await;
}

#[tokio::test(start_paused = true)]
async fn backpressured_tunnel_survives_exhausted_send_credit() {
    tunnel_survives_quiet_windows(true).await;
}

#[tokio::test(start_paused = true)]
async fn bidirectional_data_refreshes_idle_but_not_absolute_lifetime() {
    for lifetime in [Duration::from_secs(3), Duration::from_secs(9)] {
        let (mut driver, mut peer) = connect(Deadlines {
            network_idle: Duration::from_secs(2),
            network_lifetime: lifetime,
            ..Deadlines::default()
        })
        .await;
        open_tunnel(&mut driver, &mut peer, 1).await;
        send(&mut peer, &Message::StreamReady { id: 1 }, IO_TIMEOUT)
            .await
            .unwrap();
        driver.next().await.unwrap();

        let credit = Message::StreamCredit { id: 1, bytes: 1 };
        send(&mut peer, &credit, IO_TIMEOUT).await.unwrap();
        driver.next().await.unwrap();
        tokio::time::advance(Duration::from_millis(1_200)).await;
        assert!(matches!(
            driver
                .next_with(std::future::ready(Message::StreamData {
                    id: 1,
                    offset: 0,
                    data: Bytes::new(vec![b'x']).unwrap(),
                }))
                .await
                .unwrap(),
            DriverEvent::Sent
        ));
        receive(&mut peer, IO_TIMEOUT).await.unwrap();
        driver.send(credit).await.unwrap();
        receive(&mut peer, IO_TIMEOUT).await.unwrap();

        tokio::time::advance(Duration::from_millis(1_200)).await;
        let reply = Message::StreamData {
            id: 1,
            offset: 0,
            data: Bytes::new(vec![b'y']).unwrap(),
        };
        send(&mut peer, &reply, IO_TIMEOUT).await.unwrap();
        assert_eq!(driver.next().await.unwrap(), reply);

        let now = tokio::time::Instant::now();
        let event = driver.next_with(std::future::pending()).await.unwrap();
        let (expected, duration) = if lifetime == Duration::from_secs(3) {
            (DeadlineKind::StreamLifetime, Duration::from_millis(600))
        } else {
            (DeadlineKind::StreamIdle, Duration::from_secs(2))
        };
        assert!(
            matches!(event, DriverEvent::StreamExpired { id: 1, reason } if reason == expected)
        );
        assert!(now.elapsed() >= duration && now.elapsed() <= duration + Duration::from_millis(10));
    }
}

#[tokio::test]
async fn crossed_network_abort_does_not_interrupt_another_stream() {
    let (mut driver, mut peer) = connect(Deadlines::default()).await;
    open_tunnel(&mut driver, &mut peer, 1).await;
    open_tunnel(&mut driver, &mut peer, 2).await;
    let abort = Message::StreamAbort {
        id: 1,
        error: Error::Cancelled,
    };
    driver.send(abort.clone()).await.unwrap();
    assert_eq!(receive(&mut peer, IO_TIMEOUT).await.unwrap(), abort);
    send(&mut peer, &abort, IO_TIMEOUT).await.unwrap();
    let acknowledged = Message::StreamAborted { id: 1 };
    send(&mut peer, &acknowledged, IO_TIMEOUT).await.unwrap();
    let ready = Message::StreamReady { id: 2 };
    send(&mut peer, &ready, IO_TIMEOUT).await.unwrap();
    assert_eq!(driver.next().await.unwrap(), ready);
    assert_eq!(receive(&mut peer, IO_TIMEOUT).await.unwrap(), acknowledged);
}
