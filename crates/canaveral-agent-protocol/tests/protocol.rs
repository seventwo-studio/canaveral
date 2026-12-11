use canaveral_agent_protocol::*;
use canaveral_capability::{
    Advertisement, Bytes, Error, Limits, Manifest, Operation, Reply, Request,
};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

const OBSERVE: Duration = Duration::from_secs(30);

fn binding() -> Binding {
    Binding {
        target: Uuid::from_u128(1),
        generation: 7,
        session: Uuid::from_u128(2),
    }
}

fn advertisement() -> Advertisement {
    Advertisement {
        managed_staging: false,
        version: 1,
        operations: vec![Operation::FilesRead],
        limits: Limits::default(),
    }
}

fn hello() -> Message {
    Message::Hello {
        versions: vec![VERSION],
        contract_versions: vec![canaveral_capability::VERSION],
        binding: binding(),
    }
}

fn ready() -> Message {
    Message::Ready {
        version: VERSION,
        binding: binding(),
        advertisement: advertisement(),
    }
}

fn active(side: Side) -> Session {
    let mut session = Session::new(side, binding()).unwrap();
    match side {
        Side::Node => {
            session.outgoing(&hello()).unwrap();
            session.incoming(&ready()).unwrap();
        }
        Side::Agent => {
            session.incoming(&hello()).unwrap();
            session.outgoing(&ready()).unwrap();
        }
        Side::Unknown => unreachable!(),
    }
    session
}

fn request(id: u64) -> Message {
    Message::Request {
        id,
        request: Request::new(
            Operation::FilesRead,
            None,
            canaveral_capability::Read {
                path: "notes.txt".into(),
                offset: 2,
                limit: 3,
            },
        )
        .unwrap(),
    }
}

fn stream(id: u64, manifest: Option<Manifest>) -> Message {
    Message::StreamOpen {
        id,
        binding: StreamBinding::Transfer {
            transfer: id,
            source: Side::Agent,
            manifest,
        },
    }
}

#[test]
fn message_goldens() {
    let golden: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/messages-v2.json")).unwrap();
    let messages = vec![
        hello(),
        ready(),
        request(1),
        Message::Reply {
            id: 1,
            reply: Reply::Error(Error::NotFound),
        },
        Message::Cancel { id: 1 },
        stream(1, None),
        Message::StreamReady { id: 1 },
        Message::StreamCredit { id: 1, bytes: 3 },
        Message::StreamData {
            id: 1,
            offset: 0,
            data: Bytes::new(b"abc".to_vec()).unwrap(),
        },
        Message::StreamEvent {
            id: 1,
            event: 0,
            notification: StreamEvent::ForwardConnection,
        },
        Message::StreamEventReject { id: 1, event: 0 },
        Message::StreamEnd { id: 1 },
        Message::StreamWriteDrained { id: 1 },
        Message::StreamAbort {
            id: 1,
            error: Error::Cancelled,
        },
        Message::StreamAborted { id: 1 },
        Message::Ping { nonce: 1 },
        Message::Pong { nonce: 1 },
        Message::Unknown,
    ];
    assert_eq!(messages.len(), golden.len());
    for (message, fixture) in messages.iter().zip(golden) {
        assert_eq!(serde_json::to_value(message).unwrap(), fixture);
        assert_eq!(
            serde_json::from_value::<Message>(fixture).unwrap(),
            *message
        );
        let frame = encode(message).unwrap();
        assert_eq!(
            u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize,
            frame.len() - 4
        );
        assert_eq!(
            serde_json::from_slice::<Message>(&frame[4..]).unwrap(),
            *message
        );
    }
    assert_eq!(
        serde_json::from_value::<Message>(json!({"type":"future","capability":"future"})).unwrap(),
        Message::Unknown
    );
    assert!(
        serde_json::from_value::<Message>(json!({"type":"ping","nonce":1,"priority":1})).is_err()
    );
}

