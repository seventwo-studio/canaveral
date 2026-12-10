use super::*;
use canaverald::{
    CapabilityProvider, HostCapabilityProvider, LifecycleAttempt, LifecycleAuthority,
    LifecycleDriver, LifecycleObservation, LifecycleOperation, LifecyclePower, LifecycleProvider,
    LifecycleSequence, LifecycleStatus, ProviderBindings,
};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, DuplexStream, ReadBuf};
use tokio::sync::Notify;

struct Running {
    connection: Option<AgentConnection>,
    generation: Option<NonZeroU64>,
    latest: Option<LifecycleObservation>,
}

struct ChildDriver {
    target: LeaseTarget,
    child: Arc<Connector>,
    state: tokio::sync::Mutex<Running>,
    gate_restart: bool,
    restart_entered: Notify,
    continue_restart: Notify,
    effects: AtomicUsize,
    checkpoint: Mutex<(Uuid, LifecycleSequence)>,
    restart_outcome: AtomicU8,
    wrong_generation: Mutex<Option<NonZeroU64>>,
    relay: Arc<ReplyGate>,
}

impl ChildDriver {
    async fn new(target: LeaseTarget, child: Arc<Connector>, gate_restart: bool) -> Arc<Self> {
        let connection = child.connect(target).await.unwrap();
        Arc::new(Self {
            target,
            child,
            state: tokio::sync::Mutex::new(Running {
                generation: Some(connection.generation),
                connection: Some(connection),
                latest: None,
            }),
            gate_restart,
            restart_entered: Notify::new(),
            continue_restart: Notify::new(),
            effects: AtomicUsize::new(0),
            checkpoint: Mutex::new((target.scope.lease_id, LifecycleSequence::Uninitialized)),
            restart_outcome: AtomicU8::new(0),
            wrong_generation: Mutex::new(None),
            relay: Arc::default(),
        })
    }

    fn power(state: &Running) -> LifecyclePower {
        match state.generation {
            Some(agent) => LifecyclePower::Running { agent: Some(agent) },
            None => LifecyclePower::Stopped,
        }
    }
}

impl LifecycleDriver for ChildDriver {
    fn status(&self, target: LeaseTarget) -> CapabilityFuture<'_, LifecycleStatus> {
        Box::pin(async move {
            assert_eq!(target, self.target);
            let (execution, ledger_sequence) = *self.checkpoint.lock().unwrap();
            Ok(LifecycleStatus {
                execution,
                ledger_sequence,
                power: Self::power(&*self.state.lock().await),
            })
        })
    }

    fn record_sequence(
        &self,
        target: LeaseTarget,
        execution: Uuid,
        expected: LifecycleSequence,
        next: LifecycleSequence,
    ) -> Result<(), ErrorCode> {
        assert_eq!(target, self.target);
        let mut checkpoint = self.checkpoint.lock().unwrap();
        if *checkpoint != (execution, expected) {
            return Err(ErrorCode::CapabilityUnavailable);
        }
        *checkpoint = (execution, next);
        Ok(())
    }

    fn apply<'a>(
        &'a self,
        attempt: LifecycleAttempt,
        authority: &'a dyn LifecycleAuthority,
    ) -> CapabilityFuture<'a, Option<LifecycleObservation>> {
        Box::pin(async move {
            assert_eq!(attempt.target, self.target);
            assert_eq!(attempt.execution, self.target.scope.lease_id);
            if self.gate_restart && attempt.operation == LifecycleOperation::Restart {
                self.restart_entered.notify_one();
                self.continue_restart.notified().await;
            }
            authority.check().await?;
            assert!(
                !self.relay.attached.load(Ordering::SeqCst),
                "agent must disconnect before the power effect"
            );
            let mut state = self.state.lock().await;
            let restart = attempt.operation == LifecycleOperation::Restart;
            self.effects.fetch_add(1, Ordering::SeqCst);
            let outcome = self.restart_outcome.load(Ordering::SeqCst);
            if restart && outcome == 1 {
                return Ok(None);
            }
            if restart && outcome == 2 {
                return Ok(Some(LifecycleObservation {
                    attempt,
                    power: Self::power(&state),
                    result: Ok(()),
                }));
            }
            if matches!(
                attempt.operation,
                LifecycleOperation::Stop | LifecycleOperation::Restart
            ) {
                state.connection = None;
                state.generation = None;
            }
            if matches!(
                attempt.operation,
                LifecycleOperation::Start | LifecycleOperation::Restart
            ) && state.connection.is_none()
            {
                let fresh = self.child.connect(self.target).await?;
                state.generation = Some(fresh.generation);
                state.connection = Some(fresh);
            }
            let observed = LifecycleObservation {
                attempt,
                power: Self::power(&state),
                result: Ok(()),
            };
            state.latest = Some(observed);
            Ok(Some(observed))
        })
    }

    fn observe(
        &self,
        attempt: LifecycleAttempt,
    ) -> CapabilityFuture<'_, Option<LifecycleObservation>> {
        Box::pin(async move {
            Ok(self
                .state
                .lock()
                .await
                .latest
                .filter(|observed| observed.attempt == attempt))
        })
    }
}

