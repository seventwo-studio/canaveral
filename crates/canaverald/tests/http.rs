#![cfg(unix)]
use canaveral_domain::*;
use canaveral_store::{
    replication::{
        ConsensusGate, FaultAction, MemoryNetwork, Peer, PeerIdentity, ReplicationOptions,
        TokioClock,
    },
    OpenOptions, SqliteStore, StoreHealth, StoreMarker,
};
use canaverald::{
    initialise, serve, serve_with_diagnostics, BoundListener, ControlSetReport, Diagnostics,
    Limits, ListenConfig, API_ROUTES,
};
use futures_util::StreamExt;
use reqwest::{header::HeaderMap, Client, Method};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpStream, sync::oneshot, task::JoinHandle};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};
use uuid::Uuid;

#[path = "http/capability_routes.rs"]
mod capability_routes;
#[path = "http/hostname.rs"]
mod hostname_cases;
#[path = "http/ingress.rs"]
mod ingress_cases;

const PASSWORD: &str = "canaveral test credential password sentinel";
const PROTOCOL: &str = "canaveral.watch.v1";
const METHODS: &[&str] = &["get", "put", "post", "patch", "delete"];

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}
fn time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}
fn credential(kind: CredentialKind) -> String {
    kind.generate().unwrap()
}

fn contract() -> &'static Value {
    static SPEC: OnceLock<Value> = OnceLock::new();
    SPEC.get_or_init(|| serde_yaml_ng::from_str(include_str!("../../../api/openapi.yaml")).unwrap())
}

fn schema(schema: &Value) -> jsonschema::Validator {
    jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .should_validate_formats(true)
        .build(&json!({"components": contract()["components"], "allOf": [schema]}))
        .unwrap()
}

fn deref(schema: &Value) -> &Value {
    match schema.get("$ref").and_then(Value::as_str) {
        Some(reference) => contract()
            .pointer(reference.strip_prefix('#').unwrap())
            .unwrap(),
        None => schema,
    }
}

fn uncovered_operations() -> &'static BTreeSet<String> {
    static OPERATIONS: OnceLock<BTreeSet<String>> = OnceLock::new();
    OPERATIONS.get_or_init(|| {
        let map: Value =
            serde_yaml_ng::from_str(include_str!("../../../script/core/coverage.yaml")).unwrap();
        map.get("uncovered")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                entry["capability"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("api:")
                    .map(str::to_owned)
            })
            .collect()
    })
}

fn operations() -> impl Iterator<Item = (&'static str, &'static str, &'static Value)> {
    contract()["paths"]
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(path, methods)| {
            METHODS.iter().filter_map(move |method| {
                methods.get(method).map(|op| (*method, path.as_str(), op))
            })
        })
}

fn check_schema(key: String, schema_value: &Value, value: &Value) {
    type Validators = Mutex<HashMap<String, Arc<jsonschema::Validator>>>;
    static SCHEMAS: OnceLock<Validators> = OnceLock::new();
    let validator = SCHEMAS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap()
        .entry(key.clone())
        .or_insert_with(|| Arc::new(schema(schema_value)))
        .clone();
    // Validation errors can contain credential material. Keep output generic.
    assert!(validator.is_valid(value), "response violated schema {key}");
}

struct Reply {
    status: u16,
    headers: HeaderMap,
    bytes: Vec<u8>,
}
impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes)
            .unwrap_or_else(|_| panic!("expected JSON, status {}", self.status))
    }

    fn assert_status(&self, status: u16) {
        assert_eq!(self.status, status);
    }

    fn code(&self, code: ErrorCode) {
        self.assert_status(code.status());
        assert_eq!(self.json()["code"], code.code());
    }

    fn validate(&self, method: &Method, url: &str) {
        let path = url.split('?').next().unwrap();
        let (_, template, op) = operations()
            .find(|(m, template, _)| {
                method.as_str().eq_ignore_ascii_case(m) && path_matches(path, template)
            })
            .unwrap_or_else(|| panic!("no OpenAPI operation for {method} {path}"));
        let status = self.status.to_string();
        let response =
            deref(op["responses"].get(&status).unwrap_or_else(|| {
                panic!("{} does not describe status {status}", op["operationId"])
            }));
        if let Some(content) = response.get("content") {
            let mime = self.headers["content-type"].to_str().unwrap();
            let body = &content[mime]["schema"];
            assert!(!body.is_null(), "unexpected content type");
            let value = self.json();
            check_schema(format!("{method} {template} {status}"), body, &value);
            if self.status >= 400 {
                let code = ErrorCode::ALL
                    .iter()
                    .find(|code| value["code"] == code.code())
                    .unwrap();
                assert!(
                    value == json!(Problem::from(*code)),
                    "problem response contains unexpected data"
                );
            }
        } else {
            assert!(self.bytes.is_empty());
        }
        if let Some(headers) = response.get("headers").and_then(Value::as_object) {
            for (name, spec) in headers {
                let spec = deref(spec);
                if let Some(value) = self.headers.get(name) {
                    let value = value.to_str().unwrap();
                    let value = if spec["schema"]["type"] == "integer" {
                        json!(value.parse::<u64>().unwrap())
                    } else {
                        json!(value)
                    };
                    check_schema(
                        format!("{method} {template} {status} {name}"),
                        &spec["schema"],
                        &value,
                    );
                } else {
                    let optional = spec["required"] == false
                        || (self.status == 412 && name == "ETag")
                        || name == "Set-Cookie"
                        || (method == Method::PUT
                            && template == "/organisations/{organisationId}"
                            && name.starts_with("Canaveral-"))
                        || (name == "Canaveral-Leader"
                            && self.json()["code"] != "control_leader_required")
                        || (name == "Retry-After"
                            && (self.json()["code"] == "receipt_quota_exceeded"
                                || (self.status == 503
                                    && self.json()["code"] != "loss_retention_full")));
                    assert!(optional, "required response header {name} absent");
                }
            }
        }
    }

    fn identical_missing(&self, other: &Self) {
        self.code(ErrorCode::NotFound);
        other.code(ErrorCode::NotFound);
        self.identical_problem(other);
    }

    fn identical_problem(&self, other: &Self) {
        assert_eq!(self.status, other.status);
        for name in [
            "content-type",
            "cache-control",
            "etag",
            "content-length",
            "vary",
            "www-authenticate",
        ] {
            assert_eq!(
                self.headers.get(name),
                other.headers.get(name),
                "header {name} differs"
            );
        }
        assert_eq!(self.bytes, other.bytes);
    }
}

fn path_matches(path: &str, template: &str) -> bool {
    let a: Vec<_> = path.split('/').collect();
    let b: Vec<_> = template.split('/').collect();
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| *a == b || b.starts_with('{'))
}

#[derive(Clone, Default)]
struct Auth(Option<String>);
impl Auth {
    fn bearer(token: &str) -> Self {
        Self(Some(format!("Bearer {token}")))
    }
    fn setup(token: &str) -> Self {
        Self(Some(format!("Setup {token}")))
    }
    fn key(token: &str) -> Self {
        Self(Some(format!("ProjectKey {token}")))
    }
}

struct Server {
    base: String,
    client: Client,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}
impl Server {
    async fn start(store: Arc<MemoryStore>, dashboard: Option<PathBuf>) -> Self {
        Self::start_at(store, dashboard, ([127, 0, 0, 1], 0).into()).await
    }

    async fn start_at(
        store: Arc<MemoryStore>,
        dashboard: Option<PathBuf>,
        addr: std::net::SocketAddr,
    ) -> Self {
        Self::start_with(
            store,
            ListenConfig {
                bind: addr,
                dashboard,
                ..ListenConfig::default()
            },
        )
        .await
    }

