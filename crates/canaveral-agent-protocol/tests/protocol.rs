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
        version: 1,
        operations: vec![Operation::FilesRead],
        limits: Limits::default(),
    }
}

fn hello() -> Message {
    Message::Hello {
        versions: vec![VERSION],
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
        source: Side::Agent,
        manifest,
        terminal: None,
    }
}

#[test]
fn message_goldens() {
    let golden: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/messages-v1.json")).unwrap();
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
        Message::StreamEnd { id: 1 },
        Message::StreamAbort {
            id: 1,
            error: Error::Cancelled,
        },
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
            binding: binding()
        }),
        Err(Fault::Version)
    );
    let mut agent = Session::new(Side::Agent, binding()).unwrap();
    assert_eq!(
        agent.incoming(&Message::Hello {
            versions: vec![VERSION; MAX_VERSIONS + 1],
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
    node.consumed(2, 3).unwrap();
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
fn aborted_streams_keep_buffered_bytes_charged() {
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
    }
    node.consumed(1, 1).unwrap();
    node.outgoing(&stream(MAX_STREAMS as u64 + 1, None))
        .unwrap();
    assert_eq!(
        node.outgoing(&stream(MAX_STREAMS as u64 + 2, None)),
        Err(Fault::Limit)
    );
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
    let message = Message::StreamData {
        id: 1,
        offset: 0,
        data: Bytes::new(data.to_vec()).unwrap(),
    };
    let encoded = encode(&message).unwrap();
    let (mut sender, mut receiver) = tokio::io::duplex(31);
    let (written, received) = tokio::join!(
        async {
            for part in encoded.chunks(fragment) {
                sender.write_all(part).await?;
            }
            sender.shutdown().await
        },
        receive(&mut receiver, OBSERVE)
    );
    written.is_ok() && received == Ok(message)
}

#[tokio::test]
async fn seeded_fragmentation_properties() {
    let seed = std::env::var("CANAVERAL_TEST_SEED")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(1729);
    eprintln!("frame property seed {seed}");
    let mut random = seed;
    let mut next = || {
        random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
        random >> 32
    };
    for _ in 0..64 {
        let length = next() as usize % 2048;
        let mut fragment = next() as usize % 129 + 1;
        let data: Vec<_> = (0..length).map(|_| next() as u8).collect();
        if !frame_property(&data, fragment).await {
            let mut prefix = data.len();
            while prefix > 0 && !frame_property(&data[..prefix / 2], fragment).await {
                prefix /= 2;
            }
            while fragment > 1 && !frame_property(&data[..prefix], fragment / 2).await {
                fragment /= 2;
            }
            panic!("frame property seed={seed}, failing prefix={prefix}, fragment={fragment}");
        }
    }
}
