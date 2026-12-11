//! Local refusals and closed streams on a shared guest channel answer the
//! one call or stream they concern and leave the channel and its other work
//! running.

use super::heartbeat_tests::{start_session, Fixture, Started};
use super::network::NetworkOperation;
use super::*;
use canaveral_capability::{Bytes, NetworkLimits, TerminalRead};
use contract::Operation::{FilesStat, NetworkTunnel, TerminalReconnect};
use serde_json::json;
use std::sync::atomic::Ordering;
use tokio::io::DuplexStream;

const PORT: u16 = 8080;

async fn session(operations: Vec<contract::Operation>) -> (Arc<Fixture>, Started) {
    let store = Fixture::new();
    let started = start_session(
        store.clone(),
        Advertisement {
            managed_staging: false,
            version: contract::VERSION,
            operations,
            limits: contract::Limits {
                network: Some(NetworkLimits::default()),
                ..contract::Limits::default()
            },
        },
    )
    .await;
    store.logical.store(2, Ordering::SeqCst);
    started.clock.sample(&*store).await.unwrap();
    (store, started)
}

/// The next frame from the node, answering keepalives on the way.
async fn frame(peer: &mut DuplexStream) -> Message {
    loop {
        match wire::receive(peer, wire::IO_TIMEOUT).await.unwrap() {
            Message::Ping { nonce } => {
                wire::send(peer, &Message::Pong { nonce }, wire::IO_TIMEOUT)
                    .await
                    .unwrap();
            }
            message => return message,
        }
    }
}

async fn agent(peer: &mut DuplexStream, message: Message) {
    wire::send(peer, &message, wire::IO_TIMEOUT).await.unwrap();
}

fn invoke(
    calls: &mpsc::Sender<Pending>,
    operation: contract::Operation,
    mutation: Option<u64>,
    args: impl Serialize,
) -> oneshot::Receiver<CapabilityResult<Reply>> {
    let (reply, result) = oneshot::channel();
    assert!(calls
        .try_send(Pending {
            dispatched: None,
            managed_generation: None,
            request: Request::new(operation, mutation, args).unwrap(),
            reply,
            queue_slot: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
        })
        .is_ok());
    result
}

/// A `files.stat` call that reaches the agent with the expected wire ID and
/// completes: the channel is still serving calls.
async fn stat_round_trip(started: &mut Started, expected_id: u64) {
    let reply = invoke(
        &started.calls,
        FilesStat,
        None,
        contract::Path {
            path: "file".into(),
        },
    );
    let message = frame(&mut started.peer).await;
    let Message::Request { id, request } = message else {
        panic!("expected the stat request, got {message:?}")
    };
    assert_eq!((id, request.operation), (expected_id, FilesStat));
    agent(
        &mut started.peer,
        Message::Reply {
            id,
            reply: Reply::Error(contract::Error::NotFound),
        },
    )
    .await;
    assert_eq!(
        reply.await.unwrap(),
        Ok(Reply::Error(contract::Error::NotFound))
    );
}

async fn open_tunnel(started: &mut Started) -> (network::NetworkHandle, u64) {
    let handle = started
        .network
        .open(NetworkOperation::Tunnel { port: PORT })
        .unwrap();
    let message = frame(&mut started.peer).await;
    let Message::Request { id, request } = message else {
        panic!("expected the tunnel request, got {message:?}")
    };
    assert_eq!(request.operation, NetworkTunnel);
    agent(
        &mut started.peer,
        Message::Reply {
            id,
            reply: Reply::Ok(json!({})),
        },
    )
    .await;
    assert_eq!(
        frame(&mut started.peer).await,
        Message::StreamOpen {
            id,
            binding: StreamBinding::Tunnel {
                request: id,
                port: PORT,
            },
        }
    );
    agent(&mut started.peer, Message::StreamReady { id }).await;
    assert!(matches!(handle.next().await, network::NetworkEvent::Ready));
    assert!(matches!(
        frame(&mut started.peer).await,
        Message::StreamCredit { id: stream, .. } if stream == id
    ));
    (handle, id)
}

