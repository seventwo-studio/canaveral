use super::{bounded_body, required, Endpoint, Ids, State};
use crate::{
    auth,
    capability_host::{self as host, contract_error},
    now,
    transport::ConnectionPermit,
    ApiResult, CapabilityCall, CapabilityCaller,
};
use axum::{
    body::Body,
    extract::{
        ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade},
        FromRequestParts, Path, Request,
    },
    http::{header, request::Parts, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use canaveral_agent_protocol::MAX_FRAME_BYTES;
use canaveral_capability::Operation;
use canaveral_domain::{
    Applied, CommandV2, CredentialKind, ErrorCode, Fingerprint, LeaseScope, Mutation, Problem,
    QueryKind, Store, Verifier, View,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::future::Future;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::{timeout, timeout_at, Instant};
use uuid::Uuid;

const MAX_CAPABILITY_SOCKETS: usize = 32;
const MAX_CAPABILITY_SOCKETS_PER_ORGANISATION: usize = MAX_CAPABILITY_SOCKETS / 2;
const MAX_SOCKETS_PER_LEASE: usize = 4;
const MAX_LEASE_CLAIM_ATTEMPTS: usize = 3;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(300);
pub(super) const SOCKET_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const SUBPROTOCOL: &str = "canaveral.capability.v1";

pub(super) async fn dispatch<S: Store + 'static>(
    state: Arc<State<S>>,
    endpoint: Endpoint,
    mut parts: Parts,
    body: Body,
) -> ApiResult<Response> {
    let lease = async {
        let Path(ids) = Path::<Ids>::from_request_parts(&mut parts, &state)
            .await
            .map_err(|_| ErrorCode::NotFound)?;
        let scope = LeaseScope {
            project: ids.project().map_err(|_| ErrorCode::NotFound)?,
            request_id: required(ids.request_id).map_err(|_| ErrorCode::NotFound)?,
            lease_id: required(ids.lease_id).map_err(|_| ErrorCode::NotFound)?,
        };
        auth::origin(&parts.headers, &state.config.origin, false)?;
        if matches!(endpoint, Endpoint::LeaseKey) {
            return issue(&state, parts, body, scope).await;
        }
        let verifier = bearer(&parts.headers)?;
        let target =
            host::authorise(&*state.store, &state.capability_clock, scope, verifier).await?;
        let caller = CapabilityCaller { target, verifier };
        match endpoint {
            Endpoint::CapabilityAdvertisement => {
                let ad = state.capabilities.advertisement(caller).await?;
                Ok(Json(ad).into_response())
            }
            Endpoint::CapabilityInvoke => {
                let operation = ids.capability_operation.ok_or(ErrorCode::InvalidRequest)?;
                let operation_id = if matches!(
                    operation.as_str(),
                    "lifecycle.start" | "lifecycle.stop" | "lifecycle.restart"
                ) {
                    auth::single_header(&parts.headers, "operation-id", ErrorCode::InvalidRequest)?
                        .and_then(|value| Uuid::parse_str(value).ok())
                        .filter(|id| !id.is_nil())
                } else {
                    None
                };
                let call: CapabilityCall =
                    bounded_body(Request::from_parts(parts, body), MAX_FRAME_BYTES).await?;
                check_path(&operation, call.request.operation)?;
                if streaming(call.request.operation) {
                    return Err(ErrorCode::UpgradeRequired.into());
                }
                let result = invoke(&state, caller, call, operation_id).await?;
                Ok(Json(result).into_response())
            }
            Endpoint::CapabilityStream => upgrade(state, parts, caller).await,
            _ => Err(ErrorCode::Internal.into()),
        }
    };
    let response: ApiResult<Response> = lease.await;
    if let Err(error) = &response {
        tracing::info!(code = error.0.code(), "capability access refused");
    }
    response
}

/// The claim names the request generation it acts on, as cancel, renew and
/// release do.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LeaseKeyClaim {
    generation: u64,
}

