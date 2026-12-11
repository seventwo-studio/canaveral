use super::*;

#[path = "capability_routes/lifecycle.rs"]
mod lifecycle;
#[path = "capability_routes/providers.rs"]
mod providers;
#[path = "capability_routes/rfb.rs"]
mod rfb;
#[path = "capability_routes/ssh.rs"]
mod ssh;
#[path = "capability_routes/ssh_fixture.rs"]
mod ssh_fixture;
use canaveral_agent_protocol as wire;
use canaveral_capability::{self as cap, conformance};
use canaverald::{
    router_with_connector, AgentConnection, ApiConfig, CapabilityCall, CapabilityFuture,
    ChangeSignal, TargetAdvertisement, TargetConnector,
};
use futures_util::SinkExt;
use std::num::NonZeroU64;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(8);
const STREAM_PROTOCOL: &str = "canaveral.capability.v1";
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Connector {
    workspace: PathBuf,
    exits: mpsc::UnboundedSender<ExitStatus>,
}

impl TargetConnector for Connector {
    fn connect(&self, target: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        Box::pin(async move {
            // The test-only agent serves a temporary directory that is not
            // the root of its own mount; the shipped binary refuses one.
            let cargo_test = std::env::current_exe().unwrap();
            let agent = cargo_test
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("canaveral-agent-unverified-test");
            assert!(
                agent.is_file(),
                "build the fixture with cargo build -p canaveral-agent --features \
                 unverified-workspace --bin canaveral-agent-unverified-test --locked"
            );
            let root = self.workspace.join(target.scope.lease_id.to_string());
            std::fs::create_dir_all(&root).unwrap();
            let mut child = tokio::process::Command::new(agent)
                .arg(root)
                .arg(rustix::process::getuid().as_raw().to_string())
                .arg(rustix::process::getgid().as_raw().to_string())
                .arg(target.scope.lease_id.to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut reader = child.stdout.take().unwrap();
            let writer = child.stdin.take().unwrap();
            let exits = self.exits.clone();
            tokio::spawn(async move {
                let status = child.wait().await.unwrap();
                let _ = exits.send(status);
            });
            let generation = NonZeroU64::new(
                reader
                    .read_u64()
                    .await
                    .map_err(|_| ErrorCode::CapabilityUnavailable)?,
            )
            .ok_or(ErrorCode::CapabilityUnavailable)?;
            Ok(AgentConnection {
                generation,
                reader: Box::new(reader),
                writer: Box::new(writer),
            })
        })
    }
}

fn connector(path: &Path) -> (Arc<Connector>, mpsc::UnboundedReceiver<ExitStatus>) {
    let (exits, status) = mpsc::unbounded_channel();
    (
        Arc::new(Connector {
            workspace: path.to_owned(),
            exits,
        }),
        status,
    )
}

struct CapabilityServer {
    server: Server,
    clock_stop: Option<oneshot::Sender<()>>,
    clock_task: Option<JoinHandle<()>>,
}

impl std::ops::Deref for CapabilityServer {
    type Target = Server;

    fn deref(&self) -> &Server {
        &self.server
    }
}

impl CapabilityServer {
    async fn stop_clock(&mut self) {
        if let Some(stop) = self.clock_stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.clock_task.take() {
            task.await.unwrap();
        }
    }

    async fn stop(mut self) {
        self.stop_clock().await;
        self.server.stop().await;
    }
}

async fn start(
    store: Arc<MemoryStore>,
    node_id: Uuid,
    connector: Arc<dyn TargetConnector>,
    changes: ChangeSignal,
) -> CapabilityServer {
    start_with_store(store, node_id, connector, changes, Limits::default()).await
}

async fn start_with_store<S: Store + 'static>(
    store: Arc<S>,
    node_id: Uuid,
    connector: Arc<dyn TargetConnector>,
    changes: ChangeSignal,
    limits: Limits,
) -> CapabilityServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let config = ApiConfig {
        origin: base.clone(),
        secure: false,
        dashboard: None,
        limits,
        change_signal: changes,
    };
    let (stopping, signals) = watch::channel(());
    let app = router_with_connector(
        store.clone(),
        config,
        NodeActor {
            node_id,
            incarnation: 1,
        },
        connector,
        signals,
    )
    .await
    .unwrap();
    let (shutdown, stop) = oneshot::channel();
    let task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = stop.await;
                stopping.send_replace(());
            })
            .await
            .unwrap();
    });
    keep_clock(
        Server {
            base,
            client: Client::builder().no_proxy().timeout(WAIT).build().unwrap(),
            shutdown: Some(shutdown),
            task,
        },
        store,
    )
    .await
}

async fn keep_clock<S: Store + 'static>(server: Server, store: Arc<S>) -> CapabilityServer {
    advance_clock(&*store).await;
    let (clock_stop, mut stop_clock) = oneshot::channel();
    let clock_task = tokio::spawn(async move {
        let cadence = Duration::from_secs(1);
        let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + cadence, cadence);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = &mut stop_clock => break,
                _ = ticks.tick() => advance_clock(&*store).await,
            }
        }
    });
    CapabilityServer {
        server,
        clock_stop: Some(clock_stop),
        clock_task: Some(clock_task),
    }
}

async fn reserve(f: &Fixture, request: u128, lease: u128, cpu: u64) -> (String, EphemeralLease) {
    submit_lease(f, id(request), cpu).await;
    ready_lease(f, id(request), id(lease)).await
}

async fn submit_lease(f: &Fixture, request_id: Uuid, cpu: u64) {
    let key = Actor::ProjectKey(verifier(CredentialKind::ProjectKey, &f.key));
    let mut spec = ephemeral_spec();
    spec.resources.cpu_millicores = cpu;
    proposal(
        &f.s,
        key,
        Mutation::SubmitEphemeral {
            project: f.project,
            request_id,
            spec,
        },
        None,
        time(),
    )
    .await;
}

async fn ready_lease(f: &Fixture, request_id: Uuid, lease_id: Uuid) -> (String, EphemeralLease) {
    let node = NodeActor {
        node_id: f.node,
        incarnation: 1,
    };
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
        panic!("no candidate for fixture lease")
    };
    assert_eq!(expected.request_id, request_id);
    let generation = expected.generation;
    proposal(
        &f.s,
        Actor::Node(node),
        Mutation::AdmitEphemeral { expected, lease_id },
        None,
        time(),
    )
    .await;
    let Applied::Resource(Resource::Ephemeral(ready)) = proposal(
        &f.s,
        Actor::Node(node),
        Mutation::ReadyEphemeral {
            project: f.project,
            request_id,
            generation,
            lease_id,
        },
        None,
        time(),
    )
    .await
    else {
        panic!("fixture lease did not become ready")
    };
    assert_eq!(ready.state, EphemeralState::Ready);
    (
        format!(
            "{}/ephemeral-requests/{request_id}/leases/{lease_id}",
            f.project_path()
        ),
        ready.lease.unwrap(),
    )
}

/// A lease-key claim names the generation of the request on its path.
async fn claim_body(f: &Fixture, lease_path: &str) -> Value {
    let request_id = lease_path
        .split("/ephemeral-requests/")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .and_then(|id| Uuid::parse_str(id).ok())
        .unwrap();
    generation_body(f, request_id).await
}

/// The body that names a request's current generation.
async fn generation_body(f: &Fixture, request_id: Uuid) -> Value {
    let View::Resource(Resource::Ephemeral(request)) =
        f.s.read(Query {
            actor: Actor::ProjectKey(verifier(CredentialKind::ProjectKey, &f.key)),
            at: time(),
            kind: QueryKind::Get(Subject::Object(Object {
                collection: Collection::Ephemeral { project: f.project },
                id: request_id,
            })),
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("no request {request_id}")
    };
    json!({ "generation": request.generation })
}

async fn claim(server: &Server, f: &Fixture, lease_path: &str) -> Auth {
    claim_as(server, f, lease_path, f.auth("project_key")).await
}

async fn claim_as(server: &Server, f: &Fixture, lease_path: &str, owner: &Auth) -> Auth {
    let path = format!("{lease_path}/key");
    let operation = Uuid::new_v4();
    let issued = server
        .send_id(
            Method::PUT,
            &path,
            owner,
            Some(claim_body(f, lease_path).await),
            None,
            operation,
        )
        .await;
    issued.assert_status(201);
    assert_eq!(issued.headers["cache-control"], "no-store");
    let token = issued.json()["leaseKey"].as_str().unwrap().to_owned();
    server
        .send(
            Method::PUT,
            &path,
            owner,
            Some(claim_body(f, lease_path).await),
            None,
        )
        .await
        .code(ErrorCode::LeaseKeyAlreadyIssued);
    Auth(Some(format!("LeaseKey {token}")))
}

async fn ws(server: &Server, base: &str, auth: &Auth) -> Socket {
    ws_protocol(server, base, auth, STREAM_PROTOCOL)
        .await
        .unwrap()
}

async fn ws_protocol(
    server: &Server,
    base: &str,
    auth: &Auth,
    protocol: &str,
) -> Result<Socket, tokio_tungstenite::tungstenite::Error> {
    let path = format!("{base}/capability-stream");
    let mut request = format!(
        "ws{}/api/v1{path}",
        server.base.strip_prefix("http").unwrap()
    )
    .into_client_request()
    .unwrap();
    request
        .headers_mut()
        .insert("authorization", auth.0.as_ref().unwrap().parse().unwrap());
    request
        .headers_mut()
        .insert("sec-websocket-protocol", protocol.parse().unwrap());
    let (socket, response) = timeout(WAIT, connect_async(request)).await.unwrap()?;
    assert_eq!(
        response.headers().get("sec-websocket-protocol").unwrap(),
        protocol
    );
    Reply {
        status: 101,
        headers: response.headers().clone(),
        bytes: Vec::new(),
    }
    .validate(&Method::GET, &path);
    Ok(socket)
}

async fn ws_frame(socket: &mut Socket) -> Value {
    let Some(Ok(Message::Text(frame))) = timeout(WAIT, socket.next()).await.unwrap() else {
        panic!("capability socket did not deliver a JSON frame");
    };
    let frame = serde_json::from_str(&frame).unwrap();
    check_schema(
        "capability socket".into(),
        &json!({"$ref": "#/components/schemas/CapabilityFrame"}),
        &frame,
    );
    frame
}

async fn target(server: &Server, path: &str, key: &Auth) -> TargetAdvertisement {
    let result = server
        .send(
            Method::GET,
            &format!("{path}/capabilities"),
            key,
            None,
            None,
        )
        .await;
    result.assert_status(200);
    serde_json::from_slice(&result.bytes).unwrap()
}

struct Harness<'a> {
    server: &'a Server,
    base: String,
    key: Auth,
    ad: TargetAdvertisement,
    socket: Option<Socket>,
}

