use crate::{
    auth::{self, RateLimit},
    cursor::{Owner, Position, Sealer},
    diagnostics::{self, Diagnostics},
    now, watch, ApiResult,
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
    sync::Arc,
};
use tokio::sync::{Mutex, RwLock, Semaphore};
use uuid::Uuid;

mod input;

#[derive(Clone)]
pub struct ApiConfig {
    pub origin: String,
    pub secure: bool,
    pub dashboard: Option<PathBuf>,
}

pub(crate) struct State<S> {
    pub store: Arc<S>,
    pub diagnostics: Option<Diagnostics<S>>,
    pub config: ApiConfig,
    pub sealer: Sealer,
    pub dummy: PasswordHash,
    pub password_slots: Arc<Semaphore>,
    pub rate: Mutex<RateLimit>,
    pub shutdown: Option<tokio::sync::watch::Receiver<()>>,
    // A watch sends at most one frame under a read permit. An HTTP mutation
    // acquiring the write permit makes revocations atomic with frame enqueue.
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

    pub async fn propose(&self, command: CommandV1) -> ApiResult<Applied> {
        let _permit = self.changes.write().await;
        let Outcome::V1(applied) = self.store.propose(Command::V1(command)).await?;
        match applied {
            Applied::Rejected(code) => Err(code.into()),
            result => Ok(result),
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
    Installation,
    Diagnostics,
    Nodes,
    Node,
    Organisations,
    Organisation,
    OrganisationMembers,
    OrganisationMember,
    SetupCredentials,
    SetupCredential,
    Projects,
    Project,
    ProjectMembers,
    ProjectMember,
    Keys,
    Key,
    Me,
    Setup,
    Login,
    Logout,
    Watch,
}

macro_rules! routes {
    ($($method:ident $path:literal => $endpoint:ident),* $(,)?) => {
        /// Method and path inventory, relative to /api/v1.
        pub const API_ROUTES: &[(&str, &str)] = &[$((stringify!($method), $path)),*];

        fn register<S: Store + 'static>() -> Router<Arc<State<S>>> {
            Router::new()$(.route($path, on(MethodFilter::$method,
                |state, request| dispatch(Endpoint::$endpoint, Method::$method, state, request)
            )))*
        }
    }
}

routes! {
    GET "/installation" => Installation,
    GET "/installation/diagnostics" => Diagnostics,
    PATCH "/installation" => Installation,
    GET "/nodes" => Nodes,
    GET "/nodes/{nodeId}" => Node,
    PATCH "/nodes/{nodeId}" => Node,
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

pub(crate) async fn router_with_shutdown<S: Store + 'static>(
    store: Arc<S>,
    config: ApiConfig,
    shutdown: Option<tokio::sync::watch::Receiver<()>>,
    diagnostics: Option<Diagnostics<S>>,
) -> Result<Router, ErrorCode> {
    let dummy = tokio::task::spawn_blocking(|| {
        PasswordHash::prepare("Canaveral unused dummy password for unknown accounts")
    })
    .await
    .map_err(|_| ErrorCode::Internal)?
    .map_err(|_| ErrorCode::Internal)?;
    let dashboard = config.dashboard.clone();
    let state = Arc::new(State {
        store,
        diagnostics,
        config,
        dummy,
        sealer: Sealer::new().map_err(|e| e.0)?,
        rate: Mutex::default(),
        shutdown,
        password_slots: Arc::new(Semaphore::new(4)),
        changes: RwLock::default(),
    });
    let missing = || async { crate::ApiError(ErrorCode::NotFound) };
    let api = register()
        .fallback(missing)
        .method_not_allowed_fallback(|| async { crate::ApiError(ErrorCode::MethodNotAllowed) })
        .layer(middleware::from_fn(request_log))
        .with_state(state);
    let mut app = Router::new()
        .nest("/api/v1", api)
        .route("/api", axum::routing::any(missing))
        .route("/api/{*rest}", axum::routing::any(missing));
    if let Some(directory) = dashboard {
        app =
            app.fallback(move |request| crate::transport::static_file(directory.clone(), request));
    }
    Ok(app)
}

async fn request_log(request: Request, next: Next) -> Response {
    let request_id = Uuid::new_v4();
    let mut response = next.run(request).await;
    tracing::info!(%request_id, status = response.status().as_u16(), "api request");
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // A response identifier would make hidden-object responses distinguishable
    // byte for byte. Log identifiers are generated and kept server-side.
    response
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ids {
    node_id: Option<Uuid>,
    organisation_id: Option<Uuid>,
    organisation_member_id: Option<Uuid>,
    setup_id: Option<Uuid>,
    project_id: Option<Uuid>,
    project_member_id: Option<Uuid>,
    key_id: Option<Uuid>,
    session_id: Option<Uuid>,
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
    fn collection(self, ids: &Ids) -> ApiResult<Collection> {
        Ok(match self {
            Self::Node | Self::Nodes => Collection::Nodes,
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
            Self::Node => ids.node_id,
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
    let protected = expected != Method::GET || matches!(endpoint, Endpoint::Watch);
    if protected {
        auth::origin(&parts.headers, &state.config.origin, false)?;
    }
    let credentials = auth::authenticate(&parts.headers).map_err(|error| {
        if matches!(endpoint, Endpoint::Diagnostics) {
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

    if matches!(endpoint, Endpoint::Watch) {
        return watch::upgrade(state, parts, credentials.actor).await;
    }
    if expected == Method::GET {
        return get(&state, endpoint, &ids, credentials.actor, parts.uri.query()).await;
    }
    let id = auth::single_header(&parts.headers, "operation-id", ErrorCode::InvalidRequest)?
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or(ErrorCode::InvalidRequest)?;
    let if_match = if expected == Method::PATCH
        || (expected == Method::DELETE && !matches!(endpoint, Endpoint::Logout))
    {
        version(&parts.headers)?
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
        let ip = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |info| {
                info.0.ip().to_canonical()
            });
        return auth::sign_in(&state, request, ip, required(ids.session_id)?, id).await;
    }
    let (actor, mutation) = if matches!(endpoint, Endpoint::Setup) {
        input::redeem(&state, request, credentials.actor).await?
    } else {
        (
            credentials.actor,
            input::mutation(endpoint, &expected, ids, request).await?,
        )
    };
    let fingerprint = input::fingerprint(&mutation, actor, if_match)?;
    let outcome = state
        .propose(CommandV1 {
            actor,
            at: now(),
            operation: Some(Operation { id, fingerprint }),
            if_match,
            mutation,
        })
        .await?;
    match outcome {
        Applied::Resource(resource) => {
            let status = if expected == Method::PUT {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            resource_response(status, resource)
        }
        Applied::Empty => {
            let mut response = StatusCode::NO_CONTENT.into_response();
            if matches!(endpoint, Endpoint::Logout) && credentials.cookie {
                response
                    .headers_mut()
                    .insert(header::SET_COOKIE, auth::cookie("", 0, state.config.secure));
            }
            Ok(response)
        }
        _ => Err(ErrorCode::Internal.into()),
    }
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

pub(crate) async fn body<T: DeserializeOwned>(request: Request) -> ApiResult<T> {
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
    // A valid request contains at most one 1 KiB password, even before JSON escaping.
    let bytes = to_bytes(request.into_body(), 16 * 1024)
        .await
        .map_err(|_| ErrorCode::PayloadTooLarge)?;
    serde_json::from_slice(&bytes).map_err(|_| ErrorCode::InvalidRequest.into())
}

fn resource_response(status: StatusCode, resource: Resource) -> ApiResult<Response> {
    let version = resource.version();
    let body = resource.api_body().map_err(|_| ErrorCode::Internal)?;
    let mut response = (status, Json(body)).into_response();
    response.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(&format!("\"{version}\"")).expect("numeric version"),
    );
    Ok(response)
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
        Endpoint::Installation => QueryKind::Get(Subject::Installation),
        Endpoint::Me => QueryKind::Me,
        Endpoint::Diagnostics => return diagnostics::get(state, actor).await,
        Endpoint::Nodes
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
        View::Resource(resource) => resource_response(StatusCode::OK, resource),
        View::Me(me) => Ok(Json(me).into_response()),
        _ => Err(ErrorCode::Internal.into()),
    }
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
        .map(Resource::api_body)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ErrorCode::Internal)?;
    Ok(Json(json!({ "items": items, "nextCursor": next, "watchCursor": watch })).into_response())
}
