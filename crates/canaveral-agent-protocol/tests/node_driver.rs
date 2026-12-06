use canaveral_agent_protocol::*;
use canaveral_capability::{
    Advertisement, Bytes, Error, Limits, Manifest, Operation, Reply, Request, TransferId,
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

fn stream(id: u64, source: Side, kind: StreamKind) -> Message {
    Message::StreamOpen {
        id,
        source,
        kind,
        manifest: None,
        terminal: None,
    }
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
        network_lifetime: Duration::from_secs(3),
        ..Deadlines::default()
    };
    for expected in [
        DeadlineKind::StreamReady,
        DeadlineKind::StreamCredit,
        DeadlineKind::StreamLifetime,
    ] {
        let (mut driver, mut peer) = connect(policy.clone()).await;
        driver
            .send(stream(1, Side::Node, StreamKind::Network))
            .await
            .unwrap();
        if expected != DeadlineKind::StreamReady {
            send(&mut peer, &Message::StreamReady { id: 1 }, IO_TIMEOUT)
                .await
                .unwrap();
            assert_eq!(driver.next().await.unwrap(), Message::StreamReady { id: 1 });
        }
        if expected == DeadlineKind::StreamLifetime {
            send(
                &mut peer,
                &Message::StreamCredit { id: 1, bytes: 4 },
                IO_TIMEOUT,
            )
            .await
            .unwrap();
            assert_eq!(
                driver.next().await.unwrap(),
                Message::StreamCredit { id: 1, bytes: 4 }
            );
        }
        assert_eq!(driver.next().await, Err(Fault::PeerDeadline(expected)));
        assert_eq!(driver.next().await, Err(Fault::Disconnected));
    }
    let policy = Deadlines {
        transfer_lifetime: Duration::from_secs(2),
        terminal_lifetime: Duration::from_secs(3),
        display_lifetime: Duration::from_secs(4),
        ..Deadlines::default()
    };
    for (kind, seconds) in [
        (StreamKind::Transfer, 2),
        (StreamKind::Terminal, 3),
        (StreamKind::Display, 4),
    ] {
        let (mut driver, mut peer) = connect(policy.clone()).await;
        let now = tokio::time::Instant::now();
        driver
            .send(Message::StreamOpen {
                id: 1,
                source: Side::Agent,
                kind,
                manifest: (kind == StreamKind::Display).then(|| Manifest::of(b"pixels")),
                terminal: (kind == StreamKind::Terminal).then_some(
                    canaveral_capability::TerminalRead {
                        session: 1,
                        cursor: 0,
                    },
                ),
            })
            .await
            .unwrap();
        send(&mut peer, &Message::StreamReady { id: 1 }, IO_TIMEOUT)
            .await
            .unwrap();
        driver.next().await.unwrap();
        assert_eq!(
            driver.next().await,
            Err(Fault::PeerDeadline(DeadlineKind::StreamLifetime))
        );
        assert_eq!(now.elapsed(), Duration::from_secs(seconds));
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
        .send(Message::StreamOpen {
            id: 1,
            source: Side::Agent,
            kind: StreamKind::Transfer,
            manifest: Some(Manifest::of(b"abc")),
            terminal: None,
        })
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
    driver
        .send(stream(1, Side::Node, StreamKind::Network))
        .await
        .unwrap();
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
}

#[test]
fn handshake_negotiates_contract_separately_and_preserves_strict_v1() {
    let mut node = Session::new(Side::Node, binding()).unwrap();
    let hello = Message::Hello {
        versions: vec![1],
        contract_versions: vec![2, 1],
        binding: binding(),
    };
    node.outgoing(&hello).unwrap();
    node.incoming(&Message::Ready {
        version: VERSION,
        binding: binding(),
        advertisement: offer(2),
    })
    .unwrap();
    assert_eq!(node.contract_version(), Some(2));
    assert_eq!(node.outgoing(&request(1)), Err(Fault::Version));

    let mut node = Session::new(Side::Node, binding()).unwrap();
    node.outgoing(&hello).unwrap();
    assert_eq!(
        node.incoming(&Message::Ready {
            version: VERSION,
            binding: binding(),
            advertisement: offer(3)
        }),
        Err(Fault::Version)
    );
    assert!(serde_json::from_value::<Message>(
        json!({"type":"ping","nonce":1,"v2_only_field":true})
    )
    .is_err());

    let mut node = Session::new(Side::Node, binding()).unwrap();
    node.outgoing(&hello).unwrap();
    node.incoming(&Message::Ready {
        version: VERSION,
        binding: binding(),
        advertisement: offer(1),
    })
    .unwrap();
    node.outgoing(&stream(1, Side::Node, StreamKind::Network))
        .unwrap();
    assert_eq!(
        node.incoming(&Message::StreamAbort {
            id: 1,
            error: Error::Unknown
        }),
        Err(Fault::PeerReply)
    );
}

#[tokio::test(start_paused = true)]
async fn slow_reader_and_credit_flood_reach_driver_faults() {
    let (mut driver, mut peer) = connect(Deadlines::default()).await;
    driver
        .send(stream(1, Side::Node, StreamKind::Network))
        .await
        .unwrap();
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
