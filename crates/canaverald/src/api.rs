use crate::{
    auth::{self, RateLimit},
    cursor::{Owner, Position, Sealer},
    dashboard::{api_not_found, Dashboard},
    diagnostics::{self, Diagnostics},
    now, watch, ApiResult, ChangeSignal, Limits,
};
use axum::{
    body::to_bytes,
    extract::{ConnectInfo, FromRequestParts, Path, Request, State as AxumState},
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{on, MethodFilter},
    Json, Router,
};
use canaveral_domain::*;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::json;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::{RwLock, Semaphore};
use uuid::Uuid;

mod capabilities;
mod capability_display;
mod capability_network;
pub(crate) mod hostname;
pub use hostname::{HostnameTxtResolver, TxtLookup};
pub(crate) mod input;
mod output;

#[derive(Clone)]
pub struct ApiConfig {
    pub origin: String,
    pub secure: bool,
    pub dashboard: Option<PathBuf>,
    pub limits: Limits,
    pub change_signal: ChangeSignal,
}

pub(crate) struct State<S> {
    pub store: Arc<S>,
    pub diagnostics: Option<Diagnostics<S>>,
    pub capabilities: Arc<dyn crate::CapabilityHop>,
    pub capability_sockets: Arc<capabilities::SocketAdmission>,
    pub capability_clock: Arc<crate::capability_host::ClockProgress>,
    pub capability_node: Option<NodeActor>,
    pub capability_remote_files: bool,
    pub archive_failure: std::sync::Mutex<Option<crate::control_membership::ArchiveFailure>>,
    pub config: ApiConfig,
    pub sealer: Sealer,
    pub dummy: PasswordHash,
    pub sign_in_slots: Arc<Semaphore>,
    pub setup_slots: Arc<Semaphore>,
    pub watch_limits: watch::Admission,
    proposals: Arc<Semaphore>,
    hostname_verifier: hostname::Verifier,
    pub rate: Arc<Mutex<RateLimit>>,
    pub shutdown: Option<tokio::sync::watch::Receiver<()>>,
    // Order watch snapshots with API mutations. Socket I/O never takes this permit.
    pub changes: RwLock<()>,
}

impl<S: Store> State<S> {
    pub async fn read(&self, actor: Actor, kind: QueryKind) -> ApiResult<Versioned<View>> {
        Ok(self
            .store
            .read(Query {
                actor,
                at: now(),
                kind,
            })
            .await??)
    }

    pub async fn propose(self: &Arc<Self>, command: CommandV2) -> ApiResult<Applied>
    where
        S: 'static,
    {
        let queued = Arc::clone(&self.proposals)
            .try_acquire_owned()
            .map_err(|_| ErrorCode::Unavailable)?;
        let state = Arc::clone(self);
        // Keep an admitted proposal and its notification alive if a client
        // disconnects or the HTTP request deadline expires after submission.
        let result = tokio::spawn(async move {
            let _queued = queued;
            let _ordered = state.changes.write().await;
            let result = state.store.propose(Command::V2(command)).await;
            state.config.change_signal.notify();
            result
        })
        .await
        .map_err(|_| ErrorCode::Internal)?;
        let Outcome::V1(applied) = result?;
        match applied {
            Applied::Rejected(code) => Err(code.into()),
            result => Ok(result),
        }
    }

    /// The committed outcome of `command`'s operation, without proposing it.
    /// `None` means the operation has not committed and would be new work.
    pub async fn replay(&self, command: CommandV2) -> ApiResult<Option<Applied>> {
        let View::Replay(outcome) = self
            .read(command.actor, QueryKind::Replay(Box::new(command)))
            .await?
            .value
        else {
            return Err(ErrorCode::Internal.into());
        };
        match outcome {
            None => Ok(None),
            Some(Outcome::V1(Applied::Rejected(code))) => Err(code.into()),
            Some(Outcome::V1(applied)) => Ok(Some(applied)),
        }
    }

    pub async fn owner(&self, actor: Actor) -> ApiResult<Owner> {
        match actor {
            Actor::Session(_) => match self.read(actor, QueryKind::Session).await?.value {
                View::Session(session) => Ok(Owner::Account(session.account_id)),
                _ => Err(ErrorCode::Internal.into()),
            },
            Actor::ProjectKey(verifier) => Ok(Owner::Key(verifier)),
            _ => Err(ErrorCode::Unauthenticated.into()),
        }
    }
}

#[derive(Clone, Copy)]
enum Endpoint {
    HostnameLimits,
    SharedWebListeners,
    Hostname,
    HostnameVerification,
    IngressLimits,
    IngressAddresses,
    IngressDelegation,
    IngressPermission,
    IngressPublication,
    Installation,
    Diagnostics,
    Volumes,
    Volume,
    VolumeRecovery,
    ClearVolumeHold,
    DiscardVolumeCopy,
    PermanentList(PermanentKind),
    PermanentItem(PermanentKind),
    PermanentManagement(PermanentKind),
    ControlSet,
    ControlMembership,
    Nodes,
    Placement,
    EphemeralRequests,
    EphemeralRequest,
    CancelEphemeral,
    RenewEphemeral,
    ReleaseEphemeral,
    ExplainEphemeral,
    LeaseKey,
    CapabilityAdvertisement,
    CapabilityInvoke,
    CapabilityStream,
    OrganisationEphemeralPolicy,
    OrganisationEphemeralCeiling,
    ProjectEphemeralPolicy,
    EphemeralQueue,
    Node,
    NodeUsage,
    JoinMaterial,
    RemoveNode,
    NodeIdentity,
    NodeDefaults,
    JoinTokens,
    JoinToken,
    Organisations,
    Organisation,
    OrganisationMembers,
    OrganisationMember,
    SetupCredentials,
    SetupCredential,
    FirstOwnerSetup,
    Projects,
    Project,
    ProjectMembers,
    ProjectMember,
    GrantCandidates,
    Keys,
    Key,
    Me,
    Setup,
    Login,
    Logout,
    Watch,
}

