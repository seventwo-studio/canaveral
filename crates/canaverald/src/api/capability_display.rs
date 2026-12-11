use super::capabilities::{receive_text, send, SOCKET_SEND_TIMEOUT};
use super::State;
use crate::{capability_host, CapabilityCall, CapabilityCaller, DisplayImage};
use axum::extract::ws::{Message, WebSocket};
use canaveral_capability::{DisplayFrame, DisplayFrames, Operation, CHUNK_BYTES};
use canaveral_domain::{ErrorCode, Store};
use serde::{Deserialize, Serialize};
use std::future::Future;
use tokio::time::{timeout, Duration, Instant};

pub(super) const SUBPROTOCOL: &str = "canaveral.display.v1";
const FRAME_WINDOW: u32 = capability_host::DISPLAY_FRAME_BYTES as u32;
const IDLE: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Control {
    Credit { bytes: u32 },
    Close,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event<'a> {
    Open,
    Frame { frame: &'a DisplayFrame },
    FrameEnd { sequence: u64 },
    Resize { width: u32, height: u32 },
}

pub(super) async fn serve<S: Store>(
    state: &State<S>,
    socket: &mut WebSocket,
    caller: CapabilityCaller,
) -> Option<ErrorCode> {
    match inner(state, socket, caller).await {
        Ok(()) | Err(ErrorCode::CapabilityCancelled) => {
            let _ = timeout(SOCKET_SEND_TIMEOUT, socket.send(Message::Close(None))).await;
            None
        }
        Err(ErrorCode::CapabilityChannelLost) => {
            capability_host::revalidate(&*state.store, &state.capability_clock, caller)
                .await
                .err()
                .or(Some(ErrorCode::CapabilityChannelLost))
        }
        Err(error) => Some(error),
    }
}

async fn inner<S: Store>(
    state: &State<S>,
    socket: &mut WebSocket,
    caller: CapabilityCaller,
) -> Result<(), ErrorCode> {
    let Some(open) = receive_text(Instant::now() + Duration::from_secs(5), socket).await? else {
        return Ok(());
    };
    let call: CapabilityCall =
        serde_json::from_str(&open).map_err(|_| ErrorCode::InvalidRequest)?;
    call.request
        .validate_arguments()
        .map_err(capability_host::contract_error)?;
    if call.request.operation != Operation::DisplayFrames || call.request.mutation.is_some() {
        return Err(ErrorCode::InvalidRequest);
    }
    let args: DisplayFrames = call
        .request
        .args()
        .map_err(capability_host::contract_error)?;
    let mut stream = state
        .capabilities
        .open_display(caller, call.channel, args)
        .await?;
    if !send(socket, Event::Open).await {
        return Ok(());
    }
    let check = || capability_host::revalidate(&*state.store, &state.capability_clock, caller);
    let mut previous_size = None;
    loop {
        // One grant reserves one bounded frame. No snapshot is retained
        // while waiting for credit from a slow viewer.
        let control = tokio::select! {
            result = receive_text(Instant::now() + IDLE, socket) => result?,
            error = stream.closed() => return Err(error),
            result = state.capabilities.channel_end(caller, call.channel) => return result,
        };
        let Some(control) = control else {
            return Ok(());
        };
        match serde_json::from_str(&control).map_err(|_| ErrorCode::InvalidRequest)? {
            Control::Close => return Ok(()),
            Control::Credit { bytes } if bytes == FRAME_WINDOW => {}
            Control::Credit { .. } => return Err(ErrorCode::CapabilityLimitExceeded),
        }
        let frame = tokio::select! {
            frame = stream.next() => frame?,
            result = state.capabilities.channel_end(caller, call.channel) => return result,
            result = wait_for_viewer_close(socket) => return result,
        };
        if frame.bytes.len() > FRAME_WINDOW as usize {
            return Err(ErrorCode::CapabilityLimitExceeded);
        }
        let size = (frame.descriptor.width, frame.descriptor.height);
        let send_frame = deliver(socket, &frame, previous_size, check);
        tokio::select! {
            biased;
            error = stream.closed() => return Err(error),
            result = state.capabilities.channel_end(caller, call.channel) => return result,
            result = send_frame => result?,
        }
        stream.delivered();
        previous_size = Some(size);
    }
}

async fn wait_for_viewer_close(socket: &mut WebSocket) -> Result<(), ErrorCode> {
    loop {
        match socket.recv().await {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Text(text)))
                if matches!(serde_json::from_str(&text), Ok(Control::Close)) =>
            {
                return Ok(())
            }
            Some(Ok(Message::Text(_) | Message::Binary(_))) => {
                return Err(ErrorCode::InvalidRequest)
            }
            _ => return Ok(()),
        }
    }
}

