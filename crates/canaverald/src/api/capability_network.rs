use super::capabilities::{receive_text, send, SOCKET_SEND_TIMEOUT};
use super::State;
use crate::{capability_host, CapabilityCaller, NetworkEvent, NetworkOperation};
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use canaveral_domain::{ErrorCode, Store};
use serde::{Deserialize, Serialize};
use tokio::time::{timeout, Duration, Instant};
use uuid::Uuid;

pub(super) const SUBPROTOCOL: &str = "canaveral.network.v1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Open {
    channel: Uuid,
    request: NetworkOperation,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Control {
    HalfClose,
    Reject { ticket: Uuid },
    Close,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
    Open,
    Credit { bytes: u32 },
    Incoming { ticket: Uuid },
    HalfClose,
    Close,
}

pub(super) async fn serve<S: Store>(
    state: &State<S>,
    socket: &mut WebSocket,
    caller: CapabilityCaller,
) -> Option<ErrorCode> {
    let open = match receive_text(Instant::now() + Duration::from_secs(5), socket).await {
        Ok(Some(open)) => match serde_json::from_str::<Open>(&open) {
            Ok(open) => open,
            Err(_) => return Some(ErrorCode::InvalidRequest),
        },
        Ok(None) => return None,
        Err(error) => return Some(error),
    };
    let request = state
        .capabilities
        .open_network(caller, open.channel, open.request);
    tokio::pin!(request);
    let handle = loop {
        tokio::select! {
            result = &mut request => match result {
                Ok(handle) => break handle,
                Err(error) => return Some(error),
            },
            frame = socket.recv() => match frame {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Text(_) | Message::Binary(_))) => return Some(ErrorCode::InvalidRequest),
                _ => return None,
            }
        }
    };
    let mut ready = false;
    let mut credit = 0u32;
    loop {
        tokio::select! {
            frame = socket.recv() => {
                let action = match frame {
                    Some(Ok(Message::Binary(data))) if ready => {
                        let bytes = data.len() as u32;
                        if bytes == 0 || bytes > credit || data.len() > canaveral_capability::CHUNK_BYTES {
                            return Some(ErrorCode::CapabilityLimitExceeded);
                        }
                        credit -= bytes;
                        handle.data(data.to_vec()).await
                    }
                    Some(Ok(Message::Text(text))) if ready => {
                        match serde_json::from_str(&text) {
                            Ok(Control::HalfClose) => handle.half_close().await,
                            Ok(Control::Reject { ticket }) => handle.reject(ticket).await,
                            Ok(Control::Close) => {
                                return match handle.close().await {
                                    Ok(()) => { finish(socket).await; None }
                                    Err(error) => Some(channel_error(state, caller, error).await),
                                }
                            }
                            Err(_) => return Some(ErrorCode::InvalidRequest),
                        }
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Ok(Message::Text(_) | Message::Binary(_))) => return Some(ErrorCode::InvalidRequest),
                    _ => return None,
                };
                if let Err(error) = action {
                    return Some(channel_error(state, caller, error).await);
                }
            }
            event = handle.next() => {
                let event = match event {
                    NetworkEvent::Ready => { ready = true; Event::Open }
                    NetworkEvent::Credit(bytes) => { credit += bytes; Event::Credit { bytes } },
                    NetworkEvent::Incoming(ticket) => Event::Incoming { ticket },
                    NetworkEvent::HalfClose => Event::HalfClose,
                    NetworkEvent::Data(data) => {
                        let bytes = data.len() as u32;
                        if !matches!(
                            timeout(SOCKET_SEND_TIMEOUT, socket.send(Message::Binary(data.into()))).await,
                            Ok(Ok(()))
                        ) {
                            return Some(ErrorCode::CapabilityDeadlineExceeded);
                        }
                        if let Err(error) = handle.consumed(bytes).await {
                            return Some(channel_error(state, caller, error).await);
                        }
                        continue;
                    }
                    NetworkEvent::Close(Ok(())) => { finish(socket).await; return None; }
                    NetworkEvent::Close(Err(error)) => return Some(channel_error(state, caller, error).await),
                };
                if !send(socket, event).await {
                    return Some(ErrorCode::CapabilityDeadlineExceeded);
                }
            }
        }
    }
}

async fn channel_error<S: Store>(
    state: &State<S>,
    caller: CapabilityCaller,
    error: ErrorCode,
) -> ErrorCode {
    if error == ErrorCode::CapabilityChannelLost {
        if let Err(revoked) =
            capability_host::revalidate(&*state.store, &state.capability_clock, caller).await
        {
            return revoked;
        }
    }
    error
}

async fn finish(socket: &mut WebSocket) {
    if send(socket, Event::Close).await {
        let _ = timeout(
            SOCKET_SEND_TIMEOUT,
            socket.send(Message::Close(Some(CloseFrame {
                code: 1000,
                reason: "".into(),
            }))),
        )
        .await;
    }
}