macro_rules! routes {
    ($($method:ident $path:literal => $endpoint:ident $(($kind:path))?),* $(,)?) => {
        /// Method and path inventory, relative to /api/v1.
        pub const API_ROUTES: &[(&str, &str)] = &[$((stringify!($method), $path)),*];

        fn register<S: Store + 'static>() -> Router<Arc<State<S>>> {
            Router::new()$(.route($path, on(MethodFilter::$method,
                |state, request| async move {
                    let endpoint = Endpoint::$endpoint $(($kind))?;
                    dispatch(endpoint, Method::$method, state, request).await.map_err(|error| {
                        if endpoint.hides_unauthenticated() && error.0.status() == 401 {
                            ErrorCode::NotFound.into()
                        } else {
                            error
                        }
                    })
                }
            )))*
        }
    }
}

routes! {
    GET "/installation/hostname-limits" => HostnameLimits,
    PUT "/installation/hostname-limits" => HostnameLimits,
    GET "/nodes/{nodeId}/shared-web-listeners" => SharedWebListeners,
    PUT "/nodes/{nodeId}/shared-web-listeners" => SharedWebListeners,
    GET "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}/hostname" => Hostname,
    PUT "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}/hostname" => Hostname,
    DELETE "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}/hostname" => Hostname,
    POST "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}/hostname/verification" => HostnameVerification,
    GET "/installation/ingress-limits" => IngressLimits,
    PUT "/installation/ingress-limits" => IngressLimits,
    GET "/nodes/{nodeId}/ingress-addresses" => IngressAddresses,
    PUT "/nodes/{nodeId}/ingress-addresses" => IngressAddresses,
    GET "/organisations/{organisationId}/projects/{projectId}/ingress-delegation" => IngressDelegation,
    PUT "/organisations/{organisationId}/projects/{projectId}/ingress-delegation" => IngressDelegation,
    GET "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}/ingress-permission" => IngressPermission,
    PUT "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}/ingress-permission" => IngressPermission,
    GET "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}/publication" => IngressPublication,
    PUT "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}/publication" => IngressPublication,
    DELETE "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}/publication" => IngressPublication,
    GET "/organisations/{organisationId}/projects/{projectId}/volumes" => Volumes,
    GET "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}" => Volume,
    PUT "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}" => Volume,
    PATCH "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}" => Volume,
    DELETE "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}" => Volume,
    GET "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}/recovery" => VolumeRecovery,
    PUT "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}/clear-hold" => ClearVolumeHold,
    PUT "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}/discard-copy" => DiscardVolumeCopy,
    GET "/organisations/{organisationId}/projects/{projectId}/vms" => PermanentList(PermanentKind::Vm),
    GET "/organisations/{organisationId}/projects/{projectId}/vms/{resourceId}" => PermanentItem(PermanentKind::Vm),
    PUT "/organisations/{organisationId}/projects/{projectId}/vms/{resourceId}" => PermanentItem(PermanentKind::Vm),
    PATCH "/organisations/{organisationId}/projects/{projectId}/vms/{resourceId}" => PermanentItem(PermanentKind::Vm),
    DELETE "/organisations/{organisationId}/projects/{projectId}/vms/{resourceId}" => PermanentItem(PermanentKind::Vm),
    PUT "/organisations/{organisationId}/projects/{projectId}/vms/{resourceId}/management" => PermanentManagement(PermanentKind::Vm),
    GET "/organisations/{organisationId}/projects/{projectId}/services" => PermanentList(PermanentKind::Service),
    GET "/organisations/{organisationId}/projects/{projectId}/services/{resourceId}" => PermanentItem(PermanentKind::Service),
    PUT "/organisations/{organisationId}/projects/{projectId}/services/{resourceId}" => PermanentItem(PermanentKind::Service),
    PATCH "/organisations/{organisationId}/projects/{projectId}/services/{resourceId}" => PermanentItem(PermanentKind::Service),
    DELETE "/organisations/{organisationId}/projects/{projectId}/services/{resourceId}" => PermanentItem(PermanentKind::Service),
    PUT "/organisations/{organisationId}/projects/{projectId}/services/{resourceId}/management" => PermanentManagement(PermanentKind::Service),
    GET "/organisations/{organisationId}/projects/{projectId}/routes" => PermanentList(PermanentKind::Route),
    GET "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}" => PermanentItem(PermanentKind::Route),
    PUT "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}" => PermanentItem(PermanentKind::Route),
    PATCH "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}" => PermanentItem(PermanentKind::Route),
    DELETE "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}" => PermanentItem(PermanentKind::Route),
    PUT "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}/management" => PermanentManagement(PermanentKind::Route),
    GET "/installation" => Installation,
    GET "/installation/diagnostics" => Diagnostics,
    GET "/installation/control-set" => ControlSet,
    PUT "/installation/control-membership" => ControlMembership,
    PATCH "/installation" => Installation,
    GET "/nodes" => Nodes,
    GET "/placement" => Placement,
    GET "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests" => EphemeralRequests,
    GET "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}" => EphemeralRequest,
    PUT "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}" => EphemeralRequest,
    PUT "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/cancel" => CancelEphemeral,
    PUT "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/renew" => RenewEphemeral,
    PUT "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/release" => ReleaseEphemeral,
    GET "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/placement" => ExplainEphemeral,
    GET "/organisations/{organisationId}/ephemeral-policy" => OrganisationEphemeralPolicy,
    PUT "/organisations/{organisationId}/ephemeral-policy" => OrganisationEphemeralPolicy,
    GET "/organisations/{organisationId}/projects/{projectId}/ephemeral-policy" => ProjectEphemeralPolicy,
    PUT "/organisations/{organisationId}/projects/{projectId}/ephemeral-policy" => ProjectEphemeralPolicy,
    GET "/organisations/{organisationId}/ephemeral-ceiling" => OrganisationEphemeralCeiling,
    PUT "/organisations/{organisationId}/ephemeral-ceiling" => OrganisationEphemeralCeiling,
    GET "/ephemeral-queue" => EphemeralQueue,
    PUT "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/leases/{leaseId}/key" => LeaseKey,
    GET "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/leases/{leaseId}/capabilities" => CapabilityAdvertisement,
    PUT "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/leases/{leaseId}/capabilities/{capabilityOperation}" => CapabilityInvoke,
    GET "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/leases/{leaseId}/capability-stream" => CapabilityStream,
    GET "/nodes/{nodeId}" => Node,
    GET "/nodes/{nodeId}/usage" => NodeUsage,
    GET "/installation/join-material" => JoinMaterial,
    PATCH "/nodes/{nodeId}" => Node,
    DELETE "/nodes/{nodeId}" => RemoveNode,
    PATCH "/nodes/{nodeId}/identity" => NodeIdentity,
    GET "/installation/node-defaults" => NodeDefaults,
    PATCH "/installation/node-defaults" => NodeDefaults,
    GET "/join-tokens" => JoinTokens,
    PUT "/join-tokens/{joinTokenId}" => JoinToken,
    DELETE "/join-tokens/{joinTokenId}" => JoinToken,
    GET "/organisations" => Organisations,
    GET "/organisations/{organisationId}" => Organisation,
    PUT "/organisations/{organisationId}" => Organisation,
    PATCH "/organisations/{organisationId}" => Organisation,
    GET "/organisations/{organisationId}/members" => OrganisationMembers,
    GET "/organisations/{organisationId}/members/{organisationMemberId}" => OrganisationMember,
    PUT "/organisations/{organisationId}/members/{organisationMemberId}" => OrganisationMember,
    PATCH "/organisations/{organisationId}/members/{organisationMemberId}" => OrganisationMember,
    DELETE "/organisations/{organisationId}/members/{organisationMemberId}" => OrganisationMember,
    GET "/organisations/{organisationId}/setup-credentials" => SetupCredentials,
    GET "/organisations/{organisationId}/setup-credentials/{setupId}" => SetupCredential,
    PUT "/organisations/{organisationId}/setup-credentials/{setupId}" => SetupCredential,
    PUT "/organisations/{organisationId}/first-owner-setup" => FirstOwnerSetup,
    GET "/organisations/{organisationId}/projects" => Projects,
    GET "/organisations/{organisationId}/projects/{projectId}" => Project,
    PUT "/organisations/{organisationId}/projects/{projectId}" => Project,
    PATCH "/organisations/{organisationId}/projects/{projectId}" => Project,
    DELETE "/organisations/{organisationId}/projects/{projectId}" => Project,
    GET "/organisations/{organisationId}/projects/{projectId}/members" => ProjectMembers,
    GET "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}" => ProjectMember,
    PUT "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}" => ProjectMember,
    PATCH "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}" => ProjectMember,
    DELETE "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}" => ProjectMember,
    GET "/organisations/{organisationId}/projects/{projectId}/keys" => Keys,
    GET "/organisations/{organisationId}/projects/{projectId}/keys/{keyId}" => Key,
    PUT "/organisations/{organisationId}/projects/{projectId}/keys/{keyId}" => Key,
    DELETE "/organisations/{organisationId}/projects/{projectId}/keys/{keyId}" => Key,
    GET "/projects/{projectId}/grant-candidates" => GrantCandidates,
    GET "/me" => Me,
    PATCH "/me" => Me,
    PUT "/auth/setup" => Setup,
    PUT "/auth/sessions/{sessionId}" => Login,
    DELETE "/auth/sessions/current" => Logout,
    GET "/watch" => Watch,
}