    async fn start_with<S: Store + 'static>(store: Arc<S>, config: ListenConfig) -> Self {
        Self::start_with_health::<S, false>(store, config).await
    }

    async fn start_with_health<S: Store + 'static, const HELD: bool>(
        store: Arc<S>,
        config: ListenConfig,
    ) -> Self {
        let listener = BoundListener::bind(config).await.unwrap();
        let diagnostics = Self::fixture_diagnostics::<S, HELD>(
            store.as_ref(),
            Arc::new(hostname_cases::TxtFixture::default()),
        )
        .await;
        Self::launch(listener, store, Some(diagnostics))
    }

    async fn fixture_diagnostics<S: Store, const HELD: bool>(
        store: &S,
        hostname_resolver: Arc<dyn canaverald::HostnameTxtResolver>,
    ) -> Diagnostics<S> {
        let node = store
            .read(Query {
                actor: Actor::Internal,
                at: time(),
                kind: QueryKind::LocalNode {
                    node_id: canaverald::NodeIdentity::TRANSIENT_NODE_ID,
                },
            })
            .await
            .unwrap()
            .unwrap()
            .value;
        let View::Resource(Resource::Node(node)) = node else {
            panic!("no local fixture node")
        };
        Diagnostics {
            node_id: node.id,
            incarnation: node.cluster.incarnation,
            acme_directory: canaverald::acme::Directory::default(),
            hostname_resolver,
            started: Instant::now(),
            host_enabled: node.inventory.health.is_some(),
            join_material: None,
            enrolment_address: None,
            output: None,
            membership: Some(Arc::new(|_, operation, _| {
                Box::pin(async move {
                    Ok(
                        json!({"operationId": operation, "position": {"term":1,"index":0,"leader":id(1)}}),
                    )
                })
            })),
            control_set: Some(|_| {
                Box::pin(async {
                    Ok(ControlSetReport {
                        current: ControlSetConfirmation {
                            epoch: 1,
                            term: 1,
                            index: 0,
                            leader: id(1),
                            voter_sets: vec![[id(1)].into_iter().collect()],
                        },
                        awaiting_confirmation: Vec::new(),
                        pending: None,
                        progress: Vec::new(),
                    })
                })
            }),
            health: |_| {
                Box::pin(async {
                    Ok(StoreHealth {
                        loss_retention: HELD.then(|| {
                            use canaveral_store::replication::{
                                LossRetentionHealth, LossRetentionLimits,
                            };
                            let limits = LossRetentionLimits::default();
                            LossRetentionHealth {
                                oldest_retained_slot: 12,
                                resolving_slot: 15,
                                entries: 4_096,
                                bytes: limits.max_bytes,
                                limits,
                                warning: true,
                                voters_without_proof: [id(6)].into_iter().collect(),
                            }
                        }),
                        peer_progress: Default::default(),
                        schema_version: 0,
                        raft_running: true,
                        size_bytes: 0,
                        last_applied: None,
                        snapshot_build_failures: 0,
                        snapshot_last_index: None,
                        snapshot_size_bytes: None,
                        snapshot_install_limit_bytes: 0,
                        snapshot_approaching_limit: false,
                        pending_transition: None,
                    })
                })
            },
        }
    }

    fn launch<S: Store + 'static>(
        listener: BoundListener,
        store: Arc<S>,
        diagnostics: Option<Diagnostics<S>>,
    ) -> Self {
        let address = listener.local_addr().unwrap();
        let (shutdown, stop) = oneshot::channel();
        let task = tokio::spawn(async move {
            serve_with_diagnostics(
                listener,
                store,
                async {
                    let _ = stop.await;
                },
                diagnostics,
            )
            .await
            .unwrap();
        });
        Self {
            base: format!("http://{address}"),
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap(),
            shutdown: Some(shutdown),
            task,
        }
    }

    async fn stop(mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        (&mut self.task).await.unwrap();
    }

    fn request(&self, method: Method, path: &str, auth: &Auth) -> reqwest::RequestBuilder {
        let mut req = self
            .client
            .request(method, format!("{}/api/v1{path}", self.base));
        if let Some(auth) = &auth.0 {
            req = req.header("Authorization", auth);
        }
        req
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        auth: &Auth,
        body: Option<Value>,
        version: Option<u64>,
    ) -> Reply {
        self.send_id(method, path, auth, body, version, Uuid::new_v4())
            .await
    }

    async fn send_id(
        &self,
        method: Method,
        path: &str,
        auth: &Auth,
        body: Option<Value>,
        version: Option<u64>,
        op: Uuid,
    ) -> Reply {
        let request = self
            .request(method.clone(), path, auth)
            .header("Operation-Id", op.to_string());
        let request = if let Some(version) = version {
            request.header("If-Match", format!("\"{version}\""))
        } else {
            request
        };
        let request = if let Some(body) = body {
            request.json(&body)
        } else {
            request
        };
        self.checked(request, method, path).await
    }

    async fn checked(&self, request: reqwest::RequestBuilder, method: Method, path: &str) -> Reply {
        let reply = collect(request.send().await.unwrap()).await;
        reply.validate(&method, path);
        reply
    }

    async fn watch_request(&self, path: &str, auth: &Auth, origin: Option<&str>) -> Reply {
        let mut request = self
            .request(Method::GET, path, auth)
            .header("Connection", "upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("Sec-WebSocket-Protocol", PROTOCOL);
        if let Some(origin) = origin {
            request = request.header("Origin", origin);
        }
        self.checked(request, Method::GET, path).await
    }

    async fn watch(&self, path: &str, auth: &Auth) -> WebSocketStream<MaybeTlsStream<TcpStream>> {
        self.try_watch(path, auth)
            .await
            .unwrap_or_else(|| panic!("watch handshake failed"))
    }

    async fn try_watch(
        &self,
        path: &str,
        auth: &Auth,
    ) -> Option<WebSocketStream<MaybeTlsStream<TcpStream>>> {
        let mut request = format!("ws{}/api/v1{path}", &self.base[4..])
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("sec-websocket-protocol", PROTOCOL.parse().unwrap());
        if let Some(auth) = &auth.0 {
            request
                .headers_mut()
                .insert("authorization", auth.parse().unwrap());
        }
        let (ws, response) = connect_async(request).await.ok()?;
        Reply {
            status: 101,
            headers: response.headers().clone(),
            bytes: Vec::new(),
        }
        .validate(&Method::GET, path);
        Some(ws)
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

async fn collect(response: reqwest::Response) -> Reply {
    Reply {
        status: response.status().as_u16(),
        headers: response.headers().clone(),
        bytes: response.bytes().await.unwrap().to_vec(),
    }
}

async fn replicated_leader(
    gate: Arc<dyn ConsensusGate>,
) -> (tempfile::TempDir, MemoryNetwork, SqliteStore) {
    let path = tempfile::tempdir().unwrap();
    let network = MemoryNetwork::new(1729, Arc::new(TokioClock));
    let identity = PeerIdentity::from_marker(
        StoreMarker {
            installation_id: id(1),
            node_id: id(2),
            epoch: 1,
        },
        1,
    );
    let mut options = ReplicationOptions::new(network.attach(identity).unwrap());
    options.gate = gate;
    let leader = SqliteStore::create_replicated(
        path.path().join("leader.db"),
        OpenOptions::default(),
        options,
    )
    .await
    .unwrap();
    (path, network, leader)
}

async fn start_replicated_http(store: Arc<SqliteStore>) -> Server {
    let listener = BoundListener::bind(ListenConfig {
        bind: ([127, 0, 0, 1], 0).into(),
        ..ListenConfig::default()
    })
    .await
    .unwrap();
    Server::launch(listener, store, None)
}

async fn replicated_operator(server: &Server, setup: &str) -> (Uuid, Auth) {
    let account = server
        .send(
            Method::PUT,
            "/auth/setup",
            &Auth::default(),
            Some(setup_body(setup)),
            None,
        )
        .await;
    account.assert_status(201);
    let account = account.json()["id"].as_str().unwrap().parse().unwrap();
    let session = server
        .send(
            Method::PUT,
            &format!("/auth/sessions/{}", Uuid::new_v4()),
            &Auth::default(),
            Some(login_body(account, PASSWORD)),
            None,
        )
        .await;
    session.assert_status(201);
    (
        account,
        Auth::bearer(session.json()["token"].as_str().unwrap()),
    )
}

#[tokio::test]
async fn forwarded_write_replays_after_lost_raft_reply() {
    use canaverald::control_membership::ControlRelayGate;
    let (path, network, leader) = replicated_leader(Arc::new(ControlRelayGate)).await;
    let bootstrap =
        canaverald::initialise_durable(&leader, path.path(), "Fixture", "First", false, |_| Ok(()))
            .await
            .unwrap();
    let leader = Arc::new(leader);
    let root = start_replicated_http(Arc::clone(&leader)).await;
    let (_, operator) = replicated_operator(&root, &bootstrap.setup_credential.unwrap()).await;

    let leader_identity = PeerIdentity::from_marker(leader.marker(), 1);
    let marker = StoreMarker {
        node_id: id(3),
        ..leader.marker()
    };
    let identity = PeerIdentity::from_marker(marker, 1);
    let mut options = ReplicationOptions::new(network.attach(identity).unwrap());
    options.gate = Arc::new(ControlRelayGate);
    options.seed_peers = vec![Peer {
        identity: leader_identity,
        addresses: Vec::new(),
    }];
    let follower_directory = path.path().join("follower");
    std::fs::create_dir(&follower_directory).unwrap();
    let follower = SqliteStore::create_replicated_learner(
        follower_directory.join("store.db"),
        marker,
        options,
    )
    .await
    .unwrap();
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let added = leader
        .add_learner(
            Peer {
                identity,
                addresses: Vec::new(),
            },
            revision,
        )
        .await
        .unwrap();
    let caught_up = async {
        while follower.health().await.unwrap().last_applied.unwrap_or(0) < added.index {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), caught_up)
        .await
        .unwrap();
    leader
        .transition(
            vec![[leader_identity.node_id, identity.node_id]
                .into_iter()
                .collect()],
            added,
        )
        .await
        .unwrap();
    let snapshot = leader.read_control_snapshot().await.unwrap().unwrap();
    let node = snapshot
        .nodes
        .iter()
        .find(|node| node.id == leader_identity.node_id)
        .unwrap();
    let actor = NodeActor {
        node_id: node.id,
        incarnation: node.cluster.incarnation,
    };
    let mut public = node.cluster.identity.clone();
    public.mesh_public_key = "fixture-authorized-key".into();
    let command = Command::V2(CommandV2 {
        actor: Actor::Node(actor),
        at: time(),
        operation: Some(Operation {
            id: Uuid::new_v4(),
            fingerprint: Fingerprint::of(b"fixture local node edit"),
        }),
        if_match: Some(node.version),
        mutation: Mutation::RotateNodeIdentity {
            node: actor,
            identity: public,
        },
    });
    // The owning node can submit this command directly. A different
    // authenticated voter has no authority to relay it.
    assert!(matches!(
        follower.propose(command.clone()).await,
        Err(StoreError::Unavailable)
    ));
    let Outcome::V1(Applied::Resource(Resource::Node(rotated))) =
        leader.propose(command).await.unwrap()
    else {
        panic!("owning node could not edit its identity");
    };
    let publish_mesh = |change_control_address: bool| {
        let mut public = rotated.cluster.identity.clone();
        public.mesh_public_key =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [7; 32]);
        public.endpoints.push("wg://192.0.2.7:51820".into());
        if change_control_address {
            public.endpoints.push("192.0.2.7:443".into());
        }
        Command::V2(CommandV2 {
            actor: Actor::Node(actor),
            at: time(),
            operation: Some(Operation {
                id: Uuid::new_v4(),
                fingerprint: Fingerprint::of(b"fixture scoped mesh publication"),
            }),
            if_match: Some(rotated.version),
            mutation: Mutation::RotateNodeIdentity {
                node: actor,
                identity: public,
            },
        })
    };
    assert!(matches!(
        follower.propose(publish_mesh(false)).await,
        Err(StoreError::Unavailable)
    ));
    // This identity is a voting member. Only its owner can publish the mesh endpoint.
    assert!(matches!(
        leader.propose(publish_mesh(true)).await.unwrap(),
        Outcome::V1(Applied::Rejected(ErrorCode::Forbidden))
    ));
    assert!(matches!(
        leader.propose(publish_mesh(false)).await.unwrap(),
        Outcome::V1(Applied::Resource(Resource::Node(_)))
    ));
    let follower = Arc::new(follower);
    let remote = start_replicated_http(Arc::clone(&follower)).await;

    let path = format!("/organisations/{}", Uuid::new_v4());
    let body =
        Some(json!({"name":"Ack lost in transit","firstOwnerId":Uuid::new_v4(),"setup":null}));
    let operation = Uuid::new_v4();
    network
        .fault_next(
            leader_identity.node_id,
            identity.node_id,
            FaultAction::DropProposalReply,
        )
        .unwrap();
    let lost = remote
        .send_id(Method::PUT, &path, &operator, body.clone(), None, operation)
        .await;
    lost.code(ErrorCode::Unavailable);
    let committed = root.send(Method::GET, &path, &operator, None, None).await;
    committed.assert_status(200);
    let replay = remote
        .send_id(Method::PUT, &path, &operator, body, None, operation)
        .await;
    replay.assert_status(201);
    assert_eq!(committed.bytes, replay.bytes);
    assert_eq!(committed.headers["etag"], replay.headers["etag"]);

    remote.stop().await;
    root.stop().await;
    Arc::into_inner(follower).unwrap().shutdown().await.unwrap();
    Arc::into_inner(leader).unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn production_relay_gate_refuses_ephemeral_submission() {
    use canaverald::control_features::{require_ephemeral_clock, ControlFeatureRefusal};
    use canaverald::control_membership::ControlRelayGate;

    let (path, _, store) = replicated_leader(Arc::new(ControlRelayGate)).await;
    canaverald::initialise_durable(&store, path.path(), "Fixture", "First", false, |_| Ok(()))
        .await
        .unwrap();
    let permit = require_ephemeral_clock(&store).await.unwrap();
    let command = Command::V2(CommandV2 {
        actor: Actor::Internal,
        at: time(),
        operation: None,
        if_match: None,
        mutation: Mutation::EditInstallation {
            name: "Fixture must remain unchanged".into(),
        },
    });
    let before = store.health().await.unwrap().last_applied;
    assert!(matches!(
        permit.propose(&store, command).await,
        Err(ControlFeatureRefusal::ControlStateUnavailable)
    ));
    assert_eq!(store.health().await.unwrap().last_applied, before);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn ephemeral_permit_requires_the_same_membership_at_submission() {
    use canaverald::control_features::{require_ephemeral_clock, ControlFeatureRefusal};

    struct SingleVoterSignIn;
    impl ConsensusGate for SingleVoterSignIn {
        fn requires_single_voter(&self, command: &Command) -> bool {
            matches!(
                command,
                Command::V2(CommandV2 {
                    mutation: Mutation::SignIn { .. },
                    ..
                })
            )
        }
    }

    let (path, _, store) = replicated_leader(Arc::new(SingleVoterSignIn)).await;
    let bootstrap =
        canaverald::initialise_durable(&store, path.path(), "Fixture", "First", false, |_| Ok(()))
            .await
            .unwrap();
    let setup = bootstrap.setup_credential.unwrap();
    let setup = verifier(CredentialKind::Setup, &setup);
    let account_id = setup.setup_account_id();
    let at = time();
    let command = |actor, mutation| {
        Command::V2(CommandV2 {
            actor,
            mutation,
            at,
            operation: Some(Operation {
                id: Uuid::new_v4(),
                fingerprint: Fingerprint::of(b"single-voter permit fixture"),
            }),
            if_match: None,
        })
    };
    let redeemed = store
        .propose(command(
            Actor::Setup(setup),
            Mutation::RedeemSetup {
                account_id,
                display_name: "Fixture".into(),
                password: PasswordHash::prepare(PASSWORD).unwrap(),
            },
        ))
        .await
        .unwrap();
    assert!(matches!(redeemed, Outcome::V1(Applied::Resource(_))));
    let sign_in = command(
        Actor::Internal,
        Mutation::SignIn {
            account_id,
            checked_version: 1,
            session_id: id(6201),
            verifier: verifier(
                CredentialKind::Session,
                &credential(CredentialKind::Session),
            ),
            expires_at: at + 1800,
        },
    );

    let stale = require_ephemeral_clock(&store).await.unwrap();
    let identity = PeerIdentity::from_marker(
        StoreMarker {
            node_id: id(3),
            ..store.marker()
        },
        1,
    );
    let revision = store
        .add_learner(
            Peer {
                identity,
                addresses: Vec::new(),
            },
            stale.revision(),
        )
        .await
        .unwrap();
    assert!(matches!(
        stale.propose(&store, sign_in.clone()).await,
        Err(ControlFeatureRefusal::ControlStateUnavailable)
    ));
    let valid = require_ephemeral_clock(&store).await.unwrap();
    assert_eq!(valid.revision(), revision);
    let receipt = valid.propose(&store, sign_in).await.unwrap();
    assert!(matches!(receipt.outcome, Outcome::V1(Applied::Session(_))));
    store.shutdown().await.unwrap();
}

async fn frame(ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>) -> Value {
    let msg = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Message::Text(json) = msg else {
        panic!("expected watch text frame")
    };
    let value = serde_json::from_str(&json).unwrap();
    check_schema(
        "watch".into(),
        &json!({"$ref": "#/components/schemas/WatchMessage"}),
        &value,
    );
    value
}

async fn watch_refusal(
    ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
    reason: WatchRefusal,
) -> Vec<u8> {
    // Includes both required frames. Any upsert, checkpoint or extra frame fails.
    tokio::time::timeout(Duration::from_secs(2), async {
        let msg = ws.next().await.unwrap().unwrap();
        let Message::Text(body) = msg else { panic!("expected exactly one refusal problem") };
        let value: Value = serde_json::from_str(&body).unwrap();
        check_schema("watch".into(), &json!({"$ref": "#/components/schemas/WatchMessage"}), &value);
        assert_eq!(body.as_bytes(), serde_json::to_vec(&WatchMessage::problem(reason)).unwrap());
        let next = ws.next().await.unwrap().unwrap();
        assert!(matches!(next, Message::Close(Some(frame)) if u16::from(frame.code) == reason.close_code()));
        assert!(ws.next().await.is_none(), "traffic followed the watch close");
        body.as_bytes().to_vec()
    }).await.expect("watch refusal did not close within two seconds")
}

async fn revoked(ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>) {
    watch_refusal(ws, WatchRefusal::NoAccess).await;
}

struct Fixture {
    s: Arc<MemoryStore>,
    org: Uuid,
    foreign_org: Uuid,
    project: ProjectScope,
    empty_project: ProjectScope,
    node: Uuid,
    auth: HashMap<&'static str, Auth>,
    operator_account: Uuid,
    operator: Actor,
    expired_setup: String,
    used_setup: String,
    valid_setup: String,
    key: String,
}

struct Person {
    actor: Actor,
    auth: Auth,
    account: Uuid,
}

fn verifier(kind: CredentialKind, token: &str) -> Verifier {
    kind.verifier(token).unwrap()
}

fn grant(i: u128, token: &str, expires_at: u64) -> SetupGrant {
    SetupGrant {
        id: id(i),
        verifier: verifier(CredentialKind::Setup, token),
        expires_at,
    }
}

async fn proposal(
    s: &MemoryStore,
    actor: Actor,
    mutation: Mutation,
    if_match: Option<u64>,
    at: u64,
) -> Applied {
    let Outcome::V1(applied) = s
        .propose(Command::V2(CommandV2 {
            actor,
            at,
            operation: Some(Operation {
                id: Uuid::new_v4(),
                fingerprint: Fingerprint::of(b"isolated test fixture"),
            }),
            if_match,
            mutation,
        }))
        .await
        .unwrap();
    if let Applied::Rejected(code) = applied {
        panic!("fixture rejected: {}", code.code());
    }
    applied
}

async fn person(s: &MemoryStore, setup: &str) -> Person {
    static HASH: OnceLock<PasswordHash> = OnceLock::new();
    let password = HASH
        .get_or_init(|| PasswordHash::prepare(PASSWORD).unwrap())
        .clone();
    let setup = verifier(CredentialKind::Setup, setup);
    let account = setup.setup_account_id();
    proposal(
        s,
        Actor::Setup(setup),
        Mutation::RedeemSetup {
            account_id: account,
            display_name: "Test account".into(),
            password,
        },
        None,
        time(),
    )
    .await;
    session(s, account).await
}

async fn session(s: &MemoryStore, account: Uuid) -> Person {
    let token = credential(CredentialKind::Session);
    let verifier = verifier(CredentialKind::Session, &token);
    proposal(
        s,
        Actor::Internal,
        Mutation::SignIn {
            account_id: account,
            checked_version: 1,
            session_id: Uuid::new_v4(),
            verifier,
            expires_at: time() + 1800,
        },
        None,
        time(),
    )
    .await;
    Person {
        actor: Actor::Session(verifier),
        auth: Auth::bearer(&token),
        account,
    }
}

async fn organisation(s: &MemoryStore, operator: Actor, org: Uuid, first_owner: Uuid) -> Person {
    let setup = credential(CredentialKind::Setup);
    proposal(
        s,
        operator,
        Mutation::CreateOrganisation {
            organisation_id: org,
            name: "Test organisation".into(),
            first_owner_id: first_owner,
            setup: Some(grant(200, &setup, time() + 1800)),
        },
        None,
        time(),
    )
    .await;
    person(s, &setup).await
}

async fn seat(
    s: &MemoryStore,
    owner: Actor,
    org: Uuid,
    number: u128,
    expires_at: u64,
    at: u64,
) -> String {
    let token = credential(CredentialKind::Setup);
    proposal(
        s,
        owner,
        Mutation::CreateOrganisationMember {
            organisation_id: org,
            member_id: id(number),
            role: OrganisationRole::Member,
            setup: grant(number, &token, expires_at),
        },
        None,
        at,
    )
    .await;
    token
}

async fn project(s: &MemoryStore, owner: Actor, org: Uuid, n: u128) -> ProjectScope {
    let project = ProjectScope {
        organisation_id: org,
        project_id: id(n),
    };
    proposal(
        s,
        owner,
        Mutation::CreateProject {
            project,
            name: "Test project".into(),
            first_owner_id: id(50),
        },
        None,
        time(),
    )
    .await;
    project
}

async fn project_member(
    s: &MemoryStore,
    owner: Actor,
    project: ProjectScope,
    n: u128,
    role: ProjectRole,
) {
    proposal(
        s,
        owner,
        Mutation::CreateProjectMember {
            project,
            member_id: id(n + 50),
            organisation_member_id: id(n),
            role,
        },
        None,
        time(),
    )
    .await;
}

async fn key(
    s: &MemoryStore,
    owner: Actor,
    project: ProjectScope,
    n: u128,
    actions: Vec<KeyAction>,
) -> String {
    let token = credential(CredentialKind::ProjectKey);
    proposal(
        s,
        owner,
        Mutation::CreateProjectKey {
            project,
            key_id: id(n),
            name: "Test key".into(),
            actions,
            verifier: verifier(CredentialKind::ProjectKey, &token),
        },
        None,
        time(),
    )
    .await;
    token
}

impl Fixture {
    async fn build() -> Self {
        Self::build_with_ingress(false).await
    }

    async fn build_with_ingress(ingress: bool) -> Self {
        let s = Arc::new(MemoryStore::default());
        let used_setup = if ingress {
            ingress_cases::initialise_linux(&s).await
        } else {
            let work = tempfile::tempdir().unwrap();
            initialise(&*s, work.path(), "Canaveral", "Node", false)
                .await
                .unwrap()
                .setup_credential
                .unwrap()
        };
        let operator = person(&s, &used_setup).await;
        let node = s
            .read(Query {
                actor: Actor::Internal,
                at: time(),
                kind: QueryKind::LocalNode {
                    node_id: canaverald::NodeIdentity::TRANSIENT_NODE_ID,
                },
            })
            .await
            .unwrap()
            .unwrap()
            .value;
        let View::Resource(Resource::Node(mut node)) = node else {
            panic!("initial node missing")
        };
        let node_actor = NodeActor {
            node_id: node.id,
            incarnation: node.cluster.incarnation,
        };
        let mut ca_params = rcgen::CertificateParams::default();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        let ca = ca_params
            .self_signed(&rcgen::KeyPair::generate().unwrap())
            .unwrap();
        let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, ca.der());
        let Applied::Resource(Resource::Node(published)) = proposal(
            &s,
            Actor::Node(node_actor),
            Mutation::PublishControlCa {
                node: node_actor,
                ca: PublicControlCa::from_base64(&encoded).unwrap(),
                enrolment_public_key: None,
            },
            None,
            time(),
        )
        .await
        else {
            panic!("could not publish fixture CA")
        };
        let mut identity = published.cluster.identity;
        identity.mesh_public_key = "control-fixture-mesh".into();
        identity.endpoints = vec!["127.0.0.1:8000".into()];
        let outcome = proposal(
            &s,
            operator.actor,
            Mutation::RotateNodeIdentity {
                node: node_actor,
                identity,
            },
            Some(published.version),
            time(),
        )
        .await;
        if let Applied::Resource(Resource::Node(updated)) = outcome {
            node = updated;
        }
        let org = id(10);
        let foreign_org = id(20);
        let owner = organisation(&s, operator.actor, org, id(1)).await;
        let foreign = organisation(&s, operator.actor, foreign_org, id(1)).await;
        let primary = project(&s, owner.actor, org, 30).await;
        let empty_project = project(&s, owner.actor, org, 31).await;
        let other = project(&s, foreign.actor, foreign_org, 30).await;
        let mut auth = HashMap::from([
            ("operator", operator.auth),
            ("organisation_owner", owner.auth),
            ("foreign_organisation_owner", foreign.auth),
            ("unauthenticated", Auth::default()),
            ("expired_setup", Auth::default()),
            ("used_setup", Auth::default()),
            ("usable_setup", Auth::default()),
        ]);
        let mut actors = Vec::new();
        for (i, label, role) in [
            (2, "project_owner", ProjectRole::Owner),
            (3, "member", ProjectRole::Member),
            (4, "viewer", ProjectRole::Viewer),
            (5, "multi_org_member", ProjectRole::Member),
        ] {
            let setup = seat(&s, owner.actor, org, i, time() + 1800, time()).await;
            let person = person(&s, &setup).await;
            project_member(&s, owner.actor, primary, i, role).await;
            auth.insert(label, person.auth);
            actors.push(person.actor);
        }
        let foreign_membership =
            seat(&s, foreign.actor, foreign_org, 22, time() + 1800, time()).await;
        let operator_membership =
            seat(&s, foreign.actor, foreign_org, 23, time() + 1800, time()).await;
        for (actor, token) in [
            (actors[3], foreign_membership),
            (operator.actor, operator_membership),
        ] {
            proposal(
                &s,
                actor,
                Mutation::AcceptSetup {
                    verifier: verifier(CredentialKind::Setup, &token),
                },
                None,
                time(),
            )
            .await;
        }
        auth.insert("operator_member", session(&s, operator.account).await.auth);
        let active = seat(&s, owner.actor, org, 6, time() + 1800, time()).await;
        let revoked = person(&s, &active).await;
        proposal(&s, revoked.actor, Mutation::SignOut, None, time()).await;
        auth.insert("revoked_session", revoked.auth);
        let clock = time();
        let expired_setup = seat(&s, owner.actor, org, 7, clock + 1, clock).await;
        testing::tick_to(&*s, clock + 2).await;
        proposal(
            &s,
            Actor::Node(canaveral_domain::NodeActor {
                node_id: node.id,
                incarnation: node.cluster.incarnation,
            }),
            Mutation::ReportInventory {
                node_id: node.id,
                incarnation: node.cluster.incarnation,
                inventory: node.inventory,
            },
            None,
            clock + 2,
        )
        .await;
        let valid_setup = seat(&s, owner.actor, org, 8, time() + 1800, time()).await;
        let spare = seat(&s, owner.actor, org, 9, time() + 1800, time()).await;
        person(&s, &spare).await;
        let pending = credential(CredentialKind::Setup);
        proposal(
            &s,
            operator.actor,
            Mutation::CreateOrganisation {
                organisation_id: id(11),
                name: "Pending organisation".into(),
                first_owner_id: id(1),
                setup: Some(grant(200, &pending, time() + 1800)),
            },
            None,
            time(),
        )
        .await;
        proposal(
            &s,
            actors[0],
            Mutation::Delete {
                object: Object {
                    collection: Collection::ProjectMembers { project: primary },
                    id: id(50),
                },
            },
            Some(1),
            time(),
        )
        .await;
        let key = key(
            &s,
            actors[0],
            primary,
            70,
            vec![KeyAction::ProjectRead, KeyAction::EphemeralUse],
        )
        .await;
        let lacking = self::key(&s, actors[0], primary, 71, vec![]).await;
        let other_key = self::key(&s, foreign.actor, other, 70, vec![KeyAction::ProjectRead]).await;
        auth.insert("expired_setup", Auth::setup(&expired_setup));
        auth.insert("used_setup", Auth::setup(&used_setup));
        auth.insert("usable_setup", Auth::setup(&valid_setup));
        auth.insert("project_key", Auth::key(&key));
        auth.insert("key_lacking_action", Auth::key(&lacking));
        auth.insert("foreign_project_key", Auth::key(&other_key));
        Self {
            s,
            org,
            foreign_org,
            project: primary,
            empty_project,
            node: node.id,
            auth,
            operator_account: operator.account,
            operator: operator.actor,
            expired_setup,
            used_setup,
            valid_setup,
            key,
        }
    }

    async fn serve(&self) -> Server {
        Server::start(Arc::clone(&self.s), None).await
    }
    fn auth(&self, actor: &str) -> &Auth {
        &self.auth[actor]
    }
    fn project_path(&self) -> String {
        format!(
            "/organisations/{}/projects/{}",
            self.org, self.project.project_id
        )
    }
}

fn watch_path(scope: &str, f: &Fixture) -> String {
    let path = format!("/watch?scope={scope}");
    match scope {
        "organisation" => format!("{path}&organisationId={}", f.org),
        "project" => format!(
            "{path}&organisationId={}&projectId={}",
            f.org, f.project.project_id
        ),
        _ => path,
    }
}

fn setup_body(token: &str) -> Value {
    json!({"token": token, "displayName": "Test person", "password": PASSWORD})
}

fn login_body(account: Uuid, password: &str) -> Value {
    json!({"accountId": account, "password": password, "delivery": "bearer"})
}

struct Case {
    path: String,
    body: Option<Value>,
    version: Option<u64>,
}

fn ephemeral_spec() -> EphemeralSpec {
    EphemeralSpec {
        kind: EphemeralKind::LinuxSandbox,
        image: "fixture:1".into(),
        image_source: ImageSource::Installation,
        architecture: std::env::consts::ARCH.into(),
        workload_kind: WorkloadKind::General,
        resources: Resources {
            cpu_millicores: 1,
            ..Default::default()
        },
        duration_seconds: 600,
        access: BTreeSet::new(),
        priority: 1,
        preemptible: true,
        queue_deadline: time() + 1800,
    }
}

fn ephemeral_request_id(actor: &str) -> Uuid {
    id(match actor {
        "member" => 931,
        "project_key" => 932,
        "multi_org_member" => 933,
        _ => 930,
    })
}

/// The seed submits one request per role in this order, so each role's
/// request has the project's generation at its position, counting from 1.
fn ephemeral_generation(actor: &str) -> u64 {
    match actor {
        "member" => 2,
        "project_key" => 3,
        "multi_org_member" => 4,
        _ => 1,
    }
}

async fn seed_ephemeral_matrix(f: &Fixture, operation: &str) {
    seed_ephemeral_matrix_with_cpu_budget(f, operation, 10).await;
}

async fn seed_ephemeral_matrix_with_cpu_budget(f: &Fixture, operation: &str, cpu_millicores: u64) {
    if !matches!(
        operation,
        "submitEphemeral"
            | "getEphemeral"
            | "explainEphemeral"
            | "cancelEphemeral"
            | "renewEphemeral"
            | "releaseEphemeral"
    ) {
        return;
    }
    let View::Resource(Resource::Node(local)) =
        f.s.read(Query {
            actor: Actor::Internal,
            at: time(),
            kind: QueryKind::LocalNode { node_id: f.node },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("missing local node")
    };
    let node = NodeActor {
        node_id: f.node,
        incarnation: local.cluster.incarnation,
    };
    proposal(
        &f.s,
        f.operator,
        Mutation::ConfigureNode {
            node,
            name: None,
            tenancy: None,
            roles: Some(NodeRoles {
                control: true,
                host: BTreeSet::from([HostRole::Vm]),
            }),
            budgets: Some(NodeBudgets {
                ephemeral: Resources {
                    cpu_millicores,
                    ..Default::default()
                },
                ..Default::default()
            }),
        },
        Some(local.version),
        time(),
    )
    .await;
    if operation == "submitEphemeral" {
        return;
    }
    let token = f
        .auth("project_owner")
        .0
        .as_deref()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    let owner = Actor::Session(verifier(CredentialKind::Session, token));
    for role in ["project_owner", "member", "project_key", "multi_org_member"] {
        proposal(
            &f.s,
            owner,
            Mutation::SubmitEphemeral {
                project: f.project,
                request_id: ephemeral_request_id(role),
                spec: ephemeral_spec(),
            },
            None,
            time(),
        )
        .await;
        if matches!(operation, "renewEphemeral" | "releaseEphemeral") {
            let View::EphemeralAdmission(Some(expected)) =
                f.s.read(Query {
                    actor: Actor::Node(node),
                    at: time(),
                    kind: QueryKind::PlanEphemeralAdmission,
                })
                .await
                .unwrap()
                .unwrap()
                .value
            else {
                panic!("fixture could not place ephemeral")
            };
            proposal(
                &f.s,
                Actor::Node(node),
                Mutation::AdmitEphemeral {
                    expected,
                    lease_id: Uuid::new_v4(),
                },
                None,
                time(),
            )
            .await;
        }
    }
}

fn permanent_kind(path: &str) -> Option<PermanentKind> {
    [
        PermanentKind::Vm,
        PermanentKind::Service,
        PermanentKind::Route,
    ]
    .into_iter()
    .find(|kind| path.split('/').any(|segment| segment == kind.path()))
}

fn permanent_spec(kind: PermanentKind) -> PermanentSpec {
    let image = ImageRef { id: id(990) };
    let resources = Resources {
        cpu_millicores: 100,
        ..Default::default()
    };
    let workload = match kind {
        PermanentKind::Vm => PermanentConfig::Vm(VmSpec {
            architecture: "aarch64".into(),
            resources,
            boot: VmBoot::Linux { image },
            volumes: vec![],
            secrets: vec![],
        }),
        PermanentKind::Service => PermanentConfig::Service(ServiceSpec {
            architecture: "aarch64".into(),
            replicas: 1,
            containers: vec![ServiceContainer {
                name: "web".into(),
                image,
                resources,
                ports: vec![ServicePort {
                    name: "http".into(),
                    port: 8080,
                }],
                health_check: None,
                restart_policy: RestartPolicy::Never,
                volumes: vec![],
                secrets: vec![],
                command: None,
                args: None,
            }],
        }),
        PermanentKind::Route => PermanentConfig::Route(RouteSpec {
            listener: RouteListener::Https {
                hostname: "app.example.com".into(),
            },
            backend: RouteBackend::Service {
                service_id: id(991),
                port: "http".into(),
            },
            audience: RouteAudience::ProjectMembers,
        }),
    };
    PermanentSpec {
        schema_version: 1,
        name: "fixture".into(),
        workload,
    }
}

fn session_actor(auth: &Auth) -> Actor {
    let token = auth.0.as_deref().unwrap().strip_prefix("Bearer ").unwrap();
    Actor::Session(verifier(CredentialKind::Session, token))
}

async fn seed_permanent_matrix(f: &mut Fixture, kind: PermanentKind) {
    let owner = session_actor(f.auth("project_owner"));
    let project_token = key(&f.s, owner, f.project, 995, vec![KeyAction::PermanentWrite]).await;
    f.auth.insert("permanent_key", Auth::key(&project_token));
    proposal(
        &f.s,
        owner,
        Mutation::CreatePermanent {
            object: Object {
                collection: Collection::Permanent {
                    project: f.project,
                    resource_kind: kind,
                },
                id: id(995),
            },
            spec: Box::new(permanent_spec(kind)),
            manager: PermanentManager::Direct,
        },
        None,
        time(),
    )
    .await;
}

fn volume_actor_id(actor: &str) -> Uuid {
    id(match actor {
        "member" => 996,
        "permanent_key" => 997,
        "multi_org_member" => 998,
        _ => 995,
    })
}

fn route_case(template: &str, operation: &str, actor: &str, f: &Fixture) -> Case {
    let mut ids = HashMap::from([
        ("nodeId", f.node),
        ("organisationId", f.org),
        ("organisationMemberId", id(7)),
        ("setupId", id(7)),
        ("projectId", f.project.project_id),
        ("projectMemberId", id(53)),
        ("keyId", id(70)),
        ("sessionId", Uuid::new_v4()),
        ("requestId", ephemeral_request_id(actor)),
        ("resourceId", id(995)),
        (
            "joinTokenId",
            id(if actor == "operator_member" { 920 } else { 921 }),
        ),
    ]);
    let setup = || {
        json!({
            "id": id(901), "token": credential(CredentialKind::Setup), "ttlSeconds": 1800,
        })
    };
    let name = || json!({"name": "Changed"});
    let body = match operation {
        "setHostnameLimits" => Some(json!(HostnameLimits::default())),
        "setSharedWebListeners" => {
            Some(json!({"addresses": [ingress_cases::ADDRESS], "ports": [80, 443]}))
        }
        "claimHostname" => {
            ids.insert("resourceId", ingress_cases::actor_route(actor));
            Some(json!({"routeGeneration":1, "nodes":[f.node]}))
        }
        "verifyHostname" => {
            ids.insert("resourceId", ingress_cases::actor_route(actor));
            None
        }
        "setIngressLimits" => Some(json!(IngressLimits::default())),
        "setIngressAddresses" => Some(json!({"addresses": [ingress_cases::ADDRESS]})),
        "setIngressDelegation" => Some(json!({"ranges": [{"first":9000,"last":9100}]})),
        "setIngressPermission" => Some(json!({"allowed":true})),
        "publishIngress" => {
            ids.insert("resourceId", ingress_cases::actor_route(actor));
            Some(ingress_cases::publish_body(f.node))
        }
        "manageControlMembership" => {
            Some(json!({"action":"withdraw","intentPosition":{"term":1,"index":0,"leader":id(1)}}))
        }
        "createVolume" => {
            ids.insert("resourceId", volume_actor_id(actor));
            Some(json!({"sizeBytes": 4096, "placement": {"kind":"scheduled"}}))
        }
        "growVolume" => Some(json!({"sizeBytes":8192})),
        "clearVolumeHold" | "discardVolumeCopy" => {
            let resource = if actor == "operator_member" { 996 } else { 995 };
            ids.insert("resourceId", id(resource));
            Some(json!({"copyId":id(resource + 10_000),"epoch":1}))
        }
        "deleteVolume" => {
            ids.insert("resourceId", volume_actor_id(actor));
            None
        }
        "createVm" | "createService" | "createRoute" => {
            ids.insert(
                "resourceId",
                id(match actor {
                    "member" => 996,
                    "permanent_key" => 997,
                    "multi_org_member" => 998,
                    _ => 999,
                }),
            );
            Some(json!({"spec": permanent_spec(permanent_kind(template).unwrap())}))
        }
        "editVm" | "editService" | "editRoute" => {
            let mut spec = permanent_spec(permanent_kind(template).unwrap());
            spec.name = "updated".into();
            Some(json!({"spec": spec}))
        }
        "manageVm" | "manageService" | "manageRoute" => {
            Some(json!({"manager": {"kind": "stack", "id": id(996)}}))
        }
        "editInstallation" | "editProject" => Some(name()),
        "editNode" => Some(json!({
            "name": "Changed", "roles": {"control": true, "host": ["vm"]},
            "budgets": NodeBudgets::default(),
        })),
        "setNodeDefaults" => Some(json!({
            "roles": NodeDefaults::default().roles, "budgets": NodeBudgets::default(),
        })),
        "rotateNodeIdentity" => Some(json!({"meshPublicKey": "fixture-key", "endpoints": []})),
        "createJoinToken" => Some(json!({"token": credential(CredentialKind::Join)})),
        "removeNode" => {
            ids.insert(
                "nodeId",
                id(if actor == "operator_member" { 922 } else { 923 }),
            );
            None
        }
        "createOrganisation" => {
            ids.insert(
                "organisationId",
                id(if actor == "operator_member" { 812 } else { 902 }),
            );
            Some(json!({"name": "New organisation", "firstOwnerId": id(903), "setup": setup()}))
        }
        "editOrganisation" => Some(json!({"state": "disabled"})),
        "createOrganisationMember" => {
            ids.insert("organisationMemberId", id(901));
            Some(json!({"role": "member", "setup": setup()}))
        }
        "getOrganisationMember" | "editOrganisationMember" => {
            ids.insert("organisationMemberId", id(6));
            (operation == "editOrganisationMember").then(|| json!({"role": "member"}))
        }
        "issueSetupCredential" => {
            ids.insert("setupId", id(904));
            Some(
                json!({"memberId": id(8), "token": credential(CredentialKind::Setup), "ttlSeconds": 1800}),
            )
        }
        "issueFirstOwnerSetup" => {
            if matches!(actor, "operator" | "operator_member") {
                ids.insert("organisationId", id(11));
            }
            Some(json!({
                "id": if actor == "operator_member" { id(905) } else { id(906) },
                "token": credential(CredentialKind::Setup),
                "ttlSeconds": 1800
            }))
        }
        "createProject" => {
            ids.insert("projectId", id(906));
            Some(json!({"name": "New project", "firstOwnerId": id(907)}))
        }
        "deleteProject" => {
            ids.insert("projectId", f.empty_project.project_id);
            None
        }
        "createProjectMember" => {
            ids.insert("projectMemberId", id(908));
            Some(json!({"role": "viewer", "organisationMemberId": id(9)}))
        }
        "editProjectMember" => Some(json!({"role": "viewer"})),
        "createProjectKey" => {
            ids.insert("keyId", id(909));
            Some(
                json!({"name": "New key", "actions": ["project:read"], "token": credential(CredentialKind::ProjectKey)}),
            )
        }
        "submitEphemeral" => {
            let mut spec = json!(ephemeral_spec());
            spec.as_object_mut().unwrap().remove("queueDeadline");
            spec["queueTtlSeconds"] = json!(1800);
            Some(spec)
        }
        "renewEphemeral" => {
            Some(json!({"ttlSeconds": 4000, "generation": ephemeral_generation(actor)}))
        }
        "cancelEphemeral" | "releaseEphemeral" => {
            Some(json!({"generation": ephemeral_generation(actor)}))
        }
        "setOrganisationEphemeralPolicy"
        | "setProjectEphemeralPolicy"
        | "setOrganisationEphemeralCeiling" => Some(json!(EphemeralPolicy::default())),
        "editMe" => Some(json!({"displayName": "New name"})),
        "redeemSetup" => {
            let unknown;
            let token = match actor {
                "expired_setup" => &f.expired_setup,
                "used_setup" => &f.used_setup,
                "usable_setup" => &f.valid_setup,
                _ => {
                    unknown = credential(CredentialKind::Setup);
                    &unknown
                }
            };
            Some(setup_body(token))
        }
        "signIn" => Some(login_body(f.operator_account, PASSWORD)),
        _ => None,
    };
    let path = template
        .split('/')
        .map(|segment| {
            segment
                .strip_prefix('{')
                .and_then(|s| s.strip_suffix('}'))
                .map_or_else(|| segment.to_owned(), |id| ids[id].to_string())
        })
        .collect::<Vec<_>>()
        .join("/");
    Case {
        path,
        body,
        version: operation.starts_with("manage").then_some(1),
    }
}

#[tokio::test]
async fn openapi_conformance() {
    let openapi: BTreeSet<_> = operations()
        .map(|(method, path, _)| (method.to_ascii_uppercase(), path))
        .collect();
    let router: BTreeSet<_> = API_ROUTES
        .iter()
        .map(|(method, path)| ((*method).to_owned(), *path))
        .collect();
    let pending: BTreeSet<_> = operations()
        .filter(|(_, _, operation)| {
            uncovered_operations().contains(operation["operationId"].as_str().unwrap())
        })
        .map(|(method, path, _)| (method.to_ascii_uppercase(), path))
        .collect();
    assert_eq!(pending.len(), uncovered_operations().len());
    assert!(router.is_disjoint(&pending));
    assert_eq!(openapi, router.union(&pending).cloned().collect());
    let domain: BTreeSet<_> = HTTP_ROUTES
        .iter()
        .map(|route| (route.method.to_owned(), route.template))
        .collect();
    assert_eq!(domain, openapi);
    let f = Fixture::build().await;
    let server = f.serve().await;
    let op = f.auth("operator");
    let path = "/installation";
    let initial = server.send(Method::GET, path, op, None, None).await;
    initial.assert_status(200);
    let edit = Some(json!({"name": "Renamed"}));
    server
        .send(Method::PATCH, path, op, edit.clone(), None)
        .await
        .code(ErrorCode::PreconditionRequired);
    server
        .send(Method::PATCH, path, op, edit.clone(), Some(2))
        .await
        .code(ErrorCode::VersionConflict);
    let operation = Uuid::new_v4();
    let accepted = server
        .send_id(Method::PATCH, path, op, edit.clone(), Some(1), operation)
        .await;
    accepted.assert_status(200);
    let replayed = server
        .send_id(Method::PATCH, path, op, edit, Some(1), operation)
        .await;
    assert_eq!(replayed.bytes, accepted.bytes);
    assert_eq!(replayed.headers["etag"], accepted.headers["etag"]);
    server
        .send_id(
            Method::PATCH,
            path,
            op,
            Some(json!({"name": "Changed"})),
            Some(1),
            operation,
        )
        .await
        .code(ErrorCode::OperationConflict);
    server.stop().await;
}

#[tokio::test]
async fn adapter_rejections_match_openapi() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let op = f.auth("operator");
    let path = "/installation";

    let unsupported = collect(server.request(Method::POST, path, op).send().await.unwrap()).await;
    unsupported.code(ErrorCode::MethodNotAllowed);
    assert_eq!(
        unsupported.headers["content-type"],
        "application/problem+json"
    );
    check_schema(
        "unsupported method".to_owned(),
        &contract()["components"]["responses"]["Problem405"]["content"]["application/problem+json"]
            ["schema"],
        &unsupported.json(),
    );

    for (content_type, body, code) in [
        (
            "text/plain",
            "{}".to_owned(),
            ErrorCode::UnsupportedMediaType,
        ),
        (
            "application/json",
            "{".repeat(17 * 1024),
            ErrorCode::PayloadTooLarge,
        ),
        (
            "application/json",
            "{".to_owned(),
            ErrorCode::InvalidRequest,
        ),
    ] {
        let method = Method::PATCH;
        let request = server
            .request(method.clone(), path, op)
            .header("Operation-Id", Uuid::new_v4().to_string())
            .header("If-Match", "\"1\"")
            .header("Content-Type", content_type)
            .body(body);
        server.checked(request, method, path).await.code(code);
    }
    server
        .send(Method::GET, "/watch?scope=installation", op, None, None)
        .await
        .code(ErrorCode::UpgradeRequired);
    server.stop().await;
}

#[tokio::test]
async fn loss_retention_condition_is_operator_only() {
    let fixture = Fixture::build().await;
    let path = "/installation/diagnostics";
    let ordinary = fixture.serve().await;
    let clear = ordinary
        .send(Method::GET, path, fixture.auth("operator"), None, None)
        .await;
    clear.assert_status(200);
    assert!(clear.json().get("lossRetention").is_none());
    ordinary.stop().await;

    let held = Server::start_with_health::<_, true>(
        Arc::clone(&fixture.s),
        ListenConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            ..ListenConfig::default()
        },
    )
    .await;
    let operator = held
        .send(Method::GET, path, fixture.auth("operator"), None, None)
        .await;
    operator.assert_status(200);
    assert_eq!(
        operator.json()["lossRetention"],
        json!({
            "condition": "loss_retention_held",
            "oldestRetainedSlot": 12,
            "resolvingSlot": 15,
            "entries": 4_096,
            "bytes": 256 * 1024 * 1024,
            "warningBytes": 192 * 1024 * 1024,
            "maxBytes": 256 * 1024 * 1024,
            "warning": true,
            "votersWithoutProof": [id(6)]
        })
    );
    held.send(
        Method::GET,
        path,
        fixture.auth("organisation_owner"),
        None,
        None,
    )
    .await
    .code(ErrorCode::NotFound);
    held.stop().await;
}

#[tokio::test]
async fn store_failures_match_openapi() {
    let f = Fixture::build().await;
    for (failure, code) in [
        (StoreError::Corrupt, ErrorCode::Internal),
        (StoreError::Unavailable, ErrorCode::Unavailable),
        (StoreError::LossRetentionFull, ErrorCode::LossRetentionFull),
    ] {
        let server = Server::start_with(
            Arc::new(ObservedStore {
                installation_error: Some(failure),
                ..ObservedStore::new(&f)
            }),
            ListenConfig {
                bind: ([127, 0, 0, 1], 0).into(),
                ..ListenConfig::default()
            },
        )
        .await;
        let response = server
            .send(Method::GET, "/installation", f.auth("operator"), None, None)
            .await;
        response.code(code);
        if code == ErrorCode::LossRetentionFull {
            assert_eq!(response.headers["retry-after"], "60");
        }
        server.stop().await;
    }
}

#[tokio::test]
async fn nonempty_parent_and_last_owner_conflicts_match_openapi() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let owner = f.auth("organisation_owner");
    for (path, code) in [
        (f.project_path(), ErrorCode::ParentNotEmpty),
        (
            format!("/organisations/{}/members/{}", f.org, id(1)),
            ErrorCode::LastOwner,
        ),
    ] {
        let current = server.send(Method::GET, &path, owner, None, None).await;
        current.assert_status(200);
        let version = current.headers["etag"]
            .to_str()
            .unwrap()
            .trim_matches('"')
            .parse()
            .unwrap();
        server
            .send(Method::DELETE, &path, owner, None, Some(version))
            .await
            .code(code);
    }
    server.stop().await;
}