impl<'a> Harness<'a> {
    async fn new(server: &'a Server, base: String, key: Auth) -> Self {
        let ad = target(server, &base, &key).await;
        Self {
            server,
            base,
            key,
            ad,
            socket: None,
        }
    }

    async fn socket_call(&mut self, call: CapabilityCall) -> cap::Reply {
        if self.socket.is_none() {
            self.socket = Some(ws(self.server, &self.base, &self.key).await);
        }
        let socket = self.socket.as_mut().unwrap();
        socket
            .send(Message::Text(serde_json::to_string(&call).unwrap().into()))
            .await
            .unwrap();
        let reply = ws_frame(socket).await;
        if reply["type"] == "result" {
            cap::Reply::Ok(reply["value"].clone())
        } else {
            cap::Reply::Error(client_error(reply["problem"]["code"].clone()))
        }
    }

    async fn change_socket(&mut self) {
        if let Some(mut socket) = self.socket.take() {
            socket.close(None).await.unwrap();
        }
    }

    async fn invoke<T: serde::de::DeserializeOwned>(
        &mut self,
        op: cap::Operation,
        mutation: Option<u64>,
        args: impl serde::Serialize,
    ) -> cap::Result<T> {
        conformance::Harness::call(self, cap::Request::new(op, mutation, args).unwrap())
            .await
            .decode()
    }
}

impl conformance::Harness for Harness<'_> {
    fn advertisement(&self) -> &cap::Advertisement {
        &self.ad.advertisement
    }

    async fn call(&mut self, request: cap::Request) -> cap::Reply {
        use cap::Operation::*;
        let operation = request.operation;
        let call = CapabilityCall {
            channel: self.ad.channel,
            request,
        };
        if matches!(
            operation,
            FilesUpload
                | FilesDownload
                | TerminalAttach
                | TerminalReconnect
                | TerminalWrite
                | CommandsInspect
        ) {
            return self.socket_call(call).await;
        }
        let serialized = serde_json::to_value(operation).unwrap();
        let operation = if operation == FilesMkdir {
            "files.write"
        } else {
            serialized.as_str().unwrap()
        };
        let response = self
            .server
            .send(
                Method::PUT,
                &format!("{}/capabilities/{operation}", self.base),
                &self.key,
                Some(json!(call)),
                None,
            )
            .await;
        let result = response.json();
        if response.status == 200 {
            cap::Reply::Ok(result)
        } else {
            cap::Reply::Error(client_error(result["code"].clone()))
        }
    }

    async fn progress(&mut self) {
        tokio::task::yield_now().await;
    }

    /// An API caller holds no wire reservation: a stream-backed call over
    /// HTTP reserves nothing on the caller's side, so there is none to keep.
    fn stream_reserved(&self, _stream: u64) -> bool {
        false
    }
}