/// Build the API and optional dashboard against a caller-owned store.
pub async fn router<S: Store + 'static>(
    store: Arc<S>,
    config: ApiConfig,
) -> Result<Router, ErrorCode> {
    router_with_shutdown(store, config, None, None).await
}

/// Build the API with the local control context supplied by the caller.
pub async fn router_with_diagnostics<S: Store + 'static>(
    store: Arc<S>,
    config: ApiConfig,
    diagnostics: Diagnostics<S>,
) -> Result<Router, ErrorCode> {
    router_with_shutdown(store, config, None, Some(diagnostics)).await
}

pub(crate) async fn router_with_shutdown<S: Store + 'static>(
    store: Arc<S>,
    config: ApiConfig,
    shutdown: Option<tokio::sync::watch::Receiver<()>>,
    diagnostics: Option<Diagnostics<S>>,
) -> Result<Router, ErrorCode> {
    make_router(store, config, shutdown, diagnostics, None, None).await
}

/// Build an API with the local host's connector supplied by its supervisor.
pub async fn router_with_connector<S: Store + 'static>(
    store: Arc<S>,
    config: ApiConfig,
    node: NodeActor,
    connector: Arc<dyn crate::TargetConnector>,
    shutdown: tokio::sync::watch::Receiver<()>,
) -> Result<Router, ErrorCode> {
    let local = crate::capability_channel::LocalCapabilityHop::start(
        store.clone(),
        node,
        connector,
        config.change_signal.clone(),
        shutdown.clone(),
    )
    .await;
    make_router(store, config, Some(shutdown), None, Some(local), None).await
}

/// Build the control API using the session registry shared with the host listener.
pub async fn router_with_capability_channel<S: Store + 'static>(
    mut config: ApiConfig,
    local: Arc<crate::capability_channel::LocalCapabilityHop<S>>,
    channel: crate::capability_channel::Client<S>,
) -> Result<Router, ErrorCode> {
    config.change_signal = local.changes.clone();
    make_router(
        local.store.clone(),
        config,
        local.shutdown.clone(),
        None,
        Some(local),
        Some(channel),
    )
    .await
}

async fn make_router<S: Store + 'static>(
    store: Arc<S>,
    config: ApiConfig,
    shutdown: Option<tokio::sync::watch::Receiver<()>>,
    diagnostics: Option<Diagnostics<S>>,
    local: Option<Arc<crate::capability_channel::LocalCapabilityHop<S>>>,
    remote: Option<crate::capability_channel::Client<S>>,
) -> Result<Router, ErrorCode> {
    let limits = config.limits;
    let dashboard = Dashboard::new(config.dashboard.clone(), &config.origin, config.secure);
    let state =
        build_state_with_connector(store, config, shutdown, diagnostics, local, remote).await?;
    let missing = || async { crate::ApiError(ErrorCode::NotFound) };
    let api = register()
        .fallback(missing)
        .method_not_allowed_fallback(|| async { crate::ApiError(ErrorCode::MethodNotAllowed) })
        .layer(middleware::from_fn(move |request, next| {
            request_log(request, next, limits)
        }))
        .with_state(state);
    let missing_api = || async { api_not_found() };
    Ok(Router::new()
        .nest("/api/v1", api)
        .route("/api", axum::routing::any(missing_api))
        .route("/api/{*rest}", axum::routing::any(missing_api))
        .fallback(move |request| async move { dashboard.serve(request).await }))
}