#[tokio::test]
async fn membership_fanout_boundary_rejects_without_partial_rename() {
    let f = Fixture::build().await;
    let org = id(19);
    let owner = organisation(&f.s, f.operator, org, id(1)).await;
    let mut at = time();
    let mut auth = owner.auth;
    let mut actor = owner.actor;
    let mut account_version = 1;
    let server = f.serve().await;
    for count in 1..=PHASE_ZERO_CHANGE_RETENTION {
        // Advance the committed clock and refresh the session before the
        // receipt quota fills. No real-time wait is needed for either expiry.
        if count % 200 == 0 {
            at += 2 * RECEIPT_REPLAY_WINDOW;
            for _ in 0..16 {
                testing::advance_memory_fixture_clock(&f.s, at);
            }
            let token = credential(CredentialKind::Session);
            let session = verifier(CredentialKind::Session, &token);
            proposal(
                &f.s,
                Actor::Internal,
                Mutation::SignIn {
                    account_id: owner.account,
                    checked_version: account_version,
                    session_id: id(10_000 + count as u128),
                    verifier: session,
                    expires_at: at + 1800,
                },
                None,
                at,
            )
            .await;
            auth = Auth::bearer(&token);
            actor = Actor::Session(session);
        }
        let project = ProjectScope {
            organisation_id: org,
            project_id: id(count as u128),
        };
        proposal(
            &f.s,
            actor,
            Mutation::CreateProject {
                project,
                name: "Fixture project".into(),
                first_owner_id: id(50),
            },
            None,
            at,
        )
        .await;
        // The organisation membership itself also counts toward the limit.
        if count >= PHASE_ZERO_CHANGE_RETENTION - 1 {
            let at_limit = count == PHASE_ZERO_CHANGE_RETENTION - 1;
            let name = if at_limit {
                "Accepted name"
            } else {
                "Rejected name"
            };
            let reply = server
                .send(
                    Method::PATCH,
                    "/me",
                    &auth,
                    Some(json!({"displayName": name})),
                    Some(account_version),
                )
                .await;
            if at_limit {
                reply.assert_status(200);
                account_version = reply.json()["version"].as_u64().unwrap();
            } else {
                reply.code(ErrorCode::MembershipFanoutExceeded);
            }
        }
    }
    let unchanged = server
        .send(Method::GET, "/me", &auth, None, None)
        .await
        .json();
    assert_eq!(unchanged["account"]["displayName"], "Accepted name");
    assert_eq!(unchanged["account"]["version"], account_version);
    for project in [1, PHASE_ZERO_CHANGE_RETENTION] {
        let path = format!(
            "/organisations/{org}/projects/{}/members/{}",
            id(project as u128),
            id(50)
        );
        let member = server
            .send(Method::GET, &path, &auth, None, None)
            .await
            .json();
        assert_eq!(member["displayName"], "Accepted name");
        assert_eq!(member["version"], if project == 1 { 2 } else { 1 });
    }
    server.stop().await;
}

#[tokio::test]
async fn first_owner_setup_receipt_replays_after_redemption() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let org = id(11);
    let path = format!("/organisations/{org}/first-owner-setup");
    let operator = f.auth("operator");
    let token = credential(CredentialKind::Setup);
    let body = json!({
        "id": id(905), "token": token, "ttlSeconds": 1800, "note": "Replacement",
    });
    let operation = Uuid::new_v4();

    server
        .send_id(
            Method::PUT,
            &path,
            operator,
            Some(body.clone()),
            None,
            operation,
        )
        .await
        .assert_status(204);
    server
        .send(
            Method::PUT,
            "/auth/setup",
            &Auth::default(),
            Some(setup_body(&token)),
            None,
        )
        .await
        .assert_status(201);
    server
        .send_id(
            Method::PUT,
            &path,
            operator,
            Some(body.clone()),
            None,
            operation,
        )
        .await
        .assert_status(204);
    server
        .send(Method::PUT, &path, operator, Some(body.clone()), None)
        .await
        .code(ErrorCode::FirstOwnerSetupComplete);
    let mut changed = body;
    changed["note"] = json!("Another note");
    server
        .send_id(Method::PUT, &path, operator, Some(changed), None, operation)
        .await
        .code(ErrorCode::OperationConflict);
    server.stop().await;
}