#[test]
fn handshake_and_keepalive() {
    let mut session = Session::new(Side::Node, binding()).unwrap();
    session.outgoing(&hello()).unwrap();
    let mut foreign = binding();
    foreign.generation += 1;
    assert_eq!(
        session.incoming(&Message::Ready {
            version: VERSION,
            binding: foreign,
            advertisement: advertisement()
        }),
        Err(Fault::Binding)
    );
    assert_eq!(session.incoming(&ready()), Err(Fault::Unexpected));

    let mut agent = Session::new(Side::Agent, binding()).unwrap();
    assert_eq!(
        agent.incoming(&Message::Hello {
            versions: vec![VERSION + 1],
            contract_versions: vec![canaveral_capability::VERSION],
            binding: binding()
        }),
        Err(Fault::Version)
    );
    let mut agent = Session::new(Side::Agent, binding()).unwrap();
    assert_eq!(
        agent.incoming(&Message::Hello {
            versions: vec![VERSION; MAX_VERSIONS + 1],
            contract_versions: vec![canaveral_capability::VERSION],
            binding: binding()
        }),
        Err(Fault::Version)
    );
    let mut node = active(Side::Node);
    node.outgoing(&Message::Ping { nonce: 9 }).unwrap();
    node.incoming(&Message::Pong { nonce: 9 }).unwrap();
    assert_eq!(
        node.incoming(&Message::Pong { nonce: 9 }),
        Err(Fault::Unexpected)
    );
}

#[test]
fn frame_v1_is_refused_by_both_roles() {
    let mut agent = Session::new(Side::Agent, binding()).unwrap();
    assert_eq!(
        agent.incoming(&Message::Hello {
            versions: vec![1],
            contract_versions: vec![canaveral_capability::VERSION],
            binding: binding(),
        }),
        Err(Fault::Version)
    );

    let mut node = Session::new(Side::Node, binding()).unwrap();
    node.outgoing(&hello()).unwrap();
    assert_eq!(
        node.incoming(&Message::Ready {
            version: 1,
            binding: binding(),
            advertisement: advertisement(),
        }),
        Err(Fault::Version)
    );
}

#[test]
fn request_correlation_and_hostile_peers() {
    let unsolicited = Message::Reply {
        id: 1,
        reply: Reply::Error(Error::NotFound),
    };
    assert_eq!(
        active(Side::Node).incoming(&unsolicited),
        Err(Fault::Unexpected)
    );
    assert_eq!(
        active(Side::Agent).incoming(&unsolicited),
        Err(Fault::Unexpected)
    );
    assert_eq!(
        active(Side::Node).incoming(&Message::Unknown),
        Err(Fault::Unexpected)
    );
    assert_eq!(
        active(Side::Node).incoming(&request(1)),
        Err(Fault::Unexpected)
    );
    assert_eq!(
        active(Side::Agent).incoming(&Message::Cancel { id: 1 }),
        Err(Fault::Unexpected)
    );

    let mut node = active(Side::Node);
    let mut agent = active(Side::Agent);
    let request = request(1);
    node.outgoing(&request).unwrap();
    agent.incoming(&request).unwrap();
    node.outgoing(&Message::Cancel { id: 1 }).unwrap();
    agent.outgoing(&unsolicited).unwrap();
    agent.incoming(&Message::Cancel { id: 1 }).unwrap();
    node.incoming(&unsolicited).unwrap();
    assert_eq!(node.incoming(&unsolicited), Err(Fault::Unexpected));

    let mut agent = active(Side::Agent);
    for id in 1..=MAX_PENDING as u64 {
        agent.incoming(&self::request(id)).unwrap();
    }
    assert_eq!(
        agent.incoming(&self::request(MAX_PENDING as u64 + 1)),
        Err(Fault::Limit)
    );
}