#[cfg(test)]
pub(crate) async fn build_state<S: Store + 'static>(
    store: Arc<S>,
    config: ApiConfig,
    shutdown: Option<tokio::sync::watch::Receiver<()>>,
    diagnostics: Option<Diagnostics<S>>,
) -> Result<Arc<State<S>>, ErrorCode> {
    build_state_with_connector(store, config, shutdown, diagnostics, None, None).await
}

async fn build_state_with_connector<S: Store + 'static>(
    store: Arc<S>,
    config: ApiConfig,
    shutdown: Option<tokio::sync::watch::Receiver<()>>,
    diagnostics: Option<Diagnostics<S>>,
    local: Option<Arc<crate::capability_channel::LocalCapabilityHop<S>>>,
    remote: Option<crate::capability_channel::Client<S>>,
) -> Result<Arc<State<S>>, ErrorCode> {
    if !config.limits.valid() {
        return Err(ErrorCode::InvalidRequest);
    }
    let limits = config.limits;
    let dummy = tokio::task::spawn_blocking(|| {
        PasswordHash::prepare("Canaveral unused dummy password for unknown accounts")
    })
    .await
    .map_err(|_| ErrorCode::Internal)?
    .map_err(|_| ErrorCode::Internal)?;
    let local = match local {
        Some(local) => local,
        None => {
            let node = diagnostics.as_ref().map(|context| NodeActor {
                node_id: context.node_id,
                incarnation: context.incarnation,
            });
            let clock =
                crate::capability_host::ClockProgress::start(&store, shutdown.clone()).await;
            Arc::new(crate::capability_host::LocalCapabilityHop::new(
                store.clone(),
                node,
                clock,
                Arc::new(crate::capability_host::RefusingConnector),
                config.change_signal.clone(),
                shutdown.clone(),
            ))
        }
    };
    let capability_clock = local.clock.clone();
    let node = local.node;
    let capability_remote_files = remote
        .as_ref()
        .is_some_and(|client| client.has_data_route());
    let capabilities = Arc::new(crate::capability_host::remote::RoutingHop { local, remote });
    let (node_id, resolver) = diagnostics.as_ref().map_or_else(
        || {
            (
                crate::NodeIdentity::TRANSIENT_NODE_ID,
                Arc::new(hostname::SystemResolver) as Arc<dyn HostnameTxtResolver>,
            )
        },
        |local| (local.node_id, Arc::clone(&local.hostname_resolver)),
    );
    Ok(Arc::new(State {
        archive_failure: std::sync::Mutex::new(None),
        store,
        capabilities,
        capability_sockets: Arc::default(),
        capability_clock,
        capability_node: node,
        capability_remote_files,
        diagnostics,
        config,
        dummy,
        sealer: Sealer::new().map_err(|e| e.0)?,
        rate: Arc::default(),
        shutdown,
        sign_in_slots: Arc::new(Semaphore::new(auth::SIGN_IN_SLOTS)),
        setup_slots: Arc::new(Semaphore::new(auth::SETUP_SLOTS)),
        watch_limits: watch::Admission::new(limits),
        proposals: Arc::new(Semaphore::new(limits.connections)),
        changes: RwLock::default(),
        hostname_verifier: hostname::Verifier::new(node_id, resolver),
    }))
}

