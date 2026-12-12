use crate::control_membership::ArchiveFailure;
use crate::{api::State, ApiError, ApiResult, ControlMembershipRequest, MembershipRefusal};
use axum::http::HeaderValue;
use axum::{
    response::{IntoResponse, Response},
    Json,
};
use canaveral_domain::{
    authorise, Action, Actor, ControlSetConfirmation, ErrorCode, JoinMaterial, NodeState,
    Principal, QueryKind, StorageResult, Store, View, Visibility,
};
use canaveral_store::{
    replication::{LogPosition, MembershipChange, PromotionBlocker, Revision},
    SqliteStore, StoreHealth,
};
use serde::Serialize;
use std::{future::Future, net::SocketAddr, pin::Pin, sync::Arc, time::Instant};
use uuid::Uuid;

type Probe<S, T> = for<'a> fn(&'a S) -> Pin<Box<dyn Future<Output = StorageResult<T>> + Send + 'a>>;
type Membership<S> = Arc<
    dyn for<'a> Fn(
            &'a S,
            Uuid,
            ControlMembershipRequest,
        ) -> Pin<
            Box<dyn Future<Output = Result<serde_json::Value, MembershipRefusal>> + Send + 'a>,
        > + Send
        + Sync,
>;
/// Local context supplied by the control process, separate from replicated state.
pub struct Diagnostics<S> {
    pub node_id: Uuid,
    pub incarnation: u64,
    pub acme_directory: crate::acme::Directory,
    pub hostname_resolver: Arc<dyn crate::HostnameTxtResolver>,
    pub started: Instant,
    pub host_enabled: bool,
    pub health: Probe<S, StoreHealth>,
    pub join_material: Option<Probe<S, JoinMaterial>>,
    pub enrolment_address: Option<SocketAddr>,
    pub control_set: Option<Probe<S, ControlSetReport>>,
    pub membership: Option<Membership<S>>,
    pub output: Option<Arc<crate::container_output::Relay>>,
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
            acme_directory: crate::acme::Directory::default(),
            hostname_resolver: Arc::new(crate::api::hostname::SystemResolver),
            started,
            host_enabled,
            health: |store| Box::pin(store.health()),
            join_material: None,
            enrolment_address: None,
            control_set: None,
            membership: None,
            output: None,
        }
    }

    pub fn with_replication(mut self, membership: Membership<SqliteStore>) -> Self {
        self.join_material = Some(|store| Box::pin(replicated_join_material(store)));
        self.control_set = Some(|store| Box::pin(replicated_control_set(store)));
        self.membership = Some(membership);
        self
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlSetReport {
    pub current: ControlSetConfirmation,
    pub awaiting_confirmation: Vec<UnconfirmedMember>,
    pub pending: Option<PendingChange>,
    pub progress: Vec<ControlPeerProgress>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlPeerProgress {
    node_id: Uuid,
    matched: Option<LogPosition>,
    applied: Option<LogPosition>,
    last_contact_age_millis: Option<u64>,
    promotion_blocker: Option<&'static str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingChange {
    operation_id: Uuid,
    intent_position: LogPosition,
    expected_revision: Revision,
    joint_revision: Option<Revision>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checkpoint_required: Option<LogPosition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    archive_failure: Option<ArchiveFailure>,
    kind: &'static str,
    nodes: Vec<Uuid>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnconfirmedMember {
    pub node_id: Uuid,
    pub last_confirmed: Option<ControlSetConfirmation>,
}

async fn replicated_control_set(store: &SqliteStore) -> StorageResult<ControlSetReport> {
    use crate::control_proof::Position;
    use canaveral_domain::StoreError;
    let snapshot = store
        .read_control_snapshot()
        .await?
        .ok_or(StoreError::Unavailable)?;
    let view = store.view().await.map_err(|_| StoreError::Unavailable)?;
    let confirmation_read = store
        .applied_control_snapshot()
        .await?
        .ok_or(StoreError::Unavailable)?;
    if view.epoch != snapshot.epoch
        || view.committed.revision != Some(snapshot.membership)
        || confirmation_read.applied != snapshot.applied
    {
        return Err(StoreError::Unavailable);
    }
    let pending = view.pending_intent.and_then(|pending| {
        if pending.position.index > snapshot.applied.index
            || pending.joint.unwrap_or(pending.intent.expected_revision) != snapshot.membership
        {
            return None;
        }
        let (kind, nodes) = match pending.intent.change {
            MembershipChange::AddLearner { peer, .. } => {
                ("add_learner", vec![peer.identity.node_id])
            }
            MembershipChange::RemoveLearner { identity } => {
                ("remove_learner", vec![identity.node_id])
            }
            MembershipChange::UpdateEndpoints { identity, .. } => {
                ("update_endpoints", vec![identity.node_id])
            }
            MembershipChange::RetireLeafPin { identity, .. } => {
                ("retire_leaf_pin", vec![identity.node_id])
            }
            MembershipChange::Transition { voters, .. } => {
                ("transition_voters", voters.into_iter().collect())
            }
        };
        Some(PendingChange {
            operation_id: pending.intent.operation_id,
            intent_position: pending.position,
            expected_revision: pending.intent.expected_revision,
            joint_revision: pending.joint,
            checkpoint_required: view.checkpoint_blocker,
            archive_failure: None,
            kind,
            nodes,
        })
    });
    let position = Position::from(snapshot.membership);
    let current = ControlSetConfirmation {
        epoch: snapshot.epoch,
        term: position.term,
        index: position.index,
        leader: position.leader,
        voter_sets: snapshot.voters,
    };
    let awaiting_confirmation = snapshot
        .nodes
        .into_iter()
        .filter(|node| node.cluster.state == NodeState::Active)
        // Control replicas attest their applied position via Raft progress.
        // This read tracks the members that receive trust over enrolment TLS.
        .filter(|node| !snapshot.peers.contains_key(&node.id))
        .filter(|node| node.cluster.control_set_confirmation.as_ref() != Some(&current))
        .map(|node| UnconfirmedMember {
            node_id: node.id,
            last_confirmed: node.cluster.control_set_confirmation,
        })
        .collect();
    Ok(ControlSetReport {
        current,
        awaiting_confirmation,
        pending,
        progress: view
            .progress
            .into_iter()
            .map(|(node_id, progress)| ControlPeerProgress {
                node_id,
                matched: progress.matched,
                applied: progress.applied,
                last_contact_age_millis: progress
                    .last_contact_age
                    .map(|age| u64::try_from(age.as_millis()).unwrap_or(u64::MAX)),
                promotion_blocker: progress.promotion_blocker.map(|blocker| match blocker {
                    PromotionBlocker::ConfigurationChanging => "configuration_changing",
                    PromotionBlocker::UnknownProgress => "unknown_progress",
                    PromotionBlocker::EnrollmentNotApplied => "enrolment_not_applied",
                    PromotionBlocker::BehindLeader => "behind_leader",
                }),
            })
            .collect(),
    })
}

async fn replicated_join_material(store: &SqliteStore) -> StorageResult<JoinMaterial> {
    use canaveral_domain::StoreError;
    let checkpoint = crate::control_proof::current(store)
        .await
        .map_err(|_| StoreError::Unavailable)?;
    let (endpoints, authorities) = checkpoint.enrolment_material();
    Ok(JoinMaterial {
        installation_id: checkpoint.installation_id,
        endpoints,
        authorities,
    })
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    node_id: Uuid,
    daemon_version: &'static str,
    uptime_seconds: u64,
    roles: Vec<&'static str>,
    store: Persistence,
    #[serde(skip_serializing_if = "Option::is_none")]
    loss_retention: Option<serde_json::Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Persistence {
    schema_version: u32,
    size_bytes: u64,
    last_applied: Option<u64>,
}

pub(crate) async fn require_operator<S: Store>(
    state: &State<S>,
    actor: Actor,
    action: Action,
) -> ApiResult<()> {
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
    Ok(authorise(identity, action, Visibility::Hidden)?)
}

pub(crate) async fn membership<S: Store>(
    state: &State<S>,
    id: Uuid,
    request: ControlMembershipRequest,
) -> ApiResult<Response> {
    let submit = state
        .diagnostics
        .as_ref()
        .and_then(|config| config.membership.as_ref())
        .ok_or(ErrorCode::Unavailable)?;
    let archive_position = match &request {
        ControlMembershipRequest::Archive { position } => Some(*position),
        _ => None,
    };
    match submit(&state.store, id, request).await {
        Ok(receipt) => {
            let mut last = state.archive_failure.lock().expect("archive failure lock");
            if last
                .as_ref()
                .is_some_and(|failure| Some(failure.position) == archive_position)
            {
                *last = None;
            }
            Ok(Json(receipt).into_response())
        }
        Err(refusal) => {
            let mut response = if let Some(failure) = refusal.archive {
                let mut detail = failure.reason.to_owned();
                for (id, reason) in &failure.missing_signers {
                    use std::fmt::Write as _;
                    let _ = write!(detail, "; {id}: {reason}");
                }
                *state.archive_failure.lock().expect("archive failure lock") = Some(failure);
                ApiError(refusal.code).with_detail(detail)
            } else {
                ApiError(refusal.code).into_response()
            };
            if let Some(address) = refusal.leader {
                let address =
                    HeaderValue::from_str(&address.to_string()).map_err(|_| ErrorCode::Internal)?;
                response.headers_mut().insert("canaveral-leader", address);
            }
            Ok(response)
        }
    }
}

pub(crate) async fn control_set<S: Store>(state: &State<S>, actor: Actor) -> ApiResult<Response> {
    require_operator(state, actor, Action::ReadInstallationDiagnostics).await?;
    let probe = state
        .diagnostics
        .as_ref()
        .and_then(|config| config.control_set)
        .ok_or(ErrorCode::Unavailable)?;
    let mut report = probe(&state.store).await?;
    if let Some(pending) = &mut report.pending {
        pending.archive_failure = state
            .archive_failure
            .lock()
            .expect("archive failure lock")
            .as_ref()
            .filter(|failure| Some(failure.position) == pending.checkpoint_required)
            .cloned();
    }
    Ok(Json(report).into_response())
}

pub(crate) async fn get<S: Store>(state: &State<S>, actor: Actor) -> ApiResult<Response> {
    require_operator(state, actor, Action::ReadInstallationDiagnostics).await?;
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
        loss_retention: health.loss_retention.map(|held| {
            serde_json::json!({
                "condition": "loss_retention_held",
                "oldestRetainedSlot": held.oldest_retained_slot,
                "resolvingSlot": held.resolving_slot,
                "entries": held.entries,
                "bytes": held.bytes,
                "warningBytes": held.limits.warning_bytes,
                "maxBytes": held.limits.max_bytes,
                "warning": held.warning,
                "votersWithoutProof": held.voters_without_proof,
            })
        }),
        store: Persistence {
            schema_version: health.schema_version,
            size_bytes: health.size_bytes,
            last_applied: health.last_applied,
        },
    })
    .into_response())
}
