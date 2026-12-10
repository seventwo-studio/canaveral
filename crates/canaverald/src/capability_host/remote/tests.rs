use super::*;
use crate::{
    capability_host::{wire, AgentConnection, RefusingConnector, TargetConnector},
    ApiConfig, ChangeSignal,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use canaveral_domain::{
    Batch, Command, CredentialKind, Cursor, HostPlatform, Node, NodeCluster, NodeInventory,
    Outcome, PublicControlCa, ReadResult, Scope, StorageResult, Versioned,
};
use rcgen::{
    BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    PublicKeyData, SanType,
};
use rustls::pki_types::PrivatePkcs8KeyDer;
use std::{
    num::NonZeroU64,
    sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
};
use tokio::{sync::Notify, task::JoinHandle};

const INSTALLATION: Uuid = Uuid::from_u128(10);
const CONTROL: NodeActor = NodeActor {
    node_id: Uuid::from_u128(11),
    incarnation: 1,
};
const HOST: NodeActor = NodeActor {
    node_id: Uuid::from_u128(12),
    incarnation: 1,
};

fn scope(id: u128) -> LeaseScope {
    LeaseScope {
        project: ProjectScope {
            organisation_id: Uuid::from_u128(1),
            project_id: Uuid::from_u128(2),
        },
        request_id: Uuid::from_u128(3),
        lease_id: Uuid::from_u128(id),
    }
}

fn identity(actor: NodeActor, issuer: &Issuer<'static, KeyPair>) -> (Node, NodeCredentials) {
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::default();
    params.subject_alt_names = vec![SanType::URI(
        format!(
            "urn:canaveral:node:{INSTALLATION}:{}:{}",
            actor.node_id, actor.incarnation
        )
        .try_into()
        .unwrap(),
    )];
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    let leaf = params.signed_by(&key, issuer).unwrap();
    let credentials = NodeCredentials::new(
        leaf.der().clone(),
        PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
    );
    let mut cluster = NodeCluster::default();
    cluster.roles.control = actor == CONTROL;
    cluster.identity.enrolment_public_key = Some(STANDARD.encode(key.subject_public_key_info()));
    (
        Node {
            id: actor.node_id,
            name: "Fixture node".into(),
            created_at: 0,
            version: 1,
            inventory: NodeInventory {
                platform: HostPlatform::Linux,
                architecture: "aarch64".into(),
                logical_cpus: 1,
                memory_bytes: 4096,
                gpu_memory_bytes: None,
                reported_at: 0,
                disk: None,
                os_name: None,
                os_version: None,
                virtualisation: None,
                health: None,
            },
            cluster: Box::new(cluster),
        },
        credentials,
    )
}

fn credentials() -> (Vec<Node>, NodeCredentials, NodeCredentials) {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);
    let (mut control, control_leaf) = identity(CONTROL, &issuer);
    let (host, host_leaf) = identity(HOST, &issuer);
    control.cluster.control_ca =
        Some(PublicControlCa::from_base64(&STANDARD.encode(ca.der())).unwrap());
    let other_key = KeyPair::generate().unwrap();
    let mut other_ca = CertificateParams::default();
    other_ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let other_public = other_ca.self_signed(&other_key).unwrap();
    let other_issuer = Issuer::new(other_ca, other_key);
    let other = NodeActor {
        node_id: Uuid::from_u128(13),
        incarnation: 1,
    };
    let (mut other, _) = identity(other, &other_issuer);
    other.cluster.roles.control = true;
    other.cluster.control_ca =
        Some(PublicControlCa::from_base64(&STANDARD.encode(other_public.der())).unwrap());
    (vec![control, host, other], control_leaf, host_leaf)
}

struct State {
    nodes: Mutex<Vec<Node>>,
    caller: CapabilityCaller,
    clock: AtomicU64,
    revoked: AtomicBool,
    hold: AtomicU64,
    revoke_after_read: AtomicBool,
    deadline: AtomicU64,
    bulk_reads: AtomicU64,
    bulk_unavailable: AtomicBool,
    unavailable_bulk_reads: AtomicU64,
    checking: Notify,
    release: Notify,
}

impl State {
    fn new(nodes: Vec<Node>, caller: CapabilityCaller) -> Self {
        Self {
            nodes: Mutex::new(nodes),
            caller,
            clock: AtomicU64::new(1),
            revoked: AtomicBool::new(false),
            hold: AtomicU64::new(0),
            revoke_after_read: AtomicBool::new(false),
            deadline: AtomicU64::new(1000),
            bulk_reads: AtomicU64::new(0),
            bulk_unavailable: false.into(),
            unavailable_bulk_reads: 0.into(),
            checking: Notify::new(),
            release: Notify::new(),
        }
    }
}

impl Store for State {
    async fn ephemeral_clock_available(&self) -> StorageResult<bool> {
        Ok(true)
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        let value = match query.kind {
            QueryKind::Clock => View::Clock(self.clock.fetch_add(1, SeqCst)),
            QueryKind::LocalCluster => View::LocalCluster {
                installation_id: INSTALLATION,
                nodes: self.nodes.lock().unwrap().clone(),
            },
            QueryKind::LeaseTarget { scope, verifier } => {
                if scope != self.caller.target.scope
                    || !verifier.matches(self.caller.verifier)
                    || self.revoked.load(SeqCst)
                {
                    return Ok(Err(ErrorCode::NotFound));
                }
                View::LeaseTarget(self.caller.target)
            }
            QueryKind::BulkLease {
                control,
                target,
                verifier,
            } => {
                assert_eq!(control, CONTROL);
                self.bulk_reads.fetch_add(1, SeqCst);
                if self.bulk_unavailable.load(SeqCst) {
                    self.unavailable_bulk_reads.fetch_add(1, SeqCst);
                    return Ok(Err(ErrorCode::Unavailable));
                }
                if self.hold.try_update(SeqCst, SeqCst, |n| n.checked_sub(1)) == Ok(1) {
                    self.checking.notify_one();
                    self.release.notified().await;
                }
                let nodes = self.nodes.lock().unwrap();
                let node = nodes.iter().find(|node| node.id == target.node.node_id);
                let deadline = self.deadline.load(SeqCst);
                let result = if target.scope != self.caller.target.scope {
                    Err(BulkLeaseRefusal::WrongTenant)
                } else if target.node.node_id != self.caller.target.node.node_id {
                    Err(BulkLeaseRefusal::WrongExecution)
                } else if !node
                    .is_some_and(|node| node.cluster.incarnation == target.node.incarnation)
                {
                    Err(BulkLeaseRefusal::StaleIncarnation)
                } else if node.is_some_and(|node| node.cluster.placement.fenced) {
                    Err(BulkLeaseRefusal::Fenced)
                } else if self.clock.load(SeqCst) >= deadline {
                    Err(BulkLeaseRefusal::Expired)
                } else if self.revoked.load(SeqCst) || !verifier.matches(self.caller.verifier) {
                    Err(BulkLeaseRefusal::Revoked)
                } else {
                    Ok(deadline)
                };
                if result.is_ok() && self.revoke_after_read.swap(false, SeqCst) {
                    self.revoked.store(true, SeqCst);
                }
                View::BulkLease(result)
            }
            _ => panic!("unexpected fixture query"),
        };
        Ok(Ok(Versioned {
            value,
            cursor: Cursor(0),
        }))
    }

    async fn propose(&self, _: Command) -> StorageResult<Outcome> {
        unreachable!()
    }
    async fn changes(&self, _: Scope, _: Cursor) -> ReadResult<Batch> {
        unreachable!()
    }
}

#[derive(Default)]
struct Guest {
    generation: AtomicU64,
    connects: AtomicU64,
    peer: Mutex<Option<tokio::io::DuplexStream>>,
}

impl TargetConnector for Guest {
    fn managed_agent_generation(&self, _: LeaseTarget) -> Option<NonZeroU64> {
        NonZeroU64::new(self.generation.load(SeqCst))
    }

    fn connect(&self, target: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        Box::pin(async move {
            self.connects.fetch_add(1, SeqCst);
            let generation = self
                .managed_agent_generation(target)
                .ok_or(ErrorCode::CapabilityUnavailable)?;
            let stream = self
                .peer
                .lock()
                .unwrap()
                .take()
                .ok_or(ErrorCode::CapabilityUnavailable)?;
            let (reader, writer) = tokio::io::split(stream);
            Ok(AgentConnection {
                generation,
                reader: Box::new(reader),
                writer: Box::new(writer),
            })
        })
    }
}

struct Loopback {
    client: Client<State>,
    local: Arc<LocalCapabilityHop<State>>,
    store: Arc<State>,
    caller: CapabilityCaller,
    token: String,
    stop: watch::Sender<()>,
    host: JoinHandle<std::io::Result<()>>,
    service: Arc<Host<State>>,
    guest: Arc<Guest>,
    agent: tokio::io::DuplexStream,
    changes: ChangeSignal,
}

impl Loopback {
    async fn start(limits: AdmissionLimits) -> Self {
        Self::start_with_accept_errors(limits, []).await
    }

    async fn start_with_accept_errors(
        limits: AdmissionLimits,
        failures: impl IntoIterator<Item = i32, IntoIter: Send + 'static>,
    ) -> Self {
        Self::start_with_data_limits(limits, failures, data::DataLimits::default()).await
    }