#[test]
fn multiplex_credit_and_hostile_streams() {
    let mut node = active(Side::Node);
    let mut agent = active(Side::Agent);
    assert_eq!(node.incoming(&stream(1, None)), Err(Fault::Unexpected));
    for id in 1..=MAX_STREAMS as u64 {
        agent.incoming(&stream(id, None)).unwrap();
    }
    assert_eq!(
        agent.incoming(&stream(MAX_STREAMS as u64 + 1, None)),
        Err(Fault::Limit)
    );

    let mut node = active(Side::Node);
    for id in 1..=u64::from(MAX_CONNECTION_CREDIT / MAX_STREAM_CREDIT) + 1 {
        node.outgoing(&stream(id, None)).unwrap();
        node.incoming(&Message::StreamReady { id }).unwrap();
        let grant = node.outgoing(&Message::StreamCredit {
            id,
            bytes: MAX_STREAM_CREDIT,
        });
        if id * u64::from(MAX_STREAM_CREDIT) > u64::from(MAX_CONNECTION_CREDIT) {
            assert_eq!(grant, Err(Fault::Limit));
        } else {
            grant.unwrap();
        }
    }

    let mut node = active(Side::Node);
    for id in [1, 2] {
        node.outgoing(&stream(id, Some(Manifest::of(b"abc"))))
            .unwrap();
        node.incoming(&Message::StreamReady { id }).unwrap();
        node.outgoing(&Message::StreamCredit { id, bytes: 3 })
            .unwrap();
    }
    node.incoming(&Message::StreamData {
        id: 2,
        offset: 0,
        data: Bytes::new(b"abc".to_vec()).unwrap(),
    })
    .unwrap();
    node.incoming(&Message::StreamEnd { id: 2 }).unwrap();
    node.consumed(2, Side::Agent, 3).unwrap();
    node.incoming(&Message::StreamData {
        id: 1,
        offset: 0,
        data: Bytes::new(b"abd".to_vec()).unwrap(),
    })
    .unwrap();
    assert_eq!(
        node.incoming(&Message::StreamEnd { id: 1 }),
        Err(Fault::Integrity)
    );

    let mut node = active(Side::Node);
    node.outgoing(&stream(1, Some(Manifest::of(b"abcd"))))
        .unwrap();
    node.incoming(&Message::StreamReady { id: 1 }).unwrap();
    assert_eq!(
        node.incoming(&Message::StreamEnd { id: 1 }),
        Err(Fault::Integrity)
    );

    let mut node = active(Side::Node);
    node.outgoing(&stream(1, None)).unwrap();
    node.incoming(&Message::StreamReady { id: 1 }).unwrap();
    node.outgoing(&Message::StreamCredit { id: 1, bytes: 2 })
        .unwrap();
    let data = Bytes::new(b"abc".to_vec()).unwrap();
    assert_eq!(
        node.incoming(&Message::StreamData {
            id: 1,
            offset: 0,
            data
        }),
        Err(Fault::Flow)
    );

    let mut agent = active(Side::Agent);
    agent.incoming(&stream(1, None)).unwrap();
    agent.outgoing(&Message::StreamReady { id: 1 }).unwrap();
    assert_eq!(
        agent.incoming(&Message::StreamCredit {
            id: 1,
            bytes: MAX_STREAM_CREDIT + 1
        }),
        Err(Fault::Flow)
    );

    let mut node = active(Side::Node);
    let bad_manifest = Manifest {
        bytes: MAX_STREAM_TRANSFER_BYTES + 1,
        sha256: "0".repeat(64),
    };
    assert_eq!(
        node.outgoing(&stream(1, Some(bad_manifest))),
        Err(Fault::Integrity)
    );
}

#[test]
fn aborted_streams_free_slots_and_keep_buffered_bytes_charged() {
    let mut node = active(Side::Node);
    for id in 1..=MAX_STREAMS as u64 {
        node.outgoing(&stream(id, None)).unwrap();
        node.incoming(&Message::StreamReady { id }).unwrap();
        node.outgoing(&Message::StreamCredit { id, bytes: 1 })
            .unwrap();
        node.incoming(&Message::StreamData {
            id,
            offset: 0,
            data: Bytes::new(vec![b'x']).unwrap(),
        })
        .unwrap();
        node.incoming(&Message::StreamAbort {
            id,
            error: Error::Io,
        })
        .unwrap();
        node.outgoing(&Message::StreamAborted { id }).unwrap();
    }
    // The aborted streams left the wire; their unread bytes did not.
    assert_eq!(node.open_streams(), 0);
    assert_eq!(node.closed_unread(), MAX_STREAMS);
    let next = MAX_STREAMS as u64 + 1;
    node.outgoing(&stream(next, None)).unwrap();
    node.incoming(&Message::StreamReady { id: next }).unwrap();
    let grant = Message::StreamCredit { id: next, bytes: 1 };
    assert_eq!(node.outgoing(&grant), Err(Fault::Limit));
    node.consumed(1, Side::Agent, 1).unwrap();
    assert_eq!(node.closed_unread(), MAX_STREAMS - 1);
    node.outgoing(&grant).unwrap();
    // Buffered bytes on closed streams stay charged to the connection window.
    let mut node = active(Side::Node);
    let streams = u64::from(MAX_CONNECTION_CREDIT / MAX_STREAM_CREDIT);
    let chunk = canaveral_capability::CHUNK_BYTES;
    for id in 1..=streams {
        node.outgoing(&stream(id, None)).unwrap();
        node.incoming(&Message::StreamReady { id }).unwrap();
        node.outgoing(&Message::StreamCredit {
            id,
            bytes: MAX_STREAM_CREDIT,
        })
        .unwrap();
        for part in 0..MAX_STREAM_CREDIT as usize / chunk {
            node.incoming(&Message::StreamData {
                id,
                offset: (part * chunk) as u64,
                data: Bytes::new(vec![b'x'; chunk]).unwrap(),
            })
            .unwrap();
        }
        node.incoming(&Message::StreamEnd { id }).unwrap();
    }
    assert_eq!(node.open_streams(), 0);
    let next = streams + 1;
    node.outgoing(&stream(next, None)).unwrap();
    node.incoming(&Message::StreamReady { id: next }).unwrap();
    let grant = Message::StreamCredit { id: next, bytes: 1 };
    assert_eq!(node.outgoing(&grant), Err(Fault::Limit));
    node.consumed(1, Side::Agent, 1).unwrap();
    node.outgoing(&grant).unwrap();
}