#[tokio::test]
async fn tenant_matrix() {
    for (method, template, operation) in operations() {
        let name = operation["operationId"].as_str().unwrap();
        // These use a lease-key fixture and the live agent in capability_routes.
        if matches!(
            name,
            "issueLeaseKey" | "getCapabilities" | "invokeCapability" | "streamCapabilities"
        ) || uncovered_operations().contains(name)
        {
            continue;
        }
        let name = operation["operationId"].as_str().unwrap();
        let ingress = matches!(name, "publishIngress" | "withdrawIngress");
        let hostname = matches!(
            name,
            "setSharedWebListeners"
                | "claimHostname"
                | "getHostname"
                | "verifyHostname"
                | "withdrawHostname"
        );
        let mut f = Fixture::build_with_ingress(ingress || hostname).await;
        let kind = permanent_kind(template);
        if ingress {
            ingress_cases::seed(&f, name == "withdrawIngress").await;
        } else if hostname {
            ingress_cases::seed_hostnames(
                &f,
                matches!(name, "getHostname" | "verifyHostname" | "withdrawHostname"),
            )
            .await;
        } else if let Some(kind) = kind {
            seed_permanent_matrix(&mut f, kind).await;
        }
        let volumes = template.contains("/volumes");
        if volumes {
            let owner = session_actor(f.auth("project_owner"));
            let token = key(&f.s, owner, f.project, 995, vec![KeyAction::PermanentWrite]).await;
            f.auth.insert("permanent_key", Auth::key(&token));
            if name != "createVolume" {
                for number in 995..=998 {
                    proposal(
                        &f.s,
                        owner,
                        Mutation::CreateVolume {
                            object: volume_object(f.project, id(number)),
                            spec: VolumeSpec {
                                size_bytes: 4096,
                                placement: VolumePlacement::Scheduled,
                            },
                        },
                        None,
                        time(),
                    )
                    .await;
                }
            }
        }
        if matches!(
            name,
            "getVolumeRecovery" | "clearVolumeHold" | "discardVolumeCopy"
        ) {
            let host = seed_volume_recovery(&f, &[995, 996]).await;
            if name == "discardVolumeCopy" {
                remove_volume_host(&f, host).await;
            }
        }
        if matches!(name, "removeNode" | "revokeJoinToken") {
            let View::Resource(Resource::Node(local)) =
                f.s.read(Query {
                    actor: Actor::Internal,
                    at: time(),
                    kind: QueryKind::LocalNode { node_id: f.node },
                })
                .await
                .unwrap()
                .unwrap()
                .value
            else {
                panic!("missing local node")
            };
            for (token_id, node_id) in [(id(920), id(922)), (id(921), id(923))] {
                let token = verifier(CredentialKind::Join, &credential(CredentialKind::Join));
                proposal(
                    &f.s,
                    f.operator,
                    Mutation::CreateJoinToken {
                        id: token_id,
                        verifier: token,
                        ttl_seconds: None,
                        name: None,
                        roles: None,
                    },
                    None,
                    time(),
                )
                .await;
                if name == "removeNode" {
                    proposal(
                        &f.s,
                        Actor::Join(token),
                        Mutation::EnrolNode {
                            node_id,
                            previous_incarnation: None,
                            name: "Joining node".into(),
                            inventory: local.inventory.clone(),
                            mesh_public_key: format!("fixture-{node_id}"),
                            enrolment_public_key: None,
                            endpoints: vec![],
                        },
                        None,
                        time(),
                    )
                    .await;
                }
            }
        }
        seed_ephemeral_matrix(&f, name).await;
        let server = f.serve().await;
        let method = Method::from_bytes(method.to_ascii_uppercase().as_bytes()).unwrap();
        let signup = if name == "redeemSetup" {
            let org = id(12);
            Some((org, organisation(&f.s, f.operator, org, id(1)).await))
        } else {
            None
        };
        for policy in operation["x-authorization"].as_array().unwrap() {
            let produces_watch = name == "watchResources";
            let accepted = policy["actors"].as_array().unwrap();
            let is_allowed = |actor| {
                let role = match actor {
                    "operator_member" => "operator",
                    "multi_org_member" => "member",
                    _ => actor,
                };
                accepted.iter().any(|entry| entry.as_str() == Some(role))
            };
            let mut actors = f.auth.keys().copied().collect::<Vec<_>>();
            // Failures must see the state before any allowed edit or deletion.
            actors.sort_by_key(|actor| (is_allowed(*actor), *actor));
            for (index, actor) in actors.into_iter().enumerate() {
                let mut case = route_case(template, name, actor, &f);
                if name == "explainPlacement" {
                    case.path.push_str("?architecture=aarch64&role=vm&bucket=permanent&cpuMillicores=1&memoryBytes=0&diskBytes=0&gpuMemoryBytes=0");
                }
                for param in operation["parameters"].as_array().into_iter().flatten() {
                    if param["in"] == "query"
                        && param["required"] == true
                        && param["name"] == "organisationId"
                    {
                        case.path.push_str(&format!("?organisationId={}", f.org));
                    }
                }
                if produces_watch {
                    let path = watch_path(policy["scope"].as_str().unwrap(), &f);
                    let mut stream = server.watch(&path, f.auth(actor)).await;
                    if is_allowed(actor) {
                        assert_eq!(
                            frame(&mut stream).await["type"],
                            "checkpoint",
                            "watch denied for {actor}"
                        );
                    } else {
                        let refusal = match actor {
                            "unauthenticated" | "revoked_session" | "expired_setup"
                            | "used_setup" | "usable_setup" => WatchRefusal::Unauthenticated,
                            _ => WatchRefusal::NoAccess,
                        };
                        watch_refusal(&mut stream, refusal).await;
                    }
                    continue;
                }
                if name == "verifyHostname" {
                    case.version = Some(1);
                    if is_allowed(actor) {
                        let current = server
                            .send(
                                Method::GET,
                                case.path.strip_suffix("/verification").unwrap(),
                                f.auth("project_owner"),
                                None,
                                None,
                            )
                            .await;
                        current.assert_status(200);
                        case.version = current.json()["generation"].as_u64();
                    }
                }
                if matches!(method, Method::PATCH | Method::DELETE) && name != "signOut" {
                    // Confirm the current version independently using the correct
                    // actor to avoid baking state changes into the matrix.
                    let reader = match name {
                        "editInstallation" | "editNode" | "editOrganisation" | "removeNode"
                        | "rotateNodeIdentity" | "setNodeDefaults" => f.auth("operator"),
                        "editProjectMember" | "deleteProjectMember" | "deleteProjectKey" => {
                            f.auth("project_owner")
                        }
                        "editMe" => f.auth(actor),
                        _ if kind.is_some() || volumes => f.auth("project_owner"),
                        _ => f.auth("organisation_owner"),
                    };
                    if name == "revokeJoinToken" {
                        case.version = Some(1);
                    } else if is_allowed(actor) {
                        let current_path =
                            case.path.strip_suffix("/identity").unwrap_or(&case.path);
                        let current = server
                            .send(Method::GET, current_path, reader, None, None)
                            .await;
                        current.assert_status(200);
                        case.version = Some(if name == "editMe" {
                            assert!(!current.headers.contains_key("etag"));
                            current.json()["account"]["version"].as_u64().unwrap()
                        } else {
                            current.headers["etag"]
                                .to_str()
                                .unwrap()
                                .trim_matches('"')
                                .parse()
                                .unwrap()
                        });
                    } else {
                        case.version = Some(1);
                    }
                }
                let reply = {
                    let anonymous = Auth::default();
                    let mut auth = f.auth(actor);
                    if let Some((org, issuer)) = &signup {
                        if is_allowed(actor) && actor != "usable_setup" {
                            // Two sessions of the operator share an account, so
                            // put the second session's invitation in another org.
                            let org = if actor == "operator_member" {
                                f.org
                            } else {
                                *org
                            };
                            let owner = if actor == "operator_member" {
                                let token = f
                                    .auth("organisation_owner")
                                    .0
                                    .as_deref()
                                    .unwrap()
                                    .strip_prefix("Bearer ")
                                    .unwrap();
                                Actor::Session(verifier(CredentialKind::Session, token))
                            } else {
                                issuer.actor
                            };
                            let token =
                                seat(&f.s, owner, org, 300 + index as u128, time() + 1800, time())
                                    .await;
                            case.body = Some(json!({"token": token}));
                        } else {
                            auth = &anonymous;
                        }
                    }
                    server
                        .send(
                            method.clone(),
                            &case.path,
                            auth,
                            case.body.clone(),
                            case.version,
                        )
                        .await
                };
                assert_eq!(
                    reply.status < 300,
                    is_allowed(actor),
                    "{name} {} for {actor}, status {}",
                    policy["scope"],
                    reply.status,
                );
                if matches!(
                    name,
                    "getInstallationDiagnostics"
                        | "getNodeUsage"
                        | "getControlSet"
                        | "manageControlMembership"
                        | "getJoinMaterial"
                        | "listGrantCandidates"
                        | "removeNode"
                        | "rotateNodeIdentity"
                        | "getNodeDefaults"
                        | "setNodeDefaults"
                        | "listJoinTokens"
                        | "createJoinToken"
                        | "revokeJoinToken"
                ) && !is_allowed(actor)
                {
                    reply.code(ErrorCode::NotFound);
                }
                if !is_allowed(actor)
                    && matches!(
                        name,
                        "getNodeDefaults"
                            | "listJoinTokens"
                            | "getJoinMaterial"
                            | "getControlSet"
                            | "manageControlMembership"
                    )
                {
                    // These routes have no addressable resource ID. Compare
                    // their denial to an actual missing node on the same API.
                    let missing = server
                        .send(
                            Method::GET,
                            &format!("/nodes/{}", id(9999)),
                            f.auth("operator"),
                            None,
                            None,
                        )
                        .await;
                    reply.identical_missing(&missing);
                }
                if !is_allowed(actor)
                    && matches!(
                        name,
                        "listNodes"
                            | "getNodeUsage"
                            | "getNode"
                            | "editNode"
                            | "removeNode"
                            | "rotateNodeIdentity"
                            | "setNodeDefaults"
                            | "createJoinToken"
                            | "revokeJoinToken"
                    )
                {
                    let missing = match name {
                        "getNodeUsage" => format!("/nodes/{}/usage", id(9999)),
                        "rotateNodeIdentity" | "setNodeDefaults" => {
                            format!("/nodes/{}/identity", id(9999))
                        }
                        "listNodes" | "getNode" | "editNode" | "removeNode" => {
                            format!("/nodes/{}", id(9999))
                        }
                        "createJoinToken" | "revokeJoinToken" => {
                            format!("/join-tokens/{}", id(9999))
                        }
                        _ => unreachable!(),
                    };
                    let operation_id = Uuid::new_v4();
                    let mut request = server
                        .request(method.clone(), &missing, f.auth(actor))
                        .header("Operation-Id", operation_id.to_string());
                    if let Some(version) = case.version {
                        request = request.header("If-Match", format!("\"{version}\""));
                    }
                    if name == "setNodeDefaults" {
                        // The singleton has no missing ID. Exercise the
                        // operator-only identity PATCH against a missing node.
                        request =
                            request.json(&json!({"meshPublicKey": "fixture-key", "endpoints": []}));
                    } else if let Some(body) = &case.body {
                        request = request.json(body);
                    }
                    let missing = collect(request.send().await.unwrap()).await;
                    if matches!(name, "listNodes" | "getNode" | "editNode") {
                        reply.identical_problem(&missing);
                    } else {
                        reply.identical_missing(&missing);
                    }
                }
                if name == "issueFirstOwnerSetup" {
                    if is_allowed(actor) {
                        reply.assert_status(204);
                    } else if matches!(
                        actor,
                        "unauthenticated"
                            | "revoked_session"
                            | "expired_setup"
                            | "used_setup"
                            | "usable_setup"
                    ) {
                        reply.code(ErrorCode::Unauthenticated);
                    } else {
                        reply.code(ErrorCode::NotFound);
                    }
                }
                if !is_allowed(actor) {
                    assert!(
                        matches!(reply.status, 401 | 403 | 404),
                        "{name} {} for {actor} failed outside authorization: {}",
                        policy["scope"],
                        reply.status
                    );
                } else {
                    match name {
                        "getOrganisationMember"
                        | "editOrganisationMember"
                        | "getProjectMember"
                        | "createProjectMember"
                        | "editProjectMember" => {
                            assert_eq!(reply.json()["displayName"], "Test account");
                        }
                        "createOrganisationMember" => {
                            assert_eq!(reply.json()["displayName"], Value::Null);
                        }
                        "listOrganisationMembers" | "listProjectMembers" => {
                            let body = reply.json();
                            let items = body["items"].as_array().unwrap();
                            assert!(!items.is_empty());
                            for item in items {
                                if name == "listOrganisationMembers" && item["accountId"].is_null()
                                {
                                    assert_eq!(item["displayName"], Value::Null);
                                } else {
                                    assert_eq!(item["displayName"], "Test account");
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if reply.status == 404 && case.path.contains(&format!("/organisations/{}", f.org)) {
                    let missing = case.path.replace(
                        &format!("/organisations/{}", f.org),
                        &format!("/organisations/{}", id(99)),
                    );
                    let missing = server
                        .send(
                            method.clone(),
                            &missing,
                            f.auth(actor),
                            case.body,
                            case.version,
                        )
                        .await;
                    reply.identical_missing(&missing);
                }
            }
        }
        server.stop().await;
    }
    let f = Fixture::build().await;
    let server = f.serve().await;
    let auth = f.auth("organisation_owner");
    let foreign = format!("/organisations/{}", f.foreign_org);
    let missing = format!("/organisations/{}", id(999));
    server
        .send(Method::GET, &foreign, auth, None, None)
        .await
        .identical_missing(&server.send(Method::GET, &missing, auth, None, None).await);
    server.stop().await;
}

#[tokio::test]
async fn member_rename_and_invitation_note_follow_watch_visibility() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let org_owner = f.auth("organisation_owner");
    let project_owner = f.auth("project_owner");
    let mut org_watch = server
        .watch(&watch_path("organisation", &f), org_owner)
        .await;
    let mut project_watch = server
        .watch(&watch_path("project", &f), project_owner)
        .await;
    let mut viewer_watch = server
        .watch(&watch_path("project", &f), f.auth("viewer"))
        .await;
    for watch in [&mut org_watch, &mut project_watch, &mut viewer_watch] {
        assert_eq!(frame(watch).await["type"], "checkpoint");
    }

    let name = "Renamed member";
    server
        .send(
            Method::PATCH,
            "/me",
            f.auth("member"),
            Some(json!({"displayName": name})),
            Some(1),
        )
        .await
        .assert_status(200);
    for (watch, kind, member, version) in [
        (&mut org_watch, "organisation_member", id(3), 3),
        (&mut project_watch, "project_member", id(53), 2),
    ] {
        let event = frame(watch).await;
        assert_eq!(event["type"], "upsert");
        assert_eq!(event["subject"]["kind"], kind);
        assert_eq!(event["subject"]["id"], member.to_string());
        assert_eq!(event["resource"]["displayName"], name);
        assert_eq!(event["resourceVersion"], version);
    }
    // A public-to-the-project update provides a barrier for the viewer stream.
    server
        .send(
            Method::PATCH,
            &f.project_path(),
            org_owner,
            Some(json!({"name": "Project update"})),
            Some(1),
        )
        .await
        .assert_status(200);
    assert_eq!(frame(&mut viewer_watch).await["subject"]["kind"], "project");
    assert_eq!(frame(&mut org_watch).await["subject"]["kind"], "project");
    let grant = format!("{}/members/{}", f.project_path(), id(53));
    server
        .send(
            Method::PATCH,
            &grant,
            project_owner,
            Some(json!({"role": "member"})),
            Some(1),
        )
        .await
        .code(ErrorCode::VersionConflict);
    assert_eq!(
        server
            .send(
                Method::PATCH,
                &grant,
                project_owner,
                Some(json!({"role": "member"})),
                Some(2)
            )
            .await
            .json()["displayName"],
        name
    );
    server
        .send(
            Method::PATCH,
            &grant,
            project_owner,
            Some(json!({"role": "member", "displayName": name})),
            Some(3),
        )
        .await
        .code(ErrorCode::InvalidRequest);

    let audit = format!("/organisations/{}/setup-credentials", f.org);
    let invitation = format!("{audit}/{}", id(904));
    let mut input = json!({
        "memberId": id(8), "token": credential(CredentialKind::Setup), "ttlSeconds": 1800,
    });
    for bad_note in [" ", CredentialKind::Session.prefix()] {
        input["note"] = json!(bad_note);
        server
            .send(
                Method::PUT,
                &invitation,
                org_owner,
                Some(input.clone()),
                None,
            )
            .await
            .code(ErrorCode::InvalidRequest);
    }
    input["note"] = json!("For a new member");
    let operation = Uuid::new_v4();
    server
        .send_id(
            Method::PUT,
            &invitation,
            org_owner,
            Some(input.clone()),
            None,
            operation,
        )
        .await
        .assert_status(204);
    input["note"] = json!("Different label");
    server
        .send_id(
            Method::PUT,
            &invitation,
            org_owner,
            Some(input),
            None,
            operation,
        )
        .await
        .code(ErrorCode::OperationConflict);
    let event = frame(&mut org_watch).await;
    assert_eq!(event["subject"]["kind"], "setup_audit");
    assert_eq!(event["resource"]["note"], "For a new member");
    let page = server
        .send(Method::GET, &audit, org_owner, None, None)
        .await
        .json();
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.last().unwrap()["note"], "For a new member");
    assert!(items.first().unwrap().get("note").is_none());
    for actor in ["operator", "project_owner", "foreign_organisation_owner"] {
        let response = server
            .send(Method::GET, &audit, f.auth(actor), None, None)
            .await;
        assert!(matches!(response.status, 403 | 404));
    }
    server.stop().await;
}

#[tokio::test]
async fn receipt_isolation() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let operation = Uuid::new_v4();
    let path = format!("{}/keys/{}", f.project_path(), id(120));
    let body = Some(
        json!({"name": "New key", "actions": [], "token": credential(CredentialKind::ProjectKey)}),
    );
    server
        .send_id(
            Method::PUT,
            &path,
            f.auth("project_owner"),
            body.clone(),
            None,
            operation,
        )
        .await
        .assert_status(201);
    let foreign = f.auth("foreign_organisation_owner");
    let reply = server
        .send_id(Method::PUT, &path, foreign, body.clone(), None, operation)
        .await;
    let missing = path.replace(&f.org.to_string(), &id(99).to_string());
    reply.identical_missing(
        &server
            .send_id(Method::PUT, &missing, foreign, body, None, operation)
            .await,
    );
    let body = Some(json!({"displayName": "Identical request"}));
    let a = server
        .send_id(
            Method::PATCH,
            "/me",
            f.auth("organisation_owner"),
            body.clone(),
            Some(1),
            operation,
        )
        .await;
    let b = server
        .send_id(
            Method::PATCH,
            "/me",
            f.auth("project_owner"),
            body,
            Some(1),
            operation,
        )
        .await;
    a.assert_status(200);
    b.assert_status(200);
    assert_ne!(a.json()["id"], b.json()["id"]);

    server.stop().await;
}

#[tokio::test]
async fn revoke_during_watch() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let project_owner = f.auth("project_owner");
    let member = f.auth("member");
    let path = watch_path("project", &f);
    let mut session_watch = server.watch(&path, member).await;
    assert_eq!(frame(&mut session_watch).await["type"], "checkpoint");
    server
        .send(Method::DELETE, "/auth/sessions/current", member, None, None)
        .await
        .assert_status(204);
    revoked(&mut session_watch).await;

    let mut grant_watch = server.watch(&path, f.auth("viewer")).await;
    assert_eq!(frame(&mut grant_watch).await["type"], "checkpoint");
    let member_path = format!("{}/members/{}", f.project_path(), id(54));
    server
        .send(Method::DELETE, &member_path, project_owner, None, Some(1))
        .await
        .assert_status(204);
    revoked(&mut grant_watch).await;

    let mut key_watch = server.watch(&path, f.auth("project_key")).await;
    assert_eq!(frame(&mut key_watch).await["type"], "checkpoint");
    server
        .send(
            Method::DELETE,
            &format!("{}/keys/{}", f.project_path(), id(70)),
            project_owner,
            None,
            Some(1),
        )
        .await
        .assert_status(204);
    revoked(&mut key_watch).await;

    let mut role_watch = server.watch(&path, f.auth("multi_org_member")).await;
    assert_eq!(frame(&mut role_watch).await["type"], "checkpoint");
    server
        .send(
            Method::PATCH,
            &format!("{}/members/{}", f.project_path(), id(55)),
            project_owner,
            Some(json!({"role": "viewer"})),
            Some(1),
        )
        .await
        .assert_status(200);
    revoked(&mut role_watch).await;
    server.stop().await;
}

#[tokio::test]
async fn origin_checks() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let foreign = "https://foreign.invalid";
    let op = f.auth("operator");
    let path = "/installation";
    let request = server
        .request(Method::PATCH, path, op)
        .header("Origin", foreign)
        .header("Operation-Id", Uuid::new_v4().to_string())
        .header("If-Match", "\"1\"")
        .json(&json!({"name": "Changed"}));
    server
        .checked(request, Method::PATCH, path)
        .await
        .code(ErrorCode::OriginRejected);
    server
        .watch_request("/watch?scope=installation", op, Some(foreign))
        .await
        .code(ErrorCode::OriginRejected);
    let watch = "/watch?scope=installation";
    let host = server
        .request(Method::GET, watch, op)
        .header("Host", "foreign.invalid")
        .header("Connection", "upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Sec-WebSocket-Protocol", PROTOCOL);
    server
        .checked(host, Method::GET, watch)
        .await
        .code(ErrorCode::OriginRejected);

    let path = format!("/auth/sessions/{}", Uuid::new_v4());
    let login = || {
        server.request(Method::PUT, &path, &Auth::default())
        .header("Operation-Id", Uuid::new_v4().to_string())
        .json(&json!({"accountId": f.operator_account, "password": PASSWORD, "delivery": "cookie"}))
    };
    server
        .checked(login(), Method::PUT, &path)
        .await
        .code(ErrorCode::OriginRejected);
    let result = server
        .checked(login().header("Origin", &server.base), Method::PUT, &path)
        .await;
    result.assert_status(201);
    let cookie = result.headers["set-cookie"].to_str().unwrap();
    assert!(
        cookie.contains("HttpOnly")
            && cookie.contains("SameSite=Strict")
            && cookie.contains("Path=/api/v1")
    );
    assert!(!cookie.contains("Secure"));
    let cookie = cookie.split(';').next().unwrap();
    let path = "/auth/sessions/current";
    let logout = || {
        server
            .request(Method::DELETE, path, &Auth::default())
            .header("Cookie", cookie)
            .header("Operation-Id", Uuid::new_v4().to_string())
    };
    server
        .checked(logout(), Method::DELETE, path)
        .await
        .code(ErrorCode::OriginRejected);
    server
        .checked(logout().header("Origin", foreign), Method::DELETE, path)
        .await
        .code(ErrorCode::OriginRejected);
    let watch = "/watch?scope=installation";
    let request = server
        .request(Method::GET, watch, &Auth::default())
        .header("Cookie", cookie)
        .header("Connection", "upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Sec-WebSocket-Protocol", PROTOCOL);
    server
        .checked(request, Method::GET, watch)
        .await
        .code(ErrorCode::OriginRejected);
    let logged_out = server
        .checked(
            logout().header("Origin", &server.base),
            Method::DELETE,
            path,
        )
        .await;
    logged_out.assert_status(204);
    assert!(logged_out.headers["set-cookie"]
        .to_str()
        .unwrap()
        .contains("Max-Age=0"));
    server.stop().await;
}

#[tokio::test]
async fn setup_credential_once() {
    let f = Fixture::build().await;
    let work = tempfile::tempdir().unwrap();
    assert!(initialise(&*f.s, work.path(), "Again", "Again", false)
        .await
        .unwrap()
        .setup_credential
        .is_none());
    let server = f.serve().await;
    let path = "/auth/setup";
    let operation = Uuid::new_v4();
    let body = Some(setup_body(&f.valid_setup));
    let auth = Auth::default();
    let first = server
        .send_id(Method::PUT, path, &auth, body.clone(), None, operation)
        .await;
    first.assert_status(201);
    assert_eq!(
        first.json()["id"],
        verifier(CredentialKind::Setup, &f.valid_setup)
            .setup_account_id()
            .to_string()
    );
    let used = server
        .send_id(Method::PUT, path, &auth, body, None, operation)
        .await;
    used.code(ErrorCode::InvalidCredentials);
    for token in [&f.expired_setup, &credential(CredentialKind::Setup)] {
        let result = server
            .send(Method::PUT, path, &auth, Some(setup_body(token)), None)
            .await;
        assert_eq!(result.bytes, used.bytes);
    }
    server.stop().await;
}