    async fn start_with_data_limits(
        limits: AdmissionLimits,
        failures: impl IntoIterator<Item = i32, IntoIter: Send + 'static>,
        data_limits: data::DataLimits,
    ) -> Self {
        Self::start_with_lane_limits(limits, failures, data_limits, data::DataLimits::default())
            .await
    }

    async fn start_with_lane_limits(
        limits: AdmissionLimits,
        failures: impl IntoIterator<Item = i32, IntoIter: Send + 'static>,
        host_data_limits: data::DataLimits,
        client_data_limits: data::DataLimits,
    ) -> Self {
        let (nodes, control_leaf, host_leaf) = credentials();
        let kind = CredentialKind::LeaseKey;
        let token = kind.generate().unwrap();
        let caller = CapabilityCaller {
            target: LeaseTarget {
                scope: scope(4),
                node: HOST,
            },
            verifier: kind.verifier(&token).unwrap(),
        };
        let store = Arc::new(State::new(nodes.clone(), caller));
        let control_store = Arc::new(State::new(nodes, caller));
        let (implementation, agent) = tokio::io::duplex(8192);
        let guest = Arc::new(Guest {
            generation: 1.into(),
            peer: Mutex::new(Some(implementation)),
            ..Guest::default()
        });
        let (stop, shutdown) = watch::channel(());
        let changes = ChangeSignal::default();
        let local = LocalCapabilityHop::start(
            store.clone(),
            HOST,
            guest.clone(),
            changes.clone(),
            shutdown.clone(),
        )
        .await;
        let host = Host::new(local.clone(), host_leaf, limits)
            .unwrap()
            .with_data_limits(host_data_limits)
            .unwrap();
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let endpoint = listener.local_addr().unwrap();
        let host = Arc::new(host);
        let data_listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let data_endpoint = data_listener.local_addr().unwrap();
        let data = host.clone().serve_data(data_listener, shutdown.clone());
        let service = host.clone();
        let mut failures = failures.into_iter().peekable();
        let control = async move {
            if failures.peek().is_none() {
                host.serve(listener, shutdown).await
            } else {
                host.serve_accepting(
                    || {
                        let failure = failures.next();
                        let listener = &listener;
                        async move {
                            match failure {
                                Some(code) => Err(std::io::Error::from_raw_os_error(code)),
                                None => listener.accept().await,
                            }
                        }
                    },
                    shutdown,
                )
                .await
            }
        };
        let host = tokio::spawn(async move {
            tokio::try_join!(control, data)?;
            Ok(())
        });
        let client = Client::new(control_store, control_leaf, move |node| {
            (node == HOST).then_some(endpoint)
        })
        .with_data_endpoint(client_data_limits, move |node| {
            (node == HOST).then_some(data_endpoint)
        })
        .unwrap();
        Self {
            client,
            local,
            store,
            caller,
            token,
            stop,
            host,
            service,
            guest,
            agent,
            changes,
        }
    }

    async fn open_files(&mut self) -> Uuid {
        let mut socket = self.open().await;
        let binding = self.guest_hello().await;
        answer_guest(&mut self.agent, binding).await;
        let Response::Route(route) = receive(&mut socket).await else {
            panic!("expected managed route");
        };
        route.channel
    }

    async fn guest_hello(&mut self) -> wire::Binding {
        let wire::Message::Hello { binding, .. } = wire::receive(&mut self.agent, wire::IO_TIMEOUT)
            .await
            .unwrap()
        else {
            panic!("expected guest negotiation");
        };
        assert_eq!(binding.target, self.caller.target.scope.lease_id);
        assert_eq!(binding.generation, 1);
        binding
    }

    async fn open(&self) -> tokio_rustls::client::TlsStream<TcpStream> {
        let mut stream = self.client.connect(HOST).await.unwrap();
        write_frame(
            &mut stream,
            &Open {
                target: self.caller.target,
                verifier: self.caller.verifier,
                action: Action::Discover,
            },
        )
        .await
        .unwrap();
        stream
    }
}

async fn answer_guest(stream: &mut tokio::io::DuplexStream, binding: wire::Binding) {
    answer_guest_offer(stream, binding, true).await
}

async fn answer_guest_offer(
    stream: &mut tokio::io::DuplexStream,
    binding: wire::Binding,
    managed_staging: bool,
) {
    wire::send(
        stream,
        &wire::Message::Ready {
            version: wire::VERSION,
            binding,
            advertisement: contract::Advertisement {
                managed_staging,
                version: contract::VERSION,
                operations: vec![
                    contract::Operation::FilesUpload,
                    contract::Operation::FilesDownload,
                ],
                limits: contract::Limits::default(),
            },
        },
        wire::IO_TIMEOUT,
    )
    .await
    .unwrap();
}