#[tokio::test(start_paused = true)]
async fn oversized_truncated_and_slow_peers() {
    let (mut writer, mut reader) = tokio::io::duplex(16);
    writer
        .write_all(&((MAX_FRAME_BYTES + 1) as u32).to_be_bytes())
        .await
        .unwrap();
    assert_eq!(receive(&mut reader, OBSERVE).await, Err(Fault::FrameSize));
    writer.write_all(&[0, 0, 0, 4, b'{']).await.unwrap();
    assert_eq!(receive(&mut reader, OBSERVE).await, Err(Fault::Deadline));

    let (mut writer, mut reader) = tokio::io::duplex(16);
    writer.write_all(&[0, 0, 0, 4, b'{']).await.unwrap();
    writer.shutdown().await.unwrap();
    assert_eq!(
        receive(&mut reader, OBSERVE).await,
        Err(Fault::Disconnected)
    );

    let (mut writer, _never_reads) = tokio::io::duplex(1);
    assert_eq!(
        send(&mut writer, &ready(), OBSERVE).await,
        Err(Fault::Deadline)
    );
    let mut message = request(1);
    let Message::Request { request, .. } = &mut message else {
        unreachable!()
    };
    request.arguments = json!({"blob":"x".repeat(MAX_FRAME_BYTES)});
    assert_eq!(encode(&message), Err(Fault::FrameSize));
}

async fn frame_property(data: &[u8], fragment: usize) -> bool {
    let (mut sender, mut receiver) = tokio::io::duplex(8192);
    let (written, received) = tokio::join!(
        async {
            let mut offset = 0;
            for chunk in data.chunks(canaveral_capability::CHUNK_BYTES) {
                let message = Message::StreamData {
                    id: 1,
                    offset,
                    data: Bytes::new(chunk.to_vec()).unwrap(),
                };
                for part in encode(&message).unwrap().chunks(fragment) {
                    sender.write_all(part).await?;
                }
                offset += chunk.len() as u64;
            }
            sender.shutdown().await
        },
        async {
            let mut offset = 0;
            for chunk in data.chunks(canaveral_capability::CHUNK_BYTES) {
                let expected = Message::StreamData {
                    id: 1,
                    offset,
                    data: Bytes::new(chunk.to_vec()).unwrap(),
                };
                if receive(&mut receiver, OBSERVE).await != Ok(expected) {
                    drop(receiver);
                    return false;
                }
                offset += chunk.len() as u64;
            }
            receive(&mut receiver, OBSERVE).await == Err(Fault::Disconnected)
        }
    );
    written.is_ok() && received
}

#[test]
fn seeded_fragmentation_properties() {
    use canaveral_capability::conformance::property::{seeds, shrink, Generator};
    use std::hash::{BuildHasher, RandomState};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let configured = std::env::var("CANAVERAL_TEST_SEED")
        .ok()
        .and_then(|value| value.parse().ok());
    for seed in seeds(configured, RandomState::new().hash_one("framing")) {
        eprintln!("frame property seed {seed}");
        let mut generator = Generator::new(seed);
        let lengths = [
            0,
            1,
            canaveral_capability::CHUNK_BYTES + 1,
            MAX_STREAM_CREDIT as usize + 1,
            MAX_CONNECTION_CREDIT as usize + 1,
        ];
        for index in 0..28 {
            let length = lengths
                .get(index)
                .copied()
                .unwrap_or_else(|| generator.sample(MAX_STREAM_CREDIT as usize * 2));
            let stride = 1 + generator.sample(4096);
            let bytes = generator.bytes(length);
            if !runtime.block_on(frame_property(&bytes, stride)) {
                let (small, stride) = shrink(bytes, stride, |data, step| {
                    !runtime.block_on(frame_property(data, step))
                });
                panic!(
                    "frame property seed={seed}, failing length={}, fragment={stride}",
                    small.len()
                );
            }
        }
    }
}