async fn agent_data(started: &mut Started, handle: &network::NetworkHandle, id: u64, data: &[u8]) {
    agent(
        &mut started.peer,
        Message::StreamData {
            id,
            offset: 0,
            data: Bytes::new(data.to_vec()).unwrap(),
        },
    )
    .await;
    match handle.next().await {
        network::NetworkEvent::Data(received) => assert_eq!(received, data),
        _ => panic!("expected tunnel data"),
    }
}

/// A tunnel closed in both directions on the wire while the node still
/// holds unread bytes is bookkeeping only. Retiring it discards those bytes
/// without an abort, which the session would refuse and which would end the
/// whole lease channel.
#[tokio::test]
async fn closed_network_stream_with_unread_bytes_retires_without_abort() {
    let (_store, mut started) = session(vec![FilesStat, NetworkTunnel]).await;
    let (handle, id) = open_tunnel(&mut started).await;
    // The caller sees the bytes but never confirms it consumed them.
    agent_data(&mut started, &handle, id, b"unread").await;
    agent(&mut started.peer, Message::StreamEnd { id }).await;
    assert!(matches!(
        handle.next().await,
        network::NetworkEvent::HalfClose
    ));
    handle.half_close().await.unwrap();
    assert_eq!(frame(&mut started.peer).await, Message::StreamEnd { id });
    agent(&mut started.peer, Message::StreamWriteDrained { id }).await;
    // Frames are handled in order: the drain is applied before this reply.
    stat_round_trip(&mut started, id + 1).await;

    // The WebSocket goes away; the lane's cleanup tick retires the stream.
    drop(handle);
    tokio::time::sleep(network::CLEANUP_INTERVAL * 3).await;
    assert!(!started.task.is_finished(), "the lease channel ended");
    // The next frame is the call, not an abort of the closed stream.
    stat_round_trip(&mut started, id + 2).await;
    drop(started.peer);
    assert_eq!(
        started.task.await.unwrap(),
        ErrorCode::CapabilityChannelLost
    );
}

/// An invalid terminal handle is refused locally before the reconnect's
/// stream opens. Only that call fails; the tunnel and later calls continue
/// and no wire ID is consumed.
#[tokio::test]
async fn terminal_reconnect_validation_error_answers_only_that_call() {
    let (_store, mut started) = session(vec![FilesStat, NetworkTunnel, TerminalReconnect]).await;
    let (handle, id) = open_tunnel(&mut started).await;
    let refused = invoke(
        &started.calls,
        TerminalReconnect,
        Some(1),
        TerminalRead {
            session: 0,
            cursor: 0,
        },
    );
    assert_eq!(refused.await.unwrap(), Err(ErrorCode::InvalidRequest));
    agent_data(&mut started, &handle, id, b"still open").await;
    stat_round_trip(&mut started, id + 1).await;
    assert!(!started.task.is_finished());
}

/// With every stream admission held by unrelated tunnels, a terminal
/// reconnect is busy. Only that call fails; the tunnels keep working.
#[tokio::test]
async fn terminal_reconnect_without_stream_capacity_is_busy_for_that_call() {
    let (_store, mut started) = session(vec![FilesStat, NetworkTunnel, TerminalReconnect]).await;
    let mut tunnels = Vec::new();
    for _ in 0..wire::MAX_STREAMS {
        tunnels.push(open_tunnel(&mut started).await);
    }
    let busy = invoke(
        &started.calls,
        TerminalReconnect,
        Some(1),
        TerminalRead {
            session: 1,
            cursor: 0,
        },
    );
    assert_eq!(busy.await.unwrap(), Err(ErrorCode::CapabilityBusy));
    let (first, first_id) = &tunnels[0];
    agent_data(&mut started, first, *first_id, b"still open").await;
    let last_id = tunnels.last().unwrap().1;
    stat_round_trip(&mut started, last_id + 1).await;
    assert!(!started.task.is_finished());
}
