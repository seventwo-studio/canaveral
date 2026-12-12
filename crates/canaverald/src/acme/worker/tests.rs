use super::*;
use crate::{
    api::hostname::TxtLookup, control_features::OrdinaryRenewal,
    control_renewal::ControlRenewalGate,
};
use canaveral_domain::{
    Collection, CredentialKind, Fingerprint, HostPlatform, HostRole, HostnameCertificateState,
    IngressProjection, NodeInventory, Operation, PasswordHash, PermanentKind, Resource, SetupGrant,
    SharedWebListeners,
};
use canaveral_store::{
    replication::{MemoryNetwork, PeerIdentity, ReplicationOptions, TokioClock},
    OpenOptions,
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

const AT: Timestamp = 100;
const TEST_SEED: u64 = 241;

struct Dns(Mutex<Vec<Vec<u8>>>, AtomicUsize);
impl HostnameTxtResolver for Dns {
    fn lookup<'a>(&'a self, name: &'a str) -> TxtLookup<'a> {
        assert_eq!(name, "_canaveral.app.example.com.");
        self.1.fetch_add(1, Ordering::Relaxed);
        Box::pin(std::future::ready(Ok(self.0.lock().unwrap().clone())))
    }
}

struct Authority(Mutex<AuthorityState>);
struct AuthorityState {
    phase: Phase,
    creates: usize,
    inspections: usize,
    validations: usize,
    finalises: usize,
    certificate: Option<String>,
    lose_creation_reply: bool,
    inspect_error: Option<AuthorityError>,
    reject_validation: bool,
    reject_csr: bool,
}
impl Default for Authority {
    fn default() -> Self {
        Self(Mutex::new(AuthorityState {
            phase: Phase::Pending,
            creates: 0,
            inspections: 0,
            validations: 0,
            finalises: 0,
            certificate: None,
            lose_creation_reply: false,
            inspect_error: None,
            reject_validation: false,
            reject_csr: false,
        }))
    }
}

impl OrderAuthority for Authority {
    async fn new_order(&self, hostname: &str) -> Result<OrderLocator, AuthorityError> {
        assert_eq!(hostname, "app.example.com");
        let mut state = self.0.lock().unwrap();
        state.creates += 1;
        if state.lose_creation_reply {
            return Err(AuthorityError::Uncertain);
        }
        OrderLocator::from_stored(
            Directory::Staging,
            format!(
                "{}/order/1",
                Directory::Staging.url().trim_end_matches("/directory")
            ),
        )
    }

    async fn inspect(
        &self,
        _order: &OrderLocator,
        hostname: &str,
    ) -> Result<Observation, AuthorityError> {
        assert_eq!(hostname, "app.example.com");
        let mut state = self.0.lock().unwrap();
        state.inspections += 1;
        if let Some(error) = state.inspect_error {
            return Err(error);
        }
        let phase = state.phase;
        Ok(Observation {
            phase,
            challenge: (phase == Phase::Pending).then(|| {
                Http01::new(
                    "A".repeat(22),
                    format!("{}.{}", "A".repeat(22), "B".repeat(43)),
                )
                .unwrap()
            }),
        })
    }

    async fn validate(
        &self,
        _: &OrderLocator,
        _: &str,
        _: &Http01,
        authorize: impl Future<Output = Result<(), AuthorityError>> + Send,
    ) -> Result<(), AuthorityError> {
        authorize.await?;
        let mut state = self.0.lock().unwrap();
        state.validations += 1;
        if state.reject_validation {
            return Err(AuthorityError::Rejected);
        }
        state.phase = Phase::Ready;
        Ok(())
    }

    async fn finalise(
        &self,
        _: &OrderLocator,
        request: &CertificateRequest,
        authorize: impl Future<Output = Result<(), AuthorityError>> + Send,
    ) -> Result<Phase, AuthorityError> {
        authorize.await?;
        let mut state = self.0.lock().unwrap();
        assert_eq!(state.phase, Phase::Ready);
        state.finalises += 1;
        if state.reject_csr {
            return Err(AuthorityError::Rejected);
        }
        let mut csr =
            rcgen::CertificateSigningRequestParams::from_der(&request.as_der().into()).unwrap();
        csr.params.not_before = time::OffsetDateTime::from_unix_timestamp(AT as i64 - 1).unwrap();
        csr.params.not_after =
            time::OffsetDateTime::from_unix_timestamp((AT + 300) as i64).unwrap();
        let issuer = rcgen::Issuer::new(
            rcgen::CertificateParams::default(),
            rcgen::KeyPair::generate().unwrap(),
        );
        state.certificate = Some(csr.signed_by(&issuer).unwrap().pem());
        state.phase = Phase::Valid;
        Err(AuthorityError::Uncertain)
    }

    async fn download(&self, _: &OrderLocator, _: &str) -> Result<Option<String>, AuthorityError> {
        Ok(self.0.lock().unwrap().certificate.clone())
    }
}

fn options(identity: PeerIdentity) -> ReplicationOptions {
    let network = MemoryNetwork::new(TEST_SEED, Arc::new(TokioClock));
    let mut options = ReplicationOptions::new(network.attach(identity).unwrap());
    options.gate = Arc::new(ControlRenewalGate::new(OrdinaryRenewal::Disabled));
    options
}

async fn leader(store: &SqliteStore) -> LeaderCommandAuthority {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if let Ok(leader) = store.leader_command_authority().await {
                break leader;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("seed {TEST_SEED}: no control leader"))
}

struct Fixture {
    store: SqliteStore,
    identity: PeerIdentity,
    route: Object,
    generation: u64,
    node: NodeActor,
    owner: Actor,
    dns: Dns,
    wrapping: WrappingKey,
    directory: tempfile::TempDir,
}

impl Fixture {
    async fn start() -> Self {
        Self::with_ports(vec![80, 443]).await
    }

    async fn with_ports(ports: Vec<u16>) -> Self {
        eprintln!("hostname worker fixture seed {TEST_SEED}");
        let directory = tempfile::tempdir().unwrap();
        let identity = PeerIdentity {
            installation_id: Uuid::from_u128(10),
            node_id: Uuid::from_u128(11),
            incarnation: 1,
            epoch: 1,
        };
        let node = NodeActor {
            node_id: identity.node_id,
            incarnation: 1,
        };
        let store = SqliteStore::create_replicated(
            directory.path().join("store.db"),
            OpenOptions {
                installation_id: Some(identity.installation_id),
                node_id: Some(identity.node_id),
            },
            options(identity),
        )
        .await
        .unwrap();
        let _ = leader(&store).await;
        let setup = CredentialKind::Setup
            .verifier(&CredentialKind::Setup.generate().unwrap())
            .unwrap();
        let initialized = write(
            &store,
            Actor::Internal,
            None,
            Mutation::Initialise {
                installation_id: identity.installation_id,
                node_id: node.node_id,
                installation_name: "Fixture installation".into(),
                node_name: "Fixture node".into(),
                inventory: NodeInventory {
                    platform: HostPlatform::Linux,
                    architecture: "aarch64".into(),
                    logical_cpus: 1,
                    memory_bytes: 4096,
                    disk: None,
                    gpu_memory_bytes: None,
                    os_name: None,
                    os_version: None,
                    virtualisation: None,
                    reported_at: AT,
                    health: None,
                },
                operator_setup: SetupGrant {
                    id: Uuid::from_u128(12),
                    verifier: setup,
                    expires_at: AT + 1_000,
                },
            },
        )
        .await;
        let Applied::Resource(Resource::Node(host)) = initialized else {
            panic!("missing local node")
        };
        let account_id = setup.setup_account_id();
        assert!(matches!(
            write(
                &store,
                Actor::Setup(setup),
                None,
                Mutation::RedeemSetup {
                    account_id,
                    display_name: "Fixture operator".into(),
                    password: PasswordHash::prepare("fixture operator password").unwrap(),
                }
            )
            .await,
            Applied::Resource(_)
        ));
        let verifier = CredentialKind::Session
            .verifier(&CredentialKind::Session.generate().unwrap())
            .unwrap();
        assert!(matches!(
            write(
                &store,
                Actor::Internal,
                None,
                Mutation::SignIn {
                    account_id,
                    checked_version: 1,
                    session_id: Uuid::from_u128(13),
                    verifier,
                    expires_at: AT + 1000,
                }
            )
            .await,
            Applied::Session(_)
        ));
        let operator = Actor::Session(verifier);
        let mut roles = host.cluster.roles.clone();
        roles.host.insert(HostRole::Ingress);
        assert!(matches!(
            write(
                &store,
                operator,
                Some(host.version),
                Mutation::ConfigureNode {
                    node,
                    name: None,
                    roles: Some(roles),
                    budgets: None,
                    tenancy: None,
                }
            )
            .await,
            Applied::Resource(Resource::Node(_))
        ));
        let addresses = vec!["192.0.2.1".parse().unwrap()];
        assert_eq!(
            write(
                &store,
                operator,
                None,
                Mutation::SetIngressAddresses {
                    node_id: node.node_id,
                    addresses: addresses.clone()
                }
            )
            .await,
            Applied::Empty
        );
        assert_eq!(
            write(
                &store,
                operator,
                None,
                Mutation::SetSharedWebListeners {
                    node_id: node.node_id,
                    listeners: SharedWebListeners { addresses, ports },
                }
            )
            .await,
            Applied::Empty
        );
        let (project, owner) =
            canaveral_domain::testing::hostname_project_fixture(&store, AT, operator, 501, 700)
                .await;
        let View::Me(principal) = store
            .read(Query {
                actor: owner,
                at: AT,
                kind: QueryKind::Me,
            })
            .await
            .unwrap()
            .unwrap()
            .value
        else {
            panic!("missing project owner")
        };
        // The shared fixture's initial session is only 200 seconds long.
        let owner_session = CredentialKind::Session
            .verifier(&CredentialKind::Session.generate().unwrap())
            .unwrap();
        assert!(matches!(
            write(
                &store,
                Actor::Internal,
                None,
                Mutation::SignIn {
                    account_id: principal.account.id,
                    checked_version: principal.account.version,
                    session_id: Uuid::from_u128(14),
                    verifier: owner_session,
                    expires_at: AT + 1_000,
                }
            )
            .await,
            Applied::Session(_)
        ));
        let owner = Actor::Session(owner_session);
        let route = Object {
            collection: Collection::Permanent {
                project,
                resource_kind: PermanentKind::Route,
            },
            id: Uuid::from_u128(702),
        };
        let Applied::HostnameStatus(status) = write(
            &store,
            owner,
            None,
            Mutation::ClaimHostname {
                route,
                route_generation: 1,
                nodes: vec![node.node_id],
            },
        )
        .await
        else {
            panic!("missing claimed hostname")
        };
        let generation = status.generation;
        assert!(matches!(
            write(
                &store,
                owner,
                Some(generation),
                Mutation::VerifyHostname {
                    route,
                    verification: Some(HostnameVerification {
                        generation,
                        observed_at: AT,
                        verifier: node,
                        result: HostnameProofResult::Matched,
                    }),
                    ownership_epoch: 0,
                }
            )
            .await,
            Applied::HostnameStatus(_)
        ));
        let dns = Dns(
            Mutex::new(vec![status.txt_value.into_bytes()]),
            AtomicUsize::new(0),
        );
        let wrapping = WrappingKey::from_bytes(&Zeroizing::new([2; 32]));
        Self {
            store,
            identity,
            node,
            route,
            generation,
            owner,
            dns,
            wrapping,
            directory,
        }
    }

    async fn restart(self) -> Self {
        let marker = self.store.marker();
        self.store.shutdown().await.unwrap();
        let store = SqliteStore::open_replicated(
            self.directory.path().join("store.db"),
            marker,
            options(self.identity),
        )
        .await
        .unwrap();
        Self { store, ..self }
    }

    async fn scheduler(&self) -> Scheduler<'_> {
        let leader = leader(&self.store).await;
        assert!(self.store.ephemeral_clock_available().await.unwrap());
        Scheduler {
            store: &self.store,
            directory: Directory::Staging,
            leader,
            dns: &self.dns,
            wrapping: Some(
                self.wrapping
                    .check_or_register(&self.store, leader)
                    .await
                    .unwrap(),
            ),
        }
    }

    async fn status(&self) -> canaveral_domain::HostnameCertificateStatus {
        let View::HostnameStatus(status) = self
            .store
            .read(Query {
                actor: self.owner,
                at: 0,
                kind: QueryKind::Hostname(HostnameQuery::Status { route: self.route }),
            })
            .await
            .unwrap()
            .unwrap()
            .value
        else {
            panic!("missing hostname status")
        };
        status.certificate
    }

    async fn order(&self) -> (Box<HostnameClaim>, Option<Box<HostnameOrder>>) {
        let View::HostnameOrder { claim, order, .. } = self
            .scheduler()
            .await
            .read(QueryKind::Hostname(HostnameQuery::Order {
                route: self.route,
            }))
            .await
            .unwrap()
        else {
            panic!("missing hostname order view")
        };
        (claim, order)
    }

    async fn tick(&self, authority: &Authority) -> Result<(), AuthorityError> {
        self.tick_with_retries(authority, &mut RouteRetries::default())
            .await
    }

    async fn tick_with_retries(
        &self,
        authority: &Authority,
        retries: &mut RouteRetries,
    ) -> Result<(), AuthorityError> {
        let scheduler = self.scheduler().await;
        let at = scheduler.clock().await?;
        let View::HostnameOrderWork { routes, .. } = scheduler
            .read(QueryKind::Hostname(HostnameQuery::Work { after: None }))
            .await?
        else {
            panic!("missing work query")
        };
        for route in routes {
            if let Some((claim, order)) = scheduler.prepare_due(route, retries, at).await? {
                let result = scheduler.step(&claim, &order, authority).await;
                retries.record(route, order.attempt_id, scheduler.clock().await?, result);
                result?;
            }
        }
        Ok(())
    }

    async fn advance_to(&self, target: Timestamp) {
        let scheduler = self.scheduler().await;
        let mut at = scheduler.clock().await.unwrap();
        while at < target {
            let elapsed_seconds =
                (target - at).min(u64::from(canaveral_domain::CLOCK_TICK_CAP)) as u8;
            scheduler
                .commit(Mutation::AdvanceClock {
                    expected_at: at,
                    elapsed_seconds,
                })
                .await
                .unwrap();
            at += u64::from(elapsed_seconds);
        }
        assert_eq!(scheduler.clock().await.unwrap(), target);
    }

    async fn projection(&self, challenge_ack: Option<u64>) -> Box<IngressProjection> {
        let Applied::IngressProjection(projection) = write(
            &self.store,
            Actor::Node(self.node),
            None,
            Mutation::IssueIngressProjection {
                node: self.node,
                identity_revision: 0,
                observations: canaveral_domain::IngressObservations::Complete(Default::default()),
                challenge_ack,
            },
        )
        .await
        else {
            panic!("missing challenge projection")
        };
        projection
    }
}