#[test]
fn bidirectional_network_goldens() {
    let golden: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/network-v2.json")).unwrap();
    let mut node = active(Side::Node);
    let mut agent = active(Side::Agent);
    let mut data_directions = Vec::new();
    for example in golden {
        let sender: Side = serde_json::from_value(example["sender"].clone()).unwrap();
        let message: Message = serde_json::from_value(example["message"].clone()).unwrap();
        assert_eq!(serde_json::to_value(&message).unwrap(), example["message"]);
        match sender {
            Side::Node => {
                node.outgoing(&message).unwrap();
                agent.incoming(&message).unwrap();
            }
            Side::Agent => {
                agent.outgoing(&message).unwrap();
                node.incoming(&message).unwrap();
            }
            Side::Unknown => unreachable!(),
        }
        if let Message::StreamData { id, data, .. } = message {
            data_directions.push(sender);
            node.consumed(id, sender, data.as_slice().len() as u32)
                .unwrap();
            agent
                .consumed(id, sender, data.as_slice().len() as u32)
                .unwrap();
        }
    }
    assert_eq!(data_directions, [Side::Node, Side::Agent]);
}

fn exchange(node: &mut Session, agent: &mut Session, side: Side, msg: &Message) {
    match side {
        Side::Node => {
            node.outgoing(msg).unwrap();
            agent.incoming(msg).unwrap();
        }
        Side::Agent => {
            agent.outgoing(msg).unwrap();
            node.incoming(msg).unwrap();
        }
        Side::Unknown => unreachable!(),
    }
}

fn reserve_tunnel(node: &mut Session, agent: &mut Session, id: u64) {
    exchange(
        node,
        agent,
        Side::Node,
        &Message::Request {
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
        },
    );
    exchange(
        node,
        agent,
        Side::Agent,
        &Message::Reply {
            id,
            reply: Reply::Ok(json!({})),
        },
    );
    exchange(
        node,
        agent,
        Side::Node,
        &Message::StreamOpen {
            id,
            binding: StreamBinding::Tunnel {
                request: id,
                port: 443,
            },
        },
    );
    exchange(node, agent, Side::Agent, &Message::StreamReady { id });
}

#[test]
fn duplex_credit_reservations_are_independent() {
    use canaveral_capability::conformance::property::Generator;
    for seed in [1729, 24301] {
        eprintln!("duplex policy seed {seed}");
        let mut choices = Generator::new(seed);
        let mut node = active(Side::Node);
        let mut agent = active(Side::Agent);
        let lanes = u64::from(MAX_CONNECTION_CREDIT / MAX_STREAM_CREDIT);
        for id in 1..=lanes {
            reserve_tunnel(&mut node, &mut agent, id);
        }
        // Fill every node-producer window before issuing any node-side
        // receive credit. This reproduces the eight-idle-tunnel failure.
        for id in 1..=lanes {
            exchange(
                &mut node,
                &mut agent,
                Side::Agent,
                &Message::StreamCredit {
                    id,
                    bytes: MAX_STREAM_CREDIT,
                },
            );
        }
        let download = lanes + 1;
        exchange(
            &mut node,
            &mut agent,
            Side::Node,
            &stream(download, Some(Manifest::of(b"x"))),
        );
        exchange(
            &mut node,
            &mut agent,
            Side::Agent,
            &Message::StreamReady { id: download },
        );
        exchange(
            &mut node,
            &mut agent,
            Side::Node,
            &Message::StreamCredit {
                id: download,
                bytes: 1,
            },
        );
        for id in 1..=lanes {
            let receive_window = MAX_STREAM_CREDIT - u32::from(id == lanes);
            exchange(
                &mut node,
                &mut agent,
                Side::Node,
                &Message::StreamCredit {
                    id,
                    bytes: receive_window,
                },
            );
            let bytes = 1 + choices.sample(256);
            let order = if choices.sample(2) == 0 {
                [Side::Agent, Side::Node]
            } else {
                [Side::Node, Side::Agent]
            };
            for side in order {
                exchange(
                    &mut node,
                    &mut agent,
                    side,
                    &Message::StreamData {
                        id,
                        offset: 0,
                        data: Bytes::new(vec![b'x'; bytes]).unwrap(),
                    },
                );
                node.consumed(id, side, bytes as u32).unwrap();
                agent.consumed(id, side, bytes as u32).unwrap();
            }
            assert_eq!(node.send_credit(id), MAX_STREAM_CREDIT - bytes as u32);
            assert_eq!(agent.send_credit(id), receive_window - bytes as u32);
        }
    }
}