async fn deliver<F>(
    socket: &mut impl DisplayOutput,
    frame: &DisplayImage,
    previous_size: Option<(u32, u32)>,
    check: impl Fn() -> F,
) -> Result<(), ErrorCode>
where
    F: Future<Output = Result<(), ErrorCode>>,
{
    let size = (frame.descriptor.width, frame.descriptor.height);
    if previous_size.is_some_and(|previous| previous != size) {
        check().await?;
        send_message(
            socket,
            encode(Event::Resize {
                width: size.0,
                height: size.1,
            })?,
        )
        .await?;
    }
    check().await?;
    send_message(
        socket,
        encode(Event::Frame {
            frame: &frame.descriptor,
        })?,
    )
    .await?;
    for chunk in frame.bytes.chunks(CHUNK_BYTES) {
        check().await?;
        send_message(socket, Message::Binary(chunk.to_vec().into())).await?;
    }
    check().await?;
    send_message(
        socket,
        encode(Event::FrameEnd {
            sequence: frame.descriptor.sequence,
        })?,
    )
    .await
}

fn encode(event: Event<'_>) -> Result<Message, ErrorCode> {
    serde_json::to_string(&event)
        .map(|event| Message::Text(event.into()))
        .map_err(|_| ErrorCode::Internal)
}

trait DisplayOutput {
    fn send_image_part(&mut self, message: Message) -> impl Future<Output = Result<(), ()>> + Send;
}

impl DisplayOutput for WebSocket {
    async fn send_image_part(&mut self, message: Message) -> Result<(), ()> {
        self.send(message).await.map_err(|_| ())
    }
}

async fn send_message(socket: &mut impl DisplayOutput, message: Message) -> Result<(), ErrorCode> {
    timeout(SOCKET_SEND_TIMEOUT, socket.send_image_part(message))
        .await
        .map_err(|_| ErrorCode::CapabilityDeadlineExceeded)?
        .map_err(|_| ErrorCode::CapabilityChannelLost)
}

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_capability::Manifest;
    use std::sync::Mutex;

    struct Recorder<'a>(&'a Mutex<Vec<Message>>);

    impl DisplayOutput for Recorder<'_> {
        async fn send_image_part(&mut self, message: Message) -> Result<(), ()> {
            self.0.lock().unwrap().push(message);
            Ok(())
        }
    }

    #[tokio::test]
    async fn revoked_image_has_no_completion_marker() {
        let messages = Mutex::new(Vec::new());
        let mut collector = Recorder(&messages);
        let bytes = vec![1, 2, 3];
        let frame = DisplayImage {
            descriptor: DisplayFrame {
                sequence: 1,
                width: 1,
                height: 1,
                mime: "image/png".into(),
                manifest: Manifest::of(&bytes),
            },
            bytes,
        };
        let check = || {
            std::future::ready(if messages.lock().unwrap().len() >= 2 {
                Err(ErrorCode::CapabilityLeaseEnded)
            } else {
                Ok(())
            })
        };
        assert_eq!(
            deliver(&mut collector, &frame, None, check).await,
            Err(ErrorCode::CapabilityLeaseEnded),
        );
        let messages = messages.into_inner().unwrap();
        assert_eq!(messages.len(), 2);
        assert!(matches!(messages[0], Message::Text(_)));
        assert!(matches!(messages[1], Message::Binary(_)));
    }
}
