use crate::{api::State, ApiResult};
use axum::{
    response::{IntoResponse, Response},
    Json,
};
use canaveral_domain::{
    authorise, Action, Actor, ErrorCode, Principal, QueryKind, StorageResult, Store, View,
    Visibility,
};
use canaveral_store::{SqliteStore, StoreHealth};
use serde::Serialize;
use std::{future::Future, pin::Pin, time::Instant};
use uuid::Uuid;

type Probe<S> =
    for<'a> fn(&'a S) -> Pin<Box<dyn Future<Output = StorageResult<StoreHealth>> + Send + 'a>>;

/// Local context supplied by the control process, separate from replicated state.
pub struct Diagnostics<S> {
    pub node_id: Uuid,
    pub incarnation: u64,
    pub started: Instant,
    pub host_enabled: bool,
    pub health: Probe<S>,
}

impl Diagnostics<SqliteStore> {
    pub fn sqlite(
        store: &SqliteStore,
        host_enabled: bool,
        started: Instant,
        incarnation: u64,
    ) -> Self {
        Self {
            node_id: store.identity().node_id,
            incarnation,
            started,
            host_enabled,
            health: |store| Box::pin(store.health()),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    node_id: Uuid,
    daemon_version: &'static str,
    uptime_seconds: u64,
    roles: Vec<&'static str>,
    store: Persistence,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Persistence {
    schema_version: u32,
    size_bytes: u64,
    last_applied: Option<u64>,
}

pub(crate) async fn get<S: Store>(state: &State<S>, actor: Actor) -> ApiResult<Response> {
    let identity = match state.read(actor, QueryKind::Me).await {
        Ok(snapshot) => match snapshot.value {
            View::Me(me) => Principal::Session {
                operator: me.account.operator,
                organisation: None,
                project: None,
            },
            _ => return Err(ErrorCode::Internal.into()),
        },
        Err(error) if matches!(error.0.status(), 401 | 403 | 404) => {
            return Err(ErrorCode::NotFound.into());
        }
        Err(error) => return Err(error),
    };
    authorise(
        identity,
        Action::ReadInstallationDiagnostics,
        Visibility::Hidden,
    )?;
    let config = state.diagnostics.as_ref().ok_or(ErrorCode::Unavailable)?;
    let health = (config.health)(&state.store).await?;
    let mut roles = vec!["control"];
    if config.host_enabled {
        roles.push("host");
    }
    Ok(Json(Report {
        node_id: config.node_id,
        daemon_version: env!("CARGO_PKG_VERSION"),
        uptime_seconds: config.started.elapsed().as_secs(),
        roles,
        store: Persistence {
            schema_version: health.schema_version,
            size_bytes: health.size_bytes,
            last_applied: health.last_applied,
        },
    })
    .into_response())
}
