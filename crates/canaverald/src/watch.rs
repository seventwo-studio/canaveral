use crate::{
    api::{resource_json, State},
    cursor::{Owner, Position},
    now, ApiResult,
};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        FromRequestParts,
    },
    http::request::Parts,
    response::Response,
};
use canaveral_domain::*;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::time::{interval, timeout, MissedTickBehavior};
use uuid::Uuid;

const PROTOCOL: &str = "canaveral.watch.v1";
const POLL: Duration = Duration::from_millis(100);
const SEND_LIMIT: Duration = Duration::from_millis(250);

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

pub(crate) async fn upgrade<S: Store + 'static>(
    state: Arc<State<S>>,
    mut parts: Parts,
    actor: Actor,
) -> ApiResult<Response> {
    let ws = WebSocketUpgrade::from_request_parts(&mut parts, &state)
        .await
        .map_err(|_| ErrorCode::UpgradeRequired)?;
    if !ws.requested_protocols().any(|value| value == PROTOCOL) {
        return Err(ErrorCode::UpgradeRequired.into());
    }
    let input: Request = serde_urlencoded::from_str(parts.uri.query().unwrap_or_default())
        .map_err(|_| ErrorCode::InvalidRequest)?;
    let watch = match (input.scope, input.organisation_id, input.project_id) {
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
    let snapshot = state.read(actor, QueryKind::WatchCheckpoint(watch)).await?;
    let View::WatchCheckpoint(grant) = snapshot.value else {
        return Err(ErrorCode::Internal.into());
    };
    let owner = state.owner(actor).await?;
    let scope = Scope {
        actor,
        watch,
        grant,
        at: now(),
        limit: 1,
    };
    let cursor = match input.cursor {
        None => snapshot.cursor,
        Some(token) => match state.sealer.open(owner, &token)? {
            Position::Watch {
                scope: bound,
                grant: prior,
                cursor,
            } if bound == watch && prior == grant => {
                // Check retention and authority before upgrading, without consuming the batch.
                state.store.changes(scope, cursor).await??;
                cursor
            }
            _ => return Err(ErrorCode::CursorExpired.into()),
        },
    };
    Ok(ws.protocols([PROTOCOL])
        .max_message_size(1024)
        .max_frame_size(1024)
        .write_buffer_size(0)
        .max_write_buffer_size(32 * 1024)
        .on_upgrade(move |mut socket| async move {
            let result = tokio::select! {
                result = stream(&mut socket, &state, owner, scope, cursor) => result,
                () = stopped(state.shutdown.clone()) => {
                    close(&mut socket, 1001).await;
                    return;
                }
            };
            if let Err(error) = result {
                let code = match error.0 {
                    ErrorCode::CursorExpired => {
                        let frame = json!({"version": 1, "type": "problem", "problem": Problem::from(error.0)});
                        if !send(&mut socket, frame).await { return; }
                        4409
                    }
                    ErrorCode::Unauthenticated | ErrorCode::InvalidCredentials
                    | ErrorCode::NotFound | ErrorCode::Forbidden => 4403,
                    _ => 1011,
                };
                close(&mut socket, code).await;
            }
        }))
}

async fn stopped(stop: Option<tokio::sync::watch::Receiver<()>>) {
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

async fn stream<S: Store>(
    socket: &mut WebSocket,
    state: &State<S>,
    owner: Owner,
    mut scope: Scope,
    mut cursor: Cursor,
) -> ApiResult<()> {
    let mut timer = interval(POLL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut pending = false;
    let mut checkpoint_due = true;
    loop {
        tokio::select! {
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
            () = std::future::ready(()), if pending => {}
            _ = timer.tick() => {}
        }
        let _permit = state.changes.read().await;
        scope.at = now();
        let batch = state.store.changes(scope, cursor).await??;
        pending = batch.more;
        cursor = batch.cursor;
        if let Some(record) = batch.records.into_iter().next() {
            let frame = event(state, owner, scope, record)?;
            if !send(socket, frame).await {
                return Ok(());
            }
            checkpoint_due = true;
        } else if checkpoint_due {
            let token = token(state, owner, scope, cursor)?;
            if !send(
                socket,
                json!({"version": 1, "type": "checkpoint", "cursor": token}),
            )
            .await
            {
                return Ok(());
            }
            checkpoint_due = false;
        }
    }
}

async fn send(socket: &mut WebSocket, frame: Value) -> bool {
    matches!(
        timeout(
            SEND_LIMIT,
            socket.send(Message::Text(frame.to_string().into()))
        )
        .await,
        Ok(Ok(()))
    )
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

fn event<S>(
    state: &State<S>,
    owner: Owner,
    scope: Scope,
    record: ChangeRecord,
) -> ApiResult<Value> {
    let subject = match record.subject {
        Subject::Installation => match &record.change {
            Change::Upsert {
                resource: Resource::Installation(resource),
            } => {
                json!({"kind": "installation", "id": resource.id})
            }
            _ => return Err(ErrorCode::Internal.into()),
        },
        Subject::Account(_) => return Err(ErrorCode::Internal.into()),
        Subject::Object(Object { collection, id }) => match collection {
            Collection::Nodes => json!({"kind": "node", "id": id}),
            Collection::Organisations => json!({"kind": "organisation", "id": id}),
            Collection::OrganisationMembers { organisation_id } => {
                json!({"kind": "organisation_member", "id": id, "organisationId": organisation_id})
            }
            Collection::Projects { organisation_id } => {
                json!({"kind": "project", "id": id, "organisationId": organisation_id})
            }
            Collection::SetupCredentials { organisation_id } => {
                json!({"kind": "setup_audit", "id": id, "organisationId": organisation_id})
            }
            Collection::ProjectMembers { project } => {
                json!({"kind": "project_member", "id": id, "organisationId": project.organisation_id, "projectId": project.project_id})
            }
            Collection::ProjectKeys { project } => {
                json!({"kind": "project_key", "id": id, "organisationId": project.organisation_id, "projectId": project.project_id})
            }
        },
    };
    let cursor = token(state, owner, scope, record.cursor)?;
    Ok(match record.change {
        Change::Upsert { resource } => {
            if matches!(resource, Resource::Account(_)) {
                return Err(ErrorCode::Internal.into());
            }
            let version = resource.version();
            json!({"version": 1, "type": "upsert", "cursor": cursor,
                "subject": subject, "resourceVersion": version, "resource": resource_json(resource)})
        }
        Change::Delete { version } => {
            json!({"version": 1, "type": "delete", "cursor": cursor, "subject": subject, "resourceVersion": version})
        }
    })
}