async fn request_log(mut request: Request, next: Next, limits: Limits) -> Response {
    let request_id = Uuid::new_v4();
    request.extensions_mut().insert(limits);
    let mut response = match tokio::time::timeout(limits.request_timeout, next.run(request)).await {
        Ok(response) => response,
        Err(_) => crate::ApiError(ErrorCode::RequestTimeout).into_response(),
    };
    if response.status() == StatusCode::REQUEST_TIMEOUT {
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    tracing::info!(%request_id, status = response.status().as_u16(), "api request");
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    // A response identifier would make hidden-object responses distinguishable
    // byte for byte. Log identifiers are generated and kept server-side.
    response
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ids {
    node_id: Option<Uuid>,
    join_token_id: Option<Uuid>,
    request_id: Option<Uuid>,
    resource_id: Option<Uuid>,
    organisation_id: Option<Uuid>,
    organisation_member_id: Option<Uuid>,
    setup_id: Option<Uuid>,
    project_id: Option<Uuid>,
    project_member_id: Option<Uuid>,
    key_id: Option<Uuid>,
    session_id: Option<Uuid>,
    lease_id: Option<Uuid>,
    capability_operation: Option<String>,
}

fn required(id: Option<Uuid>) -> ApiResult<Uuid> {
    id.ok_or(ErrorCode::InvalidRequest.into())
}

impl Ids {
    fn organisation(&self) -> ApiResult<Uuid> {
        required(self.organisation_id)
    }

    fn project(&self) -> ApiResult<ProjectScope> {
        Ok(ProjectScope {
            organisation_id: self.organisation()?,
            project_id: required(self.project_id)?,
        })
    }
}

impl Endpoint {
    fn hides_unauthenticated(self) -> bool {
        matches!(
            self,
            Self::NodeIdentity
                | Self::NodeUsage
                | Self::JoinMaterial
                | Self::NodeDefaults
                | Self::JoinTokens
                | Self::JoinToken
                | Self::RemoveNode
        )
    }

    fn collection(self, ids: &Ids) -> ApiResult<Collection> {
        Ok(match self {
            Self::PermanentList(resource_kind)
            | Self::PermanentItem(resource_kind)
            | Self::PermanentManagement(resource_kind) => Collection::Permanent {
                project: ids.project()?,
                resource_kind,
            },
            Self::Volume
            | Self::Volumes
            | Self::VolumeRecovery
            | Self::ClearVolumeHold
            | Self::DiscardVolumeCopy => Collection::Volumes {
                project: ids.project()?,
            },
            Self::Node | Self::Nodes => Collection::Nodes,
            Self::JoinTokens => Collection::JoinTokens,
            Self::EphemeralRequest | Self::EphemeralRequests => Collection::Ephemeral {
                project: ids.project()?,
            },
            Self::Organisation | Self::Organisations => Collection::Organisations,
            Self::OrganisationMember | Self::OrganisationMembers => {
                Collection::OrganisationMembers {
                    organisation_id: ids.organisation()?,
                }
            }
            Self::Project | Self::Projects => Collection::Projects {
                organisation_id: ids.organisation()?,
            },
            Self::ProjectMember | Self::ProjectMembers => Collection::ProjectMembers {
                project: ids.project()?,
            },
            Self::Key | Self::Keys => Collection::ProjectKeys {
                project: ids.project()?,
            },
            Self::SetupCredential | Self::SetupCredentials => Collection::SetupCredentials {
                organisation_id: ids.organisation()?,
            },
            _ => return Err(ErrorCode::Internal.into()),
        })
    }

    fn object(self, ids: &Ids) -> ApiResult<Object> {
        let id = match self {
            Self::Volume
            | Self::VolumeRecovery
            | Self::ClearVolumeHold
            | Self::DiscardVolumeCopy
            | Self::PermanentItem(_)
            | Self::PermanentManagement(_) => ids.resource_id,
            Self::Node => ids.node_id,
            Self::EphemeralRequest => ids.request_id,
            Self::Organisation => ids.organisation_id,
            Self::OrganisationMember => ids.organisation_member_id,
            Self::Project => ids.project_id,
            Self::ProjectMember => ids.project_member_id,
            Self::Key => ids.key_id,
            Self::SetupCredential => ids.setup_id,
            _ => return Err(ErrorCode::Internal.into()),
        };
        Ok(Object {
            collection: self.collection(ids)?,
            id: required(id)?,
        })
    }
}

async fn dispatch<S: Store + 'static>(
    endpoint: Endpoint,
    expected: Method,
    AxumState(state): AxumState<Arc<State<S>>>,
    req: Request,
) -> ApiResult<Response> {
    if req.method() != expected {
        return Err(ErrorCode::MethodNotAllowed.into());
    }
    let (mut parts, body) = req.into_parts();
    if matches!(endpoint, Endpoint::Watch) {
        return watch::upgrade(state, parts).await;
    }
    if matches!(
        endpoint,
        Endpoint::LeaseKey
            | Endpoint::CapabilityAdvertisement
            | Endpoint::CapabilityInvoke
            | Endpoint::CapabilityStream
    ) {
        return capabilities::dispatch(state, endpoint, parts, body).await;
    }
    let protected = expected != Method::GET;
    if protected {
        auth::origin(&parts.headers, &state.config.origin, false)?;
    }
    let credentials = auth::authenticate(&parts.headers).map_err(|error| {
        if matches!(
            endpoint,
            Endpoint::Diagnostics
                | Endpoint::ControlSet
                | Endpoint::ControlMembership
                | Endpoint::GrantCandidates
        ) {
            ErrorCode::NotFound.into()
        } else {
            error
        }
    })?;
    if protected && credentials.cookie {
        auth::origin(&parts.headers, &state.config.origin, true)?;
    }
    let Path(ids) = Path::<Ids>::from_request_parts(&mut parts, &state)
        .await
        .map_err(|_| ErrorCode::InvalidRequest)?;

    // Work that needs the logical clock is refused while the store cannot
    // advance it. A read is refused at once. A command is refused only as new
    // work: a retry of an operation that already committed replays its
    // receipt first, as apply would.
    let requires_ephemeral_clock = matches!(
        endpoint,
        Endpoint::RenewEphemeral | Endpoint::ExplainEphemeral
    ) || (matches!(endpoint, Endpoint::EphemeralRequest)
        && protected);
    let clock_frozen = requires_ephemeral_clock
        && !state
            .store
            .ephemeral_clock_available()
            .await
            .map_err(crate::ApiError::from)?;
    if expected == Method::GET {
        if clock_frozen {
            return Err(ErrorCode::EphemeralClockUnavailable.into());
        }
        let mut response =
            get(&state, endpoint, &ids, credentials.actor, parts.uri.query()).await?;
        if matches!(
            endpoint,
            Endpoint::EphemeralRequests | Endpoint::JoinTokens | Endpoint::SetupCredentials
        ) {
            timing_headers(&state, &mut response, None).await?;
        }
        return Ok(response);
    }
    if matches!(endpoint, Endpoint::ControlMembership) {
        diagnostics::require_operator(&state, credentials.actor, Action::ManageCluster)
            .await
            .map_err(|error| {
                if error.0 == ErrorCode::Unavailable
                    && state
                        .diagnostics
                        .as_ref()
                        .is_some_and(|config| config.membership.is_some())
                {
                    ErrorCode::ControlQuorumUnavailable.into()
                } else {
                    error
                }
            })?;
    }
    let id = auth::single_header(&parts.headers, "operation-id", ErrorCode::InvalidRequest)?
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or(ErrorCode::InvalidRequest)?;
    if matches!(endpoint, Endpoint::ControlMembership) {
        let request = self::body(Request::from_parts(parts, body)).await?;
        return diagnostics::membership(&state, id, request).await;
    }
    let if_match = if matches!(
        endpoint,
        Endpoint::PermanentManagement(_) | Endpoint::HostnameVerification
    ) || expected == Method::PATCH
        || (expected == Method::DELETE && !matches!(endpoint, Endpoint::Logout))
    {
        version(&parts.headers)?
    } else {
        None
    };
    let node = if matches!(
        endpoint,
        Endpoint::Node | Endpoint::NodeIdentity | Endpoint::RemoveNode
    ) {
        let snapshot = state
            .read(
                credentials.actor,
                QueryKind::Get(Subject::Object(Endpoint::Node.object(&ids)?)),
            )
            .await?;
        let View::Resource(Resource::Node(node)) = snapshot.value else {
            return Err(ErrorCode::Internal.into());
        };
        Some(node)
    } else {
        None
    };
    let request = Request::from_parts(parts, body);
    if matches!(endpoint, Endpoint::Login) {
        // Browser cookies may be left over from an expired session. They
        // carry no authority on this password endpoint and still need Origin.
        if credentials.actor != Actor::Anonymous && !credentials.cookie {
            return Err(ErrorCode::InvalidCredentials.into());
        }
        let ip = source(&request);
        return auth::sign_in(&state, request, ip, required(ids.session_id)?, id).await;
    }
    let (actor, mutation) = if matches!(endpoint, Endpoint::HostnameVerification) {
        let route = Endpoint::PermanentItem(PermanentKind::Route).object(&ids)?;
        let actor = credentials.actor;
        let (verification, ownership_epoch) =
            hostname::verification(&state, actor, route, if_match, id).await?;
        (
            actor,
            Mutation::VerifyHostname {
                route,
                verification,
                ownership_epoch,
            },
        )
    } else if matches!(endpoint, Endpoint::Setup) {
        let ip = source(&request);
        input::redeem(&state, request, credentials.actor, ip).await?
    } else {
        (
            credentials.actor,
            input::mutation(endpoint, &expected, ids, node, request).await?,
        )
    };
    let fingerprint = input::fingerprint(&mutation, actor, if_match)?;
    let command = CommandV2 {
        actor,
        at: now(),
        operation: Some(Operation { id, fingerprint }),
        if_match,
        mutation,
    };
    let outcome = if clock_frozen {
        state
            .replay(command)
            .await?
            .ok_or(ErrorCode::EphemeralClockUnavailable)?
    } else {
        state.propose(command).await?
    };
    let (outcome, expiry) = match outcome {
        Applied::Timed {
            outcome,
            expires_at,
        } => (*outcome, Some(expires_at)),
        other => (other, None),
    };
    match outcome {
        Applied::HostnameStatus(status) => Ok(hostname_status(*status)),
        Applied::IngressStatus(status) => {
            let mut response = Json(&status).into_response();
            if let Some(generation) = status.claim_generation {
                set_etag(&mut response, generation);
            }
            Ok(response)
        }
        Applied::EphemeralPolicyChanged { waiting, held } => Ok(Json(
            serde_json::json!({ "waitingOverLimit": waiting, "heldOverLimit": held }),
        )
        .into_response()),
        Applied::PermanentVersionConflict { version } => {
            let mut response = crate::ApiError(ErrorCode::VersionConflict).into_response();
            set_etag(&mut response, version);
            Ok(response)
        }
        Applied::PermanentReceipt { version } => {
            let status = if expected == Method::PUT {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            let mut response = (status, Json(json!({ "version": version }))).into_response();
            set_etag(&mut response, version);
            Ok(response)
        }
        Applied::Resource(resource) => {
            let status = if expected == Method::PUT
                && !matches!(
                    endpoint,
                    Endpoint::CancelEphemeral
                        | Endpoint::RenewEphemeral
                        | Endpoint::ReleaseEphemeral
                        | Endpoint::PermanentManagement(_)
                ) {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            timed_resource_response(&state, status, resource, expiry).await
        }
        Applied::Empty => {
            let mut response = StatusCode::NO_CONTENT.into_response();
            if matches!(endpoint, Endpoint::Logout) && credentials.cookie {
                response
                    .headers_mut()
                    .insert(header::SET_COOKIE, auth::cookie("", 0, state.config.secure));
            }
            if expiry.is_some() {
                timing_headers(&state, &mut response, expiry).await?;
            }
            Ok(response)
        }
        _ => Err(ErrorCode::Internal.into()),
    }
}

async fn timed_resource_response<S: Store>(
    state: &State<S>,
    status: StatusCode,
    resource: Resource,
    fallback: Option<Timestamp>,
) -> ApiResult<Response> {
    let expires_at = match &resource {
        Resource::Ephemeral(value) => Some(
            value
                .lease
                .map_or(value.spec.queue_deadline, |lease| lease.deadline),
        ),
        Resource::JoinToken(value) => Some(value.expires_at),
        Resource::SetupAudit(value) => Some(value.expires_at),
        _ => fallback,
    };
    let mut response = resource_response(status, resource)?;
    if expires_at.is_some() {
        timing_headers(state, &mut response, expires_at).await?;
    }
    Ok(response)
}

pub(crate) async fn timing_headers<S: Store>(
    state: &State<S>,
    response: &mut Response,
    expires_at: Option<Timestamp>,
) -> ApiResult<()> {
    let View::Clock(at) = state.read(Actor::Internal, QueryKind::Clock).await?.value else {
        return Err(ErrorCode::Internal.into());
    };
    response
        .headers_mut()
        .insert("canaveral-logical-time", header::HeaderValue::from(at));
    if let Some(expires_at) = expires_at {
        response.headers_mut().insert(
            "canaveral-expires-at",
            header::HeaderValue::from(expires_at),
        );
        response.headers_mut().insert(
            "canaveral-remaining-seconds",
            header::HeaderValue::from(expires_at.saturating_sub(at)),
        );
    }
    Ok(())
}

fn version(headers: &axum::http::HeaderMap) -> ApiResult<Option<u64>> {
    let bad = ErrorCode::InvalidRequest;
    let Some(value) = auth::single_header(headers, "if-match", bad)? else {
        return Ok(None);
    };
    let version = value
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .filter(|s| !s.starts_with('0') && s.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|s| s.parse().ok())
        .ok_or(bad)?;
    Ok(Some(version))
}

fn source(request: &Request) -> IpAddr {
    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |info| {
            info.0.ip().to_canonical()
        })
}

pub(crate) async fn body<T: DeserializeOwned>(request: Request) -> ApiResult<T> {
    bounded_body(request, 16 * 1024).await
}

async fn bounded_body<T: DeserializeOwned>(request: Request, limit: usize) -> ApiResult<T> {
    let kind = auth::single_header(
        request.headers(),
        header::CONTENT_TYPE.as_str(),
        ErrorCode::UnsupportedMediaType,
    )?;
    if !kind
        .and_then(|kind| kind.split(';').next())
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"))
    {
        return Err(ErrorCode::UnsupportedMediaType.into());
    }
    let wait = request
        .extensions()
        .get::<Limits>()
        .copied()
        .unwrap_or_default()
        .body_timeout;
    let bytes = tokio::time::timeout(wait, to_bytes(request.into_body(), limit))
        .await
        .map_err(|_| ErrorCode::RequestTimeout)?
        .map_err(|_| ErrorCode::PayloadTooLarge)?;
    serde_json::from_slice(&bytes).map_err(|_| ErrorCode::InvalidRequest.into())
}

fn resource_response(status: StatusCode, resource: Resource) -> ApiResult<Response> {
    let version = resource.version();
    let body = resource.api_body().map_err(|_| ErrorCode::Internal)?;
    let mut response = (status, Json(body)).into_response();
    set_etag(&mut response, version);
    Ok(response)
}

fn set_etag(response: &mut Response, version: Version) {
    response.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(&format!("\"{version}\"")).expect("numeric version"),
    );
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    cursor: Option<String>,
    #[serde(default = "page_size")]
    limit: u16,
}

fn page_size() -> u16 {
    DEFAULT_PAGE_SIZE
}

async fn get<S: Store>(
    state: &State<S>,
    endpoint: Endpoint,
    ids: &Ids,
    actor: Actor,
    query: Option<&str>,
) -> ApiResult<Response> {
    let kind = match endpoint {
        Endpoint::PermanentItem(PermanentKind::Service) => {
            return output::get(state, actor, endpoint.object(ids)?, query).await;
        }
        Endpoint::HostnameLimits => QueryKind::Hostname(HostnameQuery::Limits),
        Endpoint::SharedWebListeners => QueryKind::Hostname(HostnameQuery::SharedListeners {
            node_id: required(ids.node_id)?,
        }),
        Endpoint::Hostname => QueryKind::Hostname(HostnameQuery::Status {
            route: Endpoint::PermanentItem(PermanentKind::Route).object(ids)?,
        }),
        Endpoint::IngressLimits => QueryKind::Ingress(IngressQuery::Limits),
        Endpoint::IngressAddresses => QueryKind::Ingress(IngressQuery::Addresses {
            node_id: required(ids.node_id)?,
        }),
        Endpoint::IngressDelegation => QueryKind::Ingress(IngressQuery::Delegation {
            project: ids.project()?,
        }),
        Endpoint::IngressPermission => QueryKind::Ingress(IngressQuery::Permission {
            member: Endpoint::ProjectMember.object(ids)?,
        }),
        Endpoint::IngressPublication => QueryKind::Ingress(IngressQuery::Publication {
            route: Endpoint::PermanentItem(PermanentKind::Route).object(ids)?,
        }),
        Endpoint::Installation => QueryKind::Get(Subject::Installation),
        Endpoint::NodeDefaults => QueryKind::NodeDefaults,
        Endpoint::Me => QueryKind::Me,
        Endpoint::VolumeRecovery => QueryKind::VolumeRecovery {
            object: endpoint.object(ids)?,
        },
        Endpoint::Placement => QueryKind::ExplainPlacement(placement_request(query)?),
        Endpoint::OrganisationEphemeralCeiling => QueryKind::EphemeralCeiling {
            organisation_id: ids.organisation()?,
        },
        Endpoint::EphemeralQueue => QueryKind::EphemeralQueue,
        Endpoint::ExplainEphemeral => QueryKind::ExplainEphemeral {
            project: ids.project()?,
            request_id: required(ids.request_id)?,
        },
        Endpoint::OrganisationEphemeralPolicy => {
            QueryKind::EphemeralPolicy(EphemeralScope::Organisation {
                organisation_id: ids.organisation()?,
            })
        }
        Endpoint::ProjectEphemeralPolicy => QueryKind::EphemeralPolicy(EphemeralScope::Project {
            project: ids.project()?,
        }),
        Endpoint::NodeUsage => QueryKind::NodeUsage {
            node_id: required(ids.node_id)?,
        },
        Endpoint::JoinMaterial => QueryKind::JoinMaterial,
        Endpoint::Diagnostics => return diagnostics::get(state, actor).await,
        Endpoint::ControlSet => return diagnostics::control_set(state, actor).await,
        Endpoint::GrantCandidates => return grant_candidates(state, actor, ids, query).await,
        Endpoint::Nodes
        | Endpoint::Volumes
        | Endpoint::PermanentList(_)
        | Endpoint::EphemeralRequests
        | Endpoint::JoinTokens
        | Endpoint::Organisations
        | Endpoint::OrganisationMembers
        | Endpoint::Projects
        | Endpoint::ProjectMembers
        | Endpoint::Keys
        | Endpoint::SetupCredentials => {
            return list(state, actor, endpoint.collection(ids)?, query).await;
        }
        _ => QueryKind::Get(Subject::Object(endpoint.object(ids)?)),
    };
    match state.read(actor, kind).await?.value {
        View::Resource(resource) => {
            timed_resource_response(state, StatusCode::OK, resource, None).await
        }
        View::HostnameLimits(limits) => Ok(Json(limits).into_response()),
        View::SharedWebListeners(listeners) => Ok(Json(listeners).into_response()),
        View::HostnameStatus(status) => Ok(hostname_status(*status)),
        View::IngressLimits(limits) => Ok(Json(limits).into_response()),
        View::IngressAddresses(addresses) => {
            Ok(Json(json!({ "addresses": addresses })).into_response())
        }
        View::IngressDelegation(ranges) => Ok(Json(json!({ "ranges": ranges })).into_response()),
        View::IngressPermission(allowed) => Ok(Json(json!({ "allowed": allowed })).into_response()),
        View::IngressStatus(status) => {
            let mut response = Json(&status).into_response();
            if let Some(generation) = status.claim_generation {
                set_etag(&mut response, generation);
            }
            Ok(response)
        }
        View::Me(me) => Ok(Json(me).into_response()),
        View::VolumeRecovery(status) => Ok(Json(status).into_response()),
        View::NodeUsage(usage) => Ok(Json(usage).into_response()),
        View::JoinMaterial(mut material) => {
            if let Some(probe) = state
                .diagnostics
                .as_ref()
                .and_then(|config| config.join_material)
            {
                material = probe(&state.store).await?;
            } else if let Some(address) = state
                .diagnostics
                .as_ref()
                .and_then(|config| config.enrolment_address)
            {
                material.endpoints = vec![address];
            }
            if material.endpoints.is_empty() || material.authorities.is_empty() {
                return Err(ErrorCode::EnrolmentUnavailable.into());
            }
            Ok(Json(material).into_response())
        }
        View::Placement(explanation) => Ok(Json(explanation).into_response()),
        View::EphemeralPlacement(explanation) => Ok(Json(explanation).into_response()),
        View::EphemeralPolicy(policy) => Ok(Json(policy).into_response()),
        View::EphemeralQueue(summary) => Ok(Json(summary).into_response()),
        _ => Err(ErrorCode::Internal.into()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct PlacementParameters {
    architecture: String,
    role: HostRole,
    bucket: Bucket,
    cpu_millicores: u64,
    memory_bytes: u64,
    disk_bytes: u64,
    gpu_memory_bytes: u64,
    #[serde(default)]
    failover: bool,
    required_node: Option<Uuid>,
    organisation_id: Option<Uuid>,
    #[serde(default)]
    workload_kind: WorkloadKind,
    #[serde(default)]
    preemptible: bool,
    excluded_nodes: Option<String>,
}

fn placement_request(query: Option<&str>) -> ApiResult<PlacementRequest> {
    let params: PlacementParameters = serde_urlencoded::from_str(query.unwrap_or_default())
        .map_err(|_| ErrorCode::InvalidRequest)?;
    let excluded_nodes = match params.excluded_nodes {
        Some(ids) => ids
            .split(',')
            .map(Uuid::parse_str)
            .collect::<Result<_, _>>()
            .map_err(|_| ErrorCode::InvalidRequest)?,
        None => Default::default(),
    };
    Ok(PlacementRequest {
        architecture: params.architecture,
        role: params.role,
        bucket: params.bucket,
        resources: Resources {
            cpu_millicores: params.cpu_millicores,
            memory_bytes: params.memory_bytes,
            disk_bytes: params.disk_bytes,
            gpu_memory_bytes: params.gpu_memory_bytes,
        },
        failover: params.failover,
        required_node: params.required_node,
        organisation_id: params.organisation_id,
        workload_kind: params.workload_kind,
        preemptible: params.preemptible,
        excluded_nodes,
    })
}

async fn list<S: Store>(
    state: &State<S>,
    actor: Actor,
    collection: Collection,
    query: Option<&str>,
) -> ApiResult<Response> {
    let List { cursor, limit } = serde_urlencoded::from_str(query.unwrap_or_default())
        .map_err(|_| ErrorCode::InvalidRequest)?;
    let owner = state.owner(actor).await?;
    let after = match cursor {
        Some(token) => match state.sealer.open(owner, &token)? {
            Position::List {
                collection: bound,
                after,
            } if bound == collection => Some(after),
            _ => return Err(ErrorCode::CursorExpired.into()),
        },
        None => None,
    };
    let snapshot = state
        .read(
            actor,
            QueryKind::List {
                collection,
                after,
                limit,
            },
        )
        .await?;
    let View::Page(page) = snapshot.value else {
        return Err(ErrorCode::Internal.into());
    };
    let next = page
        .next_after
        .map(|after| {
            state
                .sealer
                .seal(owner, Position::List { collection, after })
        })
        .transpose()?;
    let watch = page
        .watch
        .map(|(scope, grant)| {
            state.sealer.seal(
                owner,
                Position::Watch {
                    scope,
                    grant,
                    cursor: snapshot.cursor,
                },
            )
        })
        .transpose()?;
    let items = page
        .items
        .iter()
        .map(Resource::api_list_body)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ErrorCode::Internal)?;
    Ok(Json(json!({ "items": items, "nextCursor": next, "watchCursor": watch })).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CandidateList {
    organisation_id: Uuid,
    cursor: Option<String>,
    #[serde(default = "page_size")]
    limit: u16,
}

async fn grant_candidates<S: Store>(
    state: &State<S>,
    actor: Actor,
    ids: &Ids,
    query: Option<&str>,
) -> ApiResult<Response> {
    let params: CandidateList = serde_urlencoded::from_str(query.unwrap_or_default())
        .map_err(|_| ErrorCode::InvalidRequest)?;
    let project = ProjectScope {
        organisation_id: params.organisation_id,
        project_id: required(ids.project_id)?,
    };
    let owner = state.owner(actor).await.map_err(|error| {
        if error.0.status() == 401 {
            ErrorCode::NotFound.into()
        } else {
            error
        }
    })?;
    let after = match params.cursor {
        Some(token) => match state.sealer.open(owner, &token) {
            Ok(Position::GrantCandidates {
                project: bound,
                after,
            }) if bound == project => Some(after),
            _ => {
                // A caller who cannot see this project gets the same 404
                // regardless of the supplied cursor.
                state
                    .read(
                        actor,
                        QueryKind::GrantCandidates {
                            project,
                            after: None,
                            limit: 1,
                        },
                    )
                    .await?;
                return Err(ErrorCode::CursorExpired.into());
            }
        },
        None => None,
    };
    let reply = state
        .read(
            actor,
            QueryKind::GrantCandidates {
                project,
                after,
                limit: params.limit,
            },
        )
        .await?;
    let View::GrantCandidates(page) = reply.value else {
        return Err(ErrorCode::Internal.into());
    };
    let next = page
        .next_after
        .map(|after| {
            state
                .sealer
                .seal(owner, Position::GrantCandidates { project, after })
        })
        .transpose()?;
    Ok(Json(json!({"items": page.items, "nextCursor": next})).into_response())
}

fn hostname_status(status: HostnameStatus) -> Response {
    let generation = status.generation;
    let mut response = Json(status).into_response();
    set_etag(&mut response, generation);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;

    async fn state() -> Arc<State<MemoryStore>> {
        build_state(
            Arc::new(MemoryStore::default()),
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
        .unwrap()
    }

    #[tokio::test]
    async fn saturated_setup_pool_cannot_starve_sign_in_or_spend_account_budget() {
        let state = state().await;
        let account = Uuid::new_v4();
        let request = || {
            Request::builder()
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "accountId": account, "password": "test password", "delivery": "bearer",
                    })
                    .to_string(),
                ))
                .unwrap()
        };
        let source = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let busy = Arc::clone(&state.sign_in_slots)
            .acquire_many_owned(auth::SIGN_IN_SLOTS as u32)
            .await
            .unwrap();
        for _ in 0..6 {
            let error = auth::sign_in(&state, request(), source, Uuid::new_v4(), Uuid::new_v4())
                .await
                .err()
                .unwrap();
            assert_eq!(error.0, ErrorCode::Unavailable);
        }
        drop(busy);
        let _setup_busy = Arc::clone(&state.setup_slots)
            .acquire_many_owned(auth::SETUP_SLOTS as u32)
            .await
            .unwrap();
        assert_eq!(
            auth::sign_in(&state, request(), source, Uuid::new_v4(), Uuid::new_v4())
                .await
                .err()
                .unwrap()
                .0,
            ErrorCode::InvalidCredentials,
        );
        let body = json!({
            "token": CredentialKind::Setup.generate().unwrap(),
            "displayName": "Test person",
            "password": "a fixture password",
        });
        let setup = Request::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        assert_eq!(
            input::redeem(&state, setup, Actor::Anonymous, source)
                .await
                .err()
                .unwrap()
                .0,
            ErrorCode::InvalidCredentials
        );
    }
}