struct HostInput;
impl HostCapabilityProvider for HostInput {
    fn advertisement(&self, _: LeaseTarget) -> cap::Advertisement {
        let limits = cap::Limits {
            env_entries: 8,
            ..Default::default()
        };
        cap::Advertisement {
            managed_staging: false,
            version: cap::VERSION,
            operations: vec![cap::Operation::InputText],
            limits,
        }
    }

    fn invoke(
        &self,
        _: LeaseTarget,
        _: Uuid,
        request: cap::Request,
    ) -> CapabilityFuture<'_, cap::Reply> {
        Box::pin(async move {
            tokio::task::yield_now().await;
            assert_eq!(request.operation, cap::Operation::InputText);
            Ok(cap::Reply::from_result(Ok(cap::Empty {})))
        })
    }
}

#[derive(Default)]
struct ReplyGate {
    attached: AtomicBool,
    armed: AtomicBool,
    blocked: Notify,
    finished: Notify,
}

struct GatedReader {
    reader: DuplexStream,
    _close: oneshot::Sender<()>,
    gate: Arc<ReplyGate>,
}

impl Drop for GatedReader {
    fn drop(&mut self) {
        self.gate.attached.store(false, Ordering::SeqCst);
    }
}

impl AsyncRead for GatedReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.reader).poll_read(cx, bytes)
    }
}

impl ReplyGate {
    fn wrap(self: &Arc<Self>, mut connection: AgentConnection) -> AgentConnection {
        let (reader, mut writer) = tokio::io::duplex(8192);
        let (close, dropped) = oneshot::channel::<()>();
        let gate = self.clone();
        let mut guest = connection.reader;
        tokio::spawn(async move {
            let relay = async {
                while let Ok(message) = wire::receive(&mut guest, wire::IO_TIMEOUT).await {
                    if matches!(message, wire::Message::Reply { .. })
                        && gate.armed.swap(false, Ordering::SeqCst)
                    {
                        gate.blocked.notify_one();
                        std::future::pending::<()>().await;
                    }
                    if wire::send(&mut writer, &message, wire::IO_TIMEOUT)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            };
            tokio::select! {
                _ = dropped => {}
                () = relay => {}
            }
            gate.finished.notify_one();
        });
        assert!(!self.attached.swap(true, Ordering::SeqCst));
        connection.reader = Box::new(GatedReader {
            reader,
            _close: close,
            gate: self.clone(),
        });
        connection
    }
}

struct ChildSupervisor {
    driver: Arc<ChildDriver>,
    provider: Arc<LifecycleProvider>,
    mixed: bool,
}

impl TargetConnector for ChildSupervisor {
    fn connect(&self, target: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        Box::pin(async move {
            assert_eq!(target, self.driver.target);
            if let Some(stale) = self.driver.wrong_generation.lock().unwrap().take() {
                let (node, mut peer) = tokio::io::duplex(8192);
                tokio::spawn(async move {
                    let Ok(wire::Message::Hello { binding, .. }) =
                        wire::receive(&mut peer, WAIT).await
                    else {
                        return;
                    };
                    assert_eq!(binding.generation, stale.get());
                    wire::send(
                        &mut peer,
                        &wire::Message::Ready {
                            version: wire::VERSION,
                            binding,
                            advertisement: cap::Advertisement {
                                managed_staging: false,
                                version: cap::VERSION,
                                operations: vec![cap::Operation::FilesStat],
                                limits: Default::default(),
                            },
                        },
                        WAIT,
                    )
                    .await
                    .unwrap();
                    // A valid but stale agent can speak the current framing.
                    let _ = wire::receive(&mut peer, WAIT).await;
                });
                let (read, write) = tokio::io::split(node);
                return Ok(AgentConnection {
                    generation: stale,
                    reader: Box::new(read),
                    writer: Box::new(write),
                });
            }
            self.driver
                .state
                .lock()
                .await
                .connection
                .take()
                .ok_or(ErrorCode::CapabilityUnavailable)
                .map(|connection| self.driver.relay.wrap(connection))
        })
    }

    fn providers(&self, _: LeaseTarget) -> ProviderBindings {
        if self.mixed {
            let mut providers = ProviderBindings::guest();
            providers.bind(
                cap::Operation::InputText,
                Some(CapabilityProvider::Host(Arc::new(HostInput))),
            );
            providers
        } else {
            // The child still executes each power transition, while this
            // conformance fixture exercises only the node-side provider.
            ProviderBindings::default()
        }
    }

