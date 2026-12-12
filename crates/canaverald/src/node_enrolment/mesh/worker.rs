//! Owner-only local RPC to the native adapter in the mesh network namespace.
use super::*;
use clap::Args;
use tokio::net::UnixStream;

#[derive(Args)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct Worker {
    #[arg(long)]
    socket: PathBuf,
    #[arg(long)]
    bpffs: PathBuf,
    #[arg(long)]
    adapter_runtime: PathBuf,
    #[arg(long)]
    project_guard: Option<PathBuf>,
    #[arg(long, default_value = "cnvgin")]
    inside: String,
    #[arg(long, default_value = "cnvgout")]
    outside: String,
    #[arg(long, default_value = "cnvunder")]
    underlay: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Call {
    Open {
        subject: SubjectId,
        private_key: [u8; 32],
        first_use: bool,
        state: PathBuf,
        listen_port: u16,
        interface: String,
    },
    Prepare,
    Apply {
        plan: Plan,
    },
    Fence,
    Status,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Turn {
    pub nonce: Uuid,
    pub floor: Option<u64>,
    pub applied: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Response {
    Turn { turn: Turn },
    Status { status: Status },
    Unavailable,
}

pub(super) struct Client(UnixStream);

fn same_user(stream: &UnixStream) -> Result<(), Failure> {
    let uid = rustix::process::geteuid().as_raw();
    if stream.peer_cred().is_ok_and(|peer| peer.uid() == uid) {
        Ok(())
    } else {
        Err(unavailable())
    }
}

impl Client {
    pub(super) async fn open(
        config: &Config,
        identity: &IdentityFile,
        state: &Path,
    ) -> Result<Self, Failure> {
        let stream = UnixStream::connect(&config.socket)
            .await
            .map_err(|_| unavailable())?;
        same_user(&stream)?;
        let mut client = Self(stream);
        client
            .result(Call::Open {
                subject: identity.subject,
                private_key: identity.key.private,
                first_use: identity.key.first_use,
                state: state.into(),
                listen_port: config.listen_port,
                interface: config.interface.clone(),
            })
            .await?;
        Ok(client)
    }

    async fn call(&mut self, call: Call) -> Result<Response, Failure> {
        tokio::time::timeout(CONTACT_INTERVAL, async {
            write_frame(&mut self.0, &call, REPLY_BYTES).await?;
            read_frame(&mut self.0, REPLY_BYTES).await
        })
        .await
        .map_err(|_| unavailable())?
    }

    async fn result(&mut self, call: Call) -> Result<Status, Failure> {
        match self.call(call).await? {
            Response::Status { status } => Ok(status),
            _ => Err(unavailable()),
        }
    }

    pub(super) async fn prepare(&mut self) -> Result<Turn, Failure> {
        match self.call(Call::Prepare).await? {
            Response::Turn { turn } => Ok(turn),
            _ => Err(unavailable()),
        }
    }

    pub(super) async fn apply(&mut self, plan: Plan) -> Result<Status, Failure> {
        self.result(Call::Apply { plan }).await
    }

    pub(super) async fn status(&mut self) -> Result<Status, Failure> {
        self.result(Call::Status).await
    }

    pub(super) async fn fence(&mut self) -> Result<Status, Failure> {
        self.result(Call::Fence).await
    }
}

impl Worker {
    pub(crate) async fn run(self) -> Result<(), Failure> {
        #[cfg(target_os = "linux")]
        return native::run(self).await;
        #[cfg(not(target_os = "linux"))]
        Err(local(
            "mesh_unavailable: the native mesh worker requires Linux",
        ))
    }
}

#[cfg(target_os = "linux")]
mod native {
    use super::*;
    use canaveral_mesh::{
        linux::{LinuxAdapter, LinuxClock, LinuxConfig, RouteChanges},
        FileRevisionStore, InterfaceConfig, Path as MeshPath, PathEvidence, DIRECT_FRESHNESS,
    };
    use std::{
        cell::Cell,
        fs, io,
        os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    };
    use tokio::net::{UdpSocket, UnixListener};

    const PROBE_INTERVAL: Duration = Duration::from_secs(3);
    const ROUTE_HINT_INTERVAL: Duration = Duration::from_millis(500);

    fn io_error(stage: &'static str, error: io::Error) -> Failure {
        tracing::warn!(stage, %error, "mesh worker error");
        unavailable()
    }
    type NativeMesh = Running<LinuxAdapter, LinuxClock, FileRevisionStore>;

    pub(super) async fn run(worker: Worker) -> Result<(), Failure> {
        let socket = &worker.socket;
        let directory = socket.parent().ok_or_else(unavailable)?;
        private_file::private_state_dir(directory).map_err(|_| unavailable())?;
        let lock = private_file::open_private(&directory.join("mesh-worker.lock"), true)
            .map_err(|_| unavailable())?;
        lock.try_lock().map_err(|_| unavailable())?;
        match socket.symlink_metadata() {
            Ok(meta)
                if meta.uid() == rustix::process::geteuid().as_raw()
                    && meta.file_type().is_socket() =>
            {
                fs::remove_file(socket).map_err(|_| unavailable())?;
            }
            Ok(_) => return Err(unavailable()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(unavailable()),
        }
        let listener =
            UnixListener::bind(socket).map_err(|error| io_error("bind worker socket", error))?;
        fs::set_permissions(socket, fs::Permissions::from_mode(0o600))
            .map_err(|_| unavailable())?;
        loop {
            let (mut stream, _) = listener.accept().await.map_err(|_| unavailable())?;
            if same_user(&stream).is_err() {
                continue;
            }
            if let Err(error) = serve(&worker, &mut stream).await {
                tracing::debug!(%error, "local mesh worker connection ended");
            }
        }
    }

    async fn serve(worker: &Worker, stream: &mut UnixStream) -> Result<(), Failure> {
        let opened = tokio::time::timeout(CONTACT_INTERVAL, read_frame(stream, REQUEST_LIMIT))
            .await
            .map_err(|_| unavailable())??;
        let Some((mut running, mut paths)) = open(worker, opened).ok() else {
            write_frame(stream, &Response::Unavailable, REPLY_BYTES).await?;
            return Err(unavailable());
        };
        write_frame(
            stream,
            &Response::Status {
                status: paths.status(&running),
            },
            REPLY_BYTES,
        )
        .await?;
        let result = exchange(
            stream,
            &mut running,
            &mut paths,
            worker.project_guard.as_deref(),
        )
        .await;
        let _ = running.close();
        result
    }

    fn open(worker: &Worker, call: Call) -> Result<(NativeMesh, Probes), Failure> {
        let Call::Open {
            subject,
            private_key,
            first_use,
            state,
            listen_port,
            interface,
        } = call
        else {
            return Err(invalid());
        };
        if subject.installation_id.is_nil() || subject.node_id.is_nil() || subject.incarnation == 0
        {
            return Err(invalid());
        }
        let scope = Scope {
            installation: subject.installation_id,
            epoch: EPOCH,
        };
        let address = overlay_address(subject.installation_id, subject.node_id);
        let config = InterfaceConfig {
            scope,
            node: subject.node_id,
            private_key: canaveral_mesh::PrivateKey::new(private_key),
            overlay_addresses: [address].into(),
            listen: SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), listen_port),
        };
        let clock = LinuxClock::open().map_err(|error| io_error("read continuous clock", error))?;
        let adapter = LinuxAdapter::open(LinuxConfig {
            scope,
            node: subject.node_id,
            wireguard: interface.clone(),
            inside: worker.inside.clone(),
            outside: worker.outside.clone(),
            underlay: worker.underlay.clone(),
            bpffs: worker.bpffs.clone(),
            runtime: worker.adapter_runtime.clone(),
        })
        .map_err(|error| io_error("open native adapter", error))?;
        let directory = state.join(format!("mesh-journal-{}", subject.incarnation));
        let floor = Cell::new(None);
        let applied = Cell::new(None);
        let mesh = Mesh::new(
            adapter,
            clock,
            || {
                let mut store = match fs::symlink_metadata(&directory) {
                    Ok(_) => {
                        private_file::private_state_dir(&directory)?;
                        FileRevisionStore::open(&directory)?
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound && first_use => {
                        private_file::private_state_dir(&directory)?;
                        fs::File::open(&state)?.sync_all()?;
                        FileRevisionStore::initialize(&directory, scope, subject.node_id)?
                    }
                    Err(error) => return Err(error),
                };
                let record = store.load()?;
                floor.set(record.floor);
                applied.set(record.applied);
                Ok(store)
            },
            config,
        )
        .inspect_err(|error| worker_error("configure native mesh", error))
        .map_err(|_| unavailable())?;
        let running = Running {
            mesh,
            clock,
            subject,
            floor: floor.get(),
            applied: applied.get(),
            verified: None,
            observed_revision: None,
            deadline: None,
            challenge: None,
            retry: RepairRetry::default(),
        };
        Ok((running, Probes::bind(address, &interface)?))
    }

    async fn exchange(
        stream: &mut UnixStream,
        running: &mut NativeMesh,
        paths: &mut Probes,
        project_guard: Option<&Path>,
    ) -> Result<(), Failure> {
        let mut poll = tokio::time::interval(PROBE_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Route notifications prompt a check at most once per
        // ROUTE_HINT_INTERVAL; one that arrives sooner is deferred to the end
        // of that interval, never dropped.
        let mut last_audit: Option<tokio::time::Instant> = None;
        let mut deferred: Option<tokio::time::Instant> = None;
        let mut datagram = [0; 18];
        loop {
            // Read a frame to completion in a single future. Admission expiry
            // is native and remains effective even if the client stops writing.
            let call = {
                let next = read_frame(&mut *stream, REPLY_BYTES);
                tokio::pin!(next);
                loop {
                    tokio::select! {
                        // A ready frame (such as a newer plan) is served before a
                        // due check, and the periodic check before notifications and
                        // probe datagrams so neither can postpone it.
                        biased;
                        call = &mut next => break call?,
                        _ = poll.tick() => {
                            last_audit = Some(tokio::time::Instant::now());
                            deferred = None;
                            paths.reconcile(running);
                            paths.poll(running)?;
                        }
                        hint = route_hint(paths.routes.as_ref()) => match hint {
                            Ok(true) => {
                                let now = tokio::time::Instant::now();
                                match last_audit.map(|last| last + ROUTE_HINT_INTERVAL) {
                                    Some(next) if now < next => deferred = Some(next),
                                    _ => {
                                        last_audit = Some(now);
                                        deferred = None;
                                        paths.reconcile(running);
                                    }
                                }
                            }
                            Ok(false) => {}
                            Err(error) => {
                                // Checks continue on the periodic tick.
                                tracing::warn!(
                                    condition = "mesh_route_notifications_unavailable",
                                    %error,
                                    "mesh route notifications stopped; checking every {} s",
                                    PROBE_INTERVAL.as_secs()
                                );
                                paths.routes = None;
                            }
                        },
                        () = audit_at(deferred) => {
                            last_audit = Some(tokio::time::Instant::now());
                            deferred = None;
                            paths.reconcile(running);
                        }
                        result = paths.socket.recv_from(&mut datagram) => {
                            if let Ok((17, source)) = result {
                                if let Err(error) = paths.reply(running, source, &datagram[..17]) {
                                    if !paths.reconcile(running) {
                                        return Err(error);
                                    }
                                }
                            }
                        }
                    }
                }
            };
            let response = match call {
                Call::Open { .. } => return Err(invalid()),
                Call::Prepare => Response::Turn {
                    turn: Turn {
                        nonce: running.challenge(),
                        floor: running.floor,
                        applied: running.applied,
                    },
                },
                Call::Apply { mut plan } => {
                    if !guard_ready(project_guard, running.clock.boot_id()) {
                        plan.project_networks.routes.clear();
                    }
                    if let Err(refusal) = running.receive(plan) {
                        tracing::warn!(reason = %refusal, "mesh plan did not open the gate");
                        // A replay, mismatch or incomplete apply never opens
                        // a gate; stay connected to recover above the floor.
                        paths.status(running).into()
                    } else {
                        paths.poll(running)?;
                        paths.status(running).into()
                    }
                }
                Call::Fence => {
                    running.close()?;
                    paths.status(running).into()
                }
                Call::Status => paths.status(running).into(),
            };
            tokio::time::timeout(PROBE_INTERVAL, write_frame(stream, &response, REPLY_BYTES))
                .await
                .map_err(|_| unavailable())??;
        }
    }

    async fn audit_at(at: Option<tokio::time::Instant>) {
        match at {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    }

    async fn route_hint(routes: Option<&RouteChanges>) -> io::Result<bool> {
        match routes {
            Some(routes) => routes.wait().await,
            None => std::future::pending().await,
        }
    }

    fn guard_ready(path: Option<&Path>, boot: Uuid) -> bool {
        let Some(path) = path.filter(|path| path.is_absolute()) else {
            return false;
        };
        let approved = load::<ProjectGuard>(path).ok().flatten();
        let identity = fs::metadata("/proc/self/ns/net").ok();
        approved.zip(identity).is_some_and(|(guard, identity)| {
            guard.boot == boot && guard.device == identity.dev() && guard.inode == identity.ino()
        })
    }

    impl From<Status> for Response {
        fn from(status: Status) -> Self {
            Self::Status { status }
        }
    }

    struct Probe {
        nonce: [u8; 16],
        evidence: PathEvidence,
    }

    #[derive(Default)]
    struct Handshakes {
        read: Option<(Duration, AppliedRevision)>,
        last: BTreeMap<Uuid, Option<Duration>>,
    }

    struct Probes {
        socket: UdpSocket,
        awaiting: BTreeMap<Uuid, Probe>,
        routes: Option<RouteChanges>,
        handshakes: Handshakes,
    }

    impl Probes {
        fn bind(address: IpAddr, interface: &str) -> Result<Self, Failure> {
            use socket2::{Domain, Protocol, Socket, Type};
            let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))
                .map_err(|error| io_error("create UDP probe socket", error))?;
            socket
                .bind_device(Some(interface.as_bytes()))
                .map_err(|error| io_error("bind UDP probe to WireGuard device", error))?;
            socket
                .bind(&SocketAddr::new(address, PROBE_PORT).into())
                .map_err(|error| io_error("bind UDP probe to overlay address", error))?;
            socket.set_nonblocking(true).map_err(|_| unavailable())?;
            let socket = UdpSocket::from_std(socket.into()).map_err(|_| unavailable())?;
            let routes = RouteChanges::bind(interface)
                .inspect_err(|error| {
                    tracing::warn!(
                        condition = "mesh_route_notifications_unavailable",
                        %error,
                        "mesh route notifications unavailable; checking every {} s",
                        PROBE_INTERVAL.as_secs()
                    );
                })
                .ok();
            Ok(Self {
                socket,
                awaiting: BTreeMap::new(),
                handshakes: Handshakes::default(),
                routes,
            })
        }

        fn status(&mut self, running: &NativeMesh) -> Status {
            let now = running.clock.now();
            let stamp = running.mesh.enforced();
            // Status is read every half second; handshake times are a
            // diagnostic, so the per-peer WireGuard reads run at most once per
            // check interval or revision. Ages are still computed now.
            if let Some(stamp) = stamp.filter(|&stamp| {
                self.handshakes.read.is_none_or(|(at, read)| {
                    read != stamp || now.saturating_sub(at) >= PROBE_INTERVAL
                })
            }) {
                self.handshakes.last = running
                    .peers()
                    .into_iter()
                    .map(|node| {
                        let stats = running.mesh.peer_stats(node).ok().flatten();
                        (node, stats.and_then(|stats| stats.last_handshake))
                    })
                    .collect();
                self.handshakes.read = Some((now, stamp));
            }
            let peers = stamp.map_or_else(Vec::new, |stamp| {
                running
                    .peers()
                    .into_iter()
                    .map(|node| {
                        let age = self
                            .handshakes
                            .last
                            .get(&node)
                            .copied()
                            .flatten()
                            .and_then(|at| now.checked_sub(at));
                        PeerStatus {
                            node_id: node,
                            node_incarnation: running
                                .verified
                                .as_ref()
                                .and_then(|plan| plan.peers.get(&node))
                                .map_or(0, |peer| peer.identity.incarnation),
                            overlay_address: overlay_address(running.subject.installation_id, node),
                            revision_applied: stamp.revision,
                            last_handshake_age_ms: age
                                .and_then(|age| age.as_millis().try_into().ok()),
                            direct_path_verified: running.mesh.selected_path(node).is_some(),
                            project_prefixes: running
                                .verified
                                .as_ref()
                                .and_then(|plan| plan.project_prefixes.get(&node))
                                .into_iter()
                                .flatten()
                                .copied()
                                .collect(),
                            endpoint: running
                                .verified
                                .as_ref()
                                .and_then(|plan| plan.peers.get(&node))
                                .and_then(|peer| peer.candidate_endpoints.first().copied()),
                            underlay_route_missing: false,
                        }
                    })
                    .collect()
            });
            Status {
                condition: if stamp.is_some() {
                    Condition::MeshEnforced
                } else {
                    Condition::AwaitingMeshAdmission
                },
                gate: match running.deadline {
                    Some(deadline) if now < deadline && running.mesh.kernel_grant_open() => {
                        GateState::Open
                    }
                    Some(_) => GateState::Expired,
                    None => GateState::Closed,
                },
                peers,
                kernel_deadline: running
                    .deadline
                    .map(|deadline| (running.clock.boot_id(), deadline)),
                needs_operator: None,
            }
        }

        fn reconcile(&mut self, running: &mut NativeMesh) -> bool {
            let changed = running.reconcile();
            if changed {
                self.awaiting.clear();
            }
            changed
        }

        fn poll(&mut self, running: &mut NativeMesh) -> Result<(), Failure> {
            match self.poll_paths(running) {
                Err(_) if self.reconcile(running) => Ok(()),
                result => result,
            }
        }

        fn poll_paths(&mut self, running: &mut NativeMesh) -> Result<(), Failure> {
            let now = running.clock.now();
            let Some(stamp) = running.mesh.enforced() else {
                self.awaiting.clear();
                return Ok(());
            };
            if running.deadline.is_none_or(|deadline| now >= deadline) {
                self.awaiting.clear();
                return Ok(());
            }
            self.awaiting.retain(|_, probe| {
                probe.evidence.revision == stamp.revision
                    && now.saturating_sub(probe.evidence.sent_at) < PROBE_INTERVAL * 2
            });
            for node in running.peers() {
                running
                    .mesh
                    .refresh_path(node)
                    .inspect_err(|error| worker_error("refresh direct path", error))
                    .map_err(|_| unavailable())?;
                if self.awaiting.contains_key(&node) {
                    continue;
                }
                let Some(peer) = running.mesh.peer(node) else {
                    continue;
                };
                let Some(&endpoint) = peer.candidate_endpoints.first() else {
                    continue;
                };
                let identity = peer.identity;
                running
                    .mesh
                    .stage_direct_probe(node, endpoint)
                    .inspect_err(|error| worker_error("stage direct UDP probe", error))
                    .map_err(|_| unavailable())?;
                let mut bytes = [0; 17];
                let nonce = *Uuid::new_v4().as_bytes();
                bytes[1..].copy_from_slice(&nonce);
                let address = overlay_address(running.subject.installation_id, node);
                let sent_at = running.clock.now();
                if self
                    .socket
                    .try_send_to(&bytes, SocketAddr::new(address, PROBE_PORT))
                    .is_ok()
                {
                    self.awaiting.insert(
                        node,
                        Probe {
                            nonce,
                            evidence: PathEvidence {
                                scope: Scope {
                                    installation: running.subject.installation_id,
                                    epoch: stamp.epoch,
                                },
                                revision: stamp.revision,
                                peer: identity,
                                path: MeshPath::Direct(endpoint),
                                sent_at,
                            },
                        },
                    );
                }
            }
            Ok(())
        }

        fn reply(
            &mut self,
            running: &mut NativeMesh,
            source: SocketAddr,
            message: &[u8],
        ) -> Result<(), Failure> {
            if source.port() != PROBE_PORT {
                return Ok(());
            }
            let Some(node) = running.peers().into_iter().find(|&node| {
                source.ip() == overlay_address(running.subject.installation_id, node)
            }) else {
                return Ok(());
            };
            match message[0] {
                0 => {
                    // This socket receives only decrypted packets from the
                    // installed WireGuard interface and exact allowed IPs.
                    let mut reply = [1; 17];
                    reply[1..].copy_from_slice(&message[1..]);
                    let _ = self.socket.try_send_to(&reply, source);
                }
                1 => {
                    let Some(probe) = self
                        .awaiting
                        .get(&node)
                        .filter(|probe| probe.nonce == message[1..])
                        .filter(|probe| {
                            running.clock.now().saturating_sub(probe.evidence.sent_at)
                                < DIRECT_FRESHNESS
                        })
                    else {
                        return Ok(());
                    };
                    let MeshPath::Direct(candidate) = probe.evidence.path else {
                        return Ok(());
                    };
                    let endpoints = running.mesh.kernel_endpoints().map_err(|_| unavailable())?;
                    if endpoints.get(&probe.evidence.peer.public_key) == Some(&Some(candidate)) {
                        let probe = self.awaiting.remove(&node).expect("current direct probe");
                        running
                            .mesh
                            .observe_path(probe.evidence)
                            .inspect_err(|error| worker_error("select verified direct path", error))
                            .map_err(|_| unavailable())?;
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }
}