async fn receive(stream: &mut (impl AsyncRead + Unpin)) -> Response {
    timeout(CAPABILITY_CONNECT_TIMEOUT, read_frame(stream))
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn control_api_discovers_remote_guest_and_prepares_only_file_operations() {
    let mut lab = Loopback::start(AdmissionLimits::default()).await;
    let local = lab.local.session(lab.caller, None).unwrap();
    let mut stream = lab.open().await;
    let binding = lab.guest_hello().await;
    answer_guest(&mut lab.agent, binding).await;
    let Response::Route(route) = receive(&mut stream).await else {
        panic!("expected route");
    };
    assert_eq!(
        route.file_transfer_route,
        Some(FileTransferRoute::ManagedAgent)
    );
    assert_eq!(
        route.advertisement.operations,
        vec![
            contract::Operation::FilesUpload,
            contract::Operation::FilesDownload
        ],
    );
    assert_eq!(route.channel, local.channel);
    assert_eq!(
        lab.client
            .prepare(lab.caller, route.channel, contract::Operation::FilesUpload)
            .await,
        Ok(())
    );
    assert_eq!(
        lab.client
            .prepare(lab.caller, route.channel, contract::Operation::CommandsRun)
            .await,
        Err(Refusal::UnsupportedOperation)
    );
    assert_eq!(
        lab.client
            .prepare(lab.caller, Uuid::nil(), contract::Operation::FilesUpload)
            .await,
        Err(Refusal::WrongExecution)
    );

    let http = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = http.local_addr().unwrap();
    let control_local = LocalCapabilityHop::start(
        lab.client.store.clone(),
        CONTROL,
        Arc::new(RefusingConnector),
        ChangeSignal::default(),
        lab.stop.subscribe(),
    )
    .await;
    let router = crate::router_with_capability_channel(
        ApiConfig {
            origin: format!("http://{address}"),
            secure: false,
            dashboard: None,
            limits: crate::Limits::default(),
            change_signal: ChangeSignal::default(),
        },
        control_local,
        lab.client,
    )
    .await
    .unwrap();
    let mut shutdown = lab.stop.subscribe();
    let api = tokio::spawn(async move {
        axum::serve(http, router)
            .with_graceful_shutdown(async move {
                let _ = shutdown.changed().await;
            })
            .await
    });
    let job = lab.caller.target.scope;
    let url = format!("http://{address}/api/v1/organisations/{}/projects/{}/ephemeral-requests/{}/leases/{}/capabilities",
        job.project.organisation_id, job.project.project_id, job.request_id, job.lease_id);
    let response = reqwest::Client::builder()
        .no_proxy()
        .timeout(CAPABILITY_CONNECT_TIMEOUT)
        .build()
        .unwrap()
        .get(url)
        .header("Authorization", format!("LeaseKey {}", lab.token))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<TargetAdvertisement>()
        .await
        .unwrap();
    assert_eq!(response.channel, route.channel);
    assert_eq!(
        response.file_transfer_route,
        Some(FileTransferRoute::ManagedAgent)
    );
    lab.guest.generation.store(2, SeqCst);
    assert_eq!(lab.guest.connects.load(SeqCst), 1);
    lab.stop.send_replace(());
    api.await.unwrap().unwrap();
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn trust_and_lease_changes_interrupt_remote_dispatch() {
    for revoke_trust in [false, true] {
        let mut lab = Loopback::start(AdmissionLimits::default()).await;
        let mut stream = lab.open().await;
        let _ = lab.guest_hello().await;
        if revoke_trust {
            // Remove the leaf issuer while the second CA remains trusted.
            lab.store.nodes.lock().unwrap()[0].cluster.control_ca = None;
        } else {
            lab.store.revoked.store(true, SeqCst);
        }
        lab.changes.notify();
        let Response::Refused(refusal) = receive(&mut stream).await else {
            panic!("expected refusal");
        };
        assert_eq!(
            refusal,
            if revoke_trust {
                Refusal::ControlAuthorityRevoked
            } else {
                Refusal::Lease(BulkLeaseRefusal::Revoked)
            }
        );
        lab.stop.send_replace(());
        lab.host.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn cancel_precedes_dispatch_and_control_remains_live_at_job_limit() {
    let mut lab = Loopback::start(AdmissionLimits {
        per_job: 1,
        ..AdmissionLimits::default()
    })
    .await;
    lab.store.hold.store(1, SeqCst);
    let mut stream = lab.open().await;
    timeout(CAPABILITY_CONNECT_TIMEOUT, lab.store.checking.notified())
        .await
        .unwrap();
    write_frame(&mut stream, &Control::Cancel).await.unwrap();
    assert!(matches!(
        receive(&mut stream).await,
        Response::Refused(Refusal::Cancelled)
    ));
    lab.store.release.notify_one();
    assert_eq!(lab.guest.connects.load(SeqCst), 0);

    let mut stream = lab.open().await;
    let _ = lab.guest_hello().await;
    assert!(matches!(
        lab.client.discover(lab.caller).await,
        Err(Refusal::JobLimit)
    ));
    write_frame(&mut stream, &Control::Ping(7)).await.unwrap();
    assert!(matches!(receive(&mut stream).await, Response::Pong(7)));
    write_frame(&mut stream, &Control::Cancel).await.unwrap();
    assert!(matches!(
        receive(&mut stream).await,
        Response::Refused(Refusal::Cancelled)
    ));
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[test]
fn quota_limits_are_independent_and_released_on_drop() {
    let admission = Admission::new(AdmissionLimits {
        per_job: 1,
        per_target: 2,
        per_node: 3,
    })
    .unwrap();
    let job = admission.take(scope(4)).unwrap();
    assert!(matches!(admission.take(scope(4)), Err(Refusal::JobLimit)));
    let second = admission.take(scope(5)).unwrap();
    assert!(matches!(
        admission.take(scope(6)),
        Err(Refusal::TargetLimit)
    ));
    let other = LeaseScope {
        request_id: Uuid::from_u128(10),
        ..scope(4)
    };
    let _other = admission.take(other).unwrap();
    assert!(matches!(
        admission.take(LeaseScope {
            lease_id: Uuid::from_u128(11),
            ..other
        }),
        Err(Refusal::NodeLimit)
    ));
    drop((job, second));
    assert!(admission.take(scope(4)).is_ok());
}

#[tokio::test(start_paused = true)]
async fn enrolled_tls_pins_host_and_guest_generation() {
    let (nodes, control, host) = credentials();
    let caller = CapabilityCaller {
        target: LeaseTarget {
            scope: scope(4),
            node: HOST,
        },
        verifier: serde_json::from_value(serde_json::json!(vec![1_u8; 32])).unwrap(),
    };
    let store = Arc::new(State::new(nodes, caller));
    let (guest_side, mut agent) = tokio::io::duplex(8192);
    let guest = Arc::new(Guest {
        generation: 1.into(),
        peer: Mutex::new(Some(guest_side)),
        ..Guest::default()
    });
    let (stop, shutdown) = watch::channel(());
    let local = LocalCapabilityHop::start(
        store.clone(),
        HOST,
        guest.clone(),
        ChangeSignal::default(),
        shutdown,
    )
    .await;
    let host = Host::new(local, host, AdmissionLimits::default()).unwrap();
    let name = rustls::pki_types::ServerName::IpAddress(std::net::Ipv4Addr::LOCALHOST.into());
    let authority = tls::Cluster::load(&*store).await.unwrap();
    let connector =
        tokio_rustls::TlsConnector::from(Arc::new(control.client(authority, CONTROL).unwrap()));
    let (server, client) = tokio::io::duplex(16 * 1024);
    let (outcome, refused) = tokio::join!(
        host.connection(server),
        connector.connect(name.clone(), client)
    );
    assert!(matches!(outcome, Err(Refusal::ControlAuthorityRevoked)));
    assert!(refused.is_err());

    let authority = tls::Cluster::load(&*store).await.unwrap();
    let host_as_control = tokio_rustls::TlsConnector::from(Arc::new(
        host.credentials.client(authority, HOST).unwrap(),
    ));
    let (server, client) = tokio::io::duplex(16 * 1024);
    let request = async {
        let mut stream = host_as_control.connect(name.clone(), client).await.unwrap();
        let _ = write_frame(
            &mut stream,
            &Open {
                target: caller.target,
                verifier: caller.verifier,
                action: Action::Discover,
            },
        )
        .await;
        assert!(read_frame::<Response>(&mut stream).await.is_err());
    };
    let (result, ()) = tokio::join!(host.connection(server), request);
    assert_eq!(result, Err(Refusal::ControlAuthorityRevoked));
    assert_eq!(store.bulk_reads.load(SeqCst), 0);

    let authority = tls::Cluster::load(&*store).await.unwrap();
    let connector =
        tokio_rustls::TlsConnector::from(Arc::new(control.client(authority, HOST).unwrap()));
    let exchange = |action| {
        let name = name.clone();
        let host = &host;
        let connector = &connector;
        async move {
            let (server, client) = tokio::io::duplex(16 * 1024);
            let request = async {
                let mut stream = connector.connect(name, client).await.unwrap();
                write_frame(
                    &mut stream,
                    &Open {
                        target: caller.target,
                        verifier: caller.verifier,
                        action,
                    },
                )
                .await
                .unwrap();
                receive(&mut stream).await
            };
            let (outcome, reply) = tokio::join!(host.connection(server), request);
            assert_eq!(outcome, Ok(()));
            reply
        }
    };
    let guest_handshake = async {
        let wire::Message::Hello { binding, .. } =
            wire::receive(&mut agent, wire::IO_TIMEOUT).await.unwrap()
        else {
            panic!("expected guest negotiation");
        };
        answer_guest(&mut agent, binding).await;
    };
    let (discovery, ()) = tokio::join!(exchange(Action::Discover), guest_handshake);
    let Response::Route(route) = discovery else {
        panic!("expected route");
    };
    let prepare = Action::Prepare {
        channel: route.channel,
        operation: contract::Operation::FilesDownload,
    };
    assert!(matches!(exchange(prepare).await, Response::Prepared));
    store.revoke_after_read.store(true, SeqCst);
    let Response::Refused(refusal @ Refusal::Lease(BulkLeaseRefusal::Revoked)) =
        exchange(prepare).await
    else {
        panic!("expected revocation after dispatch");
    };
    assert_eq!(ErrorCode::from(refusal), ErrorCode::CapabilityLeaseEnded);
    assert!(matches!(
        host.hop.advertisement(caller).await,
        Err(ErrorCode::CapabilityLeaseEnded)
    ));
    store.revoked.store(false, SeqCst);

    store.hold.store(2, SeqCst);
    let replace = async {
        timeout(CAPABILITY_CONNECT_TIMEOUT, store.checking.notified())
            .await
            .unwrap();
        guest.generation.store(2, SeqCst);
        store.release.notify_one();
    };
    let (result, ()) = tokio::join!(exchange(prepare), replace);
    assert!(matches!(result, Response::Refused(Refusal::WrongExecution)));
    assert!(matches!(
        exchange(prepare).await,
        Response::Refused(Refusal::WrongExecution)
    ));
    assert_eq!(guest.connects.load(SeqCst), 1);
    stop.send_replace(());
}

#[tokio::test]
async fn local_route_requires_enrolment_and_keeps_the_ssh_fallback() {
    use crate::{
        CapabilityProvider, ProviderBindings, SshBinding, SshCredential, SshEndpoint, SshKey,
        SshProvider, SshSocket, SshTransports,
    };
    use contract::Operation::{FilesDownload, FilesUpload};
    use std::os::unix::fs::PermissionsExt;

    struct NoConnection;
    impl SshEndpoint for NoConnection {
        fn connect(&self, _: LeaseTarget, _: Uuid) -> CapabilityFuture<'_, SshSocket> {
            panic!("advertising the SSH route must not open a connection")
        }
    }

    let (nodes, _, _) = credentials();
    let target = LeaseTarget {
        scope: scope(4),
        node: HOST,
    };
    let caller = CapabilityCaller {
        target,
        verifier: serde_json::from_value(serde_json::json!(vec![1_u8; 32])).unwrap(),
    };
    let store = Arc::new(State::new(nodes, caller));
    let guest = Arc::new(Guest {
        generation: 1.into(),
        ..Guest::default()
    });
    let local = LocalCapabilityHop::new(
        store.clone(),
        Some(HOST),
        Arc::default(),
        guest.clone(),
        ChangeSignal::default(),
        None,
    );
    let mut bindings = ProviderBindings::guest();
    let private = tempfile::tempdir().unwrap();
    std::fs::set_permissions(private.path(), PermissionsExt::from_mode(0o700)).unwrap();
    let ssh = SshProvider::new(
        private.path(),
        SshBinding {
            target,
            execution: target.scope.lease_id,
            account: "fixture".into(),
            host_key: None,
            confined_files: true,
        },
        Arc::new(NoConnection),
        SshCredential::Injected(Arc::new(SshKey::generate().unwrap())),
        SshTransports::default(),
    )
    .unwrap();
    bindings.bind(FilesUpload, Some(CapabilityProvider::Host(ssh)));
    let mut active = bindings
        .negotiate(
            target,
            Some(&contract::Advertisement {
                managed_staging: true,
                version: contract::VERSION,
                operations: vec![FilesDownload],
                limits: contract::Limits::default(),
            }),
            false,
        )
        .unwrap();
    active.guest_generation = Some(NonZeroU64::MIN);

    assert_eq!(
        local_route(&local, target, &active).await,
        Some(FileTransferRoute::ManagedAgent)
    );
    guest.generation.store(0, SeqCst);
    assert_eq!(
        local_route(&local, target, &active).await,
        Some(FileTransferRoute::Ssh)
    );
    guest.generation.store(1, SeqCst);
    store.nodes.lock().unwrap()[1]
        .cluster
        .identity
        .enrolment_public_key = None;
    assert_eq!(
        local_route(&local, target, &active).await,
        Some(FileTransferRoute::Ssh)
    );
}

#[tokio::test]
async fn transient_accept_failures_keep_the_listener_and_compatibility_route_alive() {
    let lab = Loopback::start_with_accept_errors(
        AdmissionLimits::default(),
        [libc::ECONNABORTED, libc::EMFILE],
    )
    .await;
    lab.guest.generation.store(0, SeqCst);
    let local = LocalCapabilityHop::start(
        lab.client.store.clone(),
        CONTROL,
        Arc::new(RefusingConnector),
        ChangeSignal::default(),
        lab.stop.subscribe(),
    )
    .await;
    let routing = RoutingHop {
        local,
        remote: Some(lab.client),
    };
    assert!(matches!(
        routing.advertisement(lab.caller).await,
        Err(ErrorCode::CapabilityRemote)
    ));
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn host_checks_the_address_and_latest_fence_incarnation_and_deadline() {
    let lab = Loopback::start(AdmissionLimits::default()).await;
    let send = |mut stream, target| async move {
        write_frame(
            &mut stream,
            &Open {
                target,
                verifier: lab.caller.verifier,
                action: Action::Discover,
            },
        )
        .await
        .unwrap();
        receive(&mut stream).await
    };
    for (node, expected) in [
        (CONTROL, Refusal::WrongExecution),
        (
            NodeActor {
                incarnation: HOST.incarnation + 1,
                ..HOST
            },
            Refusal::StaleIncarnation,
        ),
    ] {
        let stream = lab.client.connect(HOST).await.unwrap();
        let reply = send(
            stream,
            LeaseTarget {
                node,
                ..lab.caller.target
            },
        )
        .await;
        assert!(matches!(reply, Response::Refused(actual) if actual == expected));
        assert_eq!(lab.store.bulk_reads.load(SeqCst), 0);
    }
    use BulkLeaseRefusal::*;
    for reason in [Fenced, StaleIncarnation, Expired] {
        let stream = lab.client.connect(HOST).await.unwrap();
        {
            let host = &mut lab.store.nodes.lock().unwrap()[1];
            match reason {
                Fenced => host.cluster.placement.fenced = true,
                StaleIncarnation => host.cluster.incarnation += 1,
                Expired => lab.store.deadline.store(0, SeqCst),
                _ => unreachable!(),
            }
        }
        let reply = send(stream, lab.caller.target).await;
        assert!(matches!(reply, Response::Refused(Refusal::Lease(actual)) if actual == reason));
        let host = &mut lab.store.nodes.lock().unwrap()[1];
        host.cluster.placement.fenced = false;
        host.cluster.incarnation = HOST.incarnation;
    }
    assert_eq!(lab.guest.connects.load(SeqCst), 0);
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn remote_discovery_uses_the_local_session_limit() {
    let (nodes, _, credentials) = credentials();
    let caller = CapabilityCaller {
        target: LeaseTarget {
            scope: scope(4),
            node: HOST,
        },
        verifier: serde_json::from_value(serde_json::json!(vec![1_u8; 32])).unwrap(),
    };
    let store = Arc::new(State::new(nodes, caller));
    let guest = Arc::new(Guest {
        generation: 1.into(),
        ..Guest::default()
    });
    let (_stop, shutdown) = watch::channel(());
    let local =
        LocalCapabilityHop::start(store, HOST, guest, ChangeSignal::default(), shutdown).await;
    let host = Host::new(local.clone(), credentials, AdmissionLimits::default()).unwrap();
    // Fill the registry from the local side without yielding to the failed
    // fixture attachments. Remote admission observes those same live slots.
    for index in 0..super::super::MAX_CAPABILITY_SESSIONS_PER_ORGANISATION {
        let target = LeaseTarget {
            scope: scope(100 + index as u128),
            ..caller.target
        };
        local
            .session(CapabilityCaller { target, ..caller }, None)
            .unwrap();
    }
    assert!(matches!(
        host.dispatch(
            &Open {
                target: caller.target,
                verifier: caller.verifier,
                action: Action::Discover
            },
            NonZeroU64::MIN
        )
        .await,
        Err(Refusal::NodeLimit)
    ));
}

fn large_transfer_actions() -> (
    Vec<(contract::Request, contract::Reply)>,
    [contract::Request; 2],
) {
    use contract::{
        ByteRange, Bytes, Download, DownloadOpen, DownloadRead, DownloadReady, Manifest, Operation,
        Reply, Request, TransferId, TransferPosition, Upload, UploadBegin, UploadChunk,
    };

    let source = vec![23; 4 * 1024 * 1024 + 1];
    let manifest = Manifest::of(&source);
    let mut actions = vec![(
        Request::new(
            Operation::FilesUpload,
            Some(1),
            Upload::Begin(UploadBegin {
                path: "upload".into(),
                manifest: manifest.clone(),
                replace: false,
                mode: 0o600,
            }),
        )
        .unwrap(),
        Reply::from_result(Ok(TransferPosition {
            transfer: 1,
            offset: 0,
        })),
    )];
    let mut mutation = 1;
    let mut offset = 0;
    for bytes in source.chunks(contract::CHUNK_BYTES) {
        mutation += 1;
        let chunk = UploadChunk {
            transfer: 1,
            offset,
            data: Bytes::new(bytes.to_vec()).unwrap(),
        };
        offset += bytes.len() as u64;
        let position = Reply::from_result(Ok(TransferPosition {
            transfer: 1,
            offset,
        }));
        actions.push((
            Request::new(Operation::FilesUpload, Some(mutation), Upload::Chunk(chunk)).unwrap(),
            position.clone(),
        ));
        if mutation == 2 {
            actions.push((
                Request::new(
                    Operation::FilesUpload,
                    None,
                    Upload::Status(TransferId { transfer: 1 }),
                )
                .unwrap(),
                position,
            ));
        }
    }
    mutation += 1;
    let download = mutation;
    actions.push((
        Request::new(
            Operation::FilesDownload,
            Some(download),
            Download::Open(DownloadOpen {
                path: "download".into(),
            }),
        )
        .unwrap(),
        Reply::from_result(Ok(DownloadReady {
            transfer: download,
            manifest,
        })),
    ));
    let mut offset = 0;
    for bytes in source.chunks(contract::CHUNK_BYTES) {
        actions.push((
            Request::new(
                Operation::FilesDownload,
                None,
                Download::Read(DownloadRead {
                    transfer: download,
                    offset,
                    limit: contract::CHUNK_BYTES as u32,
                }),
            )
            .unwrap(),
            Reply::from_result(Ok(ByteRange {
                offset,
                data: Bytes::new(bytes.to_vec()).unwrap(),
                eof: offset + bytes.len() as u64 == source.len() as u64,
            })),
        ));
        offset += bytes.len() as u64;
    }
    let control_actions = [
        Request::new(
            Operation::FilesUpload,
            Some(mutation + 1),
            Upload::Abort(TransferId { transfer: 1 }),
        )
        .unwrap(),
        Request::new(
            Operation::FilesDownload,
            Some(mutation + 2),
            Download::Close(TransferId { transfer: download }),
        )
        .unwrap(),
    ];
    (actions, control_actions)
}

#[tokio::test]
async fn separate_data_listener_forwards_both_file_directions_on_one_guest_session() {
    let mut lab = Loopback::start(AdmissionLimits::default()).await;
    let mut socket = lab.open().await;
    let binding = lab.guest_hello().await;
    answer_guest(&mut lab.agent, binding).await;
    let Response::Route(route) = receive(&mut socket).await else {
        panic!("expected route");
    };
    lab.store.deadline.store(100_000, SeqCst);
    let (actions, control_actions) = large_transfer_actions();
    use contract::{Empty, Reply};
    let cancellation = Reply::from_result(Ok(Empty {}));
    let (arrived, mut dispatched) = tokio::sync::oneshot::channel();
    let (cut, mut disconnected) = tokio::sync::oneshot::channel();
    let client = async {
        let mut cut = Some(cut);
        let mut previous_upload = None;
        let mut previous_download = None;
        for (index, (request, expected)) in actions.iter().enumerate() {
            let call = || CapabilityCall {
                channel: route.channel,
                request: request.clone(),
            };
            if index == 1 {
                let mut pending = Box::pin(lab.client.invoke_transfer(lab.caller, call()));
                tokio::select! {
                    result = &mut pending => panic!("reply before the socket cut: {result:?}"),
                    result = &mut dispatched => result.unwrap(),
                }
                drop(pending);
                cut.take().unwrap().send(()).unwrap();
                continue;
            }
            let result = timeout(CAPABILITY_CONNECT_TIMEOUT, async {
                loop {
                    let result = lab.client.invoke_transfer(lab.caller, call()).await;
                    if index != 2 || result != Err(ErrorCode::CapabilityBusy) {
                        break result;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(result.as_ref(), Ok(expected));
            let address = lab
                .client
                .cached_address(lab.caller, &call())
                .expect("reusable data lane");
            let previous = if request.operation == contract::Operation::FilesUpload {
                &mut previous_upload
            } else {
                &mut previous_download
            };
            if let Some(previous) = previous.replace(address) {
                if index == 2 {
                    assert_ne!(previous, address, "socket was cut");
                } else {
                    assert_eq!(previous, address, "transfer opened another TLS connection");
                }
            }
        }
        let mut occupied = Vec::new();
        while let Ok(lane) = lab.client.data.open(tokio::io::duplex(16).0) {
            occupied.push(lane);
        }
        assert!(!lab.client.data.available());
        for request in &control_actions {
            let call = CapabilityCall {
                channel: route.channel,
                request: request.clone(),
            };
            assert_eq!(
                lab.client.invoke_transfer(lab.caller, call).await.as_ref(),
                Ok(&cancellation)
            );
        }
    };
    let guest = async {
        let mut arrived = Some(arrived);
        for (index, (expected, reply)) in actions
            .iter()
            .map(|(expected, reply)| (expected, reply))
            .chain(
                control_actions
                    .iter()
                    .map(|request| (request, &cancellation)),
            )
            .enumerate()
        {
            let (id, request) = loop {
                match wire::receive(&mut lab.agent, wire::IO_TIMEOUT)
                    .await
                    .unwrap()
                {
                    wire::Message::Request { id, request } => break (id, request),
                    wire::Message::Ping { nonce } => wire::send(
                        &mut lab.agent,
                        &wire::Message::Pong { nonce },
                        wire::IO_TIMEOUT,
                    )
                    .await
                    .unwrap(),
                    _ => panic!("expected file operation"),
                }
            };
            if index == 1 {
                arrived.take().unwrap().send(()).unwrap();
                (&mut disconnected).await.unwrap();
            }
            assert_eq!(&request, expected);
            wire::send(
                &mut lab.agent,
                &wire::Message::Reply {
                    id,
                    reply: reply.clone(),
                },
                wire::IO_TIMEOUT,
            )
            .await
            .unwrap();
        }
    };
    timeout(Duration::from_secs(60), async {
        tokio::join!(client, guest);
    })
    .await
    .unwrap();
    assert_eq!(lab.guest.connects.load(SeqCst), 1);
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn public_websocket_transfers_large_files_and_reports_uncertain_publish() {
    use contract::{Operation, Reply, Request, TransferId, Upload};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

    let mut lab = Loopback::start(AdmissionLimits::default()).await;
    lab.store.deadline.store(100_000, SeqCst);
    let mut discovery = lab.open().await;
    let binding = lab.guest_hello().await;
    answer_guest(&mut lab.agent, binding).await;
    assert!(matches!(receive(&mut discovery).await, Response::Route(_)));

    let http = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = http.local_addr().unwrap();
    let local = LocalCapabilityHop::start(
        lab.client.store.clone(),
        CONTROL,
        Arc::new(RefusingConnector),
        ChangeSignal::default(),
        lab.stop.subscribe(),
    )
    .await;
    let router = crate::router_with_capability_channel(
        ApiConfig {
            origin: format!("http://{address}"),
            secure: false,
            dashboard: None,
            limits: crate::Limits::default(),
            change_signal: ChangeSignal::default(),
        },
        local,
        lab.client,
    )
    .await
    .unwrap();
    let mut stop = lab.stop.subscribe();
    let api = tokio::spawn(async move {
        axum::serve(http, router)
            .with_graceful_shutdown(async move {
                let _ = stop.changed().await;
            })
            .await
    });
    let job = lab.caller.target.scope;
    let base = format!(
        "{address}/api/v1/organisations/{}/projects/{}/ephemeral-requests/{}/leases/{}",
        job.project.organisation_id, job.project.project_id, job.request_id, job.lease_id
    );
    let authorization = format!("LeaseKey {}", lab.token);
    let status = reqwest::Client::builder()
        .no_proxy()
        .timeout(CAPABILITY_CONNECT_TIMEOUT)
        .build()
        .unwrap()
        .get(format!("http://{base}/capabilities"))
        .header("Authorization", &authorization)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<TargetAdvertisement>()
        .await
        .unwrap();
    assert_eq!(
        status.file_transfer_route,
        Some(FileTransferRoute::ManagedAgent)
    );
    assert_eq!(
        status.advertisement.operations,
        vec![Operation::FilesUpload, Operation::FilesDownload]
    );
    assert!(!status.advertisement.managed_staging);

    let mut upgrade = format!("ws://{base}/capability-stream")
        .into_client_request()
        .unwrap();
    upgrade
        .headers_mut()
        .insert("authorization", authorization.parse().unwrap());
    upgrade.headers_mut().insert(
        "sec-websocket-protocol",
        "canaveral.capability.v1".parse().unwrap(),
    );
    let (mut socket, _) = timeout(
        CAPABILITY_CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async(upgrade),
    )
    .await
    .unwrap()
    .unwrap();

    let (mut actions, [abort, close]) = large_transfer_actions();
    let finish = Request::new(
        Operation::FilesUpload,
        abort.mutation,
        Upload::Finish(TransferId { transfer: 1 }),
    )
    .unwrap();
    actions.push((finish.clone(), Reply::Error(contract::Error::Io)));
    actions.push((close, Reply::from_result(Ok(contract::Empty {}))));
    let (finished, mut reported) = tokio::sync::oneshot::channel();
    let client = async {
        for (request, expected) in actions
            .iter()
            .map(|(request, reply)| (request, reply))
            .chain(std::iter::once((
                &finish,
                &Reply::Error(contract::Error::Io),
            )))
        {
            let frame = serde_json::to_string(&CapabilityCall {
                channel: status.channel,
                request: request.clone(),
            })
            .unwrap();
            socket.send(Message::Text(frame.into())).await.unwrap();
            let reply = loop {
                match socket.next().await.unwrap().unwrap() {
                    Message::Text(text) => {
                        break serde_json::from_str::<serde_json::Value>(&text).unwrap()
                    }
                    Message::Ping(_) | Message::Pong(_) => {}
                    other => panic!("unexpected public response: {other:?}"),
                }
            };
            match expected {
                Reply::Ok(value) => {
                    assert_eq!(reply, serde_json::json!({"type": "result", "value": value}))
                }
                Reply::Error(contract::Error::Io) => {
                    assert_eq!(reply["type"], "problem");
                    assert_eq!(reply["problem"]["code"], "capability_publish_uncertain");
                }
                _ => panic!("unexpected test fixture reply"),
            }
        }
        finished.send(()).unwrap();
        let _ = socket.close(None).await;
    };
    let guest = async {
        for (expected, reply) in &actions {
            let (id, request) = loop {
                match wire::receive(&mut lab.agent, wire::IO_TIMEOUT)
                    .await
                    .unwrap()
                {
                    wire::Message::Request { id, request } => break (id, request),
                    wire::Message::Ping { nonce } => wire::send(
                        &mut lab.agent,
                        &wire::Message::Pong { nonce },
                        wire::IO_TIMEOUT,
                    )
                    .await
                    .unwrap(),
                    _ => panic!("expected file operation"),
                }
            };
            assert_eq!(&request, expected);
            wire::send(
                &mut lab.agent,
                &wire::Message::Reply {
                    id,
                    reply: reply.clone(),
                },
                wire::IO_TIMEOUT,
            )
            .await
            .unwrap();
        }
        loop {
            tokio::select! {
                message = wire::receive(&mut lab.agent, wire::IO_TIMEOUT) => match message.unwrap() {
                    wire::Message::Ping { nonce } => wire::send(
                        &mut lab.agent, &wire::Message::Pong { nonce }, wire::IO_TIMEOUT,
                    ).await.unwrap(),
                    _ => panic!("a publication retry entered the guest again"),
                },
                result = &mut reported => {
                    result.unwrap();
                    break;
                }
            }
        }
    };
    timeout(Duration::from_secs(60), async {
        tokio::join!(client, guest);
    })
    .await
    .unwrap();
    lab.stop.send_replace(());
    api.await.unwrap().unwrap();
    lab.host.await.unwrap().unwrap();
}

fn upload_call(channel: Uuid, mutation: Option<u64>, step: contract::Upload) -> CapabilityCall {
    CapabilityCall {
        channel,
        request: contract::Request::new(contract::Operation::FilesUpload, mutation, step).unwrap(),
    }
}

fn begin_upload(channel: Uuid, id: u64) -> (CapabilityCall, contract::Reply) {
    begin_upload_with_bytes(channel, id, b"")
}

fn begin_upload_with_bytes(
    channel: Uuid,
    id: u64,
    contents: &[u8],
) -> (CapabilityCall, contract::Reply) {
    let call = upload_call(
        channel,
        Some(id),
        contract::Upload::Begin(contract::UploadBegin {
            path: format!("file-{id}"),
            manifest: contract::Manifest::of(contents),
            replace: false,
            mode: 0o600,
        }),
    );
    let reply = contract::Reply::from_result(Ok(contract::TransferPosition {
        transfer: id,
        offset: 0,
    }));
    (call, reply)
}

async fn expect_guest_call(agent: &mut tokio::io::DuplexStream, expected: &CapabilityCall) -> u64 {
    loop {
        match wire::receive(agent, wire::IO_TIMEOUT).await.unwrap() {
            wire::Message::Request { id, request } => {
                assert_eq!(request, expected.request);
                return id;
            }
            wire::Message::Ping { nonce } => {
                wire::send(agent, &wire::Message::Pong { nonce }, wire::IO_TIMEOUT)
                    .await
                    .unwrap();
            }
            other => panic!("expected guest call, got {other:?}"),
        }
    }
}

async fn answer_transfer(lab: &mut Loopback, call: CapabilityCall, reply: contract::Reply) {
    let expected = reply.clone();
    let result = timeout(CAPABILITY_CONNECT_TIMEOUT, async {
        tokio::join!(
            lab.client.invoke_transfer(lab.caller, call.clone()),
            async {
                let id = expect_guest_call(&mut lab.agent, &call).await;
                wire::send(
                    &mut lab.agent,
                    &wire::Message::Reply { id, reply },
                    wire::IO_TIMEOUT,
                )
                .await
                .unwrap();
            }
        )
        .0
    })
    .await
    .unwrap();
    assert_eq!(result, Ok(expected));
}

async fn wait_for_staging_release(retained: &retained::Retained, scope: LeaseScope) {
    timeout(CAPABILITY_CONNECT_TIMEOUT, async {
        let mut tick = interval(Duration::from_millis(10));
        while retained.has_reservation(scope) {
            tick.tick().await;
        }
    })
    .await
    .expect("staging reservation was not released");
}

#[tokio::test]
async fn publish_retry_after_guest_disconnect_remains_uncertain() {
    let mut lab = Loopback::start(AdmissionLimits::default()).await;
    let channel = lab.open_files().await;
    let (begin, position) = begin_upload(channel, 1);
    answer_transfer(&mut lab, begin, position).await;
    let finish = upload_call(
        channel,
        Some(2),
        contract::Upload::Finish(contract::TransferId { transfer: 1 }),
    );
    let mut session = lab.local.session(lab.caller, Some(channel)).unwrap();
    let (result, ()) = timeout(CAPABILITY_CONNECT_TIMEOUT, async {
        tokio::join!(
            lab.client.invoke_transfer(lab.caller, finish.clone()),
            async {
                expect_guest_call(&mut lab.agent, &finish).await;
                drop(lab.agent);
            }
        )
    })
    .await
    .unwrap();
    assert_eq!(result, Err(ErrorCode::CapabilityPublishUncertain));
    timeout(CAPABILITY_CONNECT_TIMEOUT, session.failure())
        .await
        .unwrap();
    wait_for_staging_release(&lab.service.retained, lab.caller.target.scope).await;
    assert_eq!(
        lab.client.invoke_transfer(lab.caller, finish).await,
        Err(ErrorCode::CapabilityPublishUncertain)
    );
    let changed = upload_call(
        channel,
        Some(3),
        contract::Upload::Finish(contract::TransferId { transfer: 1 }),
    );
    assert_eq!(
        lab.client.invoke_transfer(lab.caller, changed).await,
        Ok(contract::Reply::Error(contract::Error::Conflict))
    );
    assert_eq!(lab.guest.connects.load(SeqCst), 1);
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn lease_ending_after_guest_publish_is_reported_as_uncertain() {
    let mut lab = Loopback::start(AdmissionLimits::default()).await;
    let channel = lab.open_files().await;
    let (begin, position) = begin_upload(channel, 1);
    answer_transfer(&mut lab, begin, position.clone()).await;
    let finish = upload_call(
        channel,
        Some(2),
        contract::Upload::Finish(contract::TransferId { transfer: 1 }),
    );
    let (result, ()) = timeout(CAPABILITY_CONNECT_TIMEOUT, async {
        tokio::join!(
            lab.client.invoke_transfer(lab.caller, finish.clone()),
            async {
                let id = expect_guest_call(&mut lab.agent, &finish).await;
                // The guest published. The very next committed lease check sees expiry.
                lab.store.deadline.store(0, SeqCst);
                wire::send(
                    &mut lab.agent,
                    &wire::Message::Reply {
                        id,
                        reply: position,
                    },
                    wire::IO_TIMEOUT,
                )
                .await
                .unwrap();
            }
        )
    })
    .await
    .unwrap();
    assert_eq!(result, Err(ErrorCode::CapabilityPublishUncertain));
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn publish_refused_at_the_ordered_queue_can_be_retried() {
    let mut lab = Loopback::start(AdmissionLimits::default()).await;
    let channel = lab.open_files().await;
    let (begin, position) = begin_upload(channel, 1);
    answer_transfer(&mut lab, begin, position.clone()).await;
    let finish = upload_call(
        channel,
        Some(2),
        contract::Upload::Finish(contract::TransferId { transfer: 1 }),
    );
    let mut session = lab.local.session(lab.caller, Some(channel)).unwrap();
    let pending = (0..super::super::CAPABILITY_QUEUE_DEPTH)
        .map(|_| session.reserve_call().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        lab.client.invoke_transfer(lab.caller, finish.clone()).await,
        Err(ErrorCode::CapabilityBusy)
    );
    drop(pending);
    answer_transfer(&mut lab, finish.clone(), position.clone()).await;
    drop(lab.agent);
    timeout(CAPABILITY_CONNECT_TIMEOUT, session.failure())
        .await
        .unwrap();
    assert_eq!(
        lab.client.invoke_transfer(lab.caller, finish).await,
        Ok(position)
    );
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn retained_watch_releases_staging_on_lease_end_and_generation_change() {
    for lease_ended in [true, false] {
        let mut lab = Loopback::start(AdmissionLimits::default()).await;
        let channel = lab.open_files().await;
        let mut session = lab.local.session(lab.caller, Some(channel)).unwrap();
        let (begin, position) = begin_upload(channel, 1);
        answer_transfer(&mut lab, begin, position).await;
        let scope = lab.caller.target.scope;
        assert!(lab.service.retained.has_reservation(scope));
        if lease_ended {
            // Leave the ordered hop's coarse LeaseTarget fixture valid to
            // exercise the retained watch's authoritative BulkLease read.
            lab.store.deadline.store(0, SeqCst);
        } else {
            lab.guest.generation.store(2, SeqCst);
        }
        timeout(CAPABILITY_CONNECT_TIMEOUT, session.failure())
            .await
            .unwrap();
        wait_for_staging_release(&lab.service.retained, scope).await;
        lab.stop.send_replace(());
        lab.host.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn host_enrolment_loss_revokes_session_and_releases_staging() {
    let mut lab = Loopback::start(AdmissionLimits::default()).await;
    let channel = lab.open_files().await;
    let mut session = lab.local.session(lab.caller, Some(channel)).unwrap();
    let (begin, position) = begin_upload(channel, 1);
    answer_transfer(&mut lab, begin, position).await;
    let scope = lab.caller.target.scope;
    assert!(lab.service.retained.has_reservation(scope));

    // The local LeaseTarget fixture stays valid. Revocation must come from
    // the receiving host checking its own enrolled identity.
    lab.store
        .nodes
        .lock()
        .unwrap()
        .iter_mut()
        .find(|node| node.id == HOST.node_id)
        .unwrap()
        .cluster
        .state = canaveral_domain::NodeState::Removed;
    lab.changes.notify();
    timeout(CAPABILITY_CONNECT_TIMEOUT, session.failure())
        .await
        .unwrap();
    wait_for_staging_release(&lab.service.retained, scope).await;
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn guest_without_managed_staging_cannot_advertise_the_route() {
    let mut lab = Loopback::start(AdmissionLimits::default()).await;
    let mut socket = lab.open().await;
    let binding = lab.guest_hello().await;
    answer_guest_offer(&mut lab.agent, binding, false).await;
    assert!(matches!(
        receive(&mut socket).await,
        Response::Refused(Refusal::TargetUnavailable)
    ));
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn stalled_host_data_listener_keeps_control_slots_available() {
    let mut lab = Loopback::start_with_data_limits(
        AdmissionLimits {
            per_job: 1,
            ..AdmissionLimits::default()
        },
        [],
        data::DataLimits {
            streams: 1,
            ..data::DataLimits::default()
        },
    )
    .await;
    let channel = lab.open_files().await;
    let (begin, position) = begin_upload(channel, 1);
    answer_transfer(&mut lab, begin.clone(), position).await;

    // Begin left the only admitted data connection open. Hold its next
    // chunk after the receiver grants credit so it still owns the slot
    // when the control connection cancels the transfer.
    let mut lane = lab.client.take_cached_lane(lab.caller, &begin).unwrap();
    let data = lane.transport().unwrap();
    assert_eq!(data.get_ref().1.alpn_protocol(), Some(data::REUSE_ALPN));
    let status = upload_call(
        channel,
        None,
        contract::Upload::Status(contract::TransferId { transfer: 1 }),
    );
    let size = serde_json::to_vec(&status).unwrap().len();
    write_frame(
        data,
        &serde_json::json!({
            "target": lab.caller.target,
            "verifier": lab.caller.verifier,
            "channel": channel,
            "operation": contract::Operation::FilesUpload,
            "bytes": size,
            "chunk_bytes": 1,
        }),
    )
    .await
    .unwrap();
    let ready: serde_json::Value = read_frame(data).await.unwrap();
    assert_eq!(ready["kind"], "ready");
    assert_eq!(ready["chunk_bytes"], 1);
    timeout(CAPABILITY_CONNECT_TIMEOUT, async {
        assert_eq!(data.read_u64().await.unwrap(), 0);
        assert_eq!(data.read_u32().await.unwrap(), 1);
    })
    .await
    .unwrap();

    let endpoint = lab.client.data_endpoint.as_ref().unwrap()(HOST).unwrap();
    assert!(lab
        .client
        .connect_to(HOST, endpoint, data::REUSE_ALPN)
        .await
        .is_err());
    let abort = upload_call(
        channel,
        Some(2),
        contract::Upload::Abort(contract::TransferId { transfer: 1 }),
    );
    answer_transfer(
        &mut lab,
        abort,
        contract::Reply::from_result(Ok(contract::Empty {})),
    )
    .await;
    assert!(!lab.service.data.available());
    drop(lane);
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn transient_bulk_failure_preserves_guest_until_authority_is_revoked() {
    let mut lab = Loopback::start(AdmissionLimits::default()).await;
    let channel = lab.open_files().await;
    let (begin, position) = begin_upload(channel, 1);
    answer_transfer(&mut lab, begin.clone(), position.clone()).await;
    let mut session = lab.local.session(lab.caller, Some(channel)).unwrap();
    let mut lane = lab.client.take_cached_lane(lab.caller, &begin).unwrap();

    lab.store.bulk_unavailable.store(true, SeqCst);
    lab.changes.notify();
    assert!(timeout(
        CAPABILITY_CONNECT_TIMEOUT,
        lane.transport().unwrap().read_u8()
    )
    .await
    .unwrap()
    .is_err());
    drop(lane);
    // The data lane has closed. Leave the failure active through an
    // independent retained-transfer check before trying the same session.
    timeout(CAPABILITY_CONNECT_TIMEOUT, async {
        let mut poll = interval(Duration::from_millis(10));
        while lab.store.unavailable_bulk_reads.load(SeqCst) < 2 {
            poll.tick().await;
        }
    })
    .await
    .unwrap();
    assert!(lab.service.retained.has_upload(lab.caller.target.scope, 1));
    lab.store.bulk_unavailable.store(false, SeqCst);
    let status = upload_call(
        channel,
        None,
        contract::Upload::Status(contract::TransferId { transfer: 1 }),
    );
    answer_transfer(&mut lab, status, position).await;

    // Expire only the authoritative bulk proof. The coarse local lookup
    // still returns the lease, so this must close via the bulk checks.
    lab.store.deadline.store(0, SeqCst);
    lab.changes.notify();
    timeout(CAPABILITY_CONNECT_TIMEOUT, session.failure())
        .await
        .unwrap();
    wait_for_staging_release(&lab.service.retained, lab.caller.target.scope).await;
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn host_expires_one_upload_without_interrupting_a_siblings_chunk() {
    let mut lab = Loopback::start(AdmissionLimits::default()).await;
    let channel = lab.open_files().await;
    for id in [1, 2] {
        let (begin, position) = begin_upload_with_bytes(channel, id, b"x");
        answer_transfer(&mut lab, begin, position).await;
    }
    let scope = lab.caller.target.scope;
    assert!(lab.service.retained.has_upload(scope, 1));
    assert!(lab.service.retained.has_upload(scope, 2));
    lab.service.retained.expire_upload(scope, 1);
    timeout(CAPABILITY_CONNECT_TIMEOUT, async {
        let mut poll = interval(Duration::from_millis(10));
        while lab.service.retained.has_upload(scope, 1) {
            poll.tick().await;
        }
    })
    .await
    .unwrap();
    assert!(lab.service.retained.has_upload(scope, 2));

    let chunk = upload_call(
        channel,
        Some(3),
        contract::Upload::Chunk(contract::UploadChunk {
            transfer: 2,
            offset: 0,
            data: contract::Bytes::new(b"x".to_vec()).unwrap(),
        }),
    );
    answer_transfer(
        &mut lab,
        chunk,
        contract::Reply::from_result(Ok(contract::TransferPosition {
            transfer: 2,
            offset: 1,
        })),
    )
    .await;
    assert_eq!(lab.guest.connects.load(SeqCst), 1);
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn cached_lane_refuses_host_removed_from_client_trust() {
    let mut lab = Loopback::start(AdmissionLimits::default()).await;
    let channel = lab.open_files().await;
    let (begin, position) = begin_upload(channel, 1);
    answer_transfer(&mut lab, begin.clone(), position).await;
    assert!(lab.client.cached_address(lab.caller, &begin).is_some());
    {
        let mut nodes = lab.client.store.nodes.lock().unwrap();
        // The host record remains active, but its cached leaf uses the old key.
        nodes[1].cluster.identity.enrolment_public_key =
            nodes[2].cluster.identity.enrolment_public_key.clone();
    }
    assert!(tls::Cluster::load(&*lab.client.store)
        .await
        .unwrap()
        .host(HOST)
        .is_ok());
    let status = upload_call(
        channel,
        None,
        contract::Upload::Status(contract::TransferId { transfer: 1 }),
    );
    assert_eq!(
        timeout(
            CAPABILITY_CONNECT_TIMEOUT,
            lab.client.invoke_transfer(lab.caller, status)
        )
        .await
        .unwrap(),
        Err(ErrorCode::CapabilityUnavailable),
    );
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn full_host_pool_can_reclaim_an_idle_reusable_lane() {
    let mut lab = Loopback::start_with_data_limits(
        AdmissionLimits::default(),
        [],
        data::DataLimits {
            streams: 1,
            ..data::DataLimits::default()
        },
    )
    .await;
    let channel = lab.open_files().await;
    let (first, position) = begin_upload(channel, 1);
    answer_transfer(&mut lab, first.clone(), position).await;
    assert!(lab.client.cached_address(lab.caller, &first).is_some());

    let (second, position) = begin_upload(channel, 2);
    answer_transfer(&mut lab, second.clone(), position).await;
    assert!(lab.client.cached_address(lab.caller, &first).is_none());
    assert!(lab.client.cached_address(lab.caller, &second).is_some());
    assert!(lab.service.retained.has_upload(lab.caller.target.scope, 1));
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn client_pool_reclaims_idle_lane_with_spare_host_slots() {
    let mut lab = Loopback::start_with_lane_limits(
        AdmissionLimits::default(),
        [],
        data::DataLimits {
            streams: 2,
            ..data::DataLimits::default()
        },
        data::DataLimits {
            streams: 1,
            ..data::DataLimits::default()
        },
    )
    .await;
    let channel = lab.open_files().await;
    let (first, position) = begin_upload(channel, 1);
    answer_transfer(&mut lab, first.clone(), position).await;
    assert!(lab.client.cached_address(lab.caller, &first).is_some());
    assert!(!lab.client.data.available());
    assert!(lab.service.data.available());

    let (second, position) = begin_upload(channel, 2);
    answer_transfer(&mut lab, second.clone(), position).await;
    assert!(lab.client.cached_address(lab.caller, &first).is_none());
    assert!(lab.client.cached_address(lab.caller, &second).is_some());
    assert!(lab.service.retained.has_upload(lab.caller.target.scope, 1));
    lab.stop.send_replace(());
    lab.host.await.unwrap().unwrap();
}

#[tokio::test]
async fn reusable_data_lane_stops_on_change_and_poll_during_credit_wait() {
    for (notify, unavailable) in [(true, false), (false, false), (true, true)] {
        let (nodes, client_leaf, host_leaf) = credentials();
        let kind = CredentialKind::LeaseKey;
        let token = kind.generate().unwrap();
        let caller = CapabilityCaller {
            target: LeaseTarget {
                scope: scope(4),
                node: HOST,
            },
            verifier: kind.verifier(&token).unwrap(),
        };
        let store = Arc::new(State::new(nodes, caller));
        let changes = ChangeSignal::default();
        let (_stop, shutdown) = watch::channel(());
        let guest = Arc::new(Guest {
            generation: 1.into(),
            ..Guest::default()
        });
        let local =
            LocalCapabilityHop::start(store.clone(), HOST, guest, changes.clone(), shutdown).await;
        let host = Arc::new(Host::new(local, host_leaf, AdmissionLimits::default()).unwrap());
        let connector = tokio_rustls::TlsConnector::from(Arc::new(
            client_leaf
                .client_for(
                    tls::Cluster::load(&*store).await.unwrap(),
                    HOST,
                    data::REUSE_ALPN,
                )
                .unwrap(),
        ));
        let (incoming, outgoing) = tokio::io::duplex(16 * 1024);
        let serving = tokio::spawn(async move { host.data_connection(incoming).await });
        let mut client = connector
            .connect(
                rustls::pki_types::ServerName::IpAddress(std::net::Ipv4Addr::LOCALHOST.into()),
                outgoing,
            )
            .await
            .unwrap();
        assert_eq!(client.get_ref().1.alpn_protocol(), Some(data::REUSE_ALPN));
        write_frame(
            &mut client,
            &serde_json::json!({
                "target": caller.target,
                "verifier": caller.verifier,
                "channel": Uuid::from_u128(8),
                "operation": contract::Operation::FilesUpload,
                "bytes": 1,
                "chunk_bytes": 1,
            }),
        )
        .await
        .unwrap();
        let ready: serde_json::Value = read_frame(&mut client).await.unwrap();
        assert_eq!(ready["kind"], "ready");
        let mut credit = [0; 12];
        client.read_exact(&mut credit).await.unwrap();
        assert_eq!(credit[11], 1);

        let expected = if unavailable {
            store.bulk_unavailable.store(true, SeqCst);
            Refusal::Unavailable
        } else {
            store.deadline.store(0, SeqCst);
            Refusal::Lease(BulkLeaseRefusal::Expired)
        };
        if notify {
            changes.notify();
        }
        let stopped = timeout(Duration::from_secs(3), serving)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stopped, Err(expected));
        assert!(client.read_u8().await.is_err());
    }
}

#[cfg(all(debug_assertions, any(target_os = "linux", target_os = "macos")))]
#[tokio::test]
async fn reusable_relay_completes_slow_snapshot_from_real_agent() {
    real_agent_relay(false).await;
}

#[cfg(all(debug_assertions, any(target_os = "linux", target_os = "macos")))]
#[tokio::test]
async fn reusable_relay_admits_large_upload_begin_on_real_agent() {
    real_agent_relay(true).await;
}

#[cfg(all(debug_assertions, any(target_os = "linux", target_os = "macos")))]
async fn real_agent_relay(upload: bool) {
    struct ChildGuest(Mutex<Option<AgentConnection>>, NonZeroU64);

    impl TargetConnector for ChildGuest {
        fn managed_agent_generation(&self, _: LeaseTarget) -> Option<NonZeroU64> {
            Some(self.1)
        }

        fn connect(&self, _: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
            Box::pin(async {
                self.0
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or(ErrorCode::CapabilityChannelLost)
            })
        }
    }

    use std::{ffi::OsString, process::Stdio};
    const SIZE: u64 = 128 * 1024 * 1024;
    let (nodes, client_leaf, host_leaf) = credentials();
    let kind = CredentialKind::LeaseKey;
    let token = kind.generate().unwrap();
    let caller = CapabilityCaller {
        target: LeaseTarget {
            scope: scope(4),
            node: HOST,
        },
        verifier: kind.verifier(&token).unwrap(),
    };

    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let private = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let gate = private.path().join("release-file-work");
    if !upload {
        std::fs::File::create(root.path().join("source"))
            .unwrap()
            .set_len(SIZE)
            .unwrap();
    }
    let mut stage = OsString::from("managed-stage-parent:");
    stage.push(private.path().as_os_str());
    let binary = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("canaveral-agent-unverified-test");
    let mut child = tokio::process::Command::new(binary)
        .arg(root.path())
        .arg(rustix::process::getuid().as_raw().to_string())
        .arg(rustix::process::getgid().as_raw().to_string())
        .arg(caller.target.scope.lease_id.to_string())
        .arg(stage)
        .arg(format!("managed-transfer-bytes:{SIZE}"))
        .env("CANAVERAL_TEST_FILE_WORK_GATE", &gate)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut reader = child.stdout.take().unwrap();
    let generation = NonZeroU64::new(
        timeout(CAPABILITY_CONNECT_TIMEOUT, reader.read_u64())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let guest = Arc::new(ChildGuest(
        Mutex::new(Some(AgentConnection {
            generation,
            reader: Box::new(reader),
            writer: Box::new(child.stdin.take().unwrap()),
        })),
        generation,
    ));
    let store = Arc::new(State::new(nodes, caller));
    let (stop, shutdown) = watch::channel(());
    let local = LocalCapabilityHop::start(
        store.clone(),
        HOST,
        guest,
        ChangeSignal::default(),
        shutdown,
    )
    .await;
    let mut session = local.session(caller, None).unwrap();
    let operation = if upload {
        contract::Operation::FilesUpload
    } else {
        contract::Operation::FilesDownload
    };
    assert!(session.ready().await.unwrap().guest_transfer(operation));
    let host = Arc::new(
        Host::new(local, host_leaf, AdmissionLimits::default())
            .unwrap()
            .with_staging_limits(StagingLimits {
                per_transfer: SIZE,
                per_target: SIZE,
                per_node: SIZE,
            })
            .unwrap(),
    );

    let connector = tokio_rustls::TlsConnector::from(Arc::new(
        client_leaf
            .client_for(
                tls::Cluster::load(&*store).await.unwrap(),
                HOST,
                data::REUSE_ALPN,
            )
            .unwrap(),
    ));
    let (incoming, outgoing) = tokio::io::duplex(16 * 1024);
    let daemon = host.clone();
    let serving = tokio::spawn(async move { daemon.data_connection(incoming).await });
    let socket = connector
        .connect(
            rustls::pki_types::ServerName::IpAddress(std::net::Ipv4Addr::LOCALHOST.into()),
            outgoing,
        )
        .await
        .unwrap();
    let mut lane = data::DataAdmission::default().open(socket).unwrap();
    let request = if upload {
        contract::Request::new(
            operation,
            Some(1),
            contract::Upload::Begin(contract::UploadBegin {
                path: "destination".into(),
                manifest: contract::Manifest {
                    bytes: SIZE,
                    sha256: "0".repeat(64),
                },
                replace: false,
                mode: 0o600,
            }),
        )
    } else {
        contract::Request::new(
            operation,
            Some(1),
            contract::Download::Open(contract::DownloadOpen {
                path: "source".into(),
            }),
        )
    }
    .unwrap();
    let request = serde_json::to_vec(&CapabilityCall {
        channel: session.channel,
        request,
    })
    .unwrap();
    let chunk_bytes = lane.chunk_bytes();
    write_frame(
        lane.transport().unwrap(),
        &serde_json::json!({
            "target": caller.target,
            "verifier": caller.verifier,
            "channel": session.channel,
            "operation": operation,
            "bytes": request.len(),
            "chunk_bytes": chunk_bytes,
        }),
    )
    .await
    .unwrap();
    let ready: serde_json::Value = read_frame(lane.transport().unwrap()).await.unwrap();
    assert_eq!(ready["kind"], "ready");
    lane.send(0, &request, tokio::time::Instant::now() + CONTROL_TIMEOUT)
        .await
        .unwrap();

    if upload {
        let position = timeout(CAPABILITY_CONNECT_TIMEOUT, async {
            let header: serde_json::Value = read_frame(lane.transport().unwrap()).await.unwrap();
            assert_eq!(header["kind"], "reply");
            let length = header["bytes"].as_u64().unwrap() as u32;
            let body = lane
                .receive(0, length, tokio::time::Instant::now() + CONTROL_TIMEOUT)
                .await
                .unwrap();
            let reply: super::super::CapabilityResult<contract::Reply> =
                serde_json::from_slice(&body).unwrap();
            reply
                .unwrap()
                .decode::<contract::TransferPosition>()
                .unwrap()
        })
        .await
        .unwrap();
        assert_eq!((position.transfer, position.offset), (1, 0));
        assert!(host.retained.has_upload(caller.target.scope, 1));
        assert!(!root.path().join("destination").exists());
    } else {
        {
            let download = async {
                let header: serde_json::Value =
                    read_frame(lane.transport().unwrap()).await.unwrap();
                assert_eq!(header["kind"], "reply");
                let length = header["bytes"].as_u64().unwrap() as u32;
                let body = lane
                    .receive(0, length, tokio::time::Instant::now() + CONTROL_TIMEOUT)
                    .await
                    .unwrap();
                let reply: super::super::CapabilityResult<contract::Reply> =
                    serde_json::from_slice(&body).unwrap();
                reply.unwrap().decode::<contract::DownloadReady>().unwrap()
            };
            tokio::pin!(download);
            tokio::select! {
                result = &mut download => panic!("parked snapshot completed: {result:?}"),
                () = tokio::time::sleep(CONTROL_TIMEOUT + Duration::from_secs(1)) => {}
            }
            let open = Open {
                target: caller.target,
                verifier: caller.verifier,
                action: Action::Discover,
            };
            assert!(matches!(
                timeout(CAPABILITY_CONNECT_TIMEOUT, host.dispatch(&open, generation))
                    .await
                    .unwrap(),
                Ok(Response::Route(_))
            ));
            std::fs::write(&gate, []).unwrap();
            assert_eq!(
                timeout(wire::MANAGED_FILE_WORK_TIMEOUT, &mut download)
                    .await
                    .unwrap()
                    .manifest
                    .bytes,
                SIZE
            );
        }
        for offset in [0, SIZE - 1] {
            let request = serde_json::to_vec(&CapabilityCall {
                channel: session.channel,
                request: contract::Request::new(
                    contract::Operation::FilesDownload,
                    None,
                    contract::Download::Read(contract::DownloadRead {
                        transfer: 1,
                        offset,
                        limit: 1,
                    }),
                )
                .unwrap(),
            })
            .unwrap();
            write_frame(
                lane.transport().unwrap(),
                &serde_json::json!({
                    "target": caller.target,
                    "verifier": caller.verifier,
                    "channel": session.channel,
                    "operation": contract::Operation::FilesDownload,
                    "bytes": request.len(),
                    "chunk_bytes": chunk_bytes,
                }),
            )
            .await
            .unwrap();
            let ready: serde_json::Value = read_frame(lane.transport().unwrap()).await.unwrap();
            assert_eq!(ready["kind"], "ready");
            lane.send(0, &request, tokio::time::Instant::now() + CONTROL_TIMEOUT)
                .await
                .unwrap();
            let header: serde_json::Value = read_frame(lane.transport().unwrap()).await.unwrap();
            assert_eq!(header["kind"], "reply");
            let length = header["bytes"].as_u64().unwrap() as u32;
            let body = lane
                .receive(0, length, tokio::time::Instant::now() + CONTROL_TIMEOUT)
                .await
                .unwrap();
            let reply: super::super::CapabilityResult<contract::Reply> =
                serde_json::from_slice(&body).unwrap();
            let range = reply.unwrap().decode::<contract::ByteRange>().unwrap();
            assert_eq!(range.data.as_slice(), &[0]);
            assert_eq!(range.offset, offset);
            assert_eq!(range.eof, offset + 1 == SIZE);
        }
    }
    drop(lane);
    stop.send_replace(());
    let _ = timeout(CAPABILITY_CONNECT_TIMEOUT, serving)
        .await
        .unwrap()
        .unwrap();
    assert!(timeout(CAPABILITY_CONNECT_TIMEOUT, child.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
}
