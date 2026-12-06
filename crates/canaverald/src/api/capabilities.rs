use super::{bounded_body, input, required, Endpoint, Ids, State};
use crate::{
    auth,
    capability_host::{self as host, contract_error},
    now,
    transport::ConnectionPermit,
    ApiError, ApiResult, CapabilityCall, CapabilityCaller,
};
use axum::{
    body::Body,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        FromRequestParts, Path, Request,
    },
    http::{header, request::Parts, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use canaveral_agent_protocol::MAX_FRAME_BYTES;
use canaveral_capability::{Capability, Operation};
use canaveral_domain::{
    Applied, CommandV2, CredentialKind, ErrorCode, LeaseScope, Mutation, Problem, Store, Verifier,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::time::timeout;
use uuid::Uuid;

pub(super) const MAX_CAPABILITY_SOCKETS: usize = 32;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(300);
const SOCKET_SEND_TIMEOUT: Duration = Duration::from_secs(5);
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
            return issue(&state, &parts.headers, scope).await;
        }
        let verifier = bearer(&parts.headers)?;
        let target = host::authorise(&*state.store, scope, verifier).await?;
        let caller = CapabilityCaller { target, verifier };
        match endpoint {
            Endpoint::CapabilityAdvertisement => {
                let ad = state.capabilities.advertisement(caller).await?;
                Ok(Json(ad).into_response())
            }
            Endpoint::CapabilityInvoke => {
                let operation = ids.capability_operation.ok_or(ErrorCode::InvalidRequest)?;
                let call: CapabilityCall =
                    bounded_body(Request::from_parts(parts, body), MAX_FRAME_BYTES).await?;
                if !matches_path(&operation, call.request.operation) {
                    return Err(ErrorCode::InvalidRequest.into());
                }
                check_implemented(call.request.operation)?;
                if streaming(call.request.operation) {
                    return Err(ErrorCode::UpgradeRequired.into());
                }
                let result = invoke(&state, caller, call).await?;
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

async fn issue<S: Store + 'static>(
    state: &Arc<State<S>>,
    headers: &HeaderMap,
    scope: LeaseScope,
) -> ApiResult<Response> {
    let credentials = auth::authenticate(headers)?;
    if credentials.cookie {
        auth::origin(headers, &state.config.origin, true)?;
    }
    if !state.store.ephemeral_clock_available().await? {
        return Err(ErrorCode::EphemeralClockUnavailable.into());
    }
    let id = auth::single_header(headers, "operation-id", ErrorCode::InvalidRequest)?
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or(ErrorCode::InvalidRequest)?;
    let token = auth::generate(CredentialKind::LeaseKey)?;
    let verifier = auth::token_verifier(CredentialKind::LeaseKey, &token, ErrorCode::Internal)?;
    let mutation = Mutation::IssueLeaseKey { scope, verifier };
    // A retry never releases a second secret. The proposal's receipt binds the
    // specific verifier, and the lease record also refuses a second issuance.
    let fingerprint = input::fingerprint(&mutation, credentials.actor, None)?;
    let result = state
        .propose(CommandV2 {
            actor: credentials.actor,
            at: now(),
            operation: Some(canaveral_domain::Operation { id, fingerprint }),
            if_match: None,
            mutation,
        })
        .await;
    match result {
        Ok(Applied::Empty) => {
            Ok((StatusCode::CREATED, Json(json!({ "leaseKey": token }))).into_response())
        }
        Err(ApiError(ErrorCode::OperationConflict)) => Err(ErrorCode::LeaseKeyAlreadyIssued.into()),
        Err(error) => Err(error),
        Ok(_) => Err(ErrorCode::Internal.into()),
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

fn matches_path(path: &str, operation: Operation) -> bool {
    let default = serde_json::from_value::<Operation>(Value::String(path.to_owned()))
        .is_ok_and(|candidate| candidate == operation);
    if operation == Operation::FilesMkdir {
        // Creating a directory is a Files write operation.
        return path == "files.write";
    }
    default && (operation != Operation::Unknown || path.len() <= 64)
}

fn check_implemented(operation: Operation) -> ApiResult<()> {
    match operation.capability() {
        Capability::Files | Capability::Commands | Capability::Terminal => Ok(()),
        _ => Err(ErrorCode::CapabilityUnsupported.into()),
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
) -> ApiResult<Value> {
    check_implemented(call.request.operation)?;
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
    let ws = WebSocketUpgrade::from_request_parts(&mut parts, &state)
        .await
        .map_err(|_| ErrorCode::UpgradeRequired)?;
    if !ws.requested_protocols().any(|value| value == SUBPROTOCOL) {
        return Err(ErrorCode::UpgradeRequired.into());
    }
    let permit = state
        .capability_sockets
        .clone()
        .try_acquire_owned()
        .map_err(|_| ErrorCode::CapabilityBusy)?;
    let connection = parts.extensions.remove::<Arc<ConnectionPermit>>();
    let changes = state.config.change_signal.subscribe();
    Ok(ws.protocols([SUBPROTOCOL])
        .max_message_size(MAX_FRAME_BYTES)
        .max_frame_size(MAX_FRAME_BYTES)
        .write_buffer_size(0)
        .max_write_buffer_size(MAX_FRAME_BYTES * 2)
        .on_upgrade(move |mut socket| async move {
            let _admission = (permit, connection);
            let result = tokio::select! {
                biased;
                error = host::monitor(&*state.store, caller, changes, state.shutdown.clone()) => Some(error),
                result = serve(&state, &mut socket, caller) => result,
            };
            if let Some(error) = result {
                tracing::info!(code = error.code(), "capability stream closed");
                let _ = send(&mut socket, Frame::Problem { problem: error.into() }).await;
            }
        }))
}

async fn serve<S: Store>(
    state: &State<S>,
    socket: &mut WebSocket,
    caller: CapabilityCaller,
) -> Option<ErrorCode> {
    loop {
        let frame = match timeout(SOCKET_TIMEOUT, socket.recv()).await {
            Ok(Some(Ok(Message::Text(text)))) => text,
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            Ok(Some(Ok(Message::Binary(_)))) => return Some(ErrorCode::InvalidRequest),
            Ok(_) => return None,
            Err(_) => return Some(ErrorCode::CapabilityDeadlineExceeded),
        };
        let call = match serde_json::from_str::<CapabilityCall>(&frame) {
            Ok(call) => call,
            Err(_) => return Some(ErrorCode::InvalidRequest),
        };
        let response = match invoke(state, caller, call).await {
            Ok(value) => Frame::Result { value },
            Err(error)
                if matches!(
                    error.0,
                    ErrorCode::CapabilityLeaseEnded | ErrorCode::EphemeralClockUnavailable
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

async fn send(socket: &mut WebSocket, frame: Frame) -> bool {
    let Ok(data) = serde_json::to_string(&frame) else {
        return false;
    };
    matches!(
        timeout(SOCKET_SEND_TIMEOUT, socket.send(Message::Text(data.into()))).await,
        Ok(Ok(()))
    )
}