async fn issue<S: Store + 'static>(
    state: &Arc<State<S>>,
    parts: Parts,
    body: Body,
    scope: LeaseScope,
) -> ApiResult<Response> {
    let headers = &parts.headers;
    let credentials = auth::authenticate(headers)?;
    if credentials.cookie {
        auth::origin(headers, &state.config.origin, true)?;
    }
    let id = auth::single_header(headers, "operation-id", ErrorCode::InvalidRequest)?
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or(ErrorCode::InvalidRequest)?;
    let LeaseKeyClaim { generation } = super::body(Request::from_parts(parts, body)).await?;
    let token = auth::generate(CredentialKind::LeaseKey)?;
    let verifier = auth::token_verifier(CredentialKind::LeaseKey, &token, ErrorCode::Internal)?;
    // The receipt binds the request's scope and principal. The generated
    // verifier and the expected previous digest stay outside the intent hash.
    let intent = serde_json::to_vec(&("issue_lease_key", scope, generation))
        .map_err(|_| ErrorCode::Internal)?;
    let fingerprint = Fingerprint::of(&intent);
    state.capability_clock.sample(&*state.store).await?;
    let previous = claim_precondition(state, credentials.actor, scope).await?;
    for attempt in 1..=MAX_LEASE_CLAIM_ATTEMPTS {
        let result = state
            .propose(CommandV2 {
                actor: credentials.actor,
                at: now(),
                operation: Some(canaveral_domain::Operation { id, fingerprint }),
                if_match: None,
                mutation: Mutation::IssueLeaseKey {
                    scope,
                    generation,
                    previous,
                    verifier,
                },
            })
            .await;
        match result {
            Ok(Applied::Empty) => {
                return Ok(
                    (StatusCode::CREATED, Json(json!({ "leaseKey": token }))).into_response()
                );
            }
            Err(error) if error.0 == ErrorCode::LeaseKeyClaimRaced => {
                if attempt == MAX_LEASE_CLAIM_ATTEMPTS {
                    return Err(error);
                }
                state.capability_clock.sample(&*state.store).await?;
                if claim_precondition(state, credentials.actor, scope).await? != previous {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
            Ok(_) => return Err(ErrorCode::Internal.into()),
        }
    }
    Err(ErrorCode::LeaseKeyClaimRaced.into())
}

async fn claim_precondition<S: Store>(
    state: &State<S>,
    actor: canaveral_domain::Actor,
    scope: LeaseScope,
) -> ApiResult<Option<Fingerprint>> {
    match state
        .read(actor, QueryKind::LeaseKeyPrevious { scope })
        .await
    {
        Ok(view) => match view.value {
            View::LeaseKeyPrevious(previous) => Ok(previous),
            _ => Err(ErrorCode::Internal.into()),
        },
        // Replicated apply records normal refusals for this operation ID.
        Err(error) if error.0 == ErrorCode::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn bearer(headers: &HeaderMap) -> ApiResult<Verifier> {
    let bad = ErrorCode::NotFound;
    let header = auth::single_header(headers, header::AUTHORIZATION.as_str(), bad)?.ok_or(bad)?;
    let (scheme, key) = header.split_once(' ').ok_or(bad)?;
    if !scheme.eq_ignore_ascii_case("leasekey") {
        return Err(bad.into());
    }
    auth::token_verifier(CredentialKind::LeaseKey, key, bad)
}

fn check_path(path: &str, operation: Operation) -> ApiResult<()> {
    let path_operation = Operation::ALL
        .iter()
        .copied()
        .find(|candidate| candidate.wire_name() == Some(path));
    match (path_operation, operation) {
        (None, Operation::Unknown) => Err(ErrorCode::CapabilityUnsupported.into()),
        (Some(Operation::FilesWrite), Operation::FilesMkdir) => Ok(()),
        (Some(known), actual) if known == actual && actual != Operation::FilesMkdir => Ok(()),
        _ => Err(ErrorCode::InvalidRequest.into()),
    }
}

#[derive(Default)]
pub(crate) struct SocketAdmission(Mutex<BTreeMap<LeaseScope, usize>>);

impl SocketAdmission {
    fn take(self: &Arc<Self>, scope: LeaseScope) -> ApiResult<SocketPermit> {
        let mut sockets = self.0.lock().map_err(|_| ErrorCode::Internal)?;
        if sockets.values().sum::<usize>() >= MAX_CAPABILITY_SOCKETS {
            return Err(ErrorCode::CapabilityBusy.into());
        }
        if sockets
            .iter()
            .filter(|(active, _)| active.project.organisation_id == scope.project.organisation_id)
            .map(|(_, count)| count)
            .sum::<usize>()
            >= MAX_CAPABILITY_SOCKETS_PER_ORGANISATION
        {
            return Err(ErrorCode::CapabilityBusy.into());
        }
        let count = sockets.entry(scope).or_default();
        if *count >= MAX_SOCKETS_PER_LEASE {
            return Err(ErrorCode::CapabilityBusy.into());
        }
        *count += 1;
        Ok(SocketPermit {
            admission: self.clone(),
            scope,
        })
    }
}

struct SocketPermit {
    admission: Arc<SocketAdmission>,
    scope: LeaseScope,
}

impl Drop for SocketPermit {
    fn drop(&mut self) {
        if let Ok(mut sockets) = self.admission.0.lock() {
            if let std::collections::btree_map::Entry::Occupied(mut entry) =
                sockets.entry(self.scope)
            {
                if *entry.get() == 1 {
                    entry.remove();
                } else {
                    *entry.get_mut() -= 1;
                }
            }
        }
    }
}

fn streaming(operation: Operation) -> bool {
    matches!(
        operation,
        Operation::FilesUpload
            | Operation::FilesDownload
            | Operation::CommandsInspect
            | Operation::TerminalAttach
            | Operation::TerminalReconnect
            | Operation::TerminalWrite
    )
}

async fn invoke<S: Store>(
    state: &State<S>,
    caller: CapabilityCaller,
    call: CapabilityCall,
    operation_id: Option<Uuid>,
) -> ApiResult<Value> {
    if matches!(
        call.request.operation,
        Operation::LifecycleSnapshot | Operation::LifecycleRestore
    ) {
        return Err(ErrorCode::CapabilityUnsupported.into());
    }
    if let Some(operation) = host::LifecycleOperation::from_operation(call.request.operation) {
        call.request.validate_arguments().map_err(contract_error)?;
        if call.request.mutation.is_some() {
            return Err(ErrorCode::InvalidRequest.into());
        }
        state
            .capabilities
            .invoke_lifecycle(caller, call.channel, operation_id, operation)
            .await?;
        return Ok(json!({}));
    }
    let reply = state.capabilities.invoke(caller, call).await?;
    reply.decode().map_err(|error| contract_error(error).into())
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Frame {
    Result { value: Value },
    Problem { problem: Problem },
}

async fn upgrade<S: Store + 'static>(
    state: Arc<State<S>>,
    mut parts: Parts,
    caller: CapabilityCaller,
) -> ApiResult<Response> {
    let remote = match host::check_local(state.capability_node, caller.target) {
        Ok(()) => false,
        Err(ErrorCode::CapabilityRemote) if state.capability_remote_files => true,
        Err(error) => return Err(error.into()),
    };
    let ws = WebSocketUpgrade::from_request_parts(&mut parts, &state)
        .await
        .map_err(|_| ErrorCode::UpgradeRequired)?;
    let protocol = if ws
        .requested_protocols()
        .any(|value| value == super::capability_network::SUBPROTOCOL)
    {
        super::capability_network::SUBPROTOCOL
    } else if ws
        .requested_protocols()
        .any(|value| value == super::capability_display::SUBPROTOCOL)
    {
        super::capability_display::SUBPROTOCOL
    } else if ws.requested_protocols().any(|value| value == SUBPROTOCOL) {
        SUBPROTOCOL
    } else {
        return Err(ErrorCode::UpgradeRequired.into());
    };
    if remote {
        if protocol != SUBPROTOCOL {
            return Err(ErrorCode::CapabilityRemote.into());
        }
        let status = state.capabilities.advertisement(caller).await?;
        if status.advertisement.operations.is_empty() {
            return Err(ErrorCode::CapabilityRemote.into());
        }
    }
    let permit = state.capability_sockets.take(caller.target.scope)?;
    let connection = parts.extensions.remove::<Arc<ConnectionPermit>>();
    let changes = state.config.change_signal.subscribe();
    Ok(ws.protocols([protocol])
        .max_message_size(MAX_FRAME_BYTES)
        .max_frame_size(MAX_FRAME_BYTES)
        .write_buffer_size(0)
        .max_write_buffer_size(MAX_FRAME_BYTES * 2)
        .on_upgrade(move |mut socket| async move {
            let _admission = (permit, connection);
            let result = tokio::select! {
                biased;
                error = host::monitor(&*state.store, &state.capability_clock, caller, changes, state.shutdown.clone()) => Some(error),
                result = async {
                    if protocol == super::capability_network::SUBPROTOCOL {
                        super::capability_network::serve(&state, &mut socket, caller).await
                    } else if protocol == super::capability_display::SUBPROTOCOL {
                        super::capability_display::serve(&state, &mut socket, caller).await
                    } else {
                        serve(&state, &mut socket, caller).await
                    }
                } => result,
            };
            if let Some(error) = result {
                tracing::info!(code = error.code(), "capability stream closed");
                let _ = timeout(SOCKET_SEND_TIMEOUT, async {
                    if send(&mut socket, Frame::Problem { problem: error.into() }).await {
                        let _ = socket.send(Message::Close(Some(CloseFrame {
                            code: close_code(error),
                            reason: error.code().into(),
                        }))).await;
                    }
                }).await;
            }
        }))
}

async fn serve<S: Store>(
    state: &State<S>,
    socket: &mut WebSocket,
    caller: CapabilityCaller,
) -> Option<ErrorCode> {
    let mut idle = Instant::now() + SOCKET_TIMEOUT;
    let mut channel = None;
    loop {
        let frame = tokio::select! {
            result = receive_text(idle, socket) => result,
            result = async {
                if let Some(channel) = channel {
                    state.capabilities.channel_end(caller, channel).await
                } else {
                    std::future::pending().await
                }
            } => return result.err(),
        };
        let frame = match frame {
            Ok(Some(text)) => text,
            Ok(None) => return None,
            Err(error) => return Some(error),
        };
        idle = Instant::now() + SOCKET_TIMEOUT;
        let call = match serde_json::from_str::<CapabilityCall>(&frame) {
            Ok(call) => call,
            Err(_) => return Some(ErrorCode::InvalidRequest),
        };
        let current_channel = call.channel;
        let request = invoke(state, caller, call, None);
        tokio::pin!(request);
        let result = loop {
            tokio::select! {
                // A disconnected client drops this waiter. An already dispatched
                // mutation still completes and records its receipt in the agent.
                frame = socket.recv() => match frame {
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Ok(Message::Text(_) | Message::Binary(_))) => return Some(ErrorCode::InvalidRequest),
                    _ => return None,
                },
                result = &mut request => break result,
            }
        };
        let response = match result {
            Ok(value) => {
                channel = Some(current_channel);
                Frame::Result { value }
            }
            Err(error)
                if matches!(
                    error.0,
                    ErrorCode::CapabilityLeaseEnded
                        | ErrorCode::EphemeralClockUnavailable
                        | ErrorCode::CapabilityChannelLost
                        | ErrorCode::Unavailable
                ) =>
            {
                return Some(error.0)
            }
            Err(error) => {
                tracing::info!(code = error.0.code(), "capability operation refused");
                Frame::Problem {
                    problem: error.0.into(),
                }
            }
        };
        if !send(socket, response).await {
            return None;
        }
    }
}

pub(super) trait SocketRead {
    fn receive(&mut self) -> impl Future<Output = Option<Result<Message, ()>>> + Send;
}

impl SocketRead for WebSocket {
    async fn receive(&mut self) -> Option<Result<Message, ()>> {
        self.recv().await.map(|frame| frame.map_err(|_| ()))
    }
}

pub(super) async fn receive_text(
    deadline: Instant,
    socket: &mut impl SocketRead,
) -> Result<Option<Utf8Bytes>, ErrorCode> {
    loop {
        match timeout_at(deadline, socket.receive()).await {
            Ok(Some(Ok(Message::Text(text)))) => return Ok(Some(text)),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
            Ok(Some(Ok(Message::Binary(_)))) => return Err(ErrorCode::InvalidRequest),
            Ok(_) => return Ok(None),
            Err(_) => return Err(ErrorCode::CapabilityDeadlineExceeded),
        }
    }
}

fn close_code(error: ErrorCode) -> u16 {
    match error {
        ErrorCode::InvalidRequest
        | ErrorCode::CapabilityLimitExceeded
        | ErrorCode::CapabilityDisplaySizeExceeded => 4400,
        ErrorCode::NotFound | ErrorCode::CapabilityNotFound => 4404,
        ErrorCode::CapabilityDeadlineExceeded => 4408,
        ErrorCode::CapabilityLeaseEnded => 4410,
        ErrorCode::CapabilityChannelLost => 4412,
        _ => 1013,
    }
}

pub(super) async fn send(socket: &mut WebSocket, frame: impl Serialize) -> bool {
    let Ok(data) = serde_json::to_string(&frame) else {
        return false;
    };
    matches!(
        timeout(SOCKET_SEND_TIMEOUT, socket.send(Message::Text(data.into()))).await,
        Ok(Ok(()))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_domain::ProjectScope;

    #[test]
    fn socket_limits_are_global_per_organisation_and_per_lease() {
        let sockets = Arc::new(SocketAdmission::default());
        let scope = |org, lease| LeaseScope {
            project: ProjectScope {
                organisation_id: Uuid::from_u128(org),
                project_id: Uuid::from_u128(lease + 200),
            },
            request_id: Uuid::from_u128(lease + 100),
            lease_id: Uuid::from_u128(lease),
        };
        let mut permits: Vec<_> = (0..4).map(|_| sockets.take(scope(1, 1)).unwrap()).collect();
        let busy = |scope| {
            assert_eq!(
                sockets.take(scope).err().unwrap().0,
                ErrorCode::CapabilityBusy
            )
        };
        busy(scope(1, 1));
        drop(permits.pop());
        permits.push(sockets.take(scope(1, 1)).unwrap());
        for lease in 2..=13 {
            permits.push(sockets.take(scope(1, lease)).unwrap());
        }
        busy(scope(1, 14));
        permits.push(sockets.take(scope(2, 1)).unwrap());
        drop(permits.remove(0));
        permits.push(sockets.take(scope(1, 14)).unwrap());
        for lease in 2..=16 {
            permits.push(sockets.take(scope(2, lease)).unwrap());
        }
        busy(scope(3, 1));
        drop(permits.pop());
        assert!(sockets.take(scope(3, 1)).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_frames_do_not_extend_socket_idle_and_binary_is_refused() {
        let deadline = Instant::now() + SOCKET_TIMEOUT;
        struct Frames(bool, bool);
        impl SocketRead for Frames {
            async fn receive(&mut self) -> Option<Result<Message, ()>> {
                if self.0 {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Some(Ok(Message::Ping(Vec::new().into())))
                } else if std::mem::replace(&mut self.1, true) {
                    None
                } else {
                    Some(Ok(Message::Binary(vec![1].into())))
                }
            }
        }
        let result = receive_text(deadline, &mut Frames(true, false)).await;
        assert!(matches!(result, Err(ErrorCode::CapabilityDeadlineExceeded)));
        assert_eq!(Instant::now(), deadline);
        let result = receive_text(Instant::now() + SOCKET_TIMEOUT, &mut Frames(false, false)).await;
        assert!(matches!(result, Err(ErrorCode::InvalidRequest)));
    }
}