fn process(program: &str, args: &[&str]) -> cap::Process {
    cap::Process {
        program: program.into(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        env: Default::default(),
        cwd: String::new(),
        stdin: cap::Bytes::default(),
        timeout_ms: 20_000,
    }
}

#[tokio::test]
async fn api_conformance_against_child_agent() {
    api_conformance(false).await;
}

#[tokio::test]
async fn api_conformance_against_host_provider() {
    api_conformance(true).await;
}

async fn api_conformance(host: bool) {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let root = tempfile::tempdir().unwrap();
    let (connector, mut exits) = connector(root.path());
    let connector: Arc<dyn TargetConnector> = if host {
        providers::HostConnector::new(connector)
    } else {
        connector
    };
    let server = start(f.s.clone(), f.node, connector, ChangeSignal::default()).await;

    let (path, _) = reserve(&f, 990, 991, 1).await;
    let key = claim(&server, &f, &path).await;
    let mut files = Harness::new(&server, path, key).await;
    // The shared files suite runs its directory checks only where mkdir is
    // advertised, so the agent-backed route must advertise it.
    assert!(files.ad.advertisement.supports(cap::Operation::FilesMkdir));
    timeout(WAIT, conformance::files(&mut files)).await.unwrap();
    timeout(WAIT, conformance::unsupported(&mut files))
        .await
        .unwrap();
    files.change_socket().await;

    let (path, _) = reserve(&f, 992, 993, 1).await;
    let key = claim(&server, &f, &path).await;
    let mut jobs = Harness::new(&server, path, key).await;
    timeout(
        WAIT,
        conformance::processes(
            &mut jobs,
            process("/bin/echo", &["literal ; arguments"]),
            process("/bin/cat", &["/dev/zero"]),
            process("/bin/cat", &[]),
        ),
    )
    .await
    .unwrap();
    jobs.change_socket().await;

    let (path, _) = reserve(&f, 994, 995, 1).await;
    let key = claim(&server, &f, &path).await;
    let mut h = Harness::new(&server, path, key).await;
    let child: cap::CommandId = h
        .invoke(
            cap::Operation::CommandsRun,
            Some(1),
            process("/bin/sh", &["-c", "echo $$; exec /bin/sleep 600"]),
        )
        .await
        .unwrap();
    let pid = timeout(WAIT, async {
        loop {
            let status: cap::CommandStatus = h
                .invoke(
                    cap::Operation::CommandsInspect,
                    None,
                    cap::Inspect {
                        command: child.command,
                        stdout: 0,
                        stderr: 0,
                    },
                )
                .await
                .unwrap();
            let text = std::str::from_utf8(status.stdout.data.as_slice()).unwrap();
            if let Some((pid, _)) = text.split_once('\n') {
                break rustix::process::Pid::from_raw(pid.parse().unwrap()).unwrap();
            }
        }
    })
    .await
    .unwrap();
    assert!(rustix::process::test_kill_process(pid).is_ok());
    let _: cap::Empty = h
        .invoke(cap::Operation::CommandsCancel, Some(2), child)
        .await
        .unwrap();
    // Cancel signals at once; the agent collects the leader on a later tick.
    timeout(WAIT, async {
        while rustix::process::test_kill_process(pid).is_ok() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the cancelled process was not collected");
    h.change_socket().await;
    timeout(WAIT, server.stop()).await.unwrap();
    for _ in 0..3 {
        assert!(timeout(WAIT, exits.recv())
            .await
            .unwrap()
            .unwrap()
            .success());
    }
}

#[tokio::test]
async fn lease_keys_are_one_time_and_conceal_other_scopes() {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (path, first) = reserve(&f, 970, 971, 1).await;
    let (second, _) = reserve(&f, 972, 973, 1).await;
    let mut server = keep_clock(f.serve().await, f.s.clone()).await;
    server
        .send(Method::GET, "/installation", f.auth("operator"), None, None)
        .await
        .assert_status(200);
    // The production router is started by the server task. Establish
    // progress after its initial sample before exercising the key routes.
    advance_clock(&*f.s).await;
    let ad = format!("{path}/capabilities");
    let issue_path = format!("{path}/key");
    server
        .send(
            Method::PUT,
            &issue_path,
            f.auth("project_owner"),
            Some(claim_body(&f, &path).await),
            None,
        )
        .await
        .code(ErrorCode::NotFound);
    let key = claim(&server, &f, &path).await;
    let missing = server
        .send(Method::GET, &ad, &Auth::default(), None, None)
        .await;
    let project_key = Auth::key(&f.key);
    server
        .send(
            Method::PUT,
            &format!("{path}/capabilities/files.stat"),
            &project_key,
            Some(json!(stat(Uuid::new_v4()))),
            None,
        )
        .await
        .identical_missing(&missing);
    let stream = format!("{path}/capability-stream");
    let upgrade = server
        .request(Method::GET, &stream, &project_key)
        .header("Connection", "upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Sec-WebSocket-Protocol", STREAM_PROTOCOL);
    server
        .checked(upgrade, Method::GET, &stream)
        .await
        .identical_missing(&missing);
    for auth in [
        Auth::key(&f.key),
        f.auth("project_owner").clone(),
        Auth(Some(format!(
            "LeaseKey {}",
            credential(CredentialKind::LeaseKey)
        ))),
    ] {
        server
            .send(Method::GET, &ad, &auth, None, None)
            .await
            .identical_missing(&missing);
    }
    for other in [
        second,
        path.replace(&f.org.to_string(), &f.foreign_org.to_string()),
        path.replace(&first.id.to_string(), &id(969).to_string()),
    ] {
        server
            .send(
                Method::GET,
                &format!("{other}/capabilities"),
                &key,
                None,
                None,
            )
            .await
            .identical_missing(&missing);
    }
    server
        .send(Method::GET, &ad, &key, None, None)
        .await
        .code(ErrorCode::CapabilityUnavailable);
    let root = tempfile::tempdir().unwrap();
    server.stop_clock().await;
    let without_clock = Server::start_with(
        Arc::new(ObservedStore::new(&f)),
        ListenConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            ..ListenConfig::default()
        },
    )
    .await;
    without_clock
        .send(Method::GET, &ad, &key, None, None)
        .await
        .code(ErrorCode::EphemeralClockUnavailable);
    without_clock.stop().await;
    let (fixture_connector, mut exits) = connector(root.path());
    let remote = start(
        f.s.clone(),
        id(979),
        fixture_connector,
        ChangeSignal::default(),
    )
    .await;
    remote
        .send(Method::GET, &ad, &key, None, None)
        .await
        .code(ErrorCode::CapabilityRemote);
    let request = remote
        .request(Method::GET, &stream, &key)
        .header("Connection", "upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Sec-WebSocket-Protocol", STREAM_PROTOCOL);
    remote
        .checked(request, Method::GET, &stream)
        .await
        .code(ErrorCode::CapabilityRemote);
    timeout(WAIT, remote.stop()).await.unwrap();
    assert!(exits.try_recv().is_err());
    server
        .send(
            Method::PUT,
            &format!(
                "{}/ephemeral-requests/{}/release",
                f.project_path(),
                id(970)
            ),
            &Auth::key(&f.key),
            Some(generation_body(&f, id(970)).await),
            None,
        )
        .await
        .assert_status(200);
    server
        .send(Method::GET, &ad, &key, None, None)
        .await
        .identical_missing(&missing);
    server.stop().await;
}

#[tokio::test]
async fn interrupted_transfer_and_terminal_resume_and_restart() {
    use cap::Operation::*;
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (path, _) = reserve(&f, 900, 901, 1).await;
    let root = tempfile::tempdir().unwrap();
    let (connector, mut exits) = connector(root.path());
    let server = start(
        f.s.clone(),
        f.node,
        connector.clone(),
        ChangeSignal::default(),
    )
    .await;
    let key = claim(&server, &f, &path).await;
    let mut h = Harness::new(&server, path.clone(), key.clone()).await;
    let data = b"leased bytes";
    let p: cap::TransferPosition = h
        .invoke(
            FilesUpload,
            Some(1),
            cap::Upload::Begin(cap::UploadBegin {
                path: "transfer".into(),
                manifest: cap::Manifest::of(data),
                replace: false,
                mode: 0o600,
            }),
        )
        .await
        .unwrap();
    let chunk = |offset, bytes: &[u8]| {
        cap::Upload::Chunk(cap::UploadChunk {
            transfer: p.transfer,
            offset,
            data: cap::Bytes::new(bytes.to_vec()).unwrap(),
        })
    };
    let _: cap::TransferPosition = h
        .invoke(FilesUpload, Some(2), chunk(0, &data[..4]))
        .await
        .unwrap();
    let terminal: cap::TerminalId = h
        .invoke(
            TerminalOpen,
            Some(3),
            cap::TerminalOpen {
                process: cap::Process {
                    timeout_ms: 60_000,
                    ..process("/bin/cat", &[])
                },
                rows: 24,
                cols: 80,
            },
        )
        .await
        .unwrap();
    let cursor = cap::TerminalRead {
        session: terminal.session,
        cursor: 0,
    };
    let _: cap::TerminalOutput = h.invoke(TerminalAttach, None, &cursor).await.unwrap();
    let _: cap::Written = h
        .invoke(
            TerminalWrite,
            Some(4),
            cap::TerminalWrite {
                session: terminal.session,
                data: cap::Bytes::new(b"proof\n".to_vec()).unwrap(),
            },
        )
        .await
        .unwrap();
    let proof = timeout(WAIT, async {
        loop {
            let reply: cap::TerminalOutput = h.invoke(TerminalAttach, None, &cursor).await.unwrap();
            if reply
                .output
                .data
                .as_slice()
                .windows(5)
                .any(|bytes| bytes == b"proof")
            {
                break reply.output.data;
            }
        }
    })
    .await
    .unwrap();
    h.change_socket().await;
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    for second in 1..=31 {
        heartbeat.tick().await;
        if second % 10 == 1 {
            assert_eq!(target(&server, &path, &key).await.channel, h.ad.channel);
        }
    }
    let reconnect: cap::TerminalOutput =
        h.invoke(TerminalReconnect, Some(5), &cursor).await.unwrap();
    assert!(reconnect
        .output
        .data
        .as_slice()
        .starts_with(proof.as_slice()));
    assert_eq!(
        h.invoke(TerminalReconnect, Some(5), &cursor).await,
        Ok(reconnect)
    );
    let status: cap::TransferPosition = h
        .invoke(
            FilesUpload,
            None,
            cap::Upload::Status(cap::TransferId {
                transfer: p.transfer,
            }),
        )
        .await
        .unwrap();
    assert_eq!(status.offset, 4);
    let _: cap::TransferPosition = h
        .invoke(FilesUpload, Some(6), chunk(status.offset, &data[4..]))
        .await
        .unwrap();
    let _: cap::TransferPosition = h
        .invoke(
            FilesUpload,
            Some(7),
            cap::Upload::Finish(cap::TransferId {
                transfer: p.transfer,
            }),
        )
        .await
        .unwrap();
    let opened: cap::DownloadReady = h
        .invoke(
            FilesDownload,
            Some(8),
            cap::Download::Open(cap::DownloadOpen {
                path: "transfer".into(),
            }),
        )
        .await
        .unwrap();
    let read = |offset, limit| {
        cap::Download::Read(cap::DownloadRead {
            transfer: opened.transfer,
            offset,
            limit,
        })
    };
    let first: cap::ByteRange = h.invoke(FilesDownload, None, read(0, 4)).await.unwrap();
    h.change_socket().await;
    let rest: cap::ByteRange = h
        .invoke(
            FilesDownload,
            None,
            read(first.data.as_slice().len() as u64, 32),
        )
        .await
        .unwrap();
    assert_eq!([first.data.as_slice(), rest.data.as_slice()].concat(), data);
    let _: cap::Empty = h.invoke(TerminalClose, Some(9), terminal).await.unwrap();
    h.change_socket().await;

    let old_channel = h.ad.channel;
    timeout(WAIT, server.stop()).await.unwrap();
    assert!(timeout(WAIT, exits.recv())
        .await
        .unwrap()
        .unwrap()
        .success());
    let restarted = start(f.s.clone(), f.node, connector, ChangeSignal::default()).await;
    let ad = target(&restarted, &path, &key).await;
    assert_ne!(ad.channel, old_channel);
    let call = CapabilityCall {
        channel: old_channel,
        request: cap::Request::new(
            FilesDelete,
            Some(10),
            cap::Path {
                path: "transfer".into(),
            },
        )
        .unwrap(),
    };
    restarted
        .send(
            Method::PUT,
            &format!("{path}/capabilities/files.delete"),
            &key,
            Some(json!(call)),
            None,
        )
        .await
        .code(ErrorCode::CapabilityChannelLost);
    timeout(WAIT, restarted.stop()).await.unwrap();
    assert!(timeout(WAIT, exits.recv())
        .await
        .unwrap()
        .unwrap()
        .success());
}

struct FixturePeer {
    ready: mpsc::UnboundedSender<Uuid>,
    requested: mpsc::UnboundedSender<Uuid>,
    oversized: Option<Uuid>,
    tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl TargetConnector for FixturePeer {
    fn connect(&self, target: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        Box::pin(async move {
            let lease_id = target.scope.lease_id;
            let (node, peer) = tokio::io::duplex(8192);
            let (reader, writer) = tokio::io::split(node);
            let (mut input, mut output) = tokio::io::split(peer);
            let (ready, requested) = (self.ready.clone(), self.requested.clone());
            let oversized = self.oversized == Some(lease_id);
            let worker = tokio::spawn(async move {
                let wire::Message::Hello { binding, .. } =
                    wire::receive(&mut input, WAIT).await.unwrap()
                else {
                    panic!("expected hello");
                };
                assert_eq!(binding.target, lease_id);
                wire::send(
                    &mut output,
                    &wire::Message::Ready {
                        version: wire::VERSION,
                        binding,
                        advertisement: cap::Advertisement {
                            managed_staging: false,
                            version: cap::VERSION,
                            limits: cap::Limits::default(),
                            operations: vec![cap::Operation::FilesStat],
                        },
                    },
                    WAIT,
                )
                .await
                .unwrap();
                let _ = ready.send(lease_id);
                let wire::Message::Request { .. } = wire::receive(&mut input, WAIT).await.unwrap()
                else {
                    panic!("expected a request");
                };
                let _ = requested.send(lease_id);
                if oversized {
                    output
                        .write_u32(wire::MAX_FRAME_BYTES as u32 + 1)
                        .await
                        .unwrap();
                }
                // EOF proves the host retired the channel for both faults and revocation.
                assert_eq!(
                    timeout(WAIT, input.read(&mut [0])).await.unwrap().unwrap(),
                    0
                );
            });
            self.tasks.lock().unwrap().push(worker);
            Ok(AgentConnection {
                generation: NonZeroU64::MIN,
                reader: Box::new(reader),
                writer: Box::new(writer),
            })
        })
    }
}

fn stat(channel: Uuid) -> CapabilityCall {
    CapabilityCall {
        channel,
        request: cap::Request::new(
            cap::Operation::FilesStat,
            None,
            cap::Path {
                path: "transfer".into(),
            },
        )
        .unwrap(),
    }
}

#[derive(Clone, Copy, Debug)]
enum End {
    Release,
    Expire,
    Preempt,
    DisableOrganisation,
    ReleaseAndDisableOrganisation,
    StopClock,
    RemoveMember,
    DowngradeMember,
    DeleteProjectKey,
}

const LEASE_ENDS: [End; 6] = [
    End::Release,
    End::Expire,
    End::Preempt,
    End::DisableOrganisation,
    End::ReleaseAndDisableOrganisation,
    End::StopClock,
];

#[tokio::test]
async fn in_flight_streams_end_on_release_expiry_and_preemption() {
    inflight_revocations(false, &LEASE_ENDS).await;
}

#[tokio::test]
async fn host_in_flight_streams_end_on_release_expiry_and_preemption() {
    inflight_revocations(true, &LEASE_ENDS).await;
}

#[tokio::test]
async fn lease_keys_and_open_sessions_follow_current_owner_access() {
    let ends = [
        End::RemoveMember,
        End::DowngradeMember,
        End::DeleteProjectKey,
    ];
    inflight_revocations(false, &ends).await;
    inflight_revocations(true, &ends).await;
}

async fn inflight_revocations(host: bool, ends: &[End]) {
    for (index, &end) in ends.iter().enumerate() {
        eprintln!("lease revocation fixture {index} {end:?}");
        let f = Fixture::build().await;
        seed_ephemeral_matrix(&f, "submitEphemeral").await;
        let (ready, mut ready_events) = mpsc::unbounded_channel();
        let (requested, mut requests) = mpsc::unbounded_channel();
        let changes = ChangeSignal::default();
        let tasks = Arc::new(Mutex::new(Vec::new()));
        let connector: Arc<dyn TargetConnector> = if host {
            providers::blocked(ready, requested, tasks.clone())
        } else {
            Arc::new(FixturePeer {
                ready,
                requested,
                oversized: None,
                tasks: tasks.clone(),
            })
        };
        let mut server = start(f.s.clone(), f.node, connector, changes.clone()).await;
        let (base, lease, owner) = if matches!(end, End::RemoveMember | End::DowngradeMember) {
            let member = f.auth("member");
            server
                .send(
                    Method::PUT,
                    &format!("{}/ephemeral-requests/{}", f.project_path(), id(950)),
                    member,
                    Some(relative_submission()),
                    None,
                )
                .await
                .assert_status(201);
            let (base, lease) = ready_lease(&f, id(950), id(951)).await;
            (base, lease, member)
        } else {
            let (base, lease) = reserve(&f, 950, 951, 10).await;
            (base, lease, f.auth("project_key"))
        };
        let key = claim_as(&server, &f, &base, owner).await;
        let advertisement = target(&server, &base, &key).await;
        assert_eq!(
            timeout(WAIT, ready_events.recv()).await.unwrap(),
            Some(lease.id)
        );
        let mut socket = ws(&server, &base, &key).await;
        socket
            .send(Message::Text(
                serde_json::to_string(&stat(advertisement.channel))
                    .unwrap()
                    .into(),
            ))
            .await
            .unwrap();
        assert_eq!(
            timeout(WAIT, requests.recv()).await.unwrap(),
            Some(lease.id)
        );

        revoke(end, &f, &mut server, &lease, 950).await;
        let response = ws_frame(&mut socket).await;
        let (error, close, admission) = if matches!(end, End::StopClock) {
            (
                ErrorCode::EphemeralClockUnavailable,
                1013,
                ErrorCode::EphemeralClockUnavailable,
            )
        } else {
            (ErrorCode::CapabilityLeaseEnded, 4410, ErrorCode::NotFound)
        };
        assert_eq!(response["problem"]["code"], error.code());
        assert!(matches!(timeout(WAIT, socket.next()).await.unwrap(),
            Some(Ok(Message::Close(Some(frame)))) if u16::from(frame.code) == close));
        let path = format!("{base}/capabilities");
        let advertisement = server.send(Method::GET, &path, &key, None, None).await;
        advertisement.code(admission);
        if matches!(
            end,
            End::RemoveMember | End::DowngradeMember | End::DeleteProjectKey
        ) {
            let missing = server
                .send(Method::GET, &path, &Auth::default(), None, None)
                .await;
            advertisement.identical_missing(&missing);
            server
                .send(
                    Method::PUT,
                    &format!("{path}/files.stat"),
                    &key,
                    Some(json!(stat(Uuid::new_v4()))),
                    None,
                )
                .await
                .identical_missing(&missing);
            assert!(matches!(
                ws_protocol(&server, &base, &key, STREAM_PROTOCOL).await,
                Err(tokio_tungstenite::tungstenite::Error::Http(reply))
                    if reply.status().as_u16() == 404
            ));
        }
        join_peers(&tasks).await;
        timeout(WAIT, server.stop()).await.unwrap();
    }
}

async fn revoke(
    end: End,
    f: &Fixture,
    server: &mut CapabilityServer,
    lease: &EphemeralLease,
    request: u128,
) {
    match end {
        End::Release => {
            let path = format!(
                "{}/ephemeral-requests/{}/release",
                f.project_path(),
                id(request)
            );
            server
                .send(
                    Method::PUT,
                    &path,
                    &Auth::key(&f.key),
                    Some(generation_body(f, id(request)).await),
                    None,
                )
                .await
                .assert_status(200);
        }
        End::Expire => {
            canaveral_domain::testing::tick_to(&*f.s, lease.deadline).await;
            // Deliberately omit the API change signal.
        }
        End::Preempt => {
            let mut spec = ephemeral_spec();
            spec.priority = 7;
            let actor = Actor::ProjectKey(verifier(CredentialKind::ProjectKey, &f.key));
            proposal(
                &f.s,
                actor,
                Mutation::SubmitEphemeral {
                    project: f.project,
                    request_id: id(952),
                    spec,
                },
                None,
                time(),
            )
            .await;
            let generation = generation_body(f, id(952)).await["generation"]
                .as_u64()
                .unwrap();
            let Applied::EphemeralHold(Some(EphemeralHoldGrant { notices, .. })) = proposal(
                &f.s,
                Actor::Node(lease.node),
                Mutation::NoticeEphemeralPreemption {
                    trigger: EphemeralPreemption::HigherPriority {
                        project: f.project,
                        request_id: id(952),
                        generation,
                    },
                },
                None,
                time(),
            )
            .await
            else {
                panic!("no preemption notice")
            };
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0].lease_id, lease.id);
            canaveral_domain::testing::tick_to(&*f.s, notices[0].deadline).await;
            // The elapsed notice alone must invalidate the key.
        }
        End::DisableOrganisation => disable_organisation(f).await,
        End::ReleaseAndDisableOrganisation => {
            let path = format!(
                "{}/ephemeral-requests/{}/release",
                f.project_path(),
                id(request)
            );
            let owner = Auth::key(&f.key);
            let body = generation_body(f, id(request)).await;
            let release = server.send(Method::PUT, &path, &owner, Some(body), None);
            let (release, ()) = tokio::join!(release, disable_organisation(f));
            assert!(
                matches!(release.status, 200 | 401 | 403 | 404),
                "release status {}",
                release.status
            );
        }
        End::StopClock => server.stop_clock().await,
        End::RemoveMember | End::DowngradeMember | End::DeleteProjectKey => {
            let (method, path, body, status) = match end {
                End::RemoveMember => (Method::DELETE, format!("members/{}", id(53)), None, 204),
                End::DowngradeMember => (
                    Method::PATCH,
                    format!("members/{}", id(53)),
                    Some(json!({"role": "viewer"})),
                    200,
                ),
                End::DeleteProjectKey => (Method::DELETE, format!("keys/{}", id(70)), None, 204),
                _ => unreachable!(),
            };
            server
                .send(
                    method,
                    &format!("{}/{path}", f.project_path()),
                    f.auth("project_owner"),
                    body,
                    Some(1),
                )
                .await
                .assert_status(status);
        }
    }
}

async fn disable_organisation(f: &Fixture) {
    let View::Resource(Resource::Organisation(org)) =
        f.s.read(Query {
            actor: f.operator,
            at: time(),
            kind: QueryKind::Get(Subject::Object(Object {
                collection: Collection::Organisations,
                id: f.org,
            })),
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("no organisation")
    };
    proposal(
        &f.s,
        f.operator,
        Mutation::EditOrganisation {
            organisation_id: f.org,
            state: OrganisationState::Disabled,
        },
        Some(org.version),
        time(),
    )
    .await;
}

#[tokio::test]
async fn hostile_peer_and_stalled_queue_are_isolated() {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (stalled, stall) = reserve(&f, 960, 961, 1).await;
    let (hostile, fault) = reserve(&f, 962, 963, 1).await;
    let (ready, mut ready_events) = mpsc::unbounded_channel();
    let (requested, mut requests) = mpsc::unbounded_channel();
    let tasks = Arc::new(Mutex::new(Vec::new()));
    let server = start(
        f.s.clone(),
        f.node,
        Arc::new(FixturePeer {
            ready,
            requested,
            oversized: Some(fault.id),
            tasks: tasks.clone(),
        }),
        ChangeSignal::default(),
    )
    .await;
    let stall_key = claim(&server, &f, &stalled).await;
    let hostile_key = claim(&server, &f, &hostile).await;
    let node_ad = target(&server, &stalled, &stall_key).await;
    assert_eq!(
        timeout(WAIT, ready_events.recv()).await.unwrap(),
        Some(stall.id)
    );
    let stalled_path = format!("{stalled}/capabilities/files.stat");
    let stall_call = stat(node_ad.channel);
    let mut queue = tokio::task::JoinSet::new();
    let request = server
        .request(Method::PUT, &stalled_path, &stall_key)
        .json(&stall_call);
    queue.spawn(async move { collect(request.send().await.unwrap()).await });
    assert_eq!(
        timeout(WAIT, requests.recv()).await.unwrap(),
        Some(stall.id)
    );
    for _ in 0..11 {
        let request = server
            .request(Method::PUT, &stalled_path, &stall_key)
            .json(&stall_call);
        queue.spawn(async move { collect(request.send().await.unwrap()).await });
    }
    for _ in 0..3 {
        let overflow = timeout(WAIT, queue.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        overflow.validate(&Method::PUT, &stalled_path);
        overflow.code(ErrorCode::CapabilityBusy);
    }

    let fault_ad = target(&server, &hostile, &hostile_key).await;
    assert_eq!(
        timeout(WAIT, ready_events.recv()).await.unwrap(),
        Some(fault.id)
    );
    server
        .send(
            Method::PUT,
            &format!("{hostile}/capabilities/files.stat"),
            &hostile_key,
            Some(json!(stat(fault_ad.channel))),
            None,
        )
        .await
        .code(ErrorCode::CapabilityChannelLost);
    assert_eq!(
        timeout(WAIT, requests.recv()).await.unwrap(),
        Some(fault.id)
    );

    let path = format!(
        "{}/ephemeral-requests/{}/release",
        f.project_path(),
        id(960)
    );
    server
        .send(
            Method::PUT,
            &path,
            &Auth::key(&f.key),
            Some(generation_body(&f, id(960)).await),
            None,
        )
        .await
        .assert_status(200);
    let mut count = 0;
    while let Some(reply) = timeout(WAIT, queue.join_next()).await.unwrap() {
        let reply = reply.unwrap();
        reply.code(ErrorCode::CapabilityLeaseEnded);
        count += 1;
    }
    assert_eq!(count, 9);
    join_peers(&tasks).await;
    timeout(WAIT, server.stop()).await.unwrap();
}

async fn advance_clock(store: &impl Store) {
    let View::Clock(at) = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::Clock,
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("clock view")
    };
    canaveral_domain::testing::tick_to(store, at + 1).await;
}

fn client_error(code: Value) -> cap::Error {
    if code == ErrorCode::CapabilityNotFound.code() {
        cap::Error::NotFound
    } else {
        serde_json::from_value(code).unwrap()
    }
}

struct DelayedClaim {
    inner: Arc<MemoryStore>,
    proposals: std::sync::atomic::AtomicUsize,
    issued: Arc<std::sync::atomic::AtomicUsize>,
    committed: mpsc::UnboundedSender<usize>,
    gates: mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
    gated_proposals: usize,
}

impl Store for DelayedClaim {
    async fn ephemeral_clock_available(&self) -> StorageResult<bool> {
        self.inner.ephemeral_clock_available().await
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        self.inner.read(query).await
    }

    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        use std::sync::atomic::Ordering::SeqCst;
        let Command::V2(ref change) = command;
        if !matches!(change.mutation, Mutation::IssueLeaseKey { .. }) {
            return self.inner.propose(command).await;
        }
        let proposal = self.proposals.fetch_add(1, SeqCst);
        let inner = self.inner.clone();
        let issued = self.issued.clone();
        let committed = self.committed.clone();
        let mut gate = None;
        if proposal < self.gated_proposals {
            let (release, wait) = oneshot::channel();
            self.gates.send(release).unwrap();
            gate = Some(wait);
        }
        // An admitted proposal can finish after the HTTP request is gone.
        tokio::spawn(async move {
            if let Some(gate) = gate {
                gate.await.unwrap();
            }
            let outcome = inner.propose(command).await?;
            if outcome == Applied::Empty.into() {
                issued.fetch_add(1, SeqCst);
            }
            let _ = committed.send(proposal);
            Ok(outcome)
        })
        .await
        .unwrap()
    }

    async fn changes(&self, scope: Scope, cursor: Cursor) -> ReadResult<Batch> {
        self.inner.changes(scope, cursor).await
    }
}

async fn claim_commit_order(order: &[usize]) {
    use std::sync::atomic::Ordering::SeqCst;

    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (path, _) = reserve(&f, 910, 911, 1).await;
    let (gates, mut admitted) = mpsc::unbounded_channel();
    let (committed, mut commits) = mpsc::unbounded_channel();
    let store = Arc::new(DelayedClaim {
        inner: f.s.clone(),
        proposals: 0.into(),
        issued: Arc::default(),
        committed,
        gates,
        gated_proposals: order.len(),
    });
    let root = tempfile::tempdir().unwrap();
    let (fixture_connector, _) = connector(root.path());
    let changes = ChangeSignal::default();
    let mut servers = Vec::new();
    // An API process serializes its own proposals. Retries can land on
    // different controllers, where the committed store orders the claims.
    for _ in order {
        servers.push(
            start_with_store(
                store.clone(),
                f.node,
                fixture_connector.clone(),
                changes.clone(),
                Limits::default(),
            )
            .await,
        );
    }
    let issue = format!("{path}/key");
    let operation = id(912);
    let owner = Auth::key(&f.key);
    let body = claim_body(&f, &path).await;
    let raw_body = body.to_string();
    let address = servers[0].base.strip_prefix("http://").unwrap();
    let mut abandoned = TcpStream::connect(address).await.unwrap();
    let credentials = owner.0.as_ref().unwrap();
    abandoned.write_all(format!(
        "PUT /api/v1{issue} HTTP/1.1\r\nHost: {address}\r\nAuthorization: {credentials}\r\nOperation-Id: {operation}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{raw_body}",
        raw_body.len()
    ).as_bytes()).await.unwrap();
    let release = timeout(WAIT, admitted.recv()).await.unwrap().unwrap();
    drop(abandoned);

    let mut attempts = vec![Some((None, release))];
    for server in &servers[1..] {
        let request = server
            .request(Method::PUT, &issue, &owner)
            .header("Operation-Id", operation.to_string())
            .json(&body);
        let mut upstream =
            tokio::spawn(async move { collect(request.send().await.unwrap()).await });
        let release = timeout(WAIT, async {
            tokio::select! {
                _ = &mut upstream => panic!("the claim returned before the commit was released"),
                deadline = admitted.recv() => deadline.unwrap(),
            }
        })
        .await
        .unwrap();
        attempts.push(Some((Some(upstream), release)));
    }
    let mut key = None;
    for (position, index) in order.iter().enumerate() {
        let (client, release) = attempts[*index].take().unwrap();
        release.send(()).unwrap();
        assert_eq!(timeout(WAIT, commits.recv()).await.unwrap(), Some(*index));
        if let Some(client) = client {
            let reply = timeout(WAIT, client).await.unwrap().unwrap();
            reply.validate(&Method::PUT, &issue);
            if position == 0 {
                key = Some(claim_key(&reply));
            } else {
                reply.code(ErrorCode::LeaseKeyClaimRaced);
                assert_eq!(reply.headers["retry-after"], "1");
            }
        }
    }
    assert_eq!(store.proposals.load(SeqCst), order.len());
    assert_eq!(store.issued.load(SeqCst), 1);

    let server = &servers[0];
    let mut before = None;
    if let Some(key) = &key {
        before = Some(target(server, &path, key).await);
    }
    server
        .send_id(
            Method::PUT,
            &issue,
            &owner,
            Some(body.clone()),
            None,
            operation,
        )
        .await
        .code(ErrorCode::LeaseKeyAlreadyIssued);
    assert_eq!(store.issued.load(SeqCst), 1);
    if let (Some(key), Some(before)) = (key, before) {
        let after = target(server, &path, &key).await;
        assert_eq!(before.channel, after.channel);
    } else {
        let release = format!(
            "{}/ephemeral-requests/{}/release",
            f.project_path(),
            id(910)
        );
        server
            .send(Method::PUT, &release, &owner, Some(body), None)
            .await
            .assert_status(200);
        let (fresh, _) = reserve(&f, 915, 916, 1).await;
        let key = claim(server, &f, &fresh).await;
        target(server, &fresh, &key).await;
    }
    for server in servers {
        timeout(WAIT, server.stop()).await.unwrap();
    }
}

#[tokio::test]
async fn claim_orphan_commits_before_retry() {
    claim_commit_order(&[0, 1]).await;
}

#[tokio::test]
async fn claim_retry_commits_before_orphan() {
    claim_commit_order(&[1, 0]).await;
}

#[tokio::test]
async fn claim_three_attempts_keep_the_last_successful_key() {
    claim_commit_order(&[2, 0, 1]).await;
}

async fn join_peers(tasks: &Mutex<Vec<JoinHandle<()>>>) {
    let peers = std::mem::take(&mut *tasks.lock().unwrap());
    assert!(!peers.is_empty());
    for peer in peers {
        timeout(WAIT, peer).await.unwrap().unwrap();
    }
}

struct ErrorPeer(mpsc::UnboundedSender<JoinHandle<()>>);

impl TargetConnector for ErrorPeer {
    fn connect(&self, _: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        Box::pin(async {
            let (node, mut peer) = tokio::io::duplex(8192);
            let task = tokio::spawn(async move {
                let wire::Message::Hello { binding, .. } =
                    wire::receive(&mut peer, WAIT).await.unwrap()
                else {
                    panic!("expected hello")
                };
                wire::send(
                    &mut peer,
                    &wire::Message::Ready {
                        binding,
                        version: wire::VERSION,
                        advertisement: cap::Advertisement {
                            managed_staging: false,
                            version: cap::VERSION,
                            limits: cap::Limits::default(),
                            operations: vec![cap::Operation::FilesStat],
                        },
                    },
                    WAIT,
                )
                .await
                .unwrap();
                for (index, error) in [
                    cap::Error::NotFound,
                    cap::Error::PermissionDenied,
                    cap::Error::Cancelled,
                    cap::Error::DeadlineExceeded,
                    cap::Error::Io,
                ]
                .into_iter()
                .enumerate()
                {
                    let wire::Message::Request { id, request } =
                        wire::receive(&mut peer, WAIT).await.unwrap()
                    else {
                        panic!("expected request")
                    };
                    assert_eq!(id, index as u64 + 1);
                    assert_eq!(request.args::<cap::Path>().unwrap().path, "transfer");
                    wire::send(
                        &mut peer,
                        &wire::Message::Reply {
                            id,
                            reply: cap::Reply::Error(error),
                        },
                        WAIT,
                    )
                    .await
                    .unwrap();
                }
                assert_eq!(
                    timeout(WAIT, peer.read(&mut [0])).await.unwrap().unwrap(),
                    0
                );
            });
            assert!(self.0.send(task).is_ok());
            let (reader, writer) = tokio::io::split(node);
            Ok(AgentConnection {
                generation: NonZeroU64::MIN,
                reader: Box::new(reader),
                writer: Box::new(writer),
            })
        })
    }
}

#[tokio::test]
async fn route_validation_precedes_dispatch_and_agent_errors_are_distinct() {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (base, _) = reserve(&f, 920, 921, 1).await;
    let (tasks, mut peer) = mpsc::unbounded_channel();
    let server = start(
        f.s.clone(),
        f.node,
        Arc::new(ErrorPeer(tasks)),
        ChangeSignal::default(),
    )
    .await;
    let key = claim(&server, &f, &base).await;
    let channel = target(&server, &base, &key).await.channel;
    let invoke = |path, call| {
        let path = format!("{base}/capabilities/{path}");
        let server = &server;
        let key = &key;
        async move { server.send(Method::PUT, &path, key, Some(call), None).await }
    };
    invoke("files.read", json!(stat(channel)))
        .await
        .code(ErrorCode::InvalidRequest);
    let mut invalid = stat(channel);
    invalid.request.arguments = json!({"unexpected": "field"});
    invoke("files.stat", json!(invalid))
        .await
        .code(ErrorCode::InvalidRequest);
    for expected in [
        ErrorCode::CapabilityNotFound,
        ErrorCode::CapabilityPermissionDenied,
        ErrorCode::CapabilityCancelled,
        ErrorCode::CapabilityDeadlineExceeded,
        ErrorCode::CapabilityIo,
    ] {
        invoke("files.stat", json!(stat(channel)))
            .await
            .code(expected);
    }
    let peer = timeout(WAIT, peer.recv()).await.unwrap().unwrap();
    server.stop().await;
    timeout(WAIT, peer).await.unwrap().unwrap();
}

#[tokio::test]
async fn closing_socket_with_a_pending_call_releases_its_lease_slot() {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (base, lease) = reserve(&f, 940, 941, 1).await;
    let (ready, _) = mpsc::unbounded_channel();
    let (requested, mut requests) = mpsc::unbounded_channel();
    let tasks = Arc::new(Mutex::new(Vec::new()));
    let server = start(
        f.s.clone(),
        f.node,
        Arc::new(FixturePeer {
            ready,
            requested,
            oversized: None,
            tasks: tasks.clone(),
        }),
        ChangeSignal::default(),
    )
    .await;
    let key = claim(&server, &f, &base).await;
    let channel = target(&server, &base, &key).await.channel;
    let mut sockets = Vec::new();
    for _ in 0..4 {
        sockets.push(ws(&server, &base, &key).await);
    }
    let mut pending = sockets.pop().unwrap();
    pending
        .send(Message::Text(
            serde_json::to_string(&stat(channel)).unwrap().into(),
        ))
        .await
        .unwrap();
    assert_eq!(
        timeout(WAIT, requests.recv()).await.unwrap(),
        Some(lease.id)
    );

    let path = format!("{base}/capability-stream");
    let upgrade = || {
        server
            .request(Method::GET, &path, &key)
            .header("Connection", "upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("Sec-WebSocket-Protocol", STREAM_PROTOCOL)
    };
    let blocked = server.checked(upgrade(), Method::GET, &path).await;
    blocked.code(ErrorCode::CapabilityBusy);
    assert_eq!(blocked.headers["retry-after"], "1");

    pending.close(None).await.unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            let response = server.checked(upgrade(), Method::GET, &path).await;
            if response.status == 101 {
                break;
            }
            response.code(ErrorCode::CapabilityBusy);
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(sockets);
    server.stop().await;
    join_peers(&tasks).await;
}

const NETWORK_PROTOCOL: &str = "canaveral.network.v1";

async fn network_ws(
    server: &Server,
    path: &str,
    key: &Auth,
    channel: Uuid,
    request: Value,
) -> Socket {
    let mut socket = ws_protocol(server, path, key, NETWORK_PROTOCOL)
        .await
        .unwrap();
    let open = json!({"channel":channel, "request":request});
    check_schema(
        "network open".into(),
        &json!({"$ref":"#/components/schemas/NetworkOpen"}),
        &open,
    );
    send_network(&mut socket, open).await;
    socket
}

async fn send_network(socket: &mut Socket, event: Value) {
    socket
        .send(Message::Text(event.to_string().into()))
        .await
        .unwrap();
}

async fn next_network(socket: &mut Socket) -> Message {
    timeout(WAIT, socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

async fn network_event(socket: &mut Socket) -> Value {
    let Message::Text(text) = next_network(socket).await else {
        panic!("expected Network event")
    };
    let event: Value = serde_json::from_str(&text).unwrap();
    let schema = if event.get("problem").is_some() {
        "CapabilityFrame"
    } else {
        "NetworkEvent"
    };
    check_schema(
        schema.into(),
        &json!({"$ref": format!("#/components/schemas/{schema}")}),
        &event,
    );
    event
}

async fn network_problem(socket: &mut Socket, expected: ErrorCode, close: u16) {
    let event = network_event(socket).await;
    assert_eq!(event["problem"]["code"], expected.code(), "{event:?}");
    assert!(
        matches!(next_network(socket).await, Message::Close(Some(frame)) if u16::from(frame.code) == close)
    );
}

async fn network_opened(socket: &mut Socket, data: bool) {
    assert_eq!(network_event(socket).await, json!({"type":"open"}));
    if data {
        assert_eq!(
            network_event(socket).await,
            json!({"type":"credit","bytes":32768})
        );
    }
}

async fn network_echo(socket: &mut Socket, peer: &mut TcpStream, data: &[u8]) {
    socket
        .send(Message::Binary(data.to_vec().into()))
        .await
        .unwrap();
    let mut bytes = vec![0; data.len()];
    timeout(WAIT, peer.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bytes, data);
    peer.write_all(data).await.unwrap();
    let mut echoed = Vec::new();
    while echoed.len() < data.len() {
        match next_network(socket).await {
            Message::Binary(bytes) => echoed.extend(bytes),
            Message::Text(text) => {
                let event: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(event["type"], "credit", "{event:?}");
            }
            other => panic!("unexpected echo frame {other:?}"),
        }
    }
    assert_eq!(echoed, data);
}

async fn loopback() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

#[tokio::test]
async fn network_websockets_route_duplex_and_isolate_tickets() {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (a, _) = reserve(&f, 1600, 1601, 1).await;
    let (b, _) = reserve(&f, 1602, 1603, 1).await;
    let root = tempfile::tempdir().unwrap();
    let (connector, mut exits) = connector(root.path());
    let server = start(f.s.clone(), f.node, connector, ChangeSignal::default()).await;
    let key_a = claim(&server, &f, &a).await;
    let key_b = claim(&server, &f, &b).await;
    let Err(tokio_tungstenite::tungstenite::Error::Http(refused)) =
        ws_protocol(&server, &a, &key_b, NETWORK_PROTOCOL).await
    else {
        panic!("cross-lease upgrade was admitted")
    };
    assert_eq!(refused.status(), 404);
    let ad_a = target(&server, &a, &key_a).await;
    let ad_b = target(&server, &b, &key_b).await;
    assert_eq!(
        ad_a.advertisement.limits.network,
        Some(cap::NetworkLimits::default())
    );
    let advertisement = schema(&json!({"$ref":"#/components/schemas/TargetCapabilities"}));
    let mut extended = serde_json::to_value(&ad_a).unwrap();
    extended["advertisement"]["limits"]["future_limit"] = json!(1);
    assert!(advertisement.is_valid(&extended));
    extended["advertisement"]["limits"]["network"]["window_bytes"] = json!(0);
    assert!(!advertisement.is_valid(&extended));

    let service = loopback().await;
    let port = service.local_addr().unwrap().port();
    let ordinary_call = CapabilityCall {
        channel: ad_a.channel,
        request: cap::Request::new(
            cap::Operation::NetworkTunnel,
            None,
            cap::NetworkTunnel { port, stream: 1 },
        )
        .unwrap(),
    };
    server
        .send(
            Method::PUT,
            &format!("{a}/capabilities/network.tunnel"),
            &key_a,
            Some(serde_json::to_value(&ordinary_call).unwrap()),
            None,
        )
        .await
        .code(ErrorCode::UpgradeRequired);
    let mut ordinary_socket = ws(&server, &a, &key_a).await;
    send_network(
        &mut ordinary_socket,
        serde_json::to_value(&ordinary_call).unwrap(),
    )
    .await;
    assert_eq!(
        ws_frame(&mut ordinary_socket).await["problem"]["code"],
        ErrorCode::UpgradeRequired.code()
    );
    ordinary_socket.close(None).await.unwrap();
    drop(ordinary_socket);
    let mut direct = network_ws(
        &server,
        &a,
        &key_a,
        ad_a.channel,
        json!({"operation":"network.tunnel","port":port}),
    )
    .await;
    network_opened(&mut direct, true).await;
    let (mut peer, _) = timeout(WAIT, service.accept()).await.unwrap().unwrap();
    network_echo(&mut direct, &mut peer, b"direct").await;

    let reserved = loopback().await;
    let addr = reserved.local_addr().unwrap();
    drop(reserved);
    let mut listening = network_ws(
        &server,
        &a,
        &key_a,
        ad_a.channel,
        json!({"operation":"network.forward","port":addr.port()}),
    )
    .await;
    network_opened(&mut listening, false).await;
    let reverse_peer = TcpStream::connect(addr).await.unwrap();
    let event = network_event(&mut listening).await;
    assert_eq!(event["type"], "incoming");
    let mut rejected = reverse_peer;
    send_network(
        &mut listening,
        json!({"type":"reject","ticket":event["ticket"]}),
    )
    .await;
    assert_eq!(
        timeout(WAIT, rejected.read(&mut [0u8; 1]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    let mut reverse_peer = TcpStream::connect(addr).await.unwrap();
    let event = network_event(&mut listening).await;
    assert_eq!(event["type"], "incoming");
    let accept = json!({"operation":"accept","ticket":event["ticket"]});
    let mut invalid = network_ws(
        &server,
        &a,
        &key_a,
        ad_a.channel,
        json!({"operation":"accept","ticket":Uuid::new_v4()}),
    )
    .await;
    network_problem(&mut invalid, ErrorCode::NotFound, 4404).await;
    server
        .send(
            Method::PUT,
            &format!("{a}/capabilities/files.stat"),
            &key_a,
            Some(serde_json::to_value(stat(ad_a.channel)).unwrap()),
            None,
        )
        .await
        .code(ErrorCode::CapabilityNotFound);

    let mut other = network_ws(&server, &b, &key_b, ad_b.channel, accept.clone()).await;
    network_problem(&mut other, ErrorCode::NotFound, 4404).await;
    let mut reverse = network_ws(&server, &a, &key_a, ad_a.channel, accept.clone()).await;
    network_opened(&mut reverse, true).await;
    let mut reused = network_ws(&server, &a, &key_a, ad_a.channel, accept).await;
    network_problem(&mut reused, ErrorCode::NotFound, 4404).await;
    network_echo(&mut reverse, &mut reverse_peer, b"forwarded").await;

    send_network(&mut reverse, json!({"type":"half_close"})).await;
    assert_eq!(
        timeout(WAIT, reverse_peer.read(&mut [0u8; 1]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    reverse_peer.write_all(b"tail").await.unwrap();
    assert!(
        matches!(next_network(&mut reverse).await, Message::Binary(data) if data.as_ref() == b"tail")
    );

    let mut pending = TcpStream::connect(addr).await.unwrap();
    let pending_ticket = network_event(&mut listening).await;
    assert_eq!(pending_ticket["type"], "incoming");
    send_network(&mut listening, json!({"type":"close"})).await;
    assert_eq!(network_event(&mut listening).await, json!({"type":"close"}));
    assert!(
        matches!(next_network(&mut listening).await, Message::Close(Some(frame)) if u16::from(frame.code) == 1000)
    );
    assert_eq!(
        timeout(WAIT, reverse_peer.read(&mut [0u8; 1]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    let mut closed_ticket = network_ws(
        &server,
        &a,
        &key_a,
        ad_a.channel,
        json!({"operation":"accept", "ticket":pending_ticket["ticket"]}),
    )
    .await;
    network_problem(&mut closed_ticket, ErrorCode::NotFound, 4404).await;
    assert_eq!(
        timeout(WAIT, pending.read(&mut [0u8; 1]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    network_echo(&mut direct, &mut peer, b"still independent").await;

    let reserved = loopback().await;
    let port = reserved.local_addr().unwrap().port();
    drop(reserved);
    let mut uncredited = network_ws(
        &server,
        &a,
        &key_a,
        ad_a.channel,
        json!({"operation":"network.forward","port":port}),
    )
    .await;
    network_opened(&mut uncredited, false).await;
    uncredited
        .send(Message::Binary(vec![42].into()))
        .await
        .unwrap();
    network_problem(&mut uncredited, ErrorCode::CapabilityLimitExceeded, 4400).await;

    direct
        .send(Message::Binary(vec![1; cap::CHUNK_BYTES + 1].into()))
        .await
        .unwrap();
    network_problem(&mut direct, ErrorCode::CapabilityLimitExceeded, 4400).await;
    drop(reverse);
    timeout(WAIT, server.stop()).await.unwrap();
    for _ in 0..2 {
        assert!(timeout(WAIT, exits.recv())
            .await
            .unwrap()
            .unwrap()
            .success());
    }
}

#[tokio::test]
async fn network_shutdown_closes_socket_and_guest_connections() {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (path, _) = reserve(&f, 1610, 1611, 10).await;
    let root = tempfile::tempdir().unwrap();
    let (connector, mut exits) = connector(root.path());
    let server = start(f.s.clone(), f.node, connector, ChangeSignal::default()).await;
    let key = claim(&server, &f, &path).await;
    let ad = target(&server, &path, &key).await;
    let service = loopback().await;
    let mut socket = network_ws(
        &server,
        &path,
        &key,
        ad.channel,
        json!({"operation":"network.tunnel","port":service.local_addr().unwrap().port()}),
    )
    .await;
    network_opened(&mut socket, true).await;
    let mut peer = timeout(WAIT, service.accept()).await.unwrap().unwrap().0;
    peer.shutdown().await.unwrap();
    assert_eq!(
        network_event(&mut socket).await,
        json!({"type":"half_close"})
    );
    socket.send(Message::Binary(vec![42].into())).await.unwrap();
    assert_eq!(timeout(WAIT, peer.read_u8()).await.unwrap().unwrap(), 42);
    assert_eq!(
        network_event(&mut socket).await,
        json!({"type":"credit","bytes":1})
    );
    let shutdown = tokio::spawn(server.stop());
    network_problem(&mut socket, ErrorCode::CapabilityChannelLost, 4412).await;
    let mut byte = [0];
    assert_eq!(
        timeout(WAIT, peer.read(&mut byte)).await.unwrap().unwrap(),
        0
    );
    assert!(timeout(WAIT, exits.recv())
        .await
        .unwrap()
        .unwrap()
        .success());
    timeout(WAIT, shutdown).await.unwrap().unwrap();
}

struct IncarnationFixture {
    inner: Arc<MemoryStore>,
    replaced: std::sync::atomic::AtomicBool,
}

impl Store for IncarnationFixture {
    async fn ephemeral_clock_available(&self) -> StorageResult<bool> {
        self.inner.ephemeral_clock_available().await
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        let mut result = self.inner.read(query).await;
        if self.replaced.load(std::sync::atomic::Ordering::SeqCst) {
            if let Ok(Ok(versioned)) = &mut result {
                if let View::LeaseTarget(target) = &mut versioned.value {
                    target.node.incarnation += 1;
                }
            }
        }
        result
    }

    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        self.inner.propose(command).await
    }

    async fn changes(&self, scope: Scope, cursor: Cursor) -> ReadResult<Batch> {
        self.inner.changes(scope, cursor).await
    }
}

#[tokio::test]
async fn network_streams_end_on_live_revocation() {
    for case in [
        Some(End::Release),
        Some(End::Expire),
        Some(End::Preempt),
        Some(End::DisableOrganisation),
        None,
        Some(End::StopClock),
    ] {
        eprintln!("Network revocation fixture {case:?}");
        let f = Fixture::build().await;
        seed_ephemeral_matrix(&f, "submitEphemeral").await;
        let (path, lease) = reserve(&f, 1620, 1621, 10).await;
        let store = Arc::new(IncarnationFixture {
            inner: f.s.clone(),
            replaced: false.into(),
        });
        let root = tempfile::tempdir().unwrap();
        let (connector, mut exits) = connector(root.path());
        let mut server = start_with_store(
            store.clone(),
            f.node,
            connector,
            ChangeSignal::default(),
            Limits::default(),
        )
        .await;
        let key = claim(&server, &f, &path).await;
        let ad = target(&server, &path, &key).await;
        let service = loopback().await;
        let request =
            json!({"operation":"network.tunnel","port":service.local_addr().unwrap().port()});
        let mut streams = Vec::new();
        for marker in 1..=4 {
            let mut socket = network_ws(&server, &path, &key, ad.channel, request.clone()).await;
            network_opened(&mut socket, true).await;
            let mut peer = timeout(WAIT, service.accept()).await.unwrap().unwrap().0;
            peer.write_u8(marker).await.unwrap();
            assert!(
                matches!(next_network(&mut socket).await, Message::Binary(bytes) if bytes.as_ref() == [marker])
            );
            streams.push((socket, peer));
        }
        let Err(tokio_tungstenite::tungstenite::Error::Http(refused)) =
            ws_protocol(&server, &path, &key, NETWORK_PROTOCOL).await
        else {
            panic!("fifth lease socket was admitted")
        };
        assert_eq!(refused.status(), 429);
        if let Some(end) = case {
            revoke(end, &f, &mut server, &lease, 1620).await;
        } else {
            store
                .replaced
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let (error, code) = if matches!(case, Some(End::StopClock)) {
            (ErrorCode::EphemeralClockUnavailable, 1013)
        } else {
            (ErrorCode::CapabilityLeaseEnded, 4410)
        };
        let peer_closes = futures_util::future::join_all(streams.into_iter().map(
            |(mut socket, mut peer)| async move {
                tokio::join!(network_problem(&mut socket, error, code), async {
                    assert_eq!(peer.read(&mut [0u8; 1]).await.unwrap(), 0);
                },);
            },
        ));
        timeout(WAIT, async {
            let ((), exit) = tokio::join!(
                async {
                    peer_closes.await;
                },
                exits.recv()
            );
            assert!(exit.unwrap().success());
        })
        .await
        .unwrap();
        timeout(WAIT, server.stop()).await.unwrap();
    }
}

struct CutChannel {
    child: Arc<Connector>,
    cut: watch::Receiver<()>,
}

impl TargetConnector for CutChannel {
    fn connect(&self, target: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        Box::pin(async move {
            let AgentConnection {
                generation,
                mut reader,
                writer,
            } = self.child.connect(target).await?;
            let (mut bridge, read) = tokio::io::duplex(8192);
            let mut cut = self.cut.clone();
            cut.borrow_and_update();
            tokio::spawn(async move {
                tokio::select! {
                    _ = tokio::io::copy(&mut reader, &mut bridge) => {}
                    _ = cut.changed() => {}
                }
            });
            Ok(AgentConnection {
                generation,
                reader: Box::new(read),
                writer,
            })
        })
    }
}

#[tokio::test]
async fn network_channel_loss_is_explicit_and_closes_the_socket() {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (path, _) = reserve(&f, 1630, 1631, 10).await;
    let root = tempfile::tempdir().unwrap();
    let (child, mut exits) = connector(root.path());
    let (break_link, cut) = watch::channel(());
    let server = start(
        f.s.clone(),
        f.node,
        Arc::new(CutChannel { child, cut }),
        ChangeSignal::default(),
    )
    .await;
    let key = claim(&server, &f, &path).await;
    let ad = target(&server, &path, &key).await;
    let service = loopback().await;
    let mut socket = network_ws(
        &server,
        &path,
        &key,
        ad.channel,
        json!({"operation":"network.tunnel","port":service.local_addr().unwrap().port()}),
    )
    .await;
    network_opened(&mut socket, true).await;
    let mut peer = timeout(WAIT, service.accept()).await.unwrap().unwrap().0;
    network_echo(&mut socket, &mut peer, b"before channel loss").await;
    break_link.send_replace(());
    network_problem(&mut socket, ErrorCode::CapabilityChannelLost, 4412).await;
    assert_eq!(
        timeout(WAIT, peer.read(&mut [0u8; 1]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    timeout(WAIT, exits.recv()).await.unwrap().unwrap();
    let renewed = target(&server, &path, &key).await;
    assert_ne!(renewed.channel, ad.channel);
    let mut stale = network_ws(
        &server,
        &path,
        &key,
        ad.channel,
        json!({"operation":"network.tunnel","port":service.local_addr().unwrap().port()}),
    )
    .await;
    network_problem(&mut stale, ErrorCode::CapabilityChannelLost, 4412).await;
    timeout(WAIT, server.stop()).await.unwrap();
    assert!(timeout(WAIT, exits.recv())
        .await
        .unwrap()
        .unwrap()
        .success());
}

fn claim_key(reply: &Reply) -> Auth {
    reply.assert_status(201);
    Auth(Some(format!(
        "LeaseKey {}",
        reply.json()["leaseKey"].as_str().unwrap()
    )))
}

#[tokio::test]
async fn refused_owner_claim_before_admission_stays_refused() {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (request, lease) = (id(1700), id(1701));
    submit_lease(&f, request, 1).await;
    let root = tempfile::tempdir().unwrap();
    let (fixture_connector, _) = connector(root.path());
    let server = start(
        f.s.clone(),
        f.node,
        fixture_connector,
        ChangeSignal::default(),
    )
    .await;
    let base = format!(
        "{}/ephemeral-requests/{request}/leases/{lease}",
        f.project_path()
    );
    let path = format!("{base}/key");
    let ad = format!("{base}/capabilities");
    let owner = Auth::key(&f.key);
    let body = claim_body(&f, &base).await;
    let send = |operation| {
        server.send_id(
            Method::PUT,
            &path,
            &owner,
            Some(body.clone()),
            None,
            operation,
        )
    };
    let early = id(1702);
    // Admission has not issued a lease yet, but this is the request's owner.
    send(early).await.code(ErrorCode::NotFound);
    let (ready, _) = ready_lease(&f, request, lease).await;
    assert_eq!(ready, base);
    send(early).await.code(ErrorCode::NotFound);

    let current = claim_key(&send(id(1703)).await);
    // A replay of this previously refused ID would now find a live key for
    // the same owner. It must keep its refusal and leave that key alone.
    send(early).await.code(ErrorCode::NotFound);
    server
        .send(Method::GET, &ad, &current, None, None)
        .await
        .assert_status(200);
    timeout(WAIT, server.stop()).await.unwrap();
}

#[tokio::test]
async fn refused_owner_claim_after_issuance_stays_refused() {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (base, _) = reserve(&f, 1705, 1706, 1).await;
    let root = tempfile::tempdir().unwrap();
    let (fixture_connector, _) = connector(root.path());
    let server = start(
        f.s.clone(),
        f.node,
        fixture_connector,
        ChangeSignal::default(),
    )
    .await;
    let path = format!("{base}/key");
    let ad = format!("{base}/capabilities");
    let owner = Auth::key(&f.key);
    let body = claim_body(&f, &base).await;
    let send = |operation| {
        server.send_id(
            Method::PUT,
            &path,
            &owner,
            Some(body.clone()),
            None,
            operation,
        )
    };
    let issued = id(1707);
    let original = claim_key(&send(issued).await);
    let duplicate = id(1708);
    send(duplicate).await.code(ErrorCode::LeaseKeyAlreadyIssued);
    send(issued).await.code(ErrorCode::LeaseKeyAlreadyIssued);
    send(duplicate).await.code(ErrorCode::LeaseKeyAlreadyIssued);
    server
        .send(Method::GET, &ad, &original, None, None)
        .await
        .assert_status(200);
    timeout(WAIT, server.stop()).await.unwrap();
}

struct ClaimRaces {
    inner: Arc<MemoryStore>,
    reads: std::sync::atomic::AtomicUsize,
    proposals: std::sync::atomic::AtomicUsize,
    races: std::sync::atomic::AtomicUsize,
}

impl Store for ClaimRaces {
    async fn ephemeral_clock_available(&self) -> StorageResult<bool> {
        self.inner.ephemeral_clock_available().await
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        if matches!(query.kind, QueryKind::LeaseKeyPrevious { .. }) {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner.read(query).await
    }

    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        let Command::V2(proposal) = &command;
        if matches!(proposal.mutation, Mutation::IssueLeaseKey { .. }) {
            use std::sync::atomic::Ordering;
            self.proposals.fetch_add(1, Ordering::SeqCst);
            // Simulate transient retries that did not install a key.
            if self
                .races
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Ok(Applied::Rejected(ErrorCode::LeaseKeyClaimRaced).into());
            }
        }
        self.inner.propose(command).await
    }

    async fn changes(&self, scope: Scope, cursor: Cursor) -> ReadResult<Batch> {
        self.inner.changes(scope, cursor).await
    }
}

#[tokio::test]
async fn claims_reread_and_bound_reproposals() {
    use std::sync::atomic::Ordering;

    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (first, _) = reserve(&f, 1710, 1711, 1).await;
    let (base, _) = reserve(&f, 1713, 1714, 1).await;
    let store = Arc::new(ClaimRaces {
        inner: f.s.clone(),
        reads: 0.into(),
        proposals: 0.into(),
        races: 1.into(),
    });
    let root = tempfile::tempdir().unwrap();
    let (fixture_connector, _) = connector(root.path());
    let server = start_with_store(
        store.clone(),
        f.node,
        fixture_connector,
        ChangeSignal::default(),
        Limits::default(),
    )
    .await;
    let initial = server
        .send(
            Method::PUT,
            &format!("{first}/key"),
            &Auth::key(&f.key),
            Some(claim_body(&f, &first).await),
            None,
        )
        .await;
    target(&server, &first, &claim_key(&initial)).await;
    assert_eq!(store.reads.load(Ordering::SeqCst), 2);
    assert_eq!(store.proposals.load(Ordering::SeqCst), 2);
    store.races.store(3, Ordering::SeqCst);
    let path = format!("{base}/key");
    let operation = id(1712);
    let owner = Auth::key(&f.key);
    let body = claim_body(&f, &base).await;
    let send = || {
        server.send_id(
            Method::PUT,
            &path,
            &owner,
            Some(body.clone()),
            None,
            operation,
        )
    };
    let refused = send().await;
    refused.code(ErrorCode::LeaseKeyClaimRaced);
    assert_eq!(refused.headers["retry-after"], "1");
    assert_eq!(store.reads.load(Ordering::SeqCst), 5);
    assert_eq!(store.proposals.load(Ordering::SeqCst), 5);

    // A caller can retry the same ID after exhaustion and get the current key.
    let key = claim_key(&send().await);
    assert_eq!(store.reads.load(Ordering::SeqCst), 6);
    assert_eq!(store.proposals.load(Ordering::SeqCst), 6);
    target(&server, &base, &key).await;
    timeout(WAIT, server.stop()).await.unwrap();
}

#[tokio::test]
async fn claim_refuses_stalled_clock() {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (probe, _) = reserve(&f, 1720, 1721, 1).await;
    let (base, _) = reserve(&f, 1722, 1723, 1).await;
    let root = tempfile::tempdir().unwrap();
    let (fixture_connector, _) = connector(root.path());
    let mut server = start(
        f.s.clone(),
        f.node,
        fixture_connector,
        ChangeSignal::default(),
    )
    .await;
    let key = claim(&server, &f, &probe).await;
    server.stop_clock().await;
    let ad = format!("{probe}/capabilities");
    timeout(WAIT, async {
        loop {
            let reply = server.send(Method::GET, &ad, &key, None, None).await;
            if reply.status == 503
                && reply.json()["code"] == ErrorCode::EphemeralClockUnavailable.code()
            {
                break;
            }
            reply.assert_status(200);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    server
        .send(
            Method::PUT,
            &format!("{base}/key"),
            &Auth::key(&f.key),
            Some(claim_body(&f, &base).await),
            None,
        )
        .await
        .code(ErrorCode::EphemeralClockUnavailable);
    timeout(WAIT, server.stop()).await.unwrap();
}

#[tokio::test]
async fn changed_local_incarnation_is_unavailable() {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (base, _) = reserve(&f, 1730, 1731, 1).await;
    let store = Arc::new(IncarnationFixture {
        inner: f.s.clone(),
        replaced: true.into(),
    });
    let root = tempfile::tempdir().unwrap();
    let (fixture_connector, _) = connector(root.path());
    let server = start_with_store(
        store,
        f.node,
        fixture_connector,
        ChangeSignal::default(),
        Limits::default(),
    )
    .await;
    let key = claim(&server, &f, &base).await;
    server
        .send(
            Method::GET,
            &format!("{base}/capabilities"),
            &key,
            None,
            None,
        )
        .await
        .code(ErrorCode::CapabilityUnavailable);
    let Err(tokio_tungstenite::tungstenite::Error::Http(refused)) =
        ws_protocol(&server, &base, &key, STREAM_PROTOCOL).await
    else {
        panic!("upgrade admitted on stale local incarnation");
    };
    assert_eq!(refused.status(), 503);
    let problem: Value = serde_json::from_slice(refused.body().as_ref().unwrap()).unwrap();
    assert_eq!(problem["code"], ErrorCode::CapabilityUnavailable.code());
    timeout(WAIT, server.stop()).await.unwrap();
}

struct LateNetworkFailure {
    half_closed: Arc<tokio::sync::Notify>,
    fail: Arc<tokio::sync::Notify>,
    tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl TargetConnector for LateNetworkFailure {
    fn connect(&self, _: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        Box::pin(async move {
            let (node, mut peer) = tokio::io::duplex(wire::MAX_FRAME_BYTES);
            let half_closed = self.half_closed.clone();
            let fail = self.fail.clone();
            let task = tokio::spawn(async move {
                let wire::Message::Hello { binding, .. } =
                    wire::receive(&mut peer, WAIT).await.unwrap()
                else {
                    panic!("expected hello");
                };
                wire::send(
                    &mut peer,
                    &wire::Message::Ready {
                        version: wire::VERSION,
                        binding,
                        advertisement: cap::Advertisement {
                            managed_staging: false,
                            version: cap::VERSION,
                            operations: vec![cap::Operation::NetworkTunnel],
                            limits: cap::Limits {
                                network: Some(cap::NetworkLimits::default()),
                                ..cap::Limits::default()
                            },
                        },
                    },
                    WAIT,
                )
                .await
                .unwrap();

                let wire::Message::Request { id, .. } =
                    wire::receive(&mut peer, WAIT).await.unwrap()
                else {
                    panic!("expected tunnel request");
                };
                wire::send(
                    &mut peer,
                    &wire::Message::Reply {
                        id,
                        reply: cap::Reply::Ok(json!({})),
                    },
                    WAIT,
                )
                .await
                .unwrap();
                assert!(
                    matches!(wire::receive(&mut peer, WAIT).await.unwrap(), wire::Message::StreamOpen { id: stream, .. } if stream == id)
                );
                wire::send(&mut peer, &wire::Message::StreamReady { id }, WAIT)
                    .await
                    .unwrap();
                wire::send(
                    &mut peer,
                    &wire::Message::StreamCredit { id, bytes: 32768 },
                    WAIT,
                )
                .await
                .unwrap();
                assert!(
                    matches!(wire::receive(&mut peer, WAIT).await.unwrap(), wire::Message::StreamCredit { id: stream, .. } if stream == id)
                );
                assert!(
                    matches!(wire::receive(&mut peer, WAIT).await.unwrap(), wire::Message::StreamData { id: stream, data, .. } if stream == id && data.as_slice() == b"queued")
                );
                // TCP has produced EOF for guest-to-node bytes. The bytes
                // just received from the node are still queued for TCP.
                wire::send(&mut peer, &wire::Message::StreamEnd { id }, WAIT)
                    .await
                    .unwrap();
                assert_eq!(
                    wire::receive(&mut peer, WAIT).await.unwrap(),
                    wire::Message::StreamEnd { id }
                );
                half_closed.notify_one();
                fail.notified().await;
                wire::send(
                    &mut peer,
                    &wire::Message::StreamAbort {
                        id,
                        error: cap::Error::Io,
                    },
                    WAIT,
                )
                .await
                .unwrap();
                assert_eq!(
                    wire::receive(&mut peer, WAIT).await.unwrap(),
                    wire::Message::StreamAborted { id }
                );
            });
            self.tasks.lock().unwrap().push(task);
            let (reader, writer) = tokio::io::split(node);
            Ok(AgentConnection {
                generation: NonZeroU64::MIN,
                reader: Box::new(reader),
                writer: Box::new(writer),
            })
        })
    }
}

#[tokio::test]
async fn network_half_close_reports_late_guest_write_failure() {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (path, _) = reserve(&f, 1640, 1641, 10).await;
    let half_closed = Arc::new(tokio::sync::Notify::new());
    let fail = Arc::new(tokio::sync::Notify::new());
    let tasks = Arc::new(Mutex::new(Vec::new()));
    let connector = Arc::new(LateNetworkFailure {
        half_closed: half_closed.clone(),
        fail: fail.clone(),
        tasks: tasks.clone(),
    });
    let server = start(f.s.clone(), f.node, connector, ChangeSignal::default()).await;
    let key = claim(&server, &f, &path).await;
    let ad = target(&server, &path, &key).await;
    let mut socket = network_ws(
        &server,
        &path,
        &key,
        ad.channel,
        json!({"operation":"network.tunnel","port":4242}),
    )
    .await;
    network_opened(&mut socket, true).await;
    socket
        .send(Message::Binary(b"queued".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(
        network_event(&mut socket).await,
        json!({"type":"half_close"})
    );
    send_network(&mut socket, json!({"type":"half_close"})).await;
    timeout(WAIT, half_closed.notified()).await.unwrap();
    fail.notify_one();
    network_problem(&mut socket, ErrorCode::CapabilityIo, 1013).await;
    join_peers(&tasks).await;
    timeout(WAIT, server.stop()).await.unwrap();
}
