use super::*;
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
            let cargo_test = std::env::current_exe().unwrap();
            let agent = cargo_test
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("canaveral-agent");
            assert!(
                agent.is_file(),
                "build the fixture with cargo build -p canaveral-agent --locked"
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

async fn start(
    store: Arc<MemoryStore>,
    node_id: Uuid,
    connector: Arc<dyn TargetConnector>,
    changes: ChangeSignal,
) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let config = ApiConfig {
        origin: base.clone(),
        secure: false,
        dashboard: None,
        limits: Limits::default(),
        change_signal: changes,
    };
    let (stopping, signals) = watch::channel(());
    let app = router_with_connector(store, config, node_id, connector, signals)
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
    Server {
        base,
        client: Client::builder().no_proxy().timeout(WAIT).build().unwrap(),
        shutdown: Some(shutdown),
        task,
    }
}

async fn reserve(f: &Fixture, request: u128, lease: u128, cpu: u64) -> (String, EphemeralLease) {
    let node = NodeActor {
        node_id: f.node,
        incarnation: 1,
    };
    let token = f.key.as_str();
    let key = Actor::ProjectKey(verifier(CredentialKind::ProjectKey, token));
    let request_id = id(request);
    let lease_id = id(lease);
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

async fn claim(server: &Server, f: &Fixture, lease_path: &str) -> Auth {
    let path = format!("{lease_path}/key");
    let operation = Uuid::new_v4();
    let issued = server
        .send_id(
            Method::PUT,
            &path,
            &Auth::key(&f.key),
            None,
            None,
            operation,
        )
        .await;
    issued.assert_status(201);
    assert_eq!(issued.headers["cache-control"], "no-store");
    let token = issued.json()["leaseKey"].as_str().unwrap().to_owned();
    for op in [operation, Uuid::new_v4()] {
        server
            .send_id(Method::PUT, &path, &Auth::key(&f.key), None, None, op)
            .await
            .code(ErrorCode::LeaseKeyAlreadyIssued);
    }
    Auth(Some(format!("LeaseKey {token}")))
}

async fn ws(server: &Server, base: &str, auth: &Auth) -> Socket {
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
        .insert("sec-websocket-protocol", STREAM_PROTOCOL.parse().unwrap());
    let (socket, response) = timeout(WAIT, connect_async(request))
        .await
        .unwrap()
        .unwrap();
    Reply {
        status: 101,
        headers: response.headers().clone(),
        bytes: Vec::new(),
    }
    .validate(&Method::GET, &path);
    socket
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
            cap::Reply::Error(serde_json::from_value(reply["problem"]["code"].clone()).unwrap())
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
            cap::Reply::Error(serde_json::from_value(result["code"].clone()).unwrap())
        }
    }

    async fn progress(&mut self) {
        tokio::task::yield_now().await;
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
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let root = tempfile::tempdir().unwrap();
    let (connector, mut exits) = connector(root.path());
    let server = start(f.s.clone(), f.node, connector, ChangeSignal::default()).await;

    let (path, _) = reserve(&f, 990, 991, 1).await;
    let key = claim(&server, &f, &path).await;
    let mut files = Harness::new(&server, path, key).await;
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
    assert!(rustix::process::test_kill_process(pid).is_err());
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
    let server = f.serve().await;
    let ad = format!("{path}/capabilities");
    let issue_path = format!("{path}/key");
    server
        .send(
            Method::PUT,
            &issue_path,
            f.auth("project_owner"),
            None,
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
            None,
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
                process: process("/bin/cat", &[]),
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
            tokio::spawn(async move {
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
}

#[tokio::test]
async fn in_flight_streams_end_on_release_expiry_and_preemption() {
    for (index, end) in [End::Release, End::Expire, End::Preempt]
        .into_iter()
        .enumerate()
    {
        eprintln!("lease revocation fixture {index} {end:?}");
        let f = Fixture::build().await;
        seed_ephemeral_matrix(&f, "submitEphemeral").await;
        let (base, lease) = reserve(&f, 950, 951, 10).await;
        let (ready, mut ready_events) = mpsc::unbounded_channel();
        let (requested, mut requests) = mpsc::unbounded_channel();
        let changes = ChangeSignal::default();
        let server = start(
            f.s.clone(),
            f.node,
            Arc::new(FixturePeer {
                ready,
                requested,
                oversized: None,
            }),
            changes.clone(),
        )
        .await;
        let key = claim(&server, &f, &base).await;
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

        match end {
            End::Release => {
                let path = format!(
                    "{}/ephemeral-requests/{}/release",
                    f.project_path(),
                    id(950)
                );
                server
                    .send(Method::PUT, &path, &Auth::key(&f.key), None, None)
                    .await
                    .assert_status(200);
            }
            End::Expire => {
                canaveral_domain::testing::tick_to(&*f.s, lease.deadline).await;
                changes.notify();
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
                let Applied::EphemeralNotices(notices) = proposal(
                    &f.s,
                    Actor::Node(lease.node),
                    Mutation::NoticeEphemeralPreemption {
                        trigger: EphemeralPreemption::HigherPriority {
                            project: f.project,
                            request_id: id(952),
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
                proposal(
                    &f.s,
                    Actor::Node(lease.node),
                    Mutation::FinishEphemeralPreemption {
                        project: f.project,
                        request_id: id(950),
                        lease_id: lease.id,
                    },
                    None,
                    time(),
                )
                .await;
                changes.notify();
            }
        }
        let response = ws_frame(&mut socket).await;
        assert_eq!(response["problem"]["code"], "capability_lease_ended");
        server
            .send(
                Method::GET,
                &format!("{base}/capabilities"),
                &key,
                None,
                None,
            )
            .await
            .code(ErrorCode::NotFound);
        timeout(WAIT, server.stop()).await.unwrap();
    }
}

#[tokio::test]
async fn hostile_peer_and_stalled_queue_are_isolated() {
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (stalled, stall) = reserve(&f, 960, 961, 1).await;
    let (hostile, fault) = reserve(&f, 962, 963, 1).await;
    let (ready, mut ready_events) = mpsc::unbounded_channel();
    let (requested, mut requests) = mpsc::unbounded_channel();
    let server = start(
        f.s.clone(),
        f.node,
        Arc::new(FixturePeer {
            ready,
            requested,
            oversized: Some(fault.id),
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
        .send(Method::PUT, &path, &Auth::key(&f.key), None, None)
        .await
        .assert_status(200);
    let mut count = 0;
    while let Some(reply) = timeout(WAIT, queue.join_next()).await.unwrap() {
        let reply = reply.unwrap();
        reply.code(ErrorCode::CapabilityLeaseEnded);
        count += 1;
    }
    assert_eq!(count, 9);
    timeout(WAIT, server.stop()).await.unwrap();
}