#[tokio::test]
async fn signin_rate_limit() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let auth = Auth::default();
    let path = format!("/auth/sessions/{}", Uuid::new_v4());
    let operation = Uuid::new_v4();
    let body = Some(login_body(f.operator_account, PASSWORD));
    server
        .send_id(Method::PUT, &path, &auth, body.clone(), None, operation)
        .await
        .assert_status(201);
    let replay = server
        .send_id(Method::PUT, &path, &auth, body, None, operation)
        .await;
    replay.code(ErrorCode::AlreadyExists);
    for _ in 0..5 {
        server
            .send(
                Method::PUT,
                &path,
                &auth,
                Some(login_body(f.operator_account, "wrong")),
                None,
            )
            .await
            .code(ErrorCode::InvalidCredentials);
    }
    let result = server
        .send(
            Method::PUT,
            &path,
            &auth,
            Some(login_body(f.operator_account, PASSWORD)),
            None,
        )
        .await;
    result.code(ErrorCode::RateLimited);
    assert_eq!(result.headers["retry-after"], "60");
    for _ in 8..30 {
        server
            .send(
                Method::PUT,
                &path,
                &auth,
                Some(login_body(Uuid::new_v4(), "wrong")),
                None,
            )
            .await
            .code(ErrorCode::InvalidCredentials);
    }
    server
        .send(
            Method::PUT,
            &path,
            &auth,
            Some(login_body(Uuid::new_v4(), "wrong")),
            None,
        )
        .await
        .code(ErrorCode::RateLimited);
    server.stop().await;
}

#[tokio::test]
async fn no_secret_in_output() {
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let writer = Arc::clone(&bytes);
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(move || Capture(Arc::clone(&writer)))
            .finish(),
    )
    .unwrap();

    let f = Fixture::build().await;
    let server = f.serve().await;
    let mut operator_stream = server
        .watch("/watch?scope=installation", f.auth("operator"))
        .await;
    let mut project_stream = server
        .watch(&watch_path("project", &f), f.auth("project_owner"))
        .await;
    let mut output = vec![
        frame(&mut operator_stream).await.to_string(),
        frame(&mut project_stream).await.to_string(),
    ];

    let new_key = credential(CredentialKind::ProjectKey);
    let path = format!("{}/keys/{}", f.project_path(), id(95));
    let body = json!({"name": "Fixture key", "actions": [], "token": new_key});
    server
        .send(
            Method::PUT,
            &path,
            f.auth("project_owner"),
            Some(body.clone()),
            None,
        )
        .await
        .assert_status(201);
    output.push(frame(&mut project_stream).await.to_string());
    output.push(
        server
            .send(
                Method::PUT,
                &path,
                f.auth("foreign_organisation_owner"),
                Some(body),
                None,
            )
            .await
            .json()
            .to_string(),
    );
    output.push(
        server
            .send(
                Method::PUT,
                "/auth/setup",
                &Auth::default(),
                Some(setup_body(&f.used_setup)),
                None,
            )
            .await
            .json()
            .to_string(),
    );
    let session = format!("/auth/sessions/{}", Uuid::new_v4());
    output.push(
        server
            .send(
                Method::PUT,
                &session,
                &Auth::default(),
                Some(login_body(Uuid::new_v4(), PASSWORD)),
                None,
            )
            .await
            .json()
            .to_string(),
    );
    server
        .send(
            Method::PATCH,
            "/installation",
            f.auth("operator"),
            Some(json!({"name": "Changed"})),
            Some(1),
        )
        .await
        .assert_status(200);
    output.push(frame(&mut operator_stream).await.to_string());
    drop(operator_stream);
    drop(project_stream);
    server.stop().await;

    let logs = String::from_utf8_lossy(&bytes.lock().unwrap()).into_owned();
    assert!(logs.contains("request_id"));
    output.push(logs);
    let auth = f
        .auth("operator")
        .0
        .as_deref()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    for response in output {
        for forbidden in [
            PASSWORD,
            &f.used_setup,
            &f.valid_setup,
            &f.key,
            &new_key,
            auth,
        ] {
            assert!(!response.contains(forbidden), "credential material leaked");
        }
    }
}

#[tokio::test]
async fn non_loopback_requires_tls() {
    let result = BoundListener::bind(ListenConfig {
        bind: ([0, 0, 0, 0], 0).into(),
        ..ListenConfig::default()
    })
    .await;
    let Err(error) = result else {
        panic!("non-loopback plaintext listener was allowed")
    };
    assert!(error
        .to_string()
        .contains("non-loopback listener requires TLS"));
}

#[tokio::test]
async fn static_hosting_and_cursor_isolation() {
    let f = Fixture::build().await;
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("index.html"),
        "<!doctype html><title>Fixture</title>",
    )
    .unwrap();
    std::fs::write(root.path().join("app.js"), "console.log('fixture');").unwrap();
    let server = Server::start(Arc::clone(&f.s), Some(root.path().to_owned())).await;
    for path in ["/", "/projects/local"] {
        let reply = collect(
            server
                .client
                .get(format!("{}{path}", server.base))
                .header("Accept", "text/html")
                .send()
                .await
                .unwrap(),
        )
        .await;
        reply.assert_status(200);
        assert!(reply.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html"));
        assert_eq!(reply.headers["cache-control"], "no-cache");
        assert!(reply.bytes.starts_with(b"<!doctype html>"));
    }
    let asset = collect(
        server
            .client
            .get(format!("{}/app.js", server.base))
            .send()
            .await
            .unwrap(),
    )
    .await;
    asset.assert_status(200);
    assert!(asset.headers["content-type"]
        .to_str()
        .unwrap()
        .contains("javascript"));
    let headers = asset.headers.clone();
    let cached = collect(
        server
            .client
            .get(format!("{}/app.js", server.base))
            .header("If-Modified-Since", headers["last-modified"].clone())
            .send()
            .await
            .unwrap(),
    )
    .await;
    cached.assert_status(304);
    for path in [
        "/missing.js",
        "/api/v1/missing",
        "/api/v2/missing",
        "/api/v1",
        "/api",
    ] {
        let reply = collect(
            server
                .client
                .get(format!("{}{path}", server.base))
                .header("Accept", "text/html")
                .send()
                .await
                .unwrap(),
        )
        .await;
        reply.assert_status(404);
        if path.starts_with("/api") {
            reply.code(ErrorCode::NotFound);
            check_schema(
                "api fallback".into(),
                &json!({"$ref": "#/components/schemas/Problem"}),
                &reply.json(),
            );
        }
    }

    let op = f.auth("operator");
    let page = server
        .send(Method::GET, "/organisations?limit=1", op, None, None)
        .await
        .json();
    let next = page["nextCursor"].as_str().unwrap();
    let cursor = page["watchCursor"].as_str().unwrap();
    let next_path = format!("/organisations?limit=1&cursor={next}");
    let later = server
        .send(Method::GET, &next_path, op, None, None)
        .await
        .json();
    assert_ne!(page["items"][0]["id"], later["items"][0]["id"]);
    server
        .send(
            Method::GET,
            &next_path,
            f.auth("organisation_owner"),
            None,
            None,
        )
        .await
        .code(ErrorCode::CursorExpired);
    server
        .send(
            Method::GET,
            &format!("/nodes?cursor={next}"),
            op,
            None,
            None,
        )
        .await
        .code(ErrorCode::CursorExpired);
    let mut invalid_watch = server
        .watch(&format!("/watch?scope=installation&cursor={next}"), op)
        .await;
    watch_refusal(&mut invalid_watch, WatchRefusal::CursorExpired).await;
    server
        .watch_request(
            &format!("/watch?scope=installation&cursor={cursor}"),
            op,
            None,
        )
        .await
        .assert_status(101);
    server.stop().await;
    let server = f.serve().await;
    let mut expired_watch = server
        .watch(&format!("/watch?scope=installation&cursor={cursor}"), op)
        .await;
    watch_refusal(&mut expired_watch, WatchRefusal::CursorExpired).await;
    server.stop().await;
}

async fn cli(server: &Server, session: &std::path::Path, args: &[&str]) -> Value {
    let bin = env!("CARGO_BIN_EXE_canaverald");
    let base = server.base.clone();
    let session = session.to_owned();
    let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
    tokio::task::spawn_blocking(move || {
        let output = std::process::Command::new(bin)
            .args(["--output", "json", "--api", &base])
            .arg("--session-file")
            .arg(session)
            .args(&args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "CLI command {} failed, {}\n{}",
            args[0],
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    })
    .await
    .unwrap()
}

fn private_test_file(path: &std::path::Path, value: &str) {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(value.as_bytes())
        .unwrap();
}

#[tokio::test]
async fn cli_end_to_end() {
    use std::os::unix::fs::PermissionsExt;
    let store = Arc::new(MemoryStore::default());
    let work = tempfile::tempdir().unwrap();
    let setup = initialise(&*store, work.path(), "Canaveral", "Node", true)
        .await
        .unwrap()
        .setup_credential
        .unwrap();
    let server = Server::start(Arc::clone(&store), None).await;
    let origin: reqwest::Url = server.base.parse().unwrap();
    let address = ([127, 0, 0, 1], origin.port().unwrap()).into();
    let operator_session = work.path().join("operator.json");
    let owner_session = work.path().join("owner.json");
    let setup_path = work.path().join("setup");
    let owner_setup_path = work.path().join("owner-setup");
    let password_path = work.path().join("password");
    private_test_file(&setup_path, &setup);
    private_test_file(&password_path, PASSWORD);
    let file = |path| {
        [
            "--credential-file",
            path,
            "--password-file",
            password_path.to_str().unwrap(),
            "--display-name",
            "Local person",
        ]
    };
    let mut args = vec!["setup"];
    args.extend(file(setup_path.to_str().unwrap()));
    let operator = cli(&server, &operator_session, &args).await;
    cli(
        &server,
        &operator_session,
        &[
            "login",
            operator["id"].as_str().unwrap(),
            "--password-file",
            password_path.to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(
        std::fs::metadata(&operator_session)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let status = cli(&server, &operator_session, &["status"]).await;
    assert_eq!(status["nodes"][0]["name"], "Node");

    let organisation = cli(
        &server,
        &operator_session,
        &["org", "create", "Test organisation"],
    )
    .await;
    let org = organisation["organisation"]["id"].as_str().unwrap();
    assert_eq!(organisation["organisation"]["ownerSetup"], "pending");
    let replaced = cli(&server, &operator_session, &["org", "replace-setup", org]).await;
    private_test_file(
        &owner_setup_path,
        replaced["setupCredential"].as_str().unwrap(),
    );
    let mut args = vec!["setup"];
    args.extend(file(owner_setup_path.to_str().unwrap()));
    let owner = cli(&server, &owner_session, &args).await;
    assert_eq!(
        cli(&server, &operator_session, &["org", "show", org]).await["ownerSetup"],
        "complete"
    );
    cli(
        &server,
        &owner_session,
        &[
            "login",
            owner["id"].as_str().unwrap(),
            "--password-file",
            password_path.to_str().unwrap(),
        ],
    )
    .await;
    let project = cli(
        &server,
        &owner_session,
        &["project", "--organisation", org, "create", "Test project"],
    )
    .await;
    let project = project["id"].as_str().unwrap();
    let key = cli(
        &server,
        &owner_session,
        &[
            "key",
            "--organisation",
            org,
            "--project",
            project,
            "create",
            "Test key",
            "--project-read",
        ],
    )
    .await;
    assert!(key.get("token").is_some());
    let lists: &[(&std::path::Path, &[&str], &Value)] = &[
        (
            &operator_session,
            &["org", "list"],
            &organisation["organisation"]["id"],
        ),
        (
            &owner_session,
            &["project", "--organisation", org, "list"],
            &json!(project),
        ),
        (
            &owner_session,
            &["key", "--organisation", org, "--project", project, "list"],
            &key["key"]["id"],
        ),
    ];
    for (session, args, expected) in lists {
        assert_eq!(
            &cli(&server, session, args).await["items"][0]["id"],
            *expected
        );
    }
    server.stop().await;
    let server = Server::start_at(store, None, address).await;
    for (session, args, expected) in lists {
        assert_eq!(
            &cli(&server, session, args).await["items"][0]["id"],
            *expected
        );
    }
    server.stop().await;
}

#[tokio::test]
async fn cli_edits_and_reads_resources() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let work = tempfile::tempdir().unwrap();
    let org = f.org.to_string();
    let initial_project = f.project.project_id.to_string();
    let mut sessions = HashMap::new();
    for actor in ["operator", "organisation_owner", "project_owner"] {
        let session = work.path().join(actor);
        let token = f
            .auth(actor)
            .0
            .as_deref()
            .unwrap()
            .strip_prefix("Bearer ")
            .unwrap();
        private_test_file(
            &session,
            &json!({"token": token, "origin": server.base}).to_string(),
        );
        sessions.insert(actor, session);
    }
    let operator = &sessions["operator"];
    let owner = &sessions["organisation_owner"];
    let project_owner = &sessions["project_owner"];

    let self_view = cli(&server, operator, &["whoami"]).await;
    assert_eq!(self_view["account"]["id"], json!(f.operator_account));

    let member_args = vec!["member", "--organisation", &org];
    let project_args = vec!["project", "--organisation", &org];
    let key_args = vec!["key", "--organisation", &org, "--project", &initial_project];
    async fn call(
        server: &Server,
        session: &std::path::Path,
        base: &[&str],
        tail: &[&str],
    ) -> Value {
        let args = base
            .iter()
            .copied()
            .chain(tail.iter().copied())
            .collect::<Vec<_>>();
        cli(server, session, &args).await
    }

    let member = call(&server, owner, &member_args, &["create", "member"]).await;
    let member = member["member"]["id"].as_str().unwrap();
    assert_eq!(
        call(&server, owner, &member_args, &["show", member]).await["role"],
        "member"
    );
    assert!(call(&server, owner, &member_args, &["list"]).await["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["id"] == member));
    assert!(
        call(&server, owner, &member_args, &["audit"]).await["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["memberId"] == member)
    );
    let edited = call(
        &server,
        owner,
        &member_args,
        &["update", member, "--version", "1", "owner"],
    )
    .await;
    assert_eq!(edited["role"], "owner");
    let version = edited["version"].as_u64().unwrap().to_string();
    assert_eq!(
        call(
            &server,
            owner,
            &member_args,
            &["delete", member, "--version", &version]
        )
        .await,
        json!({})
    );

    let project = f.empty_project.project_id.to_string();
    assert_eq!(
        call(&server, owner, &project_args, &["show", &project]).await["id"],
        project
    );
    let edited = call(
        &server,
        owner,
        &project_args,
        &["update", &project, "--version", "1", "Renamed project"],
    )
    .await;
    assert_eq!(edited["name"], "Renamed project");
    let version = edited["version"].as_u64().unwrap().to_string();
    assert_eq!(
        call(
            &server,
            owner,
            &project_args,
            &["delete", &project, "--version", &version]
        )
        .await,
        json!({})
    );

    let key = id(70).to_string();
    assert_eq!(
        call(&server, project_owner, &key_args, &["show", &key]).await["id"],
        key
    );
    assert_eq!(
        call(
            &server,
            project_owner,
            &key_args,
            &["delete", &key, "--version", "1"]
        )
        .await,
        json!({})
    );

    let current = cli(&server, operator, &["org", "show", &org]).await;
    let version = current["version"].as_u64().unwrap().to_string();
    assert_eq!(
        cli(
            &server,
            operator,
            &["org", "update", &org, "--version", &version, "disabled"]
        )
        .await["state"],
        "disabled"
    );
    cli(&server, operator, &["logout"]).await;
    assert!(!operator.exists());
    server.stop().await;
}

#[tokio::test]
#[ignore = "run in release mode to measure loopback request latency"]
async fn request_latency() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let auth = f.auth("operator");
    let path = "/installation";
    let mut reads = Vec::new();
    let mut writes = Vec::new();
    for version in 1..=250 {
        let read = server.request(Method::GET, path, auth);
        let write = server
            .request(Method::PATCH, path, auth)
            .header("If-Match", format!("\"{version}\""))
            .header("Operation-Id", Uuid::new_v4().to_string())
            .json(&json!({"name": "Benchmark"}));
        for (request, timings, method) in [
            (read, &mut reads, Method::GET),
            (write, &mut writes, Method::PATCH),
        ] {
            let at = Instant::now();
            let reply = collect(request.send().await.unwrap()).await;
            let latency = at.elapsed();
            reply.validate(&method, path);
            reply.assert_status(200);
            if version > 50 {
                timings.push(latency);
            }
        }
    }
    for (operation, timings) in [("read", &mut reads), ("write", &mut writes)] {
        timings.sort_unstable();
        println!(
            "{operation}: median {:?}, p95 {:?} (n={})",
            timings[99],
            timings[189],
            timings.len()
        );
    }
    server.stop().await;
}

#[tokio::test]
async fn tls_sets_secure_cookie() {
    let f = Fixture::build().await;
    let work = tempfile::tempdir().unwrap();
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let certificate = work.path().join("cert.pem");
    let private_key = work.path().join("key.pem");
    std::fs::write(&certificate, cert.pem()).unwrap();
    private_test_file(&private_key, &signing_key.serialize_pem());

    let listener = BoundListener::bind(ListenConfig {
        bind: ([127, 0, 0, 1], 0).into(),
        certificate: Some(certificate),
        private_key: Some(private_key),
        ..ListenConfig::default()
    })
    .await
    .unwrap();
    let base = format!("https://{}", listener.local_addr().unwrap());
    let root = reqwest::Certificate::from_pem(cert.pem().as_bytes()).unwrap();
    let client = Client::builder()
        .no_proxy()
        .add_root_certificate(root)
        .build()
        .unwrap();
    let (shutdown, stop) = oneshot::channel();
    let task = tokio::spawn(async move {
        serve(listener, f.s, async {
            let _ = stop.await;
        })
        .await
        .unwrap();
    });
    let server = Server {
        base,
        client,
        shutdown: Some(shutdown),
        task,
    };
    let path = format!("/auth/sessions/{}", Uuid::new_v4());
    let request = server
        .request(Method::PUT, &path, &Auth::default())
        .header("Operation-Id", Uuid::new_v4().to_string())
        .header("Origin", &server.base)
        .json(
            &json!({"accountId": f.operator_account, "password": PASSWORD, "delivery": "cookie"}),
        );
    let login = server.checked(request, Method::PUT, &path).await;
    login.assert_status(201);
    assert!(login.headers["set-cookie"]
        .to_str()
        .unwrap()
        .ends_with("; Secure"));
    server.stop().await;
}

#[tokio::test]
async fn existing_account_accepts_invitation() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let member = f.auth("member");
    let before = server.send(Method::GET, "/me", member, None, None).await;
    before.assert_status(200);
    assert!(!before.headers.contains_key("etag"));
    let before = before.json();
    assert_eq!(before["memberships"].as_array().unwrap().len(), 1);
    let owner = f.auth("foreign_organisation_owner");
    let token = credential(CredentialKind::Setup);
    let member_path = format!("/organisations/{}/members/{}", f.foreign_org, id(101));
    server
        .send(
            Method::PUT,
            &member_path,
            owner,
            Some(json!({
                "role": "member",
                "setup": {"id": id(101), "token": token, "ttlSeconds": 1800}
            })),
            None,
        )
        .await
        .assert_status(201);
    let body = Some(json!({ "token": token }));
    let accepted = server
        .send(Method::PUT, "/auth/setup", member, body.clone(), None)
        .await;
    accepted.assert_status(201);
    assert_eq!(accepted.json(), before["account"]);
    server
        .send(Method::PUT, "/auth/setup", member, body, None)
        .await
        .code(ErrorCode::InvalidCredentials);
    let after = server
        .send(Method::GET, "/me", member, None, None)
        .await
        .json();
    let orgs: BTreeSet<_> = after["memberships"]
        .as_array()
        .unwrap()
        .iter()
        .map(|membership| membership["organisationId"].as_str().unwrap())
        .collect();
    assert_eq!(
        orgs,
        BTreeSet::from([
            f.org.to_string().as_str(),
            f.foreign_org.to_string().as_str()
        ])
    );
    assert_eq!(after["account"], before["account"]);

    let op = f.auth("operator_member");
    let response = server
        .send(
            Method::GET,
            &format!("/organisations/{}", f.org),
            op,
            None,
            None,
        )
        .await;
    response.assert_status(200);
    let organisation = response.json();
    assert_eq!(organisation.as_object().unwrap().len(), 7);
    assert_eq!(organisation["ownerSetup"], "complete");
    server
        .send(
            Method::GET,
            &format!("/organisations/{}/projects", f.org),
            op,
            None,
            None,
        )
        .await
        .code(ErrorCode::Forbidden);
    let missing_project = format!("/organisations/{}/projects/{}", f.org, id(999));
    let hidden = server
        .send(Method::GET, &f.project_path(), op, None, None)
        .await;
    hidden.identical_missing(
        &server
            .send(Method::GET, &missing_project, op, None, None)
            .await,
    );
    let foreign_projects = format!("/organisations/{}/projects", f.foreign_org);
    let visible = server
        .send(Method::GET, &foreign_projects, op, None, None)
        .await;
    visible.assert_status(200);
    assert_eq!(visible.json()["items"], json!([]));
    let summary = server.send(Method::GET, "/me", op, None, None).await.json();
    assert_eq!(summary["account"]["operator"], true);
    assert_eq!(
        summary["memberships"][0]["organisationId"],
        f.foreign_org.to_string()
    );
    server.stop().await;
}

#[tokio::test]
async fn receipt_quota_still_replays() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let viewer = f.auth("viewer");
    let operation = Uuid::new_v4();
    let body = Some(json!({"displayName": "Test name at capacity"}));
    let first = server
        .send_id(
            Method::PATCH,
            "/me",
            viewer,
            body.clone(),
            Some(1),
            operation,
        )
        .await;
    first.assert_status(200);
    for version in 2..=u64::from(RECEIPT_QUOTA) {
        server
            .send(Method::PATCH, "/me", viewer, body.clone(), Some(version))
            .await
            .assert_status(200);
    }
    let version = u64::from(RECEIPT_QUOTA) + 1;
    server
        .send(Method::PATCH, "/me", viewer, body.clone(), Some(version))
        .await
        .code(ErrorCode::ReceiptQuotaExceeded);
    let replay = server
        .send_id(Method::PATCH, "/me", viewer, body, Some(1), operation)
        .await;
    replay.assert_status(200);
    assert_eq!(replay.bytes, first.bytes);
    assert_eq!(replay.headers["etag"], first.headers["etag"]);
    server.stop().await;
}

#[tokio::test]
async fn watch_survives_project_creation_and_unrelated_membership_removal() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let owner = f.auth("organisation_owner");
    let mut creator_watch = server.watch(&watch_path("organisation", &f), owner).await;
    assert_eq!(frame(&mut creator_watch).await["type"], "checkpoint");
    let project = id(1234);
    let path = format!("/organisations/{}/projects/{project}", f.org);
    server
        .send(
            Method::PUT,
            &path,
            owner,
            Some(json!({
                "name": "New project", "firstOwnerId": id(1234),
            })),
            None,
        )
        .await
        .assert_status(201);
    let created = frame(&mut creator_watch).await;
    assert_eq!(created["subject"]["id"], project.to_string());

    let member = f.auth("multi_org_member");
    let mut other = server
        .watch(
            &format!("/watch?scope=organisation&organisationId={}", f.foreign_org),
            member,
        )
        .await;
    let mut primary = server.watch(&watch_path("project", &f), member).await;
    assert_eq!(frame(&mut other).await["type"], "checkpoint");
    assert_eq!(frame(&mut primary).await["type"], "checkpoint");
    let membership = format!("/organisations/{}/members/{}", f.foreign_org, id(22));
    server
        .send(
            Method::DELETE,
            &membership,
            f.auth("foreign_organisation_owner"),
            None,
            Some(2),
        )
        .await
        .assert_status(204);
    revoked(&mut other).await;
    server
        .send(
            Method::PATCH,
            &f.project_path(),
            owner,
            Some(json!({"name": "Still visible"})),
            Some(1),
        )
        .await
        .assert_status(200);
    assert_eq!(
        frame(&mut primary).await["resource"]["name"],
        "Still visible"
    );
    // Open watches must not keep the transport or store alive at shutdown.
    server.stop().await;
}

struct ObservedStore {
    inner: Arc<MemoryStore>,
    polls: std::sync::atomic::AtomicUsize,
    refuse_watch: bool,
    delay_installation: bool,
    installation_error: Option<StoreError>,
    /// Whether the store can advance the ephemeral clock. Off by default, as
    /// for a member of a multi-voter installation.
    clock: std::sync::atomic::AtomicBool,
}

impl ObservedStore {
    fn new(f: &Fixture) -> Self {
        Self {
            inner: Arc::clone(&f.s),
            polls: std::sync::atomic::AtomicUsize::new(0),
            refuse_watch: false,
            delay_installation: false,
            installation_error: None,
            clock: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl Store for ObservedStore {
    async fn ephemeral_clock_available(&self) -> StorageResult<bool> {
        Ok(self.clock.load(std::sync::atomic::Ordering::SeqCst))
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        if self.refuse_watch && matches!(query.kind, QueryKind::WatchCheckpoint(_)) {
            return Err(StoreError::Unavailable);
        }
        if query.kind == QueryKind::Get(Subject::Installation) {
            if let Some(error) = self.installation_error {
                return Err(error);
            }
            if self.delay_installation {
                std::future::pending::<()>().await;
            }
        }
        self.inner.read(query).await
    }

    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        self.inner.propose(command).await
    }

    async fn changes(&self, scope: Scope, cursor: Cursor) -> ReadResult<Batch> {
        self.polls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.changes(scope, cursor).await
    }
}

fn observed(f: &Fixture, refuse_watch: bool, delay_installation: bool) -> Arc<ObservedStore> {
    Arc::new(ObservedStore {
        refuse_watch,
        delay_installation,
        ..ObservedStore::new(f)
    })
}

#[tokio::test]
async fn watch_refusals_are_bounded_and_identical() {
    let f = Fixture::build().await;
    let store = observed(&f, false, false);
    let server = Server::start_with(
        store,
        ListenConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            limits: Limits {
                watch_streams: 1,
                watches_per_principal: 1,
                ..Limits::default()
            },
            ..ListenConfig::default()
        },
    )
    .await;
    let missing = format!(
        "/watch?scope=project&organisationId={}&projectId={}",
        f.foreign_org,
        id(99)
    );
    let foreign = format!(
        "/watch?scope=project&organisationId={}&projectId={}",
        f.foreign_org,
        id(30)
    );
    let actor = f.auth("member");
    let mut ws = server.watch(&foreign, actor).await;
    let foreign_body = watch_refusal(&mut ws, WatchRefusal::NoAccess).await;
    let mut ws = server.watch(&missing, actor).await;
    let missing_body = watch_refusal(&mut ws, WatchRefusal::NoAccess).await;
    assert_eq!(foreign_body, missing_body);

    let mut ws = server
        .watch("/watch?scope=installation", &Auth::default())
        .await;
    watch_refusal(&mut ws, WatchRefusal::Unauthenticated).await;
    let bad_key = Auth::key(&credential(CredentialKind::ProjectKey));
    let mut ws = server.watch(&watch_path("project", &f), &bad_key).await;
    watch_refusal(&mut ws, WatchRefusal::Unauthenticated).await;
    let mut ws = server
        .watch("/watch?scope=installation", f.auth("operator"))
        .await;
    assert_eq!(frame(&mut ws).await["type"], "checkpoint");
    // A full authenticated stream budget still allows a well-formed
    // anonymous upgrade to receive the required application refusal.
    server
        .watch_request("/watch?scope=installation", f.auth("operator"), None)
        .await
        .code(ErrorCode::RateLimited);
    let mut anonymous = server
        .watch("/watch?scope=installation", &Auth::default())
        .await;
    watch_refusal(&mut anonymous, WatchRefusal::Unauthenticated).await;
    drop(ws);
    server.stop().await;

    let server = Server::start_with(
        observed(&f, true, false),
        ListenConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            ..ListenConfig::default()
        },
    )
    .await;
    let mut ws = server
        .watch("/watch?scope=installation", f.auth("operator"))
        .await;
    watch_refusal(&mut ws, WatchRefusal::StoreUnavailable).await;
    server.stop().await;
}

#[tokio::test]
async fn unanswered_watch_pings_release_the_stream_without_store_reads() {
    use std::sync::atomic::Ordering;
    let f = Fixture::build().await;
    let store = observed(&f, false, false);
    let interval = Duration::from_millis(100);
    let server = Server::start_with(
        Arc::clone(&store),
        ListenConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            limits: Limits {
                watch_streams: 1,
                watches_per_principal: 1,
                watch_ping_interval: interval,
                ..Limits::default()
            },
            ..ListenConfig::default()
        },
    )
    .await;
    let path = "/watch?scope=installation";
    let actor = f.auth("operator");
    let mut idle = server.watch(path, actor).await;
    assert_eq!(frame(&mut idle).await["type"], "checkpoint");
    let polls = store.polls.load(Ordering::Relaxed);
    server
        .watch_request(path, actor, None)
        .await
        .code(ErrorCode::RateLimited);
    // Keep the original socket open but do not read it, so it cannot pong.
    // Wait for the daemon to release its slot instead of sleeping a fixed
    // time, so a slow machine cannot fail the test.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut replacement = loop {
        assert_eq!(store.polls.load(Ordering::Relaxed), polls);
        if let Some(replacement) = server.try_watch(path, actor).await {
            break replacement;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the idle watch kept its slot"
        );
        tokio::time::sleep(interval / 2).await;
    };
    assert_eq!(frame(&mut replacement).await["type"], "checkpoint");
    for sequence in [1u64, 2] {
        let next = tokio::time::timeout(interval * 5, idle.next())
            .await
            .unwrap();
        assert!(
            matches!(next, Some(Ok(Message::Ping(bytes))) if bytes.as_ref() == sequence.to_be_bytes())
        );
    }
    let next = tokio::time::timeout(interval * 5, idle.next())
        .await
        .unwrap();
    assert!(matches!(next, Some(Ok(Message::Close(Some(frame)))) if u16::from(frame.code) == 1001));
    server.stop().await;
}