    fn lifecycle(&self, target: LeaseTarget) -> Option<Arc<LifecycleProvider>> {
        (target == self.driver.target).then(|| self.provider.clone())
    }
}

struct LifecycleFixture {
    server: CapabilityServer,
    fixture: Fixture,
    lease: EphemeralLease,
    base: String,
    key: Auth,
    driver: Arc<ChildDriver>,
    exits: mpsc::UnboundedReceiver<ExitStatus>,
    _root: tempfile::TempDir,
}

impl LifecycleFixture {
    async fn new(mixed: bool, gate_restart: bool) -> Self {
        let fixture = Fixture::build().await;
        seed_ephemeral_matrix(&fixture, "submitEphemeral").await;
        let (base, lease) = reserve(&fixture, 1870, 1871, 10).await;
        let assigned = LeaseTarget {
            scope: canaveral_domain::LeaseScope {
                project: fixture.project,
                request_id: id(1870),
                lease_id: lease.id,
            },
            node: lease.node,
        };
        let root = tempfile::tempdir().unwrap();
        let (connector, exits) = connector(root.path());
        let driver = ChildDriver::new(assigned, connector, gate_restart).await;
        std::fs::write(
            root.path().join(lease.id.to_string()).join("transfer"),
            b"fixture",
        )
        .unwrap();
        let provider = LifecycleProvider::create(root.path(), assigned, driver.clone())
            .await
            .unwrap();
        let connector = Arc::new(ChildSupervisor {
            driver: driver.clone(),
            provider: provider.clone(),
            mixed,
        });
        let server = start(
            fixture.s.clone(),
            fixture.node,
            connector,
            ChangeSignal::default(),
        )
        .await;
        let key = claim(&server, &fixture, &base).await;
        Self {
            server,
            fixture,
            lease,
            base,
            key,
            driver,
            exits,
            _root: root,
        }
    }

    async fn ad(&self) -> TargetAdvertisement {
        target(&self.server, &self.base, &self.key).await
    }

    async fn invoke(&self, channel: Uuid, operation: cap::Operation, id: u128) -> Reply {
        let path = format!(
            "{}/capabilities/{}",
            self.base,
            operation.wire_name().unwrap()
        );
        self.server
            .send_id(
                Method::PUT,
                &path,
                &self.key,
                Some(json!(CapabilityCall {
                    channel,
                    request: cap::Request::new(operation, None, cap::Empty {}).unwrap()
                })),
                None,
                Uuid::from_u128(id),
            )
            .await
    }