#[test]
fn guest_notifications_cannot_choose_identifiers_or_cross_purposes() {
    let golden: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/stream-bindings-v1.json")).unwrap();
    let mut node = active(Side::Node);
    let mut agent = active(Side::Agent);
    let mut events = 0;
    let pixels = vec![42; canaveral_capability::CHUNK_BYTES + 1];
    for example in golden {
        let sender: Side = serde_json::from_value(example["sender"].clone()).unwrap();
        let mut msg: Message = serde_json::from_value(example["message"].clone()).unwrap();
        assert_eq!(serde_json::to_value(&msg).unwrap(), example["message"]);
        if let Message::StreamOpen { id: 2, .. } = &msg {
            assert_eq!(
                node.outgoing(&Message::StreamOpen {
                    id: 2,
                    binding: StreamBinding::ForwardControl {
                        request: 2,
                        port: 8444
                    }
                }),
                Err(Fault::Unexpected)
            );
        }
        if let Message::StreamOpen { id: 3, .. } = &msg {
            assert_eq!(
                node.outgoing(&Message::StreamOpen {
                    id: u64::MAX,
                    binding: StreamBinding::DisplayFrame {
                        control: 2,
                        event: 0
                    },
                }),
                Err(Fault::Unexpected)
            );
        }
        if let Message::StreamEvent {
            notification: StreamEvent::DisplayFrame(frame),
            ..
        } = &mut msg
        {
            frame.sequence = u64::MAX;
            frame.manifest = Manifest::of(&pixels);
        }
        if matches!(msg, Message::StreamEvent { .. }) {
            events += 1;
        }
        exchange(&mut node, &mut agent, sender, &msg);
    }
    assert_eq!(events, 3);
    assert_eq!(
        node.outgoing(&Message::StreamOpen {
            id: 8,
            binding: StreamBinding::ForwardConnection {
                control: 2,
                event: 0
            }
        }),
        Err(Fault::Unexpected)
    );
    exchange(
        &mut node,
        &mut agent,
        Side::Node,
        &Message::StreamCredit {
            id: 4,
            bytes: pixels.len() as u32,
        },
    );
    let mut offset = 0;
    for chunk in pixels.chunks(canaveral_capability::CHUNK_BYTES) {
        exchange(
            &mut node,
            &mut agent,
            Side::Agent,
            &Message::StreamData {
                id: 4,
                offset,
                data: Bytes::new(chunk.to_vec()).unwrap(),
            },
        );
        offset += chunk.len() as u64;
        for session in [&mut node, &mut agent] {
            session
                .consumed(4, Side::Agent, chunk.len() as u32)
                .unwrap();
        }
    }
    exchange(
        &mut node,
        &mut agent,
        Side::Agent,
        &Message::StreamEnd { id: 4 },
    );

    let mut node = active(Side::Node);
    node.outgoing(&Message::Request {
        id: 1,
        request: Request::new(
            Operation::NetworkTunnel,
            None,
            canaveral_capability::NetworkTunnel {
                port: 443,
                stream: 1,
            },
        )
        .unwrap(),
    })
    .unwrap();
    assert_eq!(
        node.incoming(&Message::Reply {
            id: 1,
            reply: Reply::Ok(json!({"stream":u64::MAX}))
        }),
        Err(Fault::PeerReply)
    );
    let mut node = active(Side::Node);
    assert_eq!(
        node.incoming(&Message::StreamOpen {
            id: u64::MAX,
            binding: StreamBinding::Tunnel {
                request: 1,
                port: 443
            }
        }),
        Err(Fault::Unexpected)
    );
}

struct StreamConformance {
    node: Session,
    agent: Session,
}