async fn write(
    store: &SqliteStore,
    actor: Actor,
    if_match: Option<u64>,
    mutation: Mutation,
) -> Applied {
    let Outcome::V1(applied) = store
        .propose(Command::V2(CommandV2 {
            actor,
            at: AT,
            if_match,
            operation: Some(Operation {
                id: Uuid::new_v4(),
                fingerprint: Fingerprint::of(&serde_json::to_vec(&mutation).unwrap()),
            }),
            mutation,
        }))
        .await
        .unwrap();
    applied
}

#[tokio::test]
async fn worker_skips_orders_for_nodes_without_port_80() {
    let fixture = Fixture::with_ports(vec![443]).await;
    let authority = Authority::default();
    let (claim, _) = fixture.order().await;
    fixture.tick(&authority).await.unwrap();
    let (current, order) = fixture.order().await;
    assert_eq!(fixture.dns.1.load(Ordering::Relaxed), 0);
    assert_eq!(current.proof_revision, claim.proof_revision);
    assert!(order.is_none());
    fixture.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn worker_backs_off_authority_outages_on_the_committed_clock() {
    let fixture = Fixture::start().await;
    let authority = Authority::default();
    let mut retries = RouteRetries::default();
    fixture
        .tick_with_retries(&authority, &mut retries)
        .await
        .unwrap(); // Begin
    fixture
        .tick_with_retries(&authority, &mut retries)
        .await
        .unwrap(); // record locator
    let mut at = AT;
    let expected_delays = [5, 10, 20, 40, 80, 160, 300, 300];
    for (calls, delay) in expected_delays.into_iter().enumerate() {
        let error = if calls == 0 {
            AuthorityError::Uncertain
        } else {
            AuthorityError::Unavailable
        };
        authority.0.lock().unwrap().inspect_error = Some(error);
        assert_eq!(
            fixture.tick_with_retries(&authority, &mut retries).await,
            Err(error)
        );
        fixture
            .tick_with_retries(&authority, &mut retries)
            .await
            .unwrap();
        fixture.advance_to(at + delay - 1).await;
        fixture
            .tick_with_retries(&authority, &mut retries)
            .await
            .unwrap();
        assert_eq!(authority.0.lock().unwrap().inspections, calls + 1);
        at += delay;
        fixture.advance_to(at).await;
    }
    authority.0.lock().unwrap().inspect_error = None;
    fixture
        .tick_with_retries(&authority, &mut retries)
        .await
        .unwrap();
    assert_eq!(
        authority.0.lock().unwrap().inspections,
        expected_delays.len() + 1
    );
    assert!(retries.0.is_empty());
    fixture.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn worker_reports_wrapping_key_issues_and_refuses_mismatched_custody() {
    let fixture = Fixture::start().await;
    let store = &fixture.store;
    let leader = leader(store).await;
    let missing = HostnameWrappingKeyIssue::Missing;
    let mismatch = HostnameWrappingKeyIssue::Mismatch;
    let reason = Some(Failure::HostnameWrappingKeyUnavailable);
    custody::report_missing_wrapping_key(store, leader)
        .await
        .unwrap();
    let status = fixture.status().await;
    assert_eq!(status.failure_reason, reason);
    assert_eq!(status.wrapping_key_issue, Some(missing));
    assert!(
        matches!(fixture.wrapping.check(store).await, Err(AuthorityError::WrappingKeyUnavailable(issue)) if issue == missing)
    );

    fixture
        .wrapping
        .check_or_register(store, leader)
        .await
        .unwrap();
    let (claim, _) = fixture.order().await;
    let wrong = WrappingKey::from_bytes(&Zeroizing::new([3; 32]));
    let account = async {
        let wrapping = wrong.check_or_register(store, leader).await?;
        // The extra terms gate keeps even a broken check from making a request.
        wrapping.account(store, Directory::Production, false).await
    }
    .await;
    assert!(
        matches!(account, Err(AuthorityError::WrappingKeyUnavailable(issue)) if issue == mismatch)
    );
    let seal = async {
        wrong
            .check(store)
            .await?
            .prepare_finalise(&claim, Uuid::from_u128(8))
    }
    .await;
    assert!(
        matches!(seal, Err(AuthorityError::WrappingKeyUnavailable(issue)) if issue == mismatch)
    );

    let paused = Scheduler {
        store,
        directory: Directory::Production,
        leader,
        dns: &fixture.dns,
        wrapping: None,
    };
    assert!(paused.prepare(fixture.route).await.unwrap().is_none());
    assert_eq!(fixture.dns.1.load(Ordering::Relaxed), 0);
    assert!(matches!(
        paused
            .read(QueryKind::Hostname(HostnameQuery::AcmeAccount {
                environment: canaveral_domain::AcmeEnvironment::Production
            }))
            .await
            .unwrap(),
        View::HostnameAcmeAccount(None)
    ));
    let status = fixture.status().await;
    assert_eq!(status.failure_reason, reason);
    assert_eq!(status.wrapping_key_issue, Some(mismatch));
    assert_eq!(status.last_attempt_at, None);

    let checked = fixture
        .wrapping
        .check_or_register(store, leader)
        .await
        .unwrap();
    checked
        .prepare_finalise(&claim, Uuid::from_u128(8))
        .unwrap();
    fixture.tick(&Authority::default()).await.unwrap();
    let recovered = fixture.status().await;
    assert_eq!(recovered.state, HostnameCertificateState::Issuing);
    assert_eq!(recovered.failure_reason, None);
    assert_eq!(recovered.wrapping_key_issue, None);

    assert!(matches!(
        wrong.check_or_register(store, leader).await,
        Err(AuthorityError::WrappingKeyUnavailable(issue)) if issue == mismatch
    ));
    let blocked = fixture.status().await;
    assert_eq!(blocked.state, HostnameCertificateState::Failed);
    assert_eq!(blocked.last_attempt_at, Some(AT));
    assert_eq!(blocked.wrapping_key_issue, Some(mismatch));
    assert_eq!(
        write(
            store,
            fixture.owner,
            Some(fixture.generation),
            Mutation::WithdrawHostname {
                route: fixture.route
            },
        )
        .await,
        Applied::Empty
    );
    assert!(paused.prepare(fixture.route).await.unwrap().is_none());
    let View::HostnameOrder { claim, .. } = paused
        .read(QueryKind::Hostname(HostnameQuery::Order {
            route: fixture.route,
        }))
        .await
        .unwrap()
    else {
        panic!("missing retired hostname order view")
    };
    assert_eq!(claim.state, HostnameState::Released);
    fixture.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn worker_records_a_rejected_csr_once() {
    let fixture = Fixture::start().await;
    let authority = Authority::default();
    {
        let mut state = authority.0.lock().unwrap();
        state.phase = Phase::Ready;
        state.reject_csr = true;
    }
    for _ in 0..5 {
        fixture.tick(&authority).await.unwrap();
    }
    let (claim, order) = fixture.order().await;
    let failed = order.unwrap();
    assert!(claim.order_attempt.is_none());
    assert_eq!(failed.state, State::Failed);
    assert_eq!(failed.failure, Some(Failure::FinalisationRejected));
    let retry_at = failed.retry_at.unwrap();
    assert_eq!(
        retry_at,
        AT + canaveral_domain::HOSTNAME_ORDER_RETRY_SECONDS
    );
    fixture.advance_to(retry_at - 1).await;
    fixture.tick(&authority).await.unwrap();
    assert_eq!(authority.0.lock().unwrap().finalises, 1);
    assert_eq!(*fixture.order().await.1.unwrap(), *failed);
    fixture.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn worker_cannot_initialise_a_check_tag_over_an_unopenable_legacy_account() {
    use canaveral_domain::{AcmeEnvironment, HostnameAcmeAccountUpdate, WrappedHostnameKey};

    let fixture = Fixture::start().await;
    let store = &fixture.store;
    let leader = leader(store).await;
    assert_eq!(
        store
            .propose_leader_command(
                leader,
                command(Mutation::UpdateHostnameAcmeAccount {
                    environment: AcmeEnvironment::Staging,
                    expected_revision: 0,
                    update: HostnameAcmeAccountUpdate::Prepare {
                        key: WrappedHostnameKey {
                            version: 1,
                            nonce: [1; 12],
                            ciphertext: vec![5; 48]
                        },
                    },
                }),
            )
            .await
            .unwrap()
            .outcome,
        Outcome::V1(Applied::Empty)
    );
    assert!(matches!(
        fixture.wrapping.check_or_register(store, leader).await,
        Err(AuthorityError::WrappingKeyUnavailable(
            HostnameWrappingKeyIssue::Mismatch
        ))
    ));
    let View::HostnameWrappingKey(status) = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::Hostname(HostnameQuery::WrappingKey),
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("missing wrapping key status")
    };
    assert_eq!(status.tag, None);
    assert_eq!(status.issue, Some(HostnameWrappingKeyIssue::Mismatch));
    fixture.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn worker_records_a_validation_refusal_after_confirmation() {
    let fixture = Fixture::start().await;
    let authority = Authority::default();
    authority.0.lock().unwrap().reject_validation = true;
    for _ in 0..3 {
        fixture.tick(&authority).await.unwrap();
    }
    let initial = fixture.projection(None).await;
    fixture.projection(Some(initial.revision)).await;
    fixture.tick(&authority).await.unwrap();
    fixture.tick(&authority).await.unwrap();
    let (claim, order) = fixture.order().await;
    assert!(claim.order_attempt.is_none());
    assert_eq!(order.unwrap().failure, Some(Failure::ValidationRejected));
    assert_eq!(authority.0.lock().unwrap().validations, 1);
    fixture.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn leader_resumes_known_orders_and_reconciles_a_lost_finalise_reply() {
    let fixture = Fixture::start().await;
    let authority = Authority::default();
    let first_term = leader(&fixture.store).await;
    fixture.tick(&authority).await.unwrap();
    let (claim, order) = fixture
        .scheduler()
        .await
        .prepare(fixture.route)
        .await
        .unwrap()
        .unwrap();
    let first = fixture.scheduler().await;
    assert!(first.proof_for(&claim, &order).await.unwrap());
    first
        .update(&claim, &order, Update::DispatchCreate)
        .await
        .unwrap();
    let known = authority.new_order(&claim.hostname).await.unwrap();
    // Simulate a reply arriving as the dispatching term loses leadership.
    let fixture = fixture.restart().await;
    assert_ne!(first_term, leader(&fixture.store).await);
    fixture.tick(&authority).await.unwrap();
    assert_eq!(authority.0.lock().unwrap().creates, 1);
    let mut previous = fixture.scheduler().await;
    previous.leader = first_term;
    assert_eq!(
        previous.check_leader().await,
        Err(AuthorityError::Unavailable)
    );
    previous
        .record_locator(&claim, order.attempt_id, order.revision + 1, known)
        .await
        .unwrap();
    fixture.tick(&authority).await.unwrap(); // read the existing URL and publish its challenge
    fixture.tick(&authority).await.unwrap();
    assert_eq!(authority.0.lock().unwrap().phase, Phase::Pending);
    let initial = fixture.projection(None).await;
    assert_eq!(
        initial.hostname_challenges[0].listener.generation,
        fixture.generation
    );
    fixture.projection(Some(initial.revision)).await;
    fixture.tick(&authority).await.unwrap(); // validate after the ACK
    fixture.tick(&authority).await.unwrap(); // recheck proof and seal the CSR key
    assert_eq!(
        fixture.tick(&authority).await,
        Err(AuthorityError::Uncertain)
    );
    let second_term = leader(&fixture.store).await;
    let fixture = fixture.restart().await;
    assert_ne!(second_term, leader(&fixture.store).await);
    fixture.tick(&authority).await.unwrap(); // inspect a valid order before considering any POST
    fixture.tick(&authority).await.unwrap(); // download and store with the original sealed key
    let status = fixture.status().await;
    assert_eq!(status.state, HostnameCertificateState::Ready);
    assert_eq!(status.expires_at, Some(AT + 300));
    assert_eq!(status.last_attempt_at, Some(AT));
    assert_eq!(status.failure_reason, None);
    assert_eq!(authority.0.lock().unwrap().creates, 1);
    assert_eq!(authority.0.lock().unwrap().finalises, 1);
    let renew_at = canaveral_domain::HostnameCertificateLifetime {
        not_before: AT - 1,
        expires_at: AT + 300,
    }
    .renew_at()
    .unwrap();
    fixture.advance_to(renew_at - 1).await;
    fixture.tick(&authority).await.unwrap();
    assert_eq!(
        fixture.status().await.state,
        HostnameCertificateState::Ready
    );
    fixture.advance_to(renew_at).await;
    fixture.tick(&authority).await.unwrap();
    assert_eq!(
        fixture.status().await.state,
        HostnameCertificateState::Renewing
    );
    fixture.dns.0.lock().unwrap().clear();
    fixture.tick(&authority).await.unwrap();
    let failed = fixture.status().await;
    assert_eq!(failed.state, HostnameCertificateState::Ready);
    assert_eq!(failed.expires_at, Some(AT + 300));
    assert_eq!(failed.last_attempt_at, Some(renew_at));
    assert_eq!(failed.failure_reason, Some(Failure::ProofRecheckFailed));
    assert_eq!(authority.0.lock().unwrap().creates, 1);
    fixture.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn worker_rechecks_dns_and_reconciles_an_unknown_order_after_restart() {
    use canaveral_domain::HOSTNAME_ORDER_RETRY_SECONDS as RETRY;

    let fixture = Fixture::start().await;
    let authority = Authority::default();
    let proof = std::mem::take(&mut *fixture.dns.0.lock().unwrap());
    fixture.tick(&authority).await.unwrap();
    assert_eq!(
        fixture.status().await.failure_reason,
        Some(Failure::ProofRecheckFailed)
    );
    assert_eq!(authority.0.lock().unwrap().creates, 0);
    *fixture.dns.0.lock().unwrap() = proof;
    fixture.advance_to(AT + RETRY).await;
    authority.0.lock().unwrap().lose_creation_reply = true;
    fixture.tick(&authority).await.unwrap();
    assert_eq!(
        fixture.tick(&authority).await,
        Err(AuthorityError::Uncertain)
    );
    let original = fixture.order().await.1.unwrap();
    let fixture = fixture.restart().await;
    fixture.tick(&authority).await.unwrap();
    assert_eq!(authority.0.lock().unwrap().creates, 1);
    assert_eq!(
        fixture.status().await.state,
        HostnameCertificateState::Issuing
    );
    fixture.advance_to(AT + 2 * RETRY - 1).await;
    fixture.tick(&authority).await.unwrap();
    assert_eq!(
        fixture.status().await.failure_reason,
        Some(Failure::CreationUncertain)
    );
    assert_eq!(authority.0.lock().unwrap().creates, 1);
    assert_eq!(*fixture.order().await.1.unwrap(), *original);

    fixture.advance_to(AT + 2 * RETRY).await;
    assert_eq!(
        fixture.tick(&authority).await,
        Err(AuthorityError::Uncertain)
    );
    let retried = fixture.order().await.1.unwrap();
    assert_eq!(retried.attempt_id, original.attempt_id);
    assert_eq!(retried.revision, original.revision + 1);
    assert_eq!(retried.retry_at, Some(AT + 3 * RETRY));
    authority.0.lock().unwrap().lose_creation_reply = false;
    fixture.tick(&authority).await.unwrap();
    assert_eq!(authority.0.lock().unwrap().creates, 2);

    fixture.advance_to(AT + 3 * RETRY).await;
    let proof = std::mem::take(&mut *fixture.dns.0.lock().unwrap());
    fixture.tick(&authority).await.unwrap();
    assert_eq!(authority.0.lock().unwrap().creates, 2);
    assert_eq!(*fixture.order().await.1.unwrap(), *retried);
    *fixture.dns.0.lock().unwrap() = proof;
    fixture
        .advance_to(AT + 3 * RETRY + canaveral_domain::HOSTNAME_FAILED_PROOF_INTERVAL)
        .await;
    fixture.tick(&authority).await.unwrap();
    assert_eq!(authority.0.lock().unwrap().creates, 3);
    let reconciled = fixture.order().await.1.unwrap();
    assert_eq!(reconciled.attempt_id, original.attempt_id);
    assert_eq!(reconciled.started_at, original.started_at);
    assert_eq!(reconciled.retry_at, None);
    assert!(reconciled.authority_order.is_some());
    fixture.tick(&authority).await.unwrap();
    assert_eq!(
        fixture.order().await.1.unwrap().state,
        State::ChallengePublished
    );
    fixture.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn worker_releases_a_withdrawing_claim_during_unknown_creation_hold() {
    let fixture = Fixture::start().await;
    let authority = Authority::default();
    authority.0.lock().unwrap().lose_creation_reply = true;
    fixture.tick(&authority).await.unwrap();
    assert_eq!(
        fixture.tick(&authority).await,
        Err(AuthorityError::Uncertain)
    );
    let before = fixture.order().await.1.unwrap();
    assert_eq!(before.state, State::Creating);
    assert!(before.authority_order.is_none());
    assert_eq!(
        write(
            &fixture.store,
            fixture.owner,
            Some(fixture.generation),
            Mutation::WithdrawHostname {
                route: fixture.route
            },
        )
        .await,
        Applied::Empty
    );
    assert_eq!(fixture.order().await.0.state, HostnameState::Withdrawing);
    fixture.tick(&authority).await.unwrap();
    let (claim, order) = fixture.order().await;
    assert_eq!(claim.state, HostnameState::Released);
    assert!(claim.order_attempt.is_none());
    assert!(order.is_none());
    assert_eq!(authority.0.lock().unwrap().creates, 1);
    fixture.store.shutdown().await.unwrap();
}