    async fn child_exited(&mut self) {
        assert!(timeout(WAIT, self.exits.recv())
            .await
            .unwrap()
            .unwrap()
            .success());
    }
}

impl conformance::lifecycle::Harness for LifecycleFixture {
    async fn invoke(&mut self, operation: cap::Operation, operation_id: u128) -> cap::Result<()> {
        let ad = self.ad().await;
        let result = LifecycleFixture::invoke(self, ad.channel, operation, operation_id).await;
        if result.status == 200 {
            assert_eq!(result.json(), json!({}));
            Ok(())
        } else {
            result.code(ErrorCode::OperationConflict);
            Err(cap::Error::Conflict)
        }
    }
}

#[tokio::test]
async fn lifecycle_conformance_against_child_driver() {
    let mut f = LifecycleFixture::new(false, false).await;
    conformance::lifecycle::replay(&mut f).await;
    assert_eq!(f.driver.effects.load(Ordering::SeqCst), 3);
    f.child_exited().await;
    f.child_exited().await;
    let ad = f.ad().await;
    for operation in [
        cap::Operation::LifecycleSnapshot,
        cap::Operation::LifecycleRestore,
    ] {
        assert!(!ad.advertisement.supports(operation));
        f.invoke(ad.channel, operation, 9)
            .await
            .code(ErrorCode::CapabilityUnsupported);
    }
    let path = format!("{}/capabilities/lifecycle.start", f.base);
    let no_operation_id = f
        .server
        .request(Method::PUT, &path, &f.key)
        .json(&CapabilityCall {
            channel: ad.channel,
            request: cap::Request::new(cap::Operation::LifecycleStart, None, cap::Empty {})
                .unwrap(),
        });
    f.server
        .checked(no_operation_id, Method::PUT, &path)
        .await
        .code(ErrorCode::InvalidRequest);
    assert_eq!(
        f.invoke(ad.channel, cap::Operation::LifecycleStart, 3)
            .await
            .status,
        409
    );
    let last = f.driver.state.lock().await.connection.take().unwrap();
    drop(last);
    f.child_exited().await;
    timeout(WAIT, f.server.stop()).await.unwrap();
}

#[tokio::test]
async fn lifecycle_mixed_advertisement_and_stale_agent_after_restart() {
    use cap::Operation::*;
    let mut f = LifecycleFixture::new(true, false).await;
    let before = f.ad().await;
    assert!(before.advertisement.supports(FilesStat));
    assert!(before.advertisement.supports(InputText));
    assert!(before.advertisement.supports(LifecycleRestart));
    assert_eq!(before.advertisement.limits.env_entries, 8);
    let input = |text: &str| CapabilityCall {
        channel: before.channel,
        request: cap::Request::new(InputText, Some(1), cap::Text { text: text.into() }).unwrap(),
    };
    let input_path = format!("{}/capabilities/input.text", f.base);
    for _ in 0..2 {
        f.server
            .send(
                Method::PUT,
                &input_path,
                &f.key,
                Some(json!(input("text"))),
                None,
            )
            .await
            .assert_status(200);
    }
    f.server
        .send(
            Method::PUT,
            &input_path,
            &f.key,
            Some(json!(input("changed"))),
            None,
        )
        .await
        .code(ErrorCode::CapabilityConflict);
    let old = f.driver.state.lock().await.generation.unwrap();
    f.invoke(before.channel, LifecycleRestart, 22)
        .await
        .assert_status(200);
    f.child_exited().await;
    *f.driver.wrong_generation.lock().unwrap() = Some(old);

    let during = f.ad().await;
    assert_ne!(before.channel, during.channel);
    assert!(!during.advertisement.supports(FilesStat));
    f.server
        .send(
            Method::PUT,
            &format!("{}/capabilities/files.stat", f.base),
            &f.key,
            Some(json!(stat(before.channel))),
            None,
        )
        .await
        .code(ErrorCode::CapabilityChannelLost);

    let fresh = timeout(WAIT, async {
        loop {
            let ad = f.ad().await;
            if ad.advertisement.supports(FilesStat) {
                break ad;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fresh.channel, during.channel);
    assert_ne!(f.driver.state.lock().await.generation, Some(old));
    f.server
        .send(
            Method::PUT,
            &format!("{}/capabilities/files.stat", f.base),
            &f.key,
            Some(json!(stat(fresh.channel))),
            None,
        )
        .await
        .assert_status(200);
    let restarted = f.invoke(fresh.channel, LifecycleRestart, 22).await;
    restarted.assert_status(200);
    assert_eq!(f.driver.effects.load(Ordering::SeqCst), 1);
    assert_eq!(f.ad().await.channel, fresh.channel);
    timeout(WAIT, f.server.stop()).await.unwrap();
}

#[tokio::test]
async fn lease_end_wins_over_restart_and_prevents_start() {
    use cap::Operation::*;
    let mut f = LifecycleFixture::new(true, true).await;
    let ad = f.ad().await;
    let driver = f.driver.clone();
    let method = Method::PUT;
    let path = format!("{}/capabilities/lifecycle.restart", f.base);
    let request = f
        .server
        .request(method.clone(), &path, &f.key)
        .header("Operation-Id", Uuid::from_u128(51).to_string())
        .json(&CapabilityCall {
            channel: ad.channel,
            request: cap::Request::new(LifecycleRestart, None, cap::Empty {}).unwrap(),
        });
    let restarting = tokio::spawn(async move { collect(request.send().await.unwrap()).await });
    timeout(WAIT, driver.restart_entered.notified())
        .await
        .unwrap();
    revoke(End::Release, &f.fixture, &mut f.server, &f.lease, 1870).await;
    let refused = timeout(WAIT, restarting).await.unwrap().unwrap();
    refused.validate(&method, &path);
    refused.code(ErrorCode::CapabilityLeaseEnded);
    driver.continue_restart.notify_one();
    assert_eq!(driver.effects.load(Ordering::SeqCst), 0);
    f.invoke(ad.channel, LifecycleStart, 52)
        .await
        .code(ErrorCode::NotFound);
    f.child_exited().await;
    timeout(WAIT, f.server.stop()).await.unwrap();
}

fn pid_from_output(bytes: &[u8]) -> Option<rustix::process::Pid> {
    let (line, _) = std::str::from_utf8(bytes).ok()?.split_once('\n')?;
    let pid = line.trim().parse::<i32>().ok()?;
    (pid > 0)
        .then(|| rustix::process::Pid::from_raw(pid))
        .flatten()
}

async fn channel_closed(socket: &mut Socket) {
    assert_eq!(
        ws_frame(socket).await["problem"]["code"],
        ErrorCode::CapabilityChannelLost.code(),
    );
    assert!(matches!(
        timeout(WAIT, socket.next()).await,
        Ok(Some(Ok(Message::Close(Some(frame))))) if u16::from(frame.code) == 4412
    ));
}

#[tokio::test]
async fn lifecycle_stop_closes_command_terminal_and_network_and_keeps_reservation() {
    use cap::Operation::*;
    let mut f = LifecycleFixture::new(true, false).await;
    let ad = f.ad().await;
    let mut terminal = Harness::new(&f.server, f.base.clone(), f.key.clone()).await;
    let mut command = Harness::new(&f.server, f.base.clone(), f.key.clone()).await;
    let workload = process("/bin/sh", &["-c", "echo $$; exec /bin/sleep 600"]);
    let command_id: cap::CommandId = command
        .invoke(CommandsRun, Some(1), &workload)
        .await
        .unwrap();
    let inspect = cap::Inspect {
        command: command_id.command,
        stdout: 0,
        stderr: 0,
    };
    let command_pid = timeout(WAIT, async {
        loop {
            let result: cap::CommandStatus = command
                .invoke(CommandsInspect, None, &inspect)
                .await
                .unwrap();
            if let Some(pid) = pid_from_output(result.stdout.data.as_slice()) {
                break pid;
            }
        }
    })
    .await
    .unwrap();
    let session: cap::TerminalId = terminal
        .invoke(
            TerminalOpen,
            Some(2),
            cap::TerminalOpen {
                process: workload,
                rows: 24,
                cols: 80,
            },
        )
        .await
        .unwrap();
    let attach = cap::TerminalRead {
        session: session.session,
        cursor: 0,
    };
    let terminal_pid = timeout(WAIT, async {
        loop {
            let result: cap::TerminalOutput = terminal
                .invoke(TerminalAttach, None, &attach)
                .await
                .unwrap();
            if let Some(pid) = pid_from_output(result.output.data.as_slice()) {
                break pid;
            }
        }
    })
    .await
    .unwrap();
    for pid in [command_pid, terminal_pid] {
        assert!(rustix::process::test_kill_process(pid).is_ok());
    }
    let service = loopback().await;
    let mut network = network_ws(
        &f.server,
        &f.base,
        &f.key,
        ad.channel,
        json!({"operation":"network.tunnel","port":service.local_addr().unwrap().port()}),
    )
    .await;
    network_opened(&mut network, true).await;
    let mut peer = timeout(WAIT, service.accept()).await.unwrap().unwrap().0;
    network_echo(&mut network, &mut peer, b"before stopping").await;

    let relay = f.driver.relay.clone();
    relay.armed.store(true, Ordering::SeqCst);
    let command_socket = command.socket.as_mut().unwrap();
    command_socket
        .send(Message::Text(
            serde_json::to_string(&CapabilityCall {
                channel: ad.channel,
                request: cap::Request::new(CommandsInspect, None, inspect).unwrap(),
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    timeout(WAIT, relay.blocked.notified()).await.unwrap();
    timeout(WAIT, f.invoke(ad.channel, LifecycleStop, 33))
        .await
        .unwrap()
        .assert_status(200);
    timeout(WAIT, async {
        tokio::join!(
            channel_closed(command_socket),
            channel_closed(terminal.socket.as_mut().unwrap()),
            network_problem(&mut network, ErrorCode::CapabilityChannelLost, 4412),
            async {
                assert_eq!(peer.read(&mut [0u8; 1]).await.unwrap(), 0);
            },
            relay.finished.notified(),
        );
    })
    .await
    .unwrap();
    drop(terminal);
    drop(command);
    f.child_exited().await;
    for pid in [command_pid, terminal_pid] {
        assert!(rustix::process::test_kill_process(pid).is_err());
    }
    let live = f
        .fixture
        .s
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::CapacityLedger { node: f.lease.node },
        })
        .await
        .unwrap()
        .unwrap()
        .value;
    let View::CapacityLedger(ledger) = live else {
        panic!("expected fixture ledger")
    };
    assert!(ledger.reservations.contains_key(&f.lease.id));
    timeout(WAIT, f.server.stop()).await.unwrap();
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct CrashEffect {
    attempt: LifecycleAttempt,
    power: LifecyclePower,
    applied: bool,
}

struct CrashDriver {
    directory: PathBuf,
    boundary: String,
    recovery: bool,
}

impl CrashDriver {
    fn effects(&self) -> Vec<CrashEffect> {
        match std::fs::read(self.directory.join("effects.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("read crash driver state: {error}"),
        }
    }

    fn sequence(&self) -> LifecycleSequence {
        match std::fs::read(self.directory.join("sequence.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                LifecycleSequence::Uninitialized
            }
            Err(error) => panic!("read crash driver sequence: {error}"),
        }
    }

    fn mark(&self) {
        std::fs::write(self.directory.join("kill-ready"), self.boundary.as_bytes()).unwrap();
    }
}

impl LifecycleDriver for CrashDriver {
    fn status(&self, target: LeaseTarget) -> CapabilityFuture<'_, LifecycleStatus> {
        Box::pin(async move {
            Ok(LifecycleStatus {
                execution: target.scope.lease_id,
                ledger_sequence: self.sequence(),
                power: self
                    .effects()
                    .last()
                    .map_or(LifecyclePower::Running { agent: None }, |effect| {
                        effect.power
                    }),
            })
        })
    }

    fn record_sequence(
        &self,
        target: LeaseTarget,
        execution: Uuid,
        expected: LifecycleSequence,
        next: LifecycleSequence,
    ) -> Result<(), ErrorCode> {
        use std::io::Write;
        assert_eq!(execution, target.scope.lease_id);
        assert_eq!(expected, self.sequence());
        if !self.recovery
            && self.boundary == "ledger-before-confirm"
            && next == LifecycleSequence::Committed(1)
        {
            self.mark();
            loop {
                std::thread::park();
            }
        }
        let mut file = tempfile::NamedTempFile::new_in(&self.directory).unwrap();
        file.write_all(&serde_json::to_vec(&next).unwrap()).unwrap();
        file.as_file().sync_all().unwrap();
        file.persist(self.directory.join("sequence.json")).unwrap();
        std::fs::File::open(&self.directory)
            .unwrap()
            .sync_all()
            .unwrap();
        if !self.recovery
            && self.boundary == "sequence-before-ledger"
            && next == LifecycleSequence::Updating(1)
        {
            self.mark();
            loop {
                std::thread::park();
            }
        }
        Ok(())
    }

    fn apply<'a>(
        &'a self,
        attempt: LifecycleAttempt,
        authority: &'a dyn LifecycleAuthority,
    ) -> CapabilityFuture<'a, Option<LifecycleObservation>> {
        Box::pin(async move {
            use std::io::Write;
            authority.check().await?;
            if !self.recovery && self.boundary == "after-intent" {
                self.mark();
                std::future::pending::<()>().await;
            }
            let applied = self.recovery || self.boundary != "before-effect";
            let power = if applied && attempt.operation == LifecycleOperation::Stop {
                LifecyclePower::Stopped
            } else {
                LifecyclePower::Running { agent: None }
            };
            let mut effects = self.effects();
            assert!(effects
                .iter()
                .all(|effect| effect.attempt.operation_id != attempt.operation_id));
            effects.push(CrashEffect {
                attempt,
                power,
                applied,
            });
            // The mock driver persists positive or negative evidence
            // independently of the daemon's intent/receipt ledger.
            let mut file = tempfile::NamedTempFile::new_in(&self.directory).unwrap();
            file.write_all(&serde_json::to_vec(&effects).unwrap())
                .unwrap();
            file.as_file().sync_all().unwrap();
            file.persist(self.directory.join("effects.json")).unwrap();
            std::fs::File::open(&self.directory)
                .unwrap()
                .sync_all()
                .unwrap();
            if !self.recovery && matches!(self.boundary.as_str(), "before-effect" | "after-effect")
            {
                self.mark();
                std::future::pending::<()>().await;
            }
            Ok(Some(LifecycleObservation {
                attempt,
                power,
                result: Ok(()),
            }))
        })
    }

    fn observe(
        &self,
        attempt: LifecycleAttempt,
    ) -> CapabilityFuture<'_, Option<LifecycleObservation>> {
        Box::pin(async move {
            if self.recovery && self.boundary == "after-intent" && self.effects().is_empty() {
                // In this fixture an effect is registered before dispatch.
                // The only executor has been killed before recovery starts.
                return Ok(Some(LifecycleObservation {
                    attempt,
                    power: LifecyclePower::Running { agent: None },
                    result: Err(ErrorCode::CapabilityCancelled),
                }));
            }
            Ok(self
                .effects()
                .into_iter()
                .find(|effect| effect.attempt == attempt)
                .map(|effect| LifecycleObservation {
                    attempt,
                    power: effect.power,
                    result: if effect.applied {
                        Ok(())
                    } else {
                        Err(ErrorCode::CapabilityCancelled)
                    },
                }))
        })
    }
}

struct CrashSupervisor {
    target: LeaseTarget,
    provider: Arc<LifecycleProvider>,
}

impl TargetConnector for CrashSupervisor {
    fn connect(&self, _: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        panic!("host-only Lifecycle must not open the guest transport")
    }
    fn providers(&self, _: LeaseTarget) -> ProviderBindings {
        ProviderBindings::default()
    }
    fn lifecycle(&self, target: LeaseTarget) -> Option<Arc<LifecycleProvider>> {
        (self.target == target).then(|| self.provider.clone())
    }
}

#[tokio::test]
async fn lifecycle_crash_worker() {
    let Some(directory) = std::env::var_os("CANAVERAL_TEST_LIFECYCLE_DIR").map(PathBuf::from)
    else {
        return;
    };
    let boundary = std::env::var("CANAVERAL_TEST_LIFECYCLE_BOUNDARY").unwrap();
    let recovery = std::env::var_os("CANAVERAL_TEST_LIFECYCLE_RECOVERY").is_some();
    let f = Fixture::build().await;
    seed_ephemeral_matrix(&f, "submitEphemeral").await;
    let (base, lease) = reserve(&f, 1890, 1891, 1).await;
    let assigned = LeaseTarget {
        scope: canaveral_domain::LeaseScope {
            project: f.project,
            request_id: id(1890),
            lease_id: lease.id,
        },
        node: lease.node,
    };
    let driver = Arc::new(CrashDriver {
        directory: directory.clone(),
        boundary: boundary.clone(),
        recovery,
    });
    let provider = if recovery {
        LifecycleProvider::open(&directory, assigned, driver.clone()).await
    } else {
        LifecycleProvider::create(&directory, assigned, driver.clone()).await
    }
    .unwrap();
    let server = start(
        f.s.clone(),
        f.node,
        Arc::new(CrashSupervisor {
            target: assigned,
            provider,
        }),
        ChangeSignal::default(),
    )
    .await;
    let key = claim(&server, &f, &base).await;
    let invoke = |operation: cap::Operation, operation_id: u128| {
        let path = format!("{base}/capabilities/{}", operation.wire_name().unwrap());
        let server = &server;
        let key = &key;
        let base = &base;
        async move {
            let ad = target(server, base, key).await;
            server
                .send_id(
                    Method::PUT,
                    &path,
                    key,
                    Some(json!(CapabilityCall {
                        channel: ad.channel,
                        request: cap::Request::new(operation, None, cap::Empty {}).unwrap(),
                    })),
                    None,
                    id(operation_id),
                )
                .await
        }
    };
    if !recovery {
        invoke(cap::Operation::LifecycleStop, 1)
            .await
            .assert_status(200);
        assert_eq!(boundary, "after-receipt");
        driver.mark();
        std::future::pending::<()>().await;
    }
    if matches!(
        boundary.as_str(),
        "sequence-before-ledger" | "ledger-before-confirm"
    ) {
        assert_eq!(driver.sequence(), LifecycleSequence::Updating(1));
        invoke(cap::Operation::LifecycleStop, 1)
            .await
            .code(ErrorCode::CapabilityUnavailable);
        invoke(cap::Operation::LifecycleStart, 2)
            .await
            .code(ErrorCode::CapabilityUnavailable);
        assert!(driver.effects().is_empty());
        timeout(WAIT, server.stop()).await.unwrap();
        return;
    }
    let replay = timeout(WAIT, async {
        loop {
            let reply = invoke(cap::Operation::LifecycleStop, 1).await;
            if reply.status != 503 {
                break reply;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    if matches!(boundary.as_str(), "after-intent" | "before-effect") {
        replay.code(ErrorCode::CapabilityCancelled);
    } else {
        replay.assert_status(200);
    }
    invoke(cap::Operation::LifecycleStart, 1)
        .await
        .code(ErrorCode::OperationConflict);
    let prior = usize::from(boundary != "after-intent");
    assert_eq!(driver.effects().len(), prior);
    invoke(cap::Operation::LifecycleStart, 2)
        .await
        .assert_status(200);
    let effects = driver.effects();
    assert_eq!(effects.len(), prior + 1);
    if prior != 0 {
        assert_eq!(effects[0].applied, boundary != "before-effect");
    }
    assert!(effects[prior].applied);
    timeout(WAIT, server.stop()).await.unwrap();
}

#[tokio::test]
async fn lifecycle_daemon_crash_recovers_each_effect_boundary() {
    use std::os::unix::process::ExitStatusExt;
    for boundary in [
        "sequence-before-ledger",
        "ledger-before-confirm",
        "after-intent",
        "before-effect",
        "after-effect",
        "after-receipt",
    ] {
        let directory = tempfile::tempdir().unwrap();
        let scratch = directory.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let process = |recover| {
            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "capability_routes::lifecycle::lifecycle_crash_worker",
                ])
                .env("TMPDIR", &scratch)
                .env("CANAVERAL_TEST_LIFECYCLE_DIR", directory.path())
                .env("CANAVERAL_TEST_LIFECYCLE_BOUNDARY", boundary)
                .kill_on_drop(true);
            if recover {
                child.env("CANAVERAL_TEST_LIFECYCLE_RECOVERY", "1");
            }
            child.spawn().unwrap()
        };
        let mut running = process(false);
        timeout(WAIT, async {
            while std::fs::read(directory.path().join("kill-ready"))
                .as_deref()
                .ok()
                != Some(boundary.as_bytes())
            {
                assert!(
                    running.try_wait().unwrap().is_none(),
                    "{boundary} worker exited before its gate"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing crash gate {boundary}"));
        if matches!(boundary, "sequence-before-ledger" | "ledger-before-confirm") {
            let bytes = std::fs::read(directory.path().join("lifecycle.json")).unwrap();
            let ledger: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                ledger["sequence"],
                u64::from(boundary == "ledger-before-confirm")
            );
        }
        running.start_kill().unwrap();
        assert_eq!(
            timeout(WAIT, running.wait())
                .await
                .unwrap()
                .unwrap()
                .signal(),
            Some(9)
        );
        let status = timeout(WAIT, process(true).wait()).await.unwrap().unwrap();
        assert!(
            status.success(),
            "recovery after {boundary} failed: {status}"
        );
    }
}

#[tokio::test]
async fn lifecycle_refuses_an_ending_lease_during_preemption_notice() {
    let f = LifecycleFixture::new(true, false).await;
    let ad = f.ad().await;
    let mut spec = ephemeral_spec();
    spec.priority = 7;
    proposal(
        &f.fixture.s,
        Actor::ProjectKey(verifier(CredentialKind::ProjectKey, &f.fixture.key)),
        Mutation::SubmitEphemeral {
            project: f.fixture.project,
            request_id: id(1880),
            spec,
        },
        None,
        time(),
    )
    .await;
    let generation = super::generation_body(&f.fixture, id(1880)).await["generation"]
        .as_u64()
        .unwrap();
    let Applied::EphemeralHold(Some(EphemeralHoldGrant { notices, .. })) = proposal(
        &f.fixture.s,
        Actor::Node(f.lease.node),
        Mutation::NoticeEphemeralPreemption {
            trigger: EphemeralPreemption::HigherPriority {
                project: f.fixture.project,
                request_id: id(1880),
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
    assert_eq!(notices[0].lease_id, f.lease.id);
    // Ordinary capability authorization remains valid before the notice expires.
    f.server
        .send(
            Method::PUT,
            &format!("{}/capabilities/files.stat", f.base),
            &f.key,
            Some(json!(stat(ad.channel))),
            None,
        )
        .await
        .assert_status(200);
    f.invoke(ad.channel, cap::Operation::LifecycleRestart, 91)
        .await
        .code(ErrorCode::CapabilityLeaseEnded);
    assert_eq!(f.driver.effects.load(Ordering::SeqCst), 0);
    timeout(WAIT, f.server.stop()).await.unwrap();
}

#[tokio::test]
async fn lifecycle_http_holds_missing_or_old_ledger_and_refuses_stale_agent() {
    for rollback in [false, true] {
        let mut f = LifecycleFixture::new(true, false).await;
        let ledger = f._root.path().join("lifecycle.json");
        let before = std::fs::read(&ledger).unwrap();
        f.driver.restart_outcome.store(1, Ordering::SeqCst);
        let ad = f.ad().await;
        assert!(ad.advertisement.supports(cap::Operation::FilesStat));
        f.invoke(ad.channel, cap::Operation::LifecycleRestart, 1)
            .await
            .code(ErrorCode::CapabilityUnavailable);
        f.child_exited().await;
        let LifecycleFixture {
            server,
            fixture,
            base,
            key,
            driver,
            _root: root,
            ..
        } = f;
        server.stop().await;
        if rollback {
            std::fs::write(&ledger, before).unwrap();
        } else {
            std::fs::remove_file(&ledger).unwrap();
        }
        let old = driver.state.lock().await.generation.unwrap();
        *driver.wrong_generation.lock().unwrap() = Some(old);
        let provider = LifecycleProvider::open(root.path(), driver.target, driver.clone())
            .await
            .unwrap();
        let server = start(
            fixture.s.clone(),
            fixture.node,
            Arc::new(ChildSupervisor {
                driver: driver.clone(),
                provider,
                mixed: true,
            }),
            ChangeSignal::default(),
        )
        .await;
        let ad = target(&server, &base, &key).await;
        assert!(!ad.advertisement.supports(cap::Operation::FilesStat));
        assert!(ad.advertisement.supports(cap::Operation::LifecycleRestart));
        assert!(ad.advertisement.supports(cap::Operation::InputText));
        server
            .send(
                Method::PUT,
                &format!("{base}/capabilities/files.stat"),
                &key,
                Some(json!(stat(ad.channel))),
                None,
            )
            .await
            .code(ErrorCode::CapabilityUnsupported);
        for (operation, number) in [
            (cap::Operation::LifecycleRestart, 1),
            (cap::Operation::LifecycleStart, 2),
        ] {
            server
                .send_id(
                    Method::PUT,
                    &format!("{base}/capabilities/{}", operation.wire_name().unwrap()),
                    &key,
                    Some(json!(CapabilityCall {
                        channel: ad.channel,
                        request: cap::Request::new(operation, None, cap::Empty {}).unwrap()
                    })),
                    None,
                    id(number),
                )
                .await
                .code(ErrorCode::CapabilityUnavailable);
        }
        assert_eq!(driver.effects.load(Ordering::SeqCst), 1);
        assert_eq!(*driver.wrong_generation.lock().unwrap(), Some(old));
        server.stop().await;
    }
}

#[tokio::test]
async fn lifecycle_http_restart_refuses_an_unchanged_agent() {
    let mut f = LifecycleFixture::new(true, false).await;
    f.driver.restart_outcome.store(2, Ordering::SeqCst);
    let initial = f.ad().await;
    f.invoke(initial.channel, cap::Operation::LifecycleRestart, 81)
        .await
        .code(ErrorCode::CapabilityUnavailable);
    f.child_exited().await;
    let held = f.ad().await;
    assert_ne!(initial.channel, held.channel);
    assert!(!held.advertisement.supports(cap::Operation::FilesStat));
    f.invoke(held.channel, cap::Operation::LifecycleRestart, 81)
        .await
        .code(ErrorCode::CapabilityUnavailable);
    assert_eq!(f.driver.effects.load(Ordering::SeqCst), 1);
    f.server.stop().await;
}

#[tokio::test]
async fn lifecycle_http_reports_agent_drift_and_execution_replacement() {
    let mut f = LifecycleFixture::new(true, false).await;
    let initial = f.ad().await;
    assert!(initial.advertisement.supports(cap::Operation::FilesStat));
    {
        let mut state = f.driver.state.lock().await;
        let old = state.generation.unwrap().get();
        state.generation = NonZeroU64::new(old.wrapping_add(1).max(1));
    }
    let file = format!("{}/capabilities/files.stat", f.base);
    f.server
        .send(
            Method::PUT,
            &file,
            &f.key,
            Some(json!(stat(initial.channel))),
            None,
        )
        .await
        .code(ErrorCode::CapabilityChannelLost);
    f.child_exited().await;
    let drifted = f.ad().await;
    assert!(!drifted.advertisement.supports(cap::Operation::FilesStat));
    f.server
        .send(
            Method::PUT,
            &file,
            &f.key,
            Some(json!(stat(drifted.channel))),
            None,
        )
        .await
        .code(ErrorCode::CapabilityUnsupported);
    f.invoke(drifted.channel, cap::Operation::LifecycleRestart, 82)
        .await
        .assert_status(200);
    let restored = f.ad().await;
    assert!(restored.advertisement.supports(cap::Operation::FilesStat));

    f.driver.checkpoint.lock().unwrap().0 = id(999);
    f.invoke(restored.channel, cap::Operation::LifecycleStop, 83)
        .await
        .code(ErrorCode::CapabilityUnavailable);
    f.server
        .send(
            Method::PUT,
            &file,
            &f.key,
            Some(json!(stat(restored.channel))),
            None,
        )
        .await
        .code(ErrorCode::CapabilityChannelLost);
    f.child_exited().await;
    let replaced = f.ad().await;
    assert!(!replaced.advertisement.supports(cap::Operation::FilesStat));
    f.invoke(replaced.channel, cap::Operation::LifecycleRestart, 84)
        .await
        .code(ErrorCode::CapabilityUnavailable);
    assert_eq!(f.driver.effects.load(Ordering::SeqCst), 1);
    f.server.stop().await;
}