#[tokio::test]
async fn four_hundred_watches_are_bounded_and_idle_watches_do_not_poll() {
    use std::sync::atomic::Ordering;
    let f = Fixture::build().await;
    let store = observed(&f, false, false);
    let limits = Limits {
        watch_streams: 9,
        watches_per_principal: 8,
        ..Limits::default()
    };
    let server = Server::start_with(
        Arc::clone(&store),
        ListenConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            limits,
            ..ListenConfig::default()
        },
    )
    .await;
    let path = "/watch?scope=installation";
    let op = f.auth("operator");
    let same_account = f.auth("operator_member");
    let mut idle = Vec::new();
    for _ in 0..limits.watches_per_principal {
        let mut stream = server.watch(path, op).await;
        assert_eq!(frame(&mut stream).await["type"], "checkpoint");
        idle.push(stream);
    }
    for _ in limits.watches_per_principal..400 {
        let refused = server.watch_request(path, same_account, None).await;
        refused.code(ErrorCode::RateLimited);
        assert_eq!(refused.headers["retry-after"], "60");
    }
    let project = watch_path("project", &f);
    let mut ninth = server.watch(&project, f.auth("member")).await;
    assert_eq!(frame(&mut ninth).await["type"], "checkpoint");
    server
        .watch_request(&project, f.auth("viewer"), None)
        .await
        .code(ErrorCode::RateLimited);
    let cpu_time = || {
        let output = std::process::Command::new("/bin/ps")
            .args(["-p", &std::process::id().to_string(), "-o", "time="])
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let before = store.polls.load(Ordering::Relaxed);
    let cpu_before = cpu_time();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let cpu_after = cpu_time();
    println!("Idle test process CPU time: {cpu_before:?} -> {cpu_after:?}");
    assert_eq!(store.polls.load(Ordering::Relaxed), before);
    println!(
        "400 attempts: 8 admitted, 392 refused; 0 idle change reads across 9 streams in 400ms"
    );
    drop(idle);
    drop(ninth);
    server.stop().await;
}

#[tokio::test]
async fn request_deadlines_and_header_limits() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let f = Fixture::build().await;
    let limits = Limits {
        connections: 2,
        watch_streams: 2,
        watches_per_principal: 2,
        body_timeout: Duration::from_millis(300),
        request_timeout: Duration::from_millis(700),
        header_timeout: Duration::from_millis(500),
        ..Limits::default()
    };
    let server = Server::start_with(
        observed(&f, false, true),
        ListenConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            limits,
            ..ListenConfig::default()
        },
    )
    .await;
    let address = &server.base[7..];
    let mut stream = TcpStream::connect(address).await.unwrap();
    let headers = format!(
        "PUT /api/v1/auth/sessions/{} HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: 100\r\nOperation-Id: {}\r\n\r\n{{",
        Uuid::new_v4(), Uuid::new_v4(),
    );
    stream.write_all(headers.as_bytes()).await.unwrap();
    let mut reply = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut reply))
        .await
        .unwrap()
        .unwrap();
    let reply = String::from_utf8(reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 408"));
    assert!(reply.contains("connection: close"));
    assert!(reply.contains("request_timeout"));

    let mut incomplete = TcpStream::connect(address).await.unwrap();
    incomplete
        .write_all(b"GET /api/v1/me HTTP/1.1\r\nHost: ")
        .await
        .unwrap();
    let mut late = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(2), incomplete.read_to_end(&mut late))
        .await
        .unwrap();
    assert!(closed.is_ok() || closed.unwrap_err().kind() == std::io::ErrorKind::ConnectionReset);
    assert!(late.is_empty());

    for headers in [
        "X-Filler: foo\r\n".repeat(65),
        format!("X-Filler: {}\r\n", "a".repeat(20 * 1024)),
    ] {
        let mut socket = TcpStream::connect(address).await.unwrap();
        let request = format!("GET /api/v1/me HTTP/1.1\r\nHost: {address}\r\n{headers}\r\n");
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut output = Vec::new();
        let closed = tokio::time::timeout(Duration::from_secs(2), socket.read_to_end(&mut output))
            .await
            .unwrap();
        assert!(
            closed.is_ok() || closed.unwrap_err().kind() == std::io::ErrorKind::ConnectionReset
        );
        assert!(output.starts_with(b"HTTP/1.1 431"));
    }

    server
        .send(Method::GET, "/installation", f.auth("operator"), None, None)
        .await
        .code(ErrorCode::RequestTimeout);
    server
        .send(Method::GET, "/me", f.auth("operator"), None, None)
        .await
        .assert_status(200);
    server.stop().await;
}

#[tokio::test]
async fn connection_limit_refuses_excess_socket() {
    use tokio::io::AsyncReadExt;
    let f = Fixture::build().await;
    let server = Server::start_with(
        Arc::clone(&f.s),
        ListenConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            limits: Limits {
                connections: 2,
                watch_streams: 2,
                watches_per_principal: 2,
                ..Limits::default()
            },
            ..ListenConfig::default()
        },
    )
    .await;
    let path = "/watch?scope=installation";
    let mut first = server.watch(path, f.auth("operator")).await;
    let mut second = server.watch(path, f.auth("operator")).await;
    // The checkpoints prove both sockets are admitted and hold their permits.
    assert_eq!(frame(&mut first).await["type"], "checkpoint");
    assert_eq!(frame(&mut second).await["type"], "checkpoint");
    let address = &server.base[7..];
    let mut denied = TcpStream::connect(address).await.unwrap();
    let mut refused = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), denied.read_to_end(&mut refused))
        .await
        .unwrap()
        .unwrap();
    let (headers, body) = std::str::from_utf8(&refused)
        .unwrap()
        .split_once("\r\n\r\n")
        .unwrap();
    assert!(headers.starts_with("HTTP/1.1 429"));
    assert!(headers.contains("Retry-After: 1"));
    assert!(headers.contains("Connection: close"));
    assert!(headers.contains("Content-Type: application/problem+json"));
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap()["code"],
        "rate_limited"
    );
    drop((first, second, denied));
    server.stop().await;
}

#[tokio::test]
async fn setup_source_budget_is_independent_of_sign_in() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let body = Some(setup_body(&credential(CredentialKind::Setup)));
    for _ in 0..30 {
        server
            .send(
                Method::PUT,
                "/auth/setup",
                &Auth::default(),
                body.clone(),
                None,
            )
            .await
            .code(ErrorCode::InvalidCredentials);
    }
    let limited = server
        .send(Method::PUT, "/auth/setup", &Auth::default(), body, None)
        .await;
    limited.code(ErrorCode::RateLimited);
    assert_eq!(limited.headers["retry-after"], "60");
    let path = format!("/auth/sessions/{}", Uuid::new_v4());
    server
        .send(
            Method::PUT,
            &path,
            &Auth::default(),
            Some(login_body(f.operator_account, PASSWORD)),
            None,
        )
        .await
        .assert_status(201);
    server.stop().await;
}

#[tokio::test]
async fn hidden_nested_objects_are_indistinguishable_from_missing() {
    let f = Fixture::build().await;
    let owner = f
        .auth("organisation_owner")
        .0
        .as_deref()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    let owner = Actor::Session(verifier(CredentialKind::Session, owner));
    key(
        &f.s,
        owner,
        f.empty_project,
        72,
        vec![KeyAction::ProjectRead],
    )
    .await;
    let member = f.auth("member");
    let server = f.serve().await;
    let org = format!("/organisations/{}", f.org);
    let hidden = format!("{org}/projects/{}", f.empty_project.project_id);
    let missing = format!("{org}/projects/{}", id(99));
    server
        .send(Method::GET, &org, member, None, None)
        .await
        .assert_status(200);
    for suffix in [
        String::new(),
        format!("/members/{}", id(50)),
        format!("/keys/{}", id(72)),
    ] {
        let hidden = server
            .send(
                Method::GET,
                &format!("{hidden}{suffix}"),
                member,
                None,
                None,
            )
            .await;
        let missing = server
            .send(
                Method::GET,
                &format!("{missing}{suffix}"),
                member,
                None,
                None,
            )
            .await;
        hidden.identical_missing(&missing);
    }
    let visible = f.project_path();
    for (project, collection, existing) in [
        (hidden.as_str(), "members", id(50)),
        (hidden.as_str(), "keys", id(72)),
        (visible.as_str(), "members", id(53)),
        (visible.as_str(), "keys", id(70)),
    ] {
        let foreign = server
            .send(
                Method::GET,
                &format!("{project}/{collection}/{existing}"),
                member,
                None,
                None,
            )
            .await;
        let absent = server
            .send(
                Method::GET,
                &format!("{project}/{collection}/{}", id(99)),
                member,
                None,
                None,
            )
            .await;
        foreign.identical_missing(&absent);
    }
    let candidates = |project| {
        format!(
            "/projects/{project}/grant-candidates?organisationId={}",
            f.org
        )
    };
    let hidden = server
        .send(
            Method::GET,
            &candidates(f.empty_project.project_id),
            member,
            None,
            None,
        )
        .await;
    let missing = server
        .send(Method::GET, &candidates(id(99)), member, None, None)
        .await;
    hidden.identical_missing(&missing);
    let allowed = candidates(f.project.project_id);
    let page = server
        .send(
            Method::GET,
            &format!("{allowed}&limit=1"),
            f.auth("project_owner"),
            None,
            None,
        )
        .await;
    page.assert_status(200);
    let page = page.json();
    let next = page["nextCursor"].as_str().unwrap();
    let page_two = server
        .send(
            Method::GET,
            &format!("{allowed}&limit=1&cursor={next}"),
            f.auth("project_owner"),
            None,
            None,
        )
        .await;
    page_two.assert_status(200);
    assert_ne!(
        page["items"][0]["membershipId"],
        page_two.json()["items"][0]["membershipId"]
    );
    server
        .send(
            Method::GET,
            &format!("{allowed}&cursor={next}"),
            f.auth("organisation_owner"),
            None,
            None,
        )
        .await
        .code(ErrorCode::CursorExpired);

    let list = server
        .send(Method::GET, "/organisations", member, None, None)
        .await
        .json();
    assert!(list["items"][0]["version"].as_u64().unwrap() > 0);
    server.stop().await;
}

#[tokio::test]
async fn edit_node_budget_refusal_matches_contract() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let path = format!("/nodes/{}", f.node);
    let operator = f.auth("operator");
    let before = server.send(Method::GET, &path, operator, None, None).await;
    before.assert_status(200);
    assert_eq!(
        before.json()["cluster"]["reservationLimit"],
        MAX_NODE_RESERVATIONS
    );
    assert!(before.json()["cluster"]
        .get("failoverReservationSlots")
        .is_none());
    let version = before.json()["version"].as_u64().unwrap();
    let zero = Resources::default();
    let cases = [
        (
            Resources {
                cpu_millicores: MAX_API_INTEGER,
                ..zero
            },
            None,
            ErrorCode::BudgetCpuExceeded,
        ),
        (
            Resources {
                memory_bytes: MAX_API_INTEGER,
                ..zero
            },
            None,
            ErrorCode::BudgetMemoryExceeded,
        ),
        (
            Resources {
                disk_bytes: MAX_API_INTEGER,
                ..zero
            },
            None,
            ErrorCode::BudgetDiskExceeded,
        ),
        (
            Resources {
                gpu_memory_bytes: MAX_API_INTEGER,
                ..zero
            },
            None,
            ErrorCode::BudgetGpuMemoryExceeded,
        ),
        (
            zero,
            Some(Resources {
                cpu_millicores: 1,
                ..zero
            }),
            ErrorCode::InvalidFailoverReserve,
        ),
    ];
    let problem = &contract()["components"]["responses"]["Problem422"]["content"]
        ["application/problem+json"]["schema"];
    for (permanent, failover_reserve, reason) in cases {
        let budgets = NodeBudgets {
            permanent,
            failover_reserve,
            ..NodeBudgets::default()
        };
        let rejected = server
            .send(
                Method::PATCH,
                &path,
                operator,
                Some(json!({"budgets": budgets})),
                Some(version),
            )
            .await;
        rejected.code(reason);
        check_schema("editNode/422".to_owned(), problem, &rejected.json());
        assert_eq!(
            rejected.json(),
            serde_json::to_value(Problem::from(reason)).unwrap()
        );
    }
    let unchanged = server.send(Method::GET, &path, operator, None, None).await;
    assert_eq!(unchanged.bytes, before.bytes);
    assert_eq!(unchanged.headers["etag"], before.headers["etag"]);

    let updated = server
        .send(
            Method::PATCH,
            &path,
            operator,
            Some(json!({
                "budgets": NodeBudgets::default(),
                "roles": {"control": true, "host": ["vm"]},
                "tenancy": {"kind": "dedicated", "organisationId": f.org}
            })),
            Some(version),
        )
        .await;
    updated.assert_status(200);
    assert_eq!(
        updated.json()["cluster"]["roles"],
        json!({"control": true, "host": ["vm"]})
    );
    assert_eq!(
        updated.json()["cluster"]["budgets"],
        serde_json::to_value(NodeBudgets::default()).unwrap()
    );
    let body = updated.json();
    assert_eq!(
        body["cluster"]["tenancy"],
        json!({"kind": "dedicated", "organisationId": f.org})
    );
    let architecture = body["inventory"]["architecture"].as_str().unwrap();
    let preview = format!(
        "/placement?architecture={architecture}&role=vm&bucket=permanent&cpuMillicores=1&memoryBytes=0&diskBytes=0&gpuMemoryBytes=0&organisationId={}",
        f.foreign_org
    );
    let blocked = server
        .send(Method::GET, &preview, operator, None, None)
        .await;
    blocked.assert_status(200);
    check_schema(
        "explainPlacement/200".to_owned(),
        &contract()["components"]["schemas"]["PlacementExplanation"],
        &blocked.json(),
    );
    assert_eq!(
        blocked.json()["decision"]["reason"],
        "node_tenancy_mismatch"
    );
    server.stop().await;
}