impl canaveral_capability::conformance::streams::Harness for StreamConformance {
    fn apply(
        &mut self,
        step: canaveral_capability::conformance::streams::Step,
    ) -> std::result::Result<(), canaveral_capability::conformance::streams::Refusal> {
        use canaveral_capability::conformance::streams::{Binding, Refusal, Step, Ticket};
        let (sender, message) = match step {
            Step::Request(id, request) => (Side::Node, Message::Request { id, request }),
            Step::Approve(id) => (
                Side::Agent,
                Message::Reply {
                    id,
                    reply: Reply::Ok(json!({})),
                },
            ),
            Step::Cancel(id) => (Side::Node, Message::Cancel { id }),
            Step::Open(id, binding) => (
                Side::Node,
                Message::StreamOpen {
                    id,
                    binding: match binding {
                        Binding::Tunnel { request, port } => {
                            StreamBinding::Tunnel { request, port }
                        }
                        Binding::Forward { request, port } => {
                            StreamBinding::ForwardControl { request, port }
                        }
                        Binding::Display {
                            request,
                            view,
                            cursor,
                        } => StreamBinding::DisplayControl {
                            request,
                            view,
                            cursor,
                        },
                        Binding::Connection { control, event } => {
                            StreamBinding::ForwardConnection { control, event }
                        }
                        Binding::Frame { control, event } => {
                            StreamBinding::DisplayFrame { control, event }
                        }
                    },
                },
            ),
            Step::Ready(id) => (Side::Agent, Message::StreamReady { id }),
            Step::Grant(id, bytes) => (Side::Node, Message::StreamCredit { id, bytes }),
            Step::Issue(id, event, ticket) => (
                Side::Agent,
                Message::StreamEvent {
                    id,
                    event,
                    notification: match ticket {
                        Ticket::Connection => StreamEvent::ForwardConnection,
                        Ticket::Frame(frame) => StreamEvent::DisplayFrame(frame),
                    },
                },
            ),
            Step::Reject(id, event) => (Side::Node, Message::StreamEventReject { id, event }),
            Step::NodeData(id) => (
                Side::Node,
                Message::StreamData {
                    id,
                    offset: 0,
                    data: Bytes::new(vec![b'x']).unwrap(),
                },
            ),
        };
        let result = if sender == Side::Node {
            self.node
                .outgoing(&message)
                .and_then(|()| self.agent.incoming(&message))
        } else {
            // Feed the receiver even when a malicious sender bypasses its
            // own validation. A valid event must also pass the sender's ledger.
            self.node
                .incoming(&message)
                .and_then(|()| self.agent.outgoing(&message))
        };
        result.map_err(|fault| match fault {
            Fault::Unexpected => Refusal::Binding,
            Fault::Flow => Refusal::Flow,
            Fault::Limit => Refusal::Limit,
            other => panic!("unexpected conformance result {other:?}"),
        })
    }

    fn node_active(&self) -> bool {
        self.node.active()
    }
}

macro_rules! stream_cases {
    ($($test:ident => $case:ident),+ $(,)?) => {
        $(
            #[test]
            fn $test() {
                canaveral_capability::conformance::streams::Case::$case.check(StreamConformance {
                    node: active(Side::Node),
                    agent: active(Side::Agent),
                });
            }
        )+
    };
}

stream_cases! {
    direct_request_binding => DirectRequestBinding,
    ticket_issue => TicketIssue,
    ticket_redeem => TicketRedeem,
    ticket_reject => TicketReject,
    ticket_double_redeem => TicketDoubleRedeem,
    stream_ticket_window => StreamTicketWindow,
    connection_ticket_window => ConnectionTicketWindow,
    ticket_credit_overflow => TicketCreditOverflow,
    ticket_kind_mismatch => TicketKindMismatch,
    display_rejects_node_data => DisplayRejectsNodeData,
    cancelled_reservation_cannot_open => CancelledReservationCannotOpen,
    reservation_ordering => ReservationOrdering,
    shared_stream_capacity => SharedStreamCapacity,
}

#[test]
fn ticket_open_crossing_listener_abort_keeps_the_channel() {
    let mut node = active(Side::Node);
    let mut agent = active(Side::Agent);
    let setup = [
        (
            Side::Node,
            Message::Request {
                id: 1,
                request: Request::new(
                    Operation::NetworkForward,
                    None,
                    canaveral_capability::NetworkForward {
                        port: 8443,
                        control: 1,
                    },
                )
                .unwrap(),
            },
        ),
        (
            Side::Agent,
            Message::Reply {
                id: 1,
                reply: Reply::Ok(json!({})),
            },
        ),
        (
            Side::Node,
            Message::StreamOpen {
                id: 1,
                binding: StreamBinding::ForwardControl {
                    request: 1,
                    port: 8443,
                },
            },
        ),
        (Side::Agent, Message::StreamReady { id: 1 }),
        (
            Side::Node,
            Message::StreamCredit {
                id: 1,
                bytes: CONTROL_EVENT_CREDIT,
            },
        ),
        (
            Side::Agent,
            Message::StreamEvent {
                id: 1,
                event: 0,
                notification: StreamEvent::ForwardConnection,
            },
        ),
    ];
    for (sender, message) in setup {
        exchange(&mut node, &mut agent, sender, &message);
    }

    let closing = Message::StreamAbort {
        id: 1,
        error: Error::DeadlineExceeded,
    };
    agent.outgoing(&closing).unwrap();
    // The node has its ticket and hasn't received the abort yet.
    exchange(
        &mut node,
        &mut agent,
        Side::Node,
        &Message::StreamOpen {
            id: 2,
            binding: StreamBinding::ForwardConnection {
                control: 1,
                event: 0,
            },
        },
    );
    node.incoming(&closing).unwrap();
    for (sender, message) in [
        (Side::Node, Message::StreamAborted { id: 1 }),
        (
            Side::Agent,
            Message::StreamAbort {
                id: 2,
                error: Error::NotFound,
            },
        ),
        (Side::Node, Message::StreamAborted { id: 2 }),
        (Side::Node, Message::Ping { nonce: 1 }),
        (Side::Agent, Message::Pong { nonce: 1 }),
    ] {
        exchange(&mut node, &mut agent, sender, &message);
    }
    assert_eq!(
        node.outgoing(&Message::StreamOpen {
            id: 3,
            binding: StreamBinding::ForwardConnection {
                control: 1,
                event: 0
            },
        }),
        Err(Fault::Unexpected)
    );
}

