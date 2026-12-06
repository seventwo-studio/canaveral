use crate::{
    api::State,
    auth,
    cursor::{Owner, Position},
    now, ApiResult, Limits,
};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        FromRequestParts,
    },
    http::{header, request::Parts, uri::Authority},
    response::Response,
};
use canaveral_domain::*;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{watch, OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use uuid::Uuid;

const PROTOCOL: &str = "canaveral.watch.v1";
const SEND_LIMIT: Duration = Duration::from_millis(250);
const READ_LIMIT: Duration = Duration::from_secs(2);

/// Coalesces committed changes and wakes idle streams. A writer outside the
/// HTTP adapter must notify after a proposal so its changes can be observed.
#[derive(Clone, Debug)]
pub struct ChangeSignal(watch::Sender<()>);

impl Default for ChangeSignal {
    fn default() -> Self {
        Self(watch::channel(()).0)
    }
}

impl ChangeSignal {
    pub fn notify(&self) {
        self.0.send_replace(());
    }

    fn subscribe(&self) -> watch::Receiver<()> {
        self.0.subscribe()
    }
}

type Owners = Arc<Mutex<BTreeMap<Owner, usize>>>;

pub(crate) struct Admission {
    permits: Arc<Semaphore>,
    per_owner: usize,
    owners: Owners,
}

impl Admission {
    pub(crate) fn new(limits: Limits) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(limits.watch_streams)),
            per_owner: limits.watches_per_principal,
            owners: Owners::default(),
        }
    }

    fn take(&self) -> ApiResult<AdmissionPermit> {
        let permit = Arc::clone(&self.permits)
            .try_acquire_owned()
            .map_err(|_| ErrorCode::RateLimited)?;
        Ok(AdmissionPermit {
            _total: permit,
            owner: None,
        })
    }

    fn attach(&self, permit: &mut AdmissionPermit, owner: Owner) -> ApiResult<()> {
        let mut owners = self.owners.lock().map_err(|_| ErrorCode::Internal)?;
        let count = owners.entry(owner).or_default();
        if *count >= self.per_owner {
            return Err(ErrorCode::RateLimited.into());
        }
        *count += 1;
        permit.owner = Some((Arc::clone(&self.owners), owner));
        Ok(())
    }
}

struct AdmissionPermit {
    _total: OwnedSemaphorePermit,
    owner: Option<(Owners, Owner)>,
}

impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        if let Some((owners, owner)) = &self.owner {
            if let Ok(mut owners) = owners.lock() {
                let count = owners.get_mut(owner).expect("registered stream");
                *count -= 1;
                if *count == 0 {
                    owners.remove(owner);
                }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Request {
    scope: Kind,
    organisation_id: Option<Uuid>,
    project_id: Option<Uuid>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Installation,
    Organisation,
    Project,
}

fn request_scope(query: Option<&str>) -> ApiResult<(WatchScope, Option<String>)> {
    let input: Request = serde_urlencoded::from_str(query.unwrap_or_default())
        .map_err(|_| ErrorCode::InvalidRequest)?;
    let scope = match (input.scope, input.organisation_id, input.project_id) {
        (Kind::Installation, None, None) => WatchScope::Installation,
        (Kind::Organisation, Some(organisation_id), None) => {
            WatchScope::Organisation { organisation_id }
        }
        (Kind::Project, Some(organisation_id), Some(project_id)) => WatchScope::Project {
            project: ProjectScope {
                organisation_id,
                project_id,
            },
        },
        _ => return Err(ErrorCode::InvalidRequest.into()),
    };
    Ok((scope, input.cursor))
}

fn check_host(parts: &Parts, origin: &str, secure: bool) -> ApiResult<()> {
    let bad = ErrorCode::OriginRejected;
    let host = auth::single_header(&parts.headers, header::HOST.as_str(), bad)?
        .and_then(|host| host.parse::<Authority>().ok())
        .ok_or(bad)?;
    let expected = origin
        .split_once("://")
        .and_then(|(_, authority)| authority.parse::<Authority>().ok())
        .ok_or(ErrorCode::Internal)?;
    let default_port = if secure { 443 } else { 80 };
    if host.as_str().contains('@')
        || !host.host().eq_ignore_ascii_case(expected.host())
        || host.port_u16().unwrap_or(default_port) != expected.port_u16().unwrap_or(default_port)
    {
        return Err(bad.into());
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Viewer {
    actor: Actor,
    owner: Owner,
    expires_at: Option<u64>,
}

async fn viewer<S: Store>(state: &State<S>, actor: Actor) -> Result<Viewer, WatchRefusal> {
    let (owner, expires_at) = match actor {
        Actor::Session(_) => {
            let view = timeout(
                READ_LIMIT.min(state.config.limits.request_timeout / 2),
                state.read(actor, QueryKind::Session),
            )
            .await
            .map_err(|_| WatchRefusal::StoreUnavailable)?
            .map_err(|error| refusal(error.0, false))?;
            let View::Session(session) = view.value else {
                return Err(WatchRefusal::StoreUnavailable);
            };
            (Owner::Account(session.account_id), Some(session.expires_at))
        }
        Actor::ProjectKey(verifier) => (Owner::Key(verifier), None),
        _ => return Err(WatchRefusal::Unauthenticated),
    };
    Ok(Viewer {
        actor,
        owner,
        expires_at,
    })
}

pub(crate) async fn upgrade<S: Store + 'static>(
    state: Arc<State<S>>,
    mut parts: Parts,
) -> ApiResult<Response> {
    auth::origin(
        &parts.headers,
        &state.config.origin,
        auth::browser_cookie(&parts.headers),
    )?;
    check_host(&parts, &state.config.origin, state.config.secure)?;
    let ws = WebSocketUpgrade::from_request_parts(&mut parts, &state)
        .await
        .map_err(|_| ErrorCode::UpgradeRequired)?;
    if !ws.requested_protocols().any(|value| value == PROTOCOL) {
        return Err(ErrorCode::UpgradeRequired.into());
    }
    let (scope, cursor) = request_scope(parts.uri.query())?;
    let mut admission = state.watch_limits.take()?;
    let actor = auth::authenticate(&parts.headers)
        .map_or(Actor::Anonymous, |credentials| credentials.actor);
    let viewer = viewer(&state, actor).await;
    if let Ok(viewer) = &viewer {
        state.watch_limits.attach(&mut admission, viewer.owner)?;
    }
    let connection = parts.extensions.remove::<Arc<OwnedSemaphorePermit>>();
    let changes = state.config.change_signal.subscribe();
    Ok(ws
        .protocols([PROTOCOL])
        .max_message_size(1024)
        .max_frame_size(1024)
        .write_buffer_size(0)
        .max_write_buffer_size(32 * 1024)
        .on_upgrade(move |mut socket| async move {
            let _admission = admission;
            let _connection = connection;
            let result = tokio::select! {
                result = serve_watch(&mut socket, &state, viewer, scope, cursor, changes) => result,
                () = stopped(state.shutdown.clone()) => {
                    close(&mut socket, 1001).await;
                    return;
                }
            };
            if let Err(refusal) = result {
                if send(&mut socket, WatchMessage::problem(refusal)).await {
                    close(&mut socket, refusal.close_code()).await;
                }
            }
        }))
}

fn refusal(code: ErrorCode, established: bool) -> WatchRefusal {
    match code {
        ErrorCode::Unauthenticated | ErrorCode::InvalidCredentials if !established => {
            WatchRefusal::Unauthenticated
        }
        ErrorCode::Unauthenticated
        | ErrorCode::InvalidCredentials
        | ErrorCode::Forbidden
        | ErrorCode::NotFound => WatchRefusal::NoAccess,
        ErrorCode::CursorExpired => WatchRefusal::CursorExpired,
        _ => WatchRefusal::StoreUnavailable,
    }
}

async fn stopped(stop: Option<watch::Receiver<()>>) {
    if let Some(mut stop) = stop {
        let _ = stop.changed().await;
    } else {
        std::future::pending::<()>().await;
    }
}

async fn close(socket: &mut WebSocket, code: u16) {
    let frame = CloseFrame {
        code,
        reason: "".into(),
    };
    let _ = timeout(SEND_LIMIT, socket.send(Message::Close(Some(frame)))).await;
}

async fn serve_watch<S: Store>(
    socket: &mut WebSocket,
    state: &State<S>,
    viewer: Result<Viewer, WatchRefusal>,
    watch: WatchScope,
    resume: Option<String>,
    mut changes: watch::Receiver<()>,
) -> Result<(), WatchRefusal> {
    let viewer = viewer?;
    let snapshot = timeout(
        READ_LIMIT,
        state.read(viewer.actor, QueryKind::WatchCheckpoint(watch)),
    )
    .await
    .map_err(|_| WatchRefusal::StoreUnavailable)?
    .map_err(|error| refusal(error.0, false))?;
    let View::WatchCheckpoint(grant) = snapshot.value else {
        return Err(WatchRefusal::StoreUnavailable);
    };
    let mut cursor = match resume {
        None => snapshot.cursor,
        Some(token) => match state.sealer.open(viewer.owner, &token) {
            Ok(Position::Watch {
                scope,
                grant: prior,
                cursor,
            }) if scope == watch && prior == grant => cursor,
            _ => return Err(WatchRefusal::CursorExpired),
        },
    };
    let mut scope = Scope {
        actor: viewer.actor,
        watch,
        grant,
        at: now(),
        limit: 1,
    };
    let remain = async {
        if let Some(expires_at) = viewer.expires_at {
            tokio::time::sleep(Duration::from_secs(expires_at.saturating_sub(now()))).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(remain);
    let mut ready = true;
    let mut established = false;
    let mut sent = false;
    loop {
        tokio::select! {
            biased;
            () = &mut remain => return Err(WatchRefusal::NoAccess),
            () = std::future::ready(()), if ready => {}
            _ = changes.changed() => {}
            result = socket.recv() => {
                match result {
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Ok(Message::Text(_) | Message::Binary(_))) => {
                        close(socket, 1008).await;
                        return Ok(());
                    }
                    _ => return Ok(()),
                }
                continue;
            }
        }
        changes.borrow_and_update();
        scope.at = now();
        let (batch, frame) = timeout(
            READ_LIMIT,
            next_frame(state, viewer.owner, scope, cursor, !sent),
        )
        .await
        .map_err(|_| WatchRefusal::StoreUnavailable)?
        .map_err(|error| refusal(error.0, established))?;
        ready = batch.more;
        cursor = batch.cursor;
        established = true;
        if let Some(frame) = frame {
            // Nothing from the store or the mutation gate is held during I/O.
            // If a mutation completed before this write started, re-check
            // access before sending the prepared frame.
            if changes.has_changed().unwrap_or(false) {
                ready = true;
                cursor = batch.previous;
                continue;
            }
            if !send(socket, frame).await {
                return Ok(());
            }
            sent = true;
        }
    }
}

struct Advance {
    previous: Cursor,
    cursor: Cursor,
    more: bool,
}

async fn next_frame<S: Store>(
    state: &State<S>,
    owner: Owner,
    scope: Scope,
    previous: Cursor,
    initial: bool,
) -> ApiResult<(Advance, Option<WatchMessage>)> {
    let _permit = state.changes.read().await;
    let batch = state.store.changes(scope, previous).await??;
    let record = batch.records.into_iter().next();
    let advance = Advance {
        previous,
        cursor: record.as_ref().map_or(batch.cursor, |record| record.cursor),
        more: batch.more
            || record
                .as_ref()
                .is_some_and(|record| record.cursor != batch.cursor),
    };
    let frame = match record {
        Some(record) => WatchMessage::change(record, token(state, owner, scope, advance.cursor)?)
            .map_err(|_| ErrorCode::Internal)?,
        None if initial => Some(WatchMessage::checkpoint(token(
            state,
            owner,
            scope,
            advance.cursor,
        )?)),
        None => None,
    };
    Ok((advance, frame))
}

async fn send(socket: &mut WebSocket, frame: WatchMessage) -> bool {
    let Ok(frame) = serde_json::to_string(&frame) else {
        return false;
    };
    bounded_send(socket.send(Message::Text(frame.into()))).await
}

async fn bounded_send<E>(operation: impl std::future::Future<Output = Result<(), E>>) -> bool {
    matches!(timeout(SEND_LIMIT, operation).await, Ok(Ok(())))
}

fn token<S>(state: &State<S>, owner: Owner, scope: Scope, cursor: Cursor) -> ApiResult<String> {
    state.sealer.seal(
        owner,
        Position::Watch {
            scope: scope.watch,
            grant: scope.grant,
            cursor,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::build_state, ApiConfig};

    struct CheckpointStore;

    impl Store for CheckpointStore {
        async fn read(&self, _query: Query) -> ReadResult<Versioned<View>> {
            unreachable!("frame construction only scans changes")
        }

        async fn propose(&self, _command: Command) -> StorageResult<Outcome> {
            Ok(Applied::Empty.into())
        }

        async fn changes(&self, _scope: Scope, cursor: Cursor) -> ReadResult<Batch> {
            Ok(Ok(Batch {
                records: Vec::new(),
                cursor,
                more: false,
            }))
        }
    }

    #[tokio::test]
    async fn stalled_frame_delivery_does_not_hold_the_mutation_gate() {
        let state = build_state(
            Arc::new(CheckpointStore),
            ApiConfig {
                origin: "http://127.0.0.1".into(),
                secure: false,
                dashboard: None,
                limits: Limits::default(),
                change_signal: ChangeSignal::default(),
            },
            None,
            None,
        )
        .await
        .unwrap();
        let scope = Scope {
            actor: Actor::Anonymous,
            watch: WatchScope::Installation,
            grant: WatchGrant {
                membership_revision: Cursor::default(),
                scope_revision: Cursor::default(),
                organisation_revision: Cursor::default(),
            },
            at: now(),
            limit: 1,
        };
        let (_, frame) = next_frame(
            &state,
            Owner::Account(Uuid::new_v4()),
            scope,
            Cursor::default(),
            true,
        )
        .await
        .unwrap();
        assert!(frame.is_some());

        let delivery = bounded_send(std::future::pending::<Result<(), ()>>());
        let write = state.propose(CommandV1 {
            actor: Actor::Internal,
            at: now(),
            operation: None,
            if_match: None,
            mutation: Mutation::EditInstallation {
                name: "fixture".into(),
            },
        });
        tokio::pin!(delivery, write);
        tokio::select! {
            biased;
            _ = &mut delivery => panic!("a blocked delivery delayed a different client's write"),
            result = &mut write => assert_eq!(result.unwrap(), Applied::Empty),
        }
        assert!(!delivery.await);
    }
}