#[tokio::test]
async fn ephemeral_http_hides_foreign_requests_and_reservations() {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "releaseEphemeral").await;
    let read_only_key = key(
        &f.s,
        Actor::Session(verifier(
            CredentialKind::Session,
            f.auth("project_owner")
                .0
                .as_deref()
                .unwrap()
                .strip_prefix("Bearer ")
                .unwrap(),
        )),
        f.project,
        934,
        vec![KeyAction::ProjectRead],
    )
    .await;
    let server = f.serve().await;
    let list = format!("{}/ephemeral-requests", f.project_path());
    let present = format!("{list}/{}", ephemeral_request_id("project_owner"));
    let absent = format!("{list}/{}", id(999));
    for auth in [
        f.auth("foreign_organisation_owner"),
        f.auth("foreign_project_key"),
        &Auth::key(&read_only_key),
    ] {
        for suffix in ["", "/placement"] {
            let denied = server
                .send(Method::GET, &format!("{present}{suffix}"), auth, None, None)
                .await;
            let missing = server
                .send(Method::GET, &format!("{absent}{suffix}"), auth, None, None)
                .await;
            denied.identical_missing(&missing);
        }
    }
    let allowed = server
        .send(Method::GET, &present, f.auth("project_key"), None, None)
        .await;
    allowed.assert_status(200);
    let value = allowed.json();
    assert_eq!(value["state"], "admitted");
    assert!(value["lease"].get("node").is_none());
    assert!(value.get("sequence").is_none());
    assert!(value.get("submittedTurn").is_none());
    let queue = server
        .send(
            Method::GET,
            "/ephemeral-queue",
            f.auth("operator"),
            None,
            None,
        )
        .await;
    queue.assert_status(200);
    assert_eq!(queue.json(), json!({"waiting": 0}));
    server.stop().await;
}

#[tokio::test]
async fn relative_lifetimes_after_downtime() {
    let store = Arc::new(MemoryStore::default());
    let at = time() - 7_200;
    let node_id = canaverald::NodeIdentity::TRANSIENT_NODE_ID;
    let node = NodeActor {
        node_id,
        incarnation: 1,
    };
    let bootstrap = credential(CredentialKind::Setup);
    proposal(
        &store,
        Actor::Internal,
        Mutation::Initialise {
            installation_id: id(1001),
            node_id,
            installation_name: "Clock fixture".into(),
            node_name: "Clock fixture".into(),
            inventory: NodeInventory {
                platform: HostPlatform::Linux,
                architecture: std::env::consts::ARCH.into(),
                logical_cpus: 1,
                memory_bytes: 4096,
                gpu_memory_bytes: None,
                reported_at: at,
                disk: None,
                os_name: None,
                os_version: None,
                virtualisation: None,
                health: None,
            },
            operator_setup: grant(1002, &bootstrap, at + MAX_SETUP_LIFETIME),
        },
        None,
        at,
    )
    .await;
    let server = Server::start(Arc::clone(&store), None).await;
    macro_rules! put {
        ($path:expr, $auth:expr, $json:expr $(,)?) => {
            server.send(Method::PUT, $path, $auth, Some($json), None)
        };
    }
    let assert_timing = |reply: &Reply, issued: u64, lifetime: u64| {
        // Two capped ticks may have accrued before issuance. The exact
        // upper bound also covers the case where neither was outstanding.
        let lifetime = lifetime + 10;
        assert_eq!(reply.headers["canaveral-logical-time"], issued.to_string());
        assert_eq!(
            reply.headers["canaveral-expires-at"],
            (issued + lifetime).to_string()
        );
        assert_eq!(
            reply.headers["canaveral-remaining-seconds"],
            lifetime.to_string()
        );
    };
    let operator = person(&store, &bootstrap).await;
    let session = put!(
        &format!("/auth/sessions/{}", id(1000)),
        &Auth::default(),
        login_body(operator.account, PASSWORD),
    )
    .await;
    assert_timing(&session, at, MAX_SESSION_LIFETIME);
    let issued_session = Auth::bearer(session.json()["token"].as_str().unwrap());

    let work = tempfile::tempdir().unwrap();
    let session_path = work.path().join("operator");
    let operator_token = operator
        .auth
        .0
        .as_deref()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    private_test_file(
        &session_path,
        &json!({"token": operator_token, "origin": server.base}).to_string(),
    );
    let created = cli(&server, &session_path, &["org", "create", "Clock fixture"]).await;
    let org = created["organisation"]["id"].as_str().unwrap();
    let organisation_path = format!("/organisations/{org}");
    let setup_path = format!("{organisation_path}/first-owner-setup");
    let replacement = credential(CredentialKind::Setup);
    let replaced = put!(
        &setup_path,
        &operator.auth,
        json!({"id": id(1003), "token": replacement, "ttlSeconds": 110}),
    )
    .await;
    assert_eq!(replaced.status, 204);
    assert_timing(&replaced, at, 110);
    let owner = person(&store, &replacement).await;
    let org_id = Uuid::parse_str(org).unwrap();
    let member_path = format!("{organisation_path}/members/{}", id(1004));
    let invitation = credential(CredentialKind::Setup);
    let setup = json!({"id": id(1005), "token": invitation, "ttlSeconds": 120});
    let member = put!(
        &member_path,
        &owner.auth,
        json!({"role": "member", "setup": setup}),
    )
    .await;
    assert_eq!(member.status, 201);
    assert_timing(&member, at, 120);
    let issue_path = format!("{organisation_path}/setup-credentials/{}", id(1006));
    let new_token = credential(CredentialKind::Setup);
    let old = put!(
        &issue_path,
        &owner.auth,
        json!({"memberId": id(1004), "token": new_token, "expiresAt": time() + 120}),
    )
    .await;
    old.code(ErrorCode::InvalidRequest);
    let issued = put!(
        &issue_path,
        &owner.auth,
        json!({"memberId": id(1004), "token": new_token}),
    )
    .await;
    assert_eq!(issued.status, 204);
    assert_timing(&issued, at, MAX_SETUP_LIFETIME);
    let join_path = format!("/join-tokens/{}", id(1007));
    let join = put!(
        &join_path,
        &operator.auth,
        json!({"token": credential(CredentialKind::Join), "ttlSeconds": 90}),
    )
    .await;
    assert_eq!(join.status, 201);
    assert_timing(&join, at, 90);

    proposal(
        &store,
        operator.actor,
        Mutation::ConfigureNode {
            node,
            name: None,
            tenancy: None,
            roles: Some(NodeRoles {
                control: true,
                host: BTreeSet::from([HostRole::Vm]),
            }),
            budgets: Some(NodeBudgets {
                ephemeral: Resources {
                    cpu_millicores: 100,
                    ..Default::default()
                },
                ..Default::default()
            }),
        },
        Some(1),
        time(),
    )
    .await;
    let scope = project(&store, owner.actor, org_id, 1008).await;
    let project_token = credential(CredentialKind::ProjectKey);
    let key_path = format!(
        "{organisation_path}/projects/{}/keys/{}",
        scope.project_id,
        id(1009)
    );
    let created_key = put!(
        &key_path,
        &owner.auth,
        json!({"name": "Clock fixture", "token": project_token, "actions": ["ephemeral:use"]})
    )
    .await;
    assert_eq!(created_key.status, 201);
    assert!(!created_key.headers.contains_key("canaveral-expires-at"));
    let key_auth = Auth::key(&project_token);
    let path = format!(
        "{organisation_path}/projects/{}/ephemeral-requests/{}",
        scope.project_id,
        id(1010)
    );
    let mut request = json!(ephemeral_spec());
    request.as_object_mut().unwrap().remove("queueDeadline");
    request["queueTtlSeconds"] = json!(720);
    let mut absolute_request = request.clone();
    absolute_request["queueDeadline"] = json!(time() + 720);
    put!(&path, &key_auth, absolute_request)
        .await
        .code(ErrorCode::InvalidRequest);
    let waiting = put!(&path, &key_auth, request).await;
    assert_eq!(waiting.json()["state"], "waiting");
    assert_eq!(waiting.json()["spec"]["queueDeadline"], at + 730);
    assert_timing(&waiting, at, 720);

    let View::EphemeralAdmission(Some(expected)) = store
        .read(Query {
            actor: Actor::Node(node),
            at: time(),
            kind: QueryKind::PlanEphemeralAdmission,
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("request could not be admitted");
    };
    proposal(
        &store,
        Actor::Node(node),
        Mutation::AdmitEphemeral {
            expected,
            lease_id: id(1011),
        },
        None,
        time(),
    )
    .await;
    testing::tick_to(&*store, at + 5).await;
    let renew_path = format!("{path}/renew");
    put!(&renew_path, &key_auth, json!({"deadline": time() + 300}))
        .await
        .code(ErrorCode::InvalidRequest);
    let generation = waiting.json()["generation"].clone();
    assert_eq!(generation, 1);
    put!(&renew_path, &key_auth, json!({"ttlSeconds": 900}))
        .await
        .code(ErrorCode::InvalidRequest);
    put!(
        &renew_path,
        &key_auth,
        json!({"ttlSeconds": 900, "generation": 2})
    )
    .await
    .code(ErrorCode::EphemeralTransition);
    let renewed = put!(
        &renew_path,
        &key_auth,
        json!({"ttlSeconds": 900, "generation": generation})
    )
    .await;
    assert_eq!(renewed.status, 200);
    assert_timing(&renewed, at + 5, 900);
    assert_eq!(renewed.json()["lease"]["deadline"], at + 915);

    for (elapsed, expected) in [(99, "available"), (100, "expired")] {
        testing::tick_to(&*store, at + elapsed).await;
        let list = server
            .send(Method::GET, "/join-tokens", &operator.auth, None, None)
            .await;
        assert_eq!(list.json()["items"][0]["state"], expected);
    }
    for (elapsed, status) in [(43_209, 200), (43_210, 401)] {
        testing::advance_memory_fixture_clock(&store, at + elapsed);
        assert_eq!(
            server
                .send(Method::GET, "/me", &issued_session, None, None)
                .await
                .status,
            status
        );
    }
    let verifier = CredentialKind::Setup.verifier(&new_token).unwrap();
    let check_setup = || {
        store.read(Query {
            actor: Actor::Setup(verifier),
            at: time(),
            kind: QueryKind::CheckSetup,
        })
    };
    testing::advance_memory_fixture_clock(&store, at + 86_409);
    assert_eq!(
        check_setup().await.unwrap().unwrap().value,
        View::SetupUsable
    );
    testing::tick_to(&*store, at + 86_410).await;
    assert!(matches!(
        check_setup().await,
        Ok(Err(ErrorCode::InvalidCredentials))
    ));
    server.stop().await;
}

fn relative_submission() -> Value {
    let mut request = json!(ephemeral_spec());
    request.as_object_mut().unwrap().remove("queueDeadline");
    request["queueTtlSeconds"] = json!(720);
    request
}

#[tokio::test]
async fn ephemeral_api_refuses_new_work_without_a_clock_driver() {
    let fixture = Fixture::build().await;
    seed_ephemeral_matrix(&fixture, "renewEphemeral").await;
    let server = Server::start_with(
        Arc::new(ObservedStore::new(&fixture)),
        ListenConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            ..ListenConfig::default()
        },
    )
    .await;
    let path = format!("{}/ephemeral-requests/{}", fixture.project_path(), id(1012));
    server
        .send(
            Method::PUT,
            &path,
            fixture.auth("project_owner"),
            Some(relative_submission()),
            None,
        )
        .await
        .code(ErrorCode::EphemeralClockUnavailable);
    let held = format!(
        "{}/ephemeral-requests/{}",
        fixture.project_path(),
        ephemeral_request_id("project_owner")
    );
    server
        .send(
            Method::PUT,
            &format!("{held}/renew"),
            fixture.auth("project_owner"),
            Some(json!({
                "ttlSeconds": 900,
                "generation": ephemeral_generation("project_owner"),
            })),
            None,
        )
        .await
        .code(ErrorCode::EphemeralClockUnavailable);
    server
        .send(
            Method::GET,
            &format!("{held}/placement"),
            fixture.auth("project_owner"),
            None,
            None,
        )
        .await
        .code(ErrorCode::EphemeralClockUnavailable);
    server.stop().await;
}