#[test]
fn ready_rejects_malformed_network_limits_in_both_directions() {
    use canaveral_capability::NetworkLimits;
    let defaults = serde_json::to_value(NetworkLimits::default()).unwrap();

    let mut invalid = Vec::new();
    for field in [
        "listeners",
        "streams",
        "window_bytes",
        "connect_ms",
        "accept_ms",
        "idle_ms",
        "lifetime_ms",
    ] {
        for value in [0, defaults[field].as_u64().unwrap() + 1] {
            let mut limits = defaults.clone();
            limits[field] = json!(value);
            invalid.push(limits);
        }
    }
    let mut listeners_exceed_streams = defaults.clone();
    listeners_exceed_streams["streams"] = json!(1);
    invalid.push(listeners_exceed_streams);
    let mut deadlines_exceed_lifetime = defaults.clone();
    deadlines_exceed_lifetime["lifetime_ms"] = json!(1);
    invalid.push(deadlines_exceed_lifetime);

    for limits in invalid {
        let typed_limits = serde_json::from_value::<NetworkLimits>(limits.clone()).unwrap();
        let mut advertisement = advertisement();
        advertisement.limits.network = Some(typed_limits);
        let ready = Message::Ready {
            version: VERSION,
            binding: binding(),
            advertisement,
        };
        let mut node = Session::new(Side::Node, binding()).unwrap();
        let mut agent = Session::new(Side::Agent, binding()).unwrap();
        exchange(&mut node, &mut agent, Side::Node, &hello());
        assert_eq!(agent.outgoing(&ready), Err(Fault::Limit), "{limits:?}");
        assert_eq!(node.incoming(&ready), Err(Fault::Limit), "{limits:?}");
        assert!(serde_json::from_value::<Message>(serde_json::to_value(&ready).unwrap()).is_err());
    }

    let mut ready = serde_json::to_value(ready()).unwrap();
    ready["advertisement"]["limits"]["future_bound"] = json!(7);
    assert!(serde_json::from_value::<Message>(ready.clone()).is_ok());
    let mut invalid_endpoint = defaults;
    invalid_endpoint["endpoint"] = json!("ipv6_loopback");
    ready["advertisement"]["limits"]["network"] = invalid_endpoint;
    assert!(serde_json::from_value::<Message>(ready.clone()).is_err());
    ready["advertisement"]["limits"]["network"] = serde_json::Value::Null;
    assert!(serde_json::from_value::<Message>(ready).is_err());
}

#[test]
fn network_write_drain_requires_end_and_all_local_bytes_consumed() {
    let setup = || {
        let mut node = active(Side::Node);
        let mut agent = active(Side::Agent);
        reserve_tunnel(&mut node, &mut agent, 1);
        exchange(
            &mut node,
            &mut agent,
            Side::Agent,
            &Message::StreamCredit { id: 1, bytes: 1 },
        );
        exchange(
            &mut node,
            &mut agent,
            Side::Node,
            &Message::StreamData {
                id: 1,
                offset: 0,
                data: Bytes::new(vec![42]).unwrap(),
            },
        );
        (node, agent)
    };
    let (_, mut agent) = setup();
    let ack = Message::StreamWriteDrained { id: 1 };
    assert_eq!(agent.outgoing(&ack), Err(Fault::Flow));

    let (mut node, mut agent) = setup();
    exchange(
        &mut node,
        &mut agent,
        Side::Node,
        &Message::StreamEnd { id: 1 },
    );
    exchange(
        &mut node,
        &mut agent,
        Side::Agent,
        &Message::StreamEnd { id: 1 },
    );
    assert_eq!(agent.outgoing(&ack), Err(Fault::Flow));
    node.consumed(1, Side::Node, 1).unwrap();
    agent.consumed(1, Side::Node, 1).unwrap();
    exchange(&mut node, &mut agent, Side::Agent, &ack);
    assert_eq!(node.incoming(&ack), Err(Fault::Unexpected));
}