#[tokio::test]
async fn permanent_cli_and_project_watch_use_the_same_resource_versions() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let directory = tempfile::tempdir().unwrap();
    let session = directory.path().join("session");
    let owner = f.auth("project_owner");
    let token = owner.0.as_deref().unwrap().strip_prefix("Bearer ").unwrap();
    private_test_file(
        &session,
        &json!({"token": token, "origin": server.base}).to_string(),
    );
    let filename = directory.path().join("spec.json");
    let org = f.org.to_string();
    let project = f.project.project_id.to_string();
    for kind in [
        PermanentKind::Vm,
        PermanentKind::Service,
        PermanentKind::Route,
    ] {
        let noun = kind.path().trim_end_matches('s');
        let mut spec = permanent_spec(kind);
        std::fs::write(&filename, json!(spec).to_string()).unwrap();
        let base = [
            "permanent",
            "--organisation",
            &org,
            "--project",
            &project,
            noun,
        ];
        let operation = Uuid::new_v4().to_string();
        let call = |tail: &[&str]| {
            base.iter()
                .copied()
                .chain(tail.iter().copied())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let chosen = Uuid::new_v4().to_string();
        let mut output = call(&["create", &chosen, "--spec", filename.to_str().unwrap()]);
        output.splice(0..0, ["--operation-id".into(), operation]);
        let created = cli(
            &server,
            &session,
            &output.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await;
        let replay = cli(
            &server,
            &session,
            &output.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await;
        assert_eq!(created, replay);
        assert_eq!(created["id"], chosen);
        let object = created["id"].as_str().unwrap();
        let list = call(&["list"]);
        let list = cli(
            &server,
            &session,
            &list.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await;
        assert_eq!(list["items"][0], created);
        let cursor = list["watchCursor"].as_str().unwrap();
        let show = call(&["show", object]);
        let mut shown = cli(
            &server,
            &session,
            &show.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await;
        if kind == PermanentKind::Service {
            let plain = server
                .send(
                    Method::GET,
                    &format!("{}/{}/{object}", f.project_path(), kind.path()),
                    f.auth("project_owner"),
                    None,
                    None,
                )
                .await;
            plain.assert_status(200);
            let tails = shown
                .as_object_mut()
                .unwrap()
                .remove("replicaOutput")
                .unwrap();
            let expected: Vec<_> = (0..spec.replica_count())
                .map(|replica| json!({"replica": replica, "state": "tail_gone"}))
                .collect();
            assert_eq!(tails, json!(expected));
            assert_eq!(shown, plain.json());

            // Placement is pending until control commits an image resolution outcome.
            let steps = shown
                .as_object_mut()
                .unwrap()
                .remove("replicaSteps")
                .unwrap();
            let steps = steps.as_array().unwrap();
            assert_eq!(steps.len(), usize::from(spec.replica_count()));
            for (replica, step) in steps.iter().enumerate() {
                assert_eq!(
                    step,
                    &json!({"replica":replica,"remotePlacement":{"state":"pending"}})
                );
            }
        }
        assert_eq!(shown, created);
        let stack = id(999).to_string();
        let adopt = call(&["adopt", object, "--version", "1", "--stack", &stack]);
        let managed = cli(
            &server,
            &session,
            &adopt.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await;
        assert_eq!(managed["managedBy"]["id"], stack);
        spec.name = "edited-fixture".into();
        std::fs::write(&filename, json!({"name": spec.name}).to_string()).unwrap();
        let edit = call(&[
            "edit",
            object,
            "--version",
            "2",
            "--spec",
            filename.to_str().unwrap(),
        ]);
        let edited = cli(
            &server,
            &session,
            &edit.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await;
        assert_eq!(edited["generation"], 2);
        assert_eq!(edited["drift"]["kind"], "direct");
        let watch = call(&["watch", "--cursor", cursor]);
        let event = cli(
            &server,
            &session,
            &watch.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await;
        assert_eq!(event["subject"]["id"], object);
        assert_eq!(event["resourceVersion"], 2);
        if kind == PermanentKind::Service {
            assert!(event["resource"].is_object());
            assert!(event["resource"].get("replicaOutput").is_none());
        }
        let release = call(&["release", object, "--version", "3"]);
        let direct = cli(
            &server,
            &session,
            &release.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await;
        assert!(direct["drift"].is_null());
        let version = if kind == PermanentKind::Service {
            let mut version = direct["version"].as_u64().unwrap();
            for replicas in [3, 1] {
                std::fs::write(
                    &filename,
                    json!({"workload":{"config":{"replicas":replicas}}}).to_string(),
                )
                .unwrap();
                let args = call(&[
                    "edit",
                    object,
                    "--version",
                    &version.to_string(),
                    "--spec",
                    filename.to_str().unwrap(),
                ]);
                let scaled = cli(
                    &server,
                    &session,
                    &args.iter().map(String::as_str).collect::<Vec<_>>(),
                )
                .await;
                assert_eq!(scaled["spec"]["workload"]["config"]["replicas"], replicas);
                assert_eq!(scaled["generation"], 2);
                assert_eq!(
                    scaled["conditions"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|entry| {
                            entry["type"] == "scaling_down"
                                && entry["reason"] == "replica_retirement_pending"
                        }),
                    replicas == 1
                );
                version = scaled["version"].as_u64().unwrap();
            }
            version
        } else {
            4
        };
        let delete = call(&["delete", object, "--version", &version.to_string()]);
        let deleted = cli(
            &server,
            &session,
            &delete.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await;
        assert_eq!(deleted["state"], "deleting");

        let path = format!("{}/{}/{object}", f.project_path(), kind.path());
        let foreign = f.auth("foreign_organisation_owner");
        let hidden = server.send(Method::GET, &path, foreign, None, None).await;
        let absent = server
            .send(
                Method::GET,
                &format!("{}/{}/{}", f.project_path(), kind.path(), id(444)),
                foreign,
                None,
                None,
            )
            .await;
        hidden.identical_missing(&absent);
    }
    server.stop().await;
}

#[tokio::test]
async fn permanent_partial_writes_require_versions_and_redact_write_only_receipts() {
    let mut f = Fixture::build().await;
    seed_permanent_matrix(&mut f, PermanentKind::Service).await;
    let server = f.serve().await;
    let path = format!("{}/services/{}", f.project_path(), id(995));
    let manage = format!("{path}/management");
    let owner = f.auth("project_owner");
    let key = f.auth("permanent_key");
    server
        .send(Method::GET, &path, key, None, None)
        .await
        .code(ErrorCode::NotFound);
    server
        .send(Method::DELETE, &path, owner, None, None)
        .await
        .code(ErrorCode::PreconditionRequired);
    server
        .send(
            Method::PUT,
            &manage,
            owner,
            Some(json!({"manager":{"kind":"direct"}})),
            None,
        )
        .await
        .code(ErrorCode::PreconditionRequired);
    let operation = id(4_000);
    let patch = Some(json!({"spec":{"workload":{"config":{"replicas":2}}}}));
    let edited = server
        .send_id(Method::PATCH, &path, key, patch.clone(), Some(1), operation)
        .await;
    edited.assert_status(200);
    assert_eq!(edited.json(), json!({"version":2}));
    assert_eq!(edited.headers["etag"], "\"2\"");
    let replay = server
        .send_id(Method::PATCH, &path, key, patch, Some(1), operation)
        .await;
    assert_eq!(replay.bytes, edited.bytes);
    let current = server
        .send(Method::GET, &path, owner, None, None)
        .await
        .json();
    assert_eq!(current["spec"]["name"], "fixture");
    assert_eq!(current["spec"]["workload"]["config"]["replicas"], 2);
    assert_eq!(
        current["spec"]["workload"]["config"]["containers"][0]["name"],
        "web"
    );
    let conditions = current["conditions"].as_array().unwrap();
    assert!(!conditions
        .iter()
        .any(|condition| condition["type"] == "reference_unresolved"));
    assert!(!conditions
        .iter()
        .any(|condition| condition["type"] == "placement_blocked"));
    assert_eq!(
        current["replicaSteps"],
        json!([
            {"replica":0,"remotePlacement":{"state":"pending"}},
            {"replica":1,"remotePlacement":{"state":"pending"}}
        ])
    );
    let conflict = server.send(Method::DELETE, &path, key, None, Some(1)).await;
    conflict.code(ErrorCode::VersionConflict);
    assert_eq!(conflict.headers["etag"], "\"2\"");
    let removing = server.send(Method::DELETE, &path, key, None, Some(2)).await;
    assert_eq!(removing.json(), json!({"version":3}));

    let vm_path = format!("{}/vms/{}", f.project_path(), id(496));
    let vm = permanent_spec(PermanentKind::Vm);
    let created = server
        .send(Method::PUT, &vm_path, key, Some(json!({"spec":vm})), None)
        .await;
    assert_eq!(created.json(), json!({"version":1}));
    let win = server.send(Method::PATCH, &vm_path, owner, Some(json!({
        "spec":{"workload":{"config":{"architecture":"x86_64","boot":{
            "platform":"windows","image":null,"installMedia":{"id":id(496)},"uefi":true,"vtpm":true
        }}}}
    })), Some(1)).await;
    win.assert_status(200);
    let intent = win.json();
    assert!(intent["spec"]["workload"]["config"]["boot"]
        .get("image")
        .is_none());
    assert_eq!(
        intent["spec"]["workload"]["config"]["resources"]["cpuMillicores"],
        100
    );
    server
        .send(
            Method::PATCH,
            &vm_path,
            owner,
            Some(json!({"spec":{"name":null}})),
            Some(2),
        )
        .await
        .code(ErrorCode::InvalidRequest);

    server.stop().await;
}

/// A submission or renewal that committed before the clock froze replays its
/// receipt under the same operation ID. Only new work waits for the clock.
#[tokio::test]
async fn ephemeral_api_replays_committed_work_while_the_clock_is_frozen() {
    let fixture = Fixture::build().await;
    seed_ephemeral_matrix(&fixture, "renewEphemeral").await;
    let store = Arc::new(ObservedStore::new(&fixture));
    store.clock.store(true, std::sync::atomic::Ordering::SeqCst);
    let server = Server::start_with(
        Arc::clone(&store),
        ListenConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            ..ListenConfig::default()
        },
    )
    .await;
    let auth = fixture.auth("project_owner");
    let held = format!(
        "{}/ephemeral-requests/{}",
        fixture.project_path(),
        ephemeral_request_id("project_owner")
    );
    let renew = format!("{held}/renew");
    let renewal = json!({
        "ttlSeconds": 900,
        "generation": ephemeral_generation("project_owner"),
    });
    let submit = format!("{}/ephemeral-requests/{}", fixture.project_path(), id(1013));
    let (renew_op, submit_op) = (id(1014), id(1015));

    // Both commit, and their responses are lost.
    let renewed = server
        .send_id(
            Method::PUT,
            &renew,
            auth,
            Some(renewal.clone()),
            None,
            renew_op,
        )
        .await;
    renewed.assert_status(200);
    let submitted = server
        .send_id(
            Method::PUT,
            &submit,
            auth,
            Some(relative_submission()),
            None,
            submit_op,
        )
        .await;
    submitted.assert_status(201);

    // The installation enters the clock freeze, and the client retries.
    store
        .clock
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let replayed = server
        .send_id(
            Method::PUT,
            &renew,
            auth,
            Some(renewal.clone()),
            None,
            renew_op,
        )
        .await;
    replayed.assert_status(200);
    assert_eq!(replayed.json(), renewed.json());
    let replayed = server
        .send_id(
            Method::PUT,
            &submit,
            auth,
            Some(relative_submission()),
            None,
            submit_op,
        )
        .await;
    replayed.assert_status(201);
    assert_eq!(replayed.json(), submitted.json());

    // The receipt also decides a conflicting reuse of the operation ID.
    let mut longer = renewal.clone();
    longer["ttlSeconds"] = json!(1_200);
    server
        .send_id(Method::PUT, &renew, auth, Some(longer), None, renew_op)
        .await
        .code(ErrorCode::OperationConflict);
    // New work under a new operation ID is refused until the clock returns.
    server
        .send(Method::PUT, &renew, auth, Some(renewal), None)
        .await
        .code(ErrorCode::EphemeralClockUnavailable);
    server
        .send(
            Method::PUT,
            &format!("{}/ephemeral-requests/{}", fixture.project_path(), id(1016)),
            auth,
            Some(relative_submission()),
            None,
        )
        .await
        .code(ErrorCode::EphemeralClockUnavailable);
    // A caller cannot read another principal's receipt.
    server
        .send_id(
            Method::PUT,
            &renew,
            fixture.auth("member"),
            Some(json!({
                "ttlSeconds": 900,
                "generation": ephemeral_generation("project_owner"),
            })),
            None,
            renew_op,
        )
        .await
        .code(ErrorCode::EphemeralClockUnavailable);
    server.stop().await;
}

#[tokio::test]
async fn service_read_shows_derived_placement_steps_to_project_readers() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let owner = f.auth("project_owner");
    let object_id = id(498);
    let path = format!("{}/services/{object_id}", f.project_path());
    let spec = permanent_spec(PermanentKind::Service);
    let replicas = spec.replica_count();
    server
        .send(Method::PUT, &path, owner, Some(json!({"spec":spec})), None)
        .await
        .assert_status(201);
    let blocked_condition = json!({
        "type":"placement_blocked","reason":"images_unresolved","message":"Replica 0"
    });
    let pending = json!({"state":"pending"});
    let blocked = json!({"state":"blocked","reason":"images_unresolved"});
    for step in [&pending, &blocked] {
        if step == &blocked {
            // Commit the resolver's failure through the same command used
            // by the reconciler, then check the read projection.
            assert!(matches!(
                proposal(
                    &f.s,
                    Actor::Internal,
                    Mutation::RemotePlacement {
                        controller: NodeActor {
                            node_id: f.node,
                            incarnation: 1
                        },
                        time: PlacementTime {
                            boot: id(499),
                            elapsed_nanos: 1
                        },
                        action: Box::new(RemotePlacement::ResolveImages {
                            object: Object {
                                collection: Collection::Permanent {
                                    project: f.project,
                                    resource_kind: PermanentKind::Service,
                                },
                                id: object_id,
                            },
                            generation: 1,
                            images: None,
                        }),
                    },
                    None,
                    time(),
                )
                .await,
                Applied::Resource(Resource::Permanent(_))
            ));
        }
        let expected: Vec<_> = (0..replicas)
            .map(|replica| json!({"replica":replica,"remotePlacement":step}))
            .collect();
        for actor in ["project_owner", "member", "viewer", "project_key"] {
            let shown = server
                .send(Method::GET, &path, f.auth(actor), None, None)
                .await
                .json();
            assert_eq!(shown["replicaSteps"], json!(expected), "{actor}");
            let conditions = shown["conditions"].as_array().unwrap();
            assert_eq!(conditions.contains(&blocked_condition), step == &blocked);
            assert!(!conditions
                .iter()
                .any(|condition| condition["reason"] == "resolver_pending"));
        }
    }
    // Pages carry the stored record, without the derived steps.
    let page = server
        .send(
            Method::GET,
            &format!("{}/services", f.project_path()),
            owner,
            None,
            None,
        )
        .await
        .json();
    assert!(page["items"][0].get("replicaSteps").is_none());
    assert!(!page["items"][0]["conditions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|condition| condition["type"] == "placement_blocked"));
    server
        .send(
            Method::GET,
            &path,
            f.auth("foreign_organisation_owner"),
            None,
            None,
        )
        .await
        .code(ErrorCode::NotFound);
    server.stop().await;
}

#[tokio::test]
async fn service_output_queries_share_project_scope_and_use_named_missing_state() {
    let fixture = Fixture::build().await;
    let server = fixture.serve().await;
    let path = format!("{}/services/{}", fixture.project_path(), id(498));
    let missing = format!("{}/services/{}", fixture.project_path(), id(499));
    let owner = fixture.auth("project_owner");
    let spec = serde_json::to_value(permanent_spec(PermanentKind::Service)).unwrap();
    let replicas = spec["workload"]["config"]["replicas"].as_u64().unwrap();
    let expected: Vec<_> = (0..replicas)
        .map(|replica| json!({"replica": replica, "state":"tail_gone"}))
        .collect();
    let created = server
        .send(Method::PUT, &path, owner, Some(json!({"spec": spec})), None)
        .await
        .json();
    assert!(created.get("replicaOutput").is_none());
    for query in ["", "?output=last_exit", "?output=running"] {
        for name in ["project_owner", "member", "viewer", "project_key"] {
            let resource = server
                .send(
                    Method::GET,
                    &format!("{path}{query}"),
                    fixture.auth(name),
                    None,
                    None,
                )
                .await
                .json();
            if query.is_empty() {
                assert!(resource.get("replicaOutput").is_none(), "{name}");
            } else {
                assert_eq!(resource["replicaOutput"], json!(expected), "{name}");
            }
        }
        for name in [
            "foreign_organisation_owner",
            "foreign_project_key",
            "key_lacking_action",
        ] {
            let auth = fixture.auth(name);
            let existing = server
                .send(Method::GET, &format!("{path}{query}"), auth, None, None)
                .await;
            let missing = server
                .send(Method::GET, &format!("{missing}{query}"), auth, None, None)
                .await;
            existing.identical_problem(&missing);
            assert_ne!(existing.status, 200);
        }
    }
    let page = server
        .send(
            Method::GET,
            &format!("{}/services", fixture.project_path()),
            owner,
            None,
            None,
        )
        .await
        .json();
    assert!(page["items"][0].get("replicaOutput").is_none());
    server.stop().await;
}

#[tokio::test]
async fn service_command_and_arguments_are_bounded_and_merge_patched() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let owner = f.auth("project_owner");
    let path = format!("{}/services/{}", f.project_path(), id(497));
    let mut spec = serde_json::to_value(permanent_spec(PermanentKind::Service)).unwrap();
    let container = "/workload/config/containers/0";
    for (command, args) in [
        (json!(["wget"]), json!([])),
        (json!([]), json!(["/bin/wget"])),
        (json!(["/bin/../wget"]), json!([])),
        (json!(["/bin/wget"]), json!(["nul\u{0}"])),
        (json!(["/bin/wget"]), json!(vec!["a"; 64])),
        (json!(["/bin/wget"]), json!(["x".repeat(4097)])),
        (json!(null), json!([])),
    ] {
        let mut refused = spec.clone();
        let target = refused.pointer_mut(container).unwrap();
        target["command"] = command;
        target["args"] = args;
        server
            .send(
                Method::PUT,
                &path,
                owner,
                Some(json!({"spec":refused})),
                None,
            )
            .await
            .code(ErrorCode::InvalidRequest);
    }
    let target = spec.pointer_mut(container).unwrap();
    target["command"] = json!(["/bin/wget"]);
    target["args"] = json!(["-q", "-O-", "http://svc.cnv:8080/"]);
    let created = server
        .send(Method::PUT, &path, owner, Some(json!({"spec":spec})), None)
        .await;
    created.assert_status(201);
    let shown = server
        .send(Method::GET, &path, owner, None, None)
        .await
        .json();
    let shown_container = shown["spec"].pointer(container).unwrap().clone();
    assert_eq!(shown_container["command"], json!(["/bin/wget"]));
    assert_eq!(shown["generation"], 1);
    // Containers is an array, so a merge patch replaces it whole and a null
    // inside it is not a removal.
    let patch = |container| json!({"spec":{"workload":{"config":{"containers":[container]}}}});
    let mut without = shown_container;
    without["command"] = json!(null);
    without["args"] = json!([]);
    server
        .send(
            Method::PATCH,
            &path,
            owner,
            Some(patch(without.clone())),
            Some(1),
        )
        .await
        .code(ErrorCode::InvalidRequest);
    without.as_object_mut().unwrap().remove("command");
    let edited = server
        .send(Method::PATCH, &path, owner, Some(patch(without)), Some(1))
        .await;
    edited.assert_status(200);
    let current = server
        .send(Method::GET, &path, owner, None, None)
        .await
        .json();
    let current_container = current["spec"].pointer(container).unwrap();
    assert!(current_container.get("command").is_none());
    assert_eq!(current_container["args"], json!([]));
    assert_eq!(current["generation"], 2);
    server.stop().await;
}

#[path = "http/reconcile.rs"]
mod reconcile_cases;

#[tokio::test]
async fn volume_http_replay_watch_and_missing_foreign_match() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let owner = f.auth("project_owner");
    let base = format!("{}/volumes", f.project_path());
    let path = format!("{base}/{}", id(6000));
    let operation = id(6001);
    let spec = json!({"sizeBytes":4096,"placement":{"kind":"scheduled"}});
    let created = server
        .send_id(
            Method::PUT,
            &path,
            owner,
            Some(spec.clone()),
            None,
            operation,
        )
        .await;
    created.assert_status(201);
    assert_eq!(created.headers["etag"], "\"1\"");
    let replay = server
        .send_id(Method::PUT, &path, owner, Some(spec), None, operation)
        .await;
    assert_eq!(created.bytes, replay.bytes);
    let page = server
        .send(Method::GET, &base, owner, None, None)
        .await
        .json();
    assert_eq!(page["items"][0], created.json());
    let mut watch = server.watch(&watch_path("project", &f), owner).await;
    assert_eq!(frame(&mut watch).await["type"], "checkpoint");

    let grow_id = id(6002);
    let grow = json!({"sizeBytes":8192});
    server
        .send(Method::PATCH, &path, owner, Some(grow.clone()), None)
        .await
        .code(ErrorCode::PreconditionRequired);
    server
        .send(
            Method::PATCH,
            &path,
            owner,
            Some(json!({"sizeBytes":1})),
            Some(1),
        )
        .await
        .code(ErrorCode::VolumeSizeInvalid);
    let grown = server
        .send_id(
            Method::PATCH,
            &path,
            owner,
            Some(grow.clone()),
            Some(1),
            grow_id,
        )
        .await;
    grown.assert_status(200);
    assert_eq!(grown.headers["etag"], "\"2\"");
    assert_eq!(grown.json()["generation"], 2);
    let viewer = f.auth("viewer");
    server
        .send(
            Method::PATCH,
            &path,
            viewer,
            Some(json!({"sizeBytes":12288})),
            Some(2),
        )
        .await
        .code(ErrorCode::Forbidden);
    server
        .send(Method::DELETE, &path, viewer, None, Some(2))
        .await
        .code(ErrorCode::Forbidden);
    let replay = server
        .send_id(Method::PATCH, &path, owner, Some(grow), Some(1), grow_id)
        .await;
    assert_eq!(grown.bytes, replay.bytes);
    server
        .send(
            Method::PATCH,
            &path,
            owner,
            Some(json!({"sizeBytes":4096})),
            Some(2),
        )
        .await
        .code(ErrorCode::VolumeShrink);
    let conflict = server
        .send(
            Method::PATCH,
            &path,
            owner,
            Some(json!({"sizeBytes":12288})),
            Some(1),
        )
        .await;
    conflict.code(ErrorCode::VersionConflict);
    assert_eq!(conflict.headers["etag"], "\"2\"");
    let event = frame(&mut watch).await;
    assert_eq!(event["subject"]["kind"], "volume");
    assert_eq!(event["resource"], grown.json());
    for name in [
        "copy",
        "dispatch",
        "node",
        "engineConsumer",
        "attachmentEpoch",
    ] {
        assert!(event["resource"].get(name).is_none());
    }
    let missing = format!("{base}/{}", id(6999));
    let foreign = f.auth("foreign_organisation_owner");
    for method in [Method::GET, Method::PATCH, Method::DELETE] {
        let body = (method == Method::PATCH).then(|| json!({"sizeBytes":8192}));
        let existing = server
            .send(method.clone(), &path, foreign, body.clone(), Some(2))
            .await;
        let absent = server.send(method, &missing, foreign, body, Some(2)).await;
        existing.code(ErrorCode::NotFound);
        assert_eq!(existing.bytes, absent.bytes);
    }
    let del = id(6003);
    for _ in 0..2 {
        server
            .send_id(Method::DELETE, &path, owner, None, Some(2), del)
            .await
            .assert_status(204);
    }
    assert_eq!(frame(&mut watch).await["type"], "delete");
    server
        .send(Method::GET, &path, owner, None, None)
        .await
        .code(ErrorCode::NotFound);
    let replicated = json!({"sizeBytes":4096,"placement":{"kind":"replicated","copies":2}});
    server
        .send(Method::PUT, &missing, owner, Some(replicated), None)
        .await
        .code(ErrorCode::VolumeTopologyUnsupported);
    drop(watch);
    server.stop().await;
}

#[tokio::test]
async fn volume_cli_uses_project_versions_and_watch() {
    let f = Fixture::build().await;
    let server = f.serve().await;
    let directory = tempfile::tempdir().unwrap();
    let session = directory.path().join("session");
    let token = f
        .auth("project_owner")
        .0
        .as_deref()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    private_test_file(
        &session,
        &json!({"token":token, "origin":server.base}).to_string(),
    );
    let filename = directory.path().join("volume.json");
    std::fs::write(
        &filename,
        json!({"sizeBytes":4096,"placement":{"kind":"scheduled"}}).to_string(),
    )
    .unwrap();
    let org = f.org.to_string();
    let project = f.project.project_id.to_string();
    let object = id(6020).to_string();
    let base = ["volume", "--organisation", &org, "--project", &project];
    let call = |tail: &[&str]| {
        base.iter()
            .copied()
            .chain(tail.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let invoke = |args: Vec<String>| {
        let session = &session;
        let server = &server;
        async move {
            cli(
                server,
                session,
                &args.iter().map(String::as_str).collect::<Vec<_>>(),
            )
            .await
        }
    };
    let created = invoke(call(&[
        "create",
        &object,
        "--spec",
        filename.to_str().unwrap(),
    ]))
    .await;
    assert_eq!(created["id"], object);
    assert_eq!(invoke(call(&["show", &object])).await, created);
    let list = invoke(call(&["list"])).await;
    assert_eq!(list["items"][0], created);
    let grown = invoke(call(&[
        "grow",
        &object,
        "--version",
        "1",
        "--size-bytes",
        "8192",
    ]))
    .await;
    assert_eq!(grown["version"], 2);
    let event = invoke(call(&[
        "watch",
        "--cursor",
        list["watchCursor"].as_str().unwrap(),
    ]))
    .await;
    assert_eq!(event["resource"], grown);
    let _ = invoke(call(&["delete", &object, "--version", "2"])).await;
    assert_eq!(invoke(call(&["list"])).await["items"], json!([]));
    server.stop().await;
}

async fn volume_matrix_node(f: &Fixture, node_id: Uuid) -> Node {
    let View::Resource(Resource::Node(node)) =
        f.s.read(Query {
            actor: Actor::Internal,
            at: time(),
            kind: QueryKind::LocalNode { node_id },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("missing volume fixture node");
    };
    node
}

async fn seed_volume_recovery(f: &Fixture, volumes: &[u128]) -> NodeActor {
    let local = volume_matrix_node(f, f.node).await;
    let control = NodeActor {
        node_id: f.node,
        incarnation: local.cluster.incarnation,
    };
    let ca = local.cluster.control_ca.expect("fixture control CA");
    let issuer = ControlCaIssuer {
        node_id: f.node,
        ca_fingerprint: ca.fingerprint().to_owned(),
    };
    let token = verifier(CredentialKind::Join, &credential(CredentialKind::Join));
    let roles = NodeRoles {
        control: false,
        host: [HostRole::Volume].into_iter().collect(),
    };
    proposal(
        &f.s,
        f.operator,
        Mutation::CreateJoinToken {
            id: id(9040),
            verifier: token,
            ttl_seconds: None,
            name: None,
            roles: Some(roles),
        },
        None,
        time(),
    )
    .await;
    let host = NodeActor {
        node_id: id(9041),
        incarnation: 1,
    };
    proposal(
        &f.s,
        Actor::Join(token),
        Mutation::EnrolNode {
            node_id: host.node_id,
            previous_incarnation: None,
            name: "Fixture volume host".into(),
            inventory: NodeInventory {
                disk: Some(DiskInventory {
                    total_bytes: 16384,
                    available_bytes: 16384,
                }),
                ..local.inventory
            },
            mesh_public_key: "volume-fixture-key".into(),
            enrolment_public_key: None,
            endpoints: vec![],
        },
        None,
        time(),
    )
    .await;
    let Applied::Resource(Resource::Node(active)) = proposal(
        &f.s,
        Actor::Node(control),
        Mutation::ActivateNode {
            node: host,
            certificate_fingerprint: "volume-fixture-cert".into(),
            certificate_issuer: issuer,
            control_ca: None,
        },
        None,
        time(),
    )
    .await
    else {
        panic!("host did not activate")
    };
    proposal(
        &f.s,
        f.operator,
        Mutation::ConfigureNode {
            node: host,
            name: None,
            roles: None,
            budgets: Some(NodeBudgets {
                volume_bytes: 16384,
                ..Default::default()
            }),
            tenancy: Some(NodeTenancy::Dedicated {
                organisation_id: f.org,
            }),
        },
        Some(active.version),
        time(),
    )
    .await;
    for &volume in volumes {
        let version = volume_matrix_node(f, host.node_id)
            .await
            .cluster
            .ledger_revision;
        proposal(
            &f.s,
            Actor::Node(control),
            Mutation::AllocateVolume {
                object: volume_object(f.project, id(volume)),
                copy_id: id(volume + 10_000),
                node: host,
                expected_ledger: version,
            },
            Some(1),
            time(),
        )
        .await;
    }
    host
}

async fn remove_volume_host(f: &Fixture, host: NodeActor) {
    let version = volume_matrix_node(f, host.node_id).await.version;
    assert_eq!(
        proposal(
            &f.s,
            f.operator,
            Mutation::RemoveNode {
                node: host,
                force: true
            },
            Some(version),
            time()
        )
        .await,
        Applied::Empty
    );
}

#[tokio::test]
async fn volume_operator_cli_recovers_and_discards_an_exact_copy() {
    let f = Fixture::build().await;
    let number = 9042;
    let object = volume_object(f.project, id(number));
    proposal(
        &f.s,
        session_actor(f.auth("project_owner")),
        Mutation::CreateVolume {
            object,
            spec: VolumeSpec {
                size_bytes: 4096,
                placement: VolumePlacement::Scheduled,
            },
        },
        None,
        time(),
    )
    .await;
    let host = seed_volume_recovery(&f, &[number]).await;
    let server = f.serve().await;
    let directory = tempfile::tempdir().unwrap();
    let session = directory.path().join("session");
    let token = f
        .auth("operator")
        .0
        .as_deref()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    private_test_file(
        &session,
        &json!({"token":token, "origin":server.base}).to_string(),
    );
    let org = f.org.to_string();
    let project = f.project.project_id.to_string();
    let volume_id = object.id.to_string();
    let copy_id = id(number + 10_000).to_string();
    let invoke = |tail: &[&str]| {
        let args = ["volume", "--organisation", &org, "--project", &project]
            .into_iter()
            .chain(tail.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let session = &session;
        let server = &server;
        async move {
            cli(
                server,
                session,
                &args.iter().map(String::as_str).collect::<Vec<_>>(),
            )
            .await
        }
    };
    let recovery = invoke(&["recovery", &volume_id]).await;
    assert_eq!(
        recovery,
        json!({"copyId":copy_id,"epoch":1,"stale":false,"held":false})
    );
    invoke(&[
        "clear-hold",
        &volume_id,
        "--copy-id",
        &copy_id,
        "--epoch",
        "1",
    ])
    .await;
    remove_volume_host(&f, host).await;
    assert_eq!(invoke(&["recovery", &volume_id]).await["stale"], true);
    invoke(&[
        "discard-copy",
        &volume_id,
        "--copy-id",
        &copy_id,
        "--epoch",
        "1",
    ])
    .await;
    let reply = server
        .send(
            Method::GET,
            &format!("{}/volumes/{volume_id}/recovery", f.project_path()),
            f.auth("operator"),
            None,
            None,
        )
        .await;
    reply.code(ErrorCode::NotFound);
    server.stop().await;
}
