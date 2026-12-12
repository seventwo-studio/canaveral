use super::*;
use crate::node_enrolment::member::connect;
use canaveral_store::{
    replication::{
        ConsensusGate, EnrolledPeers, GateDecision, GateRequest, RenewalInstant,
        ReplicationOptions, TlsTransport,
    },
    CompactionOptions, OpenOptions, StartupOptions,
};
use canaveral_supervisor::{
    renewal::{Execution, Heartbeat, LeaseDuration, Message, RenewalGrant, VerifiedEnvelope},
    ClockOrigin, Instant as LeaseInstant, Placement, Request as LeaseRequest,
    Target as LeaseTarget,
};
use canaverald::{
    control_renewal::{roster_from_verified_checkpoint, ControlRenewalGate},
    ControlDomainEffect,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

struct TestSigningClock {
    policy: ControlRenewalGate,
    elapsed: AtomicU64,
    post_quorum: AtomicBool,
}

impl TestSigningClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            policy: ControlRenewalGate::new(OrdinaryRenewal::FixedEpoch),
            elapsed: AtomicU64::new(120_000_000_000),
            post_quorum: AtomicBool::new(false),
        })
    }
}

impl ConsensusGate for TestSigningClock {
    fn check(&self, request: GateRequest<'_>) -> GateDecision {
        self.policy.check(request)
    }

    fn is_renewal(&self, command: &Command) -> bool {
        self.policy.is_renewal(command)
    }

    fn renewal_execution_key(&self, command: &Command) -> Option<Uuid> {
        self.policy.renewal_execution_key(command)
    }

    fn retired_renewal_execution_key(&self, command: &Command) -> Option<Uuid> {
        self.policy.retired_renewal_execution_key(command)
    }

    fn requires_leader_proof(&self, command: &Command) -> bool {
        self.policy.requires_leader_proof(command)
    }

    fn renewal_clock(&self) -> Option<RenewalInstant> {
        Some(RenewalInstant {
            origin: Uuid::from_u128(99),
            elapsed_nanos: self.elapsed.load(Ordering::Acquire),
        })
    }

    fn validate_renewal_signing(
        &self,
        command: &Command,
        reader: &dyn canaveral_domain::Reader,
    ) -> bool {
        self.post_quorum.store(true, Ordering::Release);
        self.elapsed.fetch_add(1, Ordering::AcqRel);
        self.policy.validate_renewal_signing(command, reader)
    }
}

struct RenewalFixture {
    directory: tempfile::TempDir,
    store: Arc<SqliteStore>,
    listener: TcpListener,
    authority: Authority,
    subject: SubjectId,
    key: KeyPair,
    issued: Issued,
    checkpoint: Checkpoint,
    transport: Arc<TlsTransport>,
    operator: Actor,
}

pub(in crate::node_enrolment) struct HeartbeatTls {
    pub listener: TcpListener,
    pub acceptor: tokio_rustls::TlsAcceptor,
    pub checkpoint: Checkpoint,
    pub key: KeyPair,
    pub issued: Issued,
    pub heartbeat: Heartbeat,
    pub signer: KeyPair,
}

pub(in crate::node_enrolment) async fn heartbeat_tls() -> HeartbeatTls {
    let fixture = RenewalFixture::start().await;
    let captured = Arc::new(cluster_for(&fixture.store, true).await.unwrap());
    let acceptor = Authority::listener(captured, fixture.authority.server_key().unwrap()).unwrap();
    let heartbeat = heartbeat_for(fixture.subject, &fixture.checkpoint);
    let signer = key_from_base64(&fixture.authority.private_key).unwrap();
    Arc::try_unwrap(fixture.store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
    HeartbeatTls {
        listener: fixture.listener,
        acceptor,
        checkpoint: fixture.checkpoint,
        key: fixture.key,
        issued: fixture.issued,
        heartbeat,
        signer,
    }
}

impl RenewalFixture {
    async fn start() -> Self {
        Self::start_with_compaction(CompactionOptions::default()).await
    }

    async fn start_with_compaction(compaction: CompactionOptions) -> Self {
        Self::start_with_gate(compaction, None).await
    }

    async fn start_with_gate(
        compaction: CompactionOptions,
        fixed_gate: Option<Arc<dyn ConsensusGate>>,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let address: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let listener = TcpListener::bind(address).await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let subject = SubjectId {
            installation_id: Uuid::from_u128(77),
            node_id: Uuid::from_u128(78),
            incarnation: 1,
        };
        let authority = Authority::generate(subject.actor(), subject.installation_id).unwrap();
        let key = key().unwrap();
        let issued = authority.issue(subject, &key, 600).unwrap();
        let transport = Arc::new(
            TlsTransport::bind_enrolled(
                address,
                roots(std::slice::from_ref(&authority.certificate)).unwrap(),
                leaf_der(&issued.certificate).unwrap(),
                pkcs8(&key),
                EnrolledPeers::new(),
            )
            .await
            .unwrap(),
        );
        let options = |feature: OrdinaryRenewal| {
            let mut options = ReplicationOptions::new(transport.clone());
            options.bootstrap_ca = Some(authority.certificate.clone());
            options.bootstrap_leaf_spki = Some(key.subject_public_key_info());
            options.bootstrap_control_endpoints = vec![endpoint];
            options.bootstrap_api_address = Some(endpoint);
            options.membership_domain_effect = Some(Arc::new(ControlDomainEffect));
            if let Some(gate) = fixed_gate.as_ref().filter(|_| feature.enabled()) {
                options.gate = gate.clone();
            } else {
                options.gate = Arc::new(ControlRenewalGate::new(feature));
            }
            options
        };
        let path = directory.path().join("store.sqlite3");
        let store = SqliteStore::create_replicated(
            &path,
            OpenOptions {
                installation_id: Some(subject.installation_id),
                node_id: Some(subject.node_id),
            },
            options(OrdinaryRenewal::Disabled),
        )
        .await
        .unwrap();
        let operator = tests::bootstrap_operator(&store, directory.path()).await;
        propose(
            &store,
            None,
            Actor::Node(subject.actor()),
            Mutation::PublishControlCa {
                node: subject.actor(),
                ca: authority.certificate.clone(),
                enrolment_public_key: Some(public_key(&key)),
            },
            Some(Operation {
                id: Uuid::from_u128(81),
                fingerprint: Fingerprint::of(b"publish"),
            }),
        )
        .await
        .unwrap();
        save(&directory.path().join(CA_FILE), &authority, false).unwrap();
        let marker = store.marker();
        store.shutdown().await.unwrap();
        let store = Arc::new(
            SqliteStore::open_replicated(
                &path,
                StartupOptions {
                    identity: marker.into(),
                    compaction,
                },
                options(OrdinaryRenewal::FixedEpoch),
            )
            .await
            .unwrap(),
        );
        let checkpoint = control_proof::current(&store).await.unwrap();
        Self {
            directory,
            store,
            listener,
            authority,
            subject,
            key,
            issued,
            checkpoint,
            transport,
            operator,
        }
    }
}

pub(super) fn heartbeat_for(subject: SubjectId, checkpoint: &Checkpoint) -> Heartbeat {
    let roster = roster_from_verified_checkpoint(checkpoint).unwrap();
    Heartbeat {
        execution: Execution {
            target: LeaseTarget {
                installation: subject.installation_id,
                host: subject.node_id,
                workload: Uuid::from_u128(82),
            },
            placement: Placement {
                epoch: 1,
                generation: 1,
                incarnation: subject.incarnation,
            },
            generation: Uuid::from_u128(83),
        },
        request: LeaseRequest {
            origin: ClockOrigin {
                boot: Uuid::from_u128(84),
                supervisor: 1,
            },
            challenge: 8,
            sent: LeaseInstant(100),
        },
        policy: roster.policy(LeaseDuration(LEASE_DURATION_NS)),
        term_floor: roster.id.term,
    }
}

pub(super) async fn admit_heartbeat(store: &SqliteStore, subject: SubjectId, heartbeat: Heartbeat) {
    admit_with_permit(store, subject, heartbeat, 8).await;
}

async fn admit_with_permit(
    store: &SqliteStore,
    subject: SubjectId,
    heartbeat: Heartbeat,
    permit_id: Version,
) {
    let through = store.leader_barrier().await.unwrap().through;
    let roster = heartbeat.policy.roster;
    let admission = LeaseAdmission {
        binding: canaveral_domain::LeaseBinding::Vm,
        execution: ProtectedExecution {
            installation_id: subject.installation_id,
            workload_id: heartbeat.execution.target.workload,
            node: subject.actor(),
            generation: heartbeat.execution.placement.generation,
            execution_generation: heartbeat.execution.generation,
            epoch: 1,
            boot_origin: heartbeat.request.origin.boot,
            supervisor_origin: heartbeat.request.origin.supervisor,
        },
        permit_id,
        admission: LeasePosition {
            term: through.term,
            index: through.index,
            leader: through.leader,
        },
        required_revocation: through.index,
        roster: LeasePosition {
            term: roster.term,
            index: roster.index,
            leader: roster.leader,
        },
        voter_keys_digest: heartbeat.policy.voter_keys_digest,
    };
    let authority = store.leader_command_authority().await.unwrap();
    let command = Command::V2(CommandV2 {
        actor: Actor::Internal,
        at: 0,
        operation: None,
        if_match: None,
        mutation: Mutation::AdmitProtectedExecution { admission },
    });
    // Fixture setup can lose a quorum reply. An identical active admission
    // is idempotent. Keep both the original authority and admission position.
    let receipt = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match store
                .propose_leader_command(authority, command.clone())
                .await
            {
                Err(canaveral_domain::StoreError::Unavailable) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                result => break result,
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("fixture admission for permit {permit_id} did not settle"))
    .unwrap();
    assert_eq!(receipt.outcome, Outcome::V1(Applied::Empty));
}

pub(super) fn verified_grant(reply: Reply, checkpoint: &Checkpoint) -> RenewalGrant {
    let Reply::Renewal {
        envelope,
        signature,
    } = reply
    else {
        // Name only the reply kind and refusal reason, never its contents.
        let reply = serde_json::to_value(&reply).unwrap();
        panic!(
            "grant missing: {} {}",
            reply["type"],
            reply.get("reason").unwrap_or(&serde_json::Value::Null)
        );
    };
    let roster = roster_from_verified_checkpoint(checkpoint).unwrap();
    let verified = VerifiedEnvelope::verify(
        &STANDARD.decode(envelope).unwrap(),
        &STANDARD.decode(signature).unwrap(),
        &roster,
    )
    .unwrap();
    let Message::Grant(grant) = verified.message() else {
        panic!("grant missing");
    };
    grant
}

#[tokio::test]
async fn applied_confirmation_produces_a_grant_from_the_committed_voter_key() {
    let fixture = RenewalFixture::start().await;
    let request = heartbeat_for(fixture.subject, &fixture.checkpoint);
    admit_heartbeat(&fixture.store, fixture.subject, request).await;
    let envelope = STANDARD.encode(Message::Request(request).encode().unwrap());
    let lane = Arc::new(renewal::Lane::new(OrdinaryRenewal::FixedEpoch));
    assert!(matches!(
        renewal::answer(
            &fixture.store,
            (OrdinaryRenewal::default(), &lane),
            Some(&fixture.checkpoint),
            fixture.subject,
            (
                &fixture.authority.certificate,
                &fixture.authority.private_key
            ),
            &envelope,
            None,
        )
        .await,
        Reply::RenewalRefused {
            reason: renewal::Refused::Disabled,
            leader: None,
            ..
        }
    ));
    assert_eq!(fixture.store.renewal_cutoff().await.unwrap(), None);
    let attempt = first_attempt(&fixture.store).await;
    let future_floor = Heartbeat {
        term_floor: u64::MAX,
        ..request
    };
    assert!(matches!(
        renewal::grant(
            &fixture.store,
            &fixture.checkpoint,
            future_floor,
            (
                &fixture.authority.certificate,
                &fixture.authority.private_key
            ),
            attempt,
            &lane,
        )
        .await,
        Err(renewal::Refused::Unavailable)
    ));
    let foreign_issuer = Authority::generate(
        NodeActor {
            node_id: Uuid::from_u128(98),
            incarnation: 1,
        },
        fixture.subject.installation_id,
    )
    .unwrap();
    assert!(matches!(
        renewal::grant(
            &fixture.store,
            &fixture.checkpoint,
            request,
            (&foreign_issuer.certificate, &fixture.authority.private_key),
            attempt,
            &lane,
        )
        .await,
        Err(renewal::Refused::Unavailable)
    ));
    let mut stale_roster = request;
    stale_roster.policy.voter_keys_digest = [0; 32];
    assert!(matches!(
        renewal::grant(
            &fixture.store,
            &fixture.checkpoint,
            stale_roster,
            (
                &fixture.authority.certificate,
                &fixture.authority.private_key
            ),
            attempt,
            &lane,
        )
        .await,
        Err(renewal::Refused::RenewalMembershipChanged)
    ));
    let mut another_boot = request;
    another_boot.request.origin.boot = Uuid::from_u128(101);
    for changed in [
        another_boot,
        Heartbeat {
            execution: Execution {
                generation: Uuid::from_u128(102),
                ..request.execution
            },
            ..request
        },
        Heartbeat {
            execution: Execution {
                placement: Placement {
                    generation: 2,
                    ..request.execution.placement
                },
                ..request.execution
            },
            ..request
        },
    ] {
        assert!(matches!(
            renewal::grant(
                &fixture.store,
                &fixture.checkpoint,
                changed,
                (
                    &fixture.authority.certificate,
                    &fixture.authority.private_key
                ),
                attempt,
                &lane,
            )
            .await,
            Err(renewal::Refused::NotAdmitted)
        ));
    }
    let reply = renewal::grant(
        &fixture.store,
        &fixture.checkpoint,
        request,
        (
            &fixture.authority.certificate,
            &fixture.authority.private_key,
        ),
        attempt,
        &lane,
    )
    .await
    .unwrap();
    let Reply::Renewal {
        envelope,
        signature,
    } = reply
    else {
        panic!("grant missing");
    };
    let envelope = STANDARD.decode(envelope).unwrap();
    let signature = STANDARD.decode(signature).unwrap();
    let mut roster = roster_from_verified_checkpoint(&fixture.checkpoint).unwrap();
    let verified = VerifiedEnvelope::verify(&envelope, &signature, &roster).unwrap();
    let Message::Grant(grant) = verified.message() else {
        panic!("grant missing");
    };
    assert_eq!(grant.heartbeat, request);
    assert_eq!(grant.issuer, fixture.subject.node_id);
    let cutoff = fixture.store.renewal_cutoff().await.unwrap().unwrap();
    assert_eq!(grant.renewal.index, cutoff.through.index);
    let evidence = fixture
        .store
        .renewal_commit_evidence(cutoff.through)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(grant.renewal.term, evidence.committing_term);
    assert_eq!(grant.renewal.leader, evidence.issuer.node_id);
    roster
        .keys
        .insert(grant.issuer, key().unwrap().public_key_raw().to_vec());
    assert!(VerifiedEnvelope::verify(&envelope, &signature, &roster).is_err());
    let marker = fixture.store.marker();
    Arc::try_unwrap(fixture.store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
    let mut options = ReplicationOptions::new(fixture.transport);
    options.membership_domain_effect = Some(Arc::new(ControlDomainEffect));
    options.gate = Arc::new(ControlRenewalGate::new(OrdinaryRenewal::FixedEpoch));
    let reopened = SqliteStore::open_replicated(
        fixture.directory.path().join("store.sqlite3"),
        marker,
        options,
    )
    .await
    .unwrap();
    assert_eq!(reopened.renewal_cutoff().await.unwrap(), Some(cutoff));
    assert_eq!(
        reopened
            .renewal_commit_evidence(cutoff.through)
            .await
            .unwrap(),
        Some(evidence)
    );
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn production_renewal_refuses_heartbeats_after_a_committed_membership_intent() {
    use canaveral_store::replication::{ControlEndpoints, MembershipChange, MembershipIntent};

    let fixture = RenewalFixture::start().await;
    let store = &fixture.store;
    let request = heartbeat_for(fixture.subject, &fixture.checkpoint);
    admit_heartbeat(store, fixture.subject, request).await;
    let lane = Arc::new(renewal::Lane::for_single_voter(store).await.unwrap());
    let envelope = STANDARD.encode(Message::Request(request).encode().unwrap());
    let credentials = (
        &fixture.authority.certificate,
        fixture.authority.private_key.as_str(),
    );
    let answer = |attempt| {
        renewal::answer(
            store,
            (OrdinaryRenewal::FixedEpoch, &lane),
            Some(&fixture.checkpoint),
            fixture.subject,
            credentials,
            &envelope,
            attempt,
        )
    };
    assert!(matches!(answer(None).await, Reply::RenewalReady { .. }));
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let operation_id = Uuid::new_v4();
    store
        .prepare_membership(MembershipIntent {
            operation_id,
            expected_revision: revision,
            change: MembershipChange::UpdateEndpoints {
                identity: fixture.subject.replication_identity(),
                endpoints: ControlEndpoints::default(),
                leaf_spki: None,
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        renewal::Lane::for_single_voter(store).await,
        Err(renewal::StartupRefusal::RosterUnsettled)
    ));
    for attempt in [None, Some(first_attempt(store).await)] {
        assert!(matches!(
            answer(attempt).await,
            Reply::RenewalRefused {
                reason: renewal::Refused::RenewalMembershipChanged,
                ..
            }
        ));
    }
    assert!(matches!(
        renewal::grant(
            store,
            &fixture.checkpoint,
            request,
            credentials,
            first_attempt(store).await,
            &lane
        )
        .await,
        Err(renewal::Refused::RenewalMembershipChanged)
    ));
    assert_eq!(store.renewal_cutoff().await.unwrap(), None);
    Arc::try_unwrap(fixture.store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

#[tokio::test]
async fn heartbeat_listener_authenticates_the_sender_and_refuses_missing_committed_admission() {
    let fixture = RenewalFixture::start().await;
    let heartbeat = heartbeat_for(fixture.subject, &fixture.checkpoint);
    let RenewalFixture {
        directory,
        store,
        listener,
        authority,
        key,
        issued,
        ..
    } = fixture;
    let endpoint = listener.local_addr().unwrap();
    let (stop, server) = serve_renewal_listener(
        listener,
        store.clone(),
        directory.path().to_owned(),
        Arc::new(renewal::Lane::new(OrdinaryRenewal::FixedEpoch)),
    );
    let attempt = first_attempt(&store).await;
    let send = async |message: Heartbeat, authenticated: bool| {
        let mut stream = tokio::time::timeout(DEADLINE, async {
            loop {
                match connect(
                    &[endpoint],
                    std::slice::from_ref(&authority.certificate),
                    authenticated.then_some((&key, &issued)),
                )
                .await
                {
                    Ok(stream) => break stream,
                    Err(_) => tokio::task::yield_now().await,
                }
            }
        })
        .await
        .unwrap();
        write_frame(
            &mut stream,
            &Request::Heartbeat {
                envelope: STANDARD.encode(Message::Request(message).encode().unwrap()),
                attempt: Some(attempt),
            },
            REQUEST_LIMIT,
        )
        .await
        .unwrap();
        tokio::time::timeout(DEADLINE, read_frame::<Reply>(&mut stream, REPLY_LIMIT))
            .await
            .unwrap()
            .unwrap()
    };
    assert!(matches!(
        send(heartbeat, false).await,
        Reply::Rejected {
            code: ErrorCode::InvalidCredentials
        }
    ));
    let mut other = heartbeat;
    other.execution.target.host = Uuid::from_u128(101);
    assert!(matches!(
        send(other, true).await,
        Reply::RenewalRefused {
            reason: renewal::Refused::WrongNode,
            leader: None,
            ..
        }
    ));
    other = heartbeat;
    other.execution.placement.incarnation += 1;
    assert!(matches!(
        send(other, true).await,
        Reply::RenewalRefused {
            reason: renewal::Refused::WrongNode,
            leader: None,
            ..
        }
    ));
    other = heartbeat;
    other.execution.placement.epoch += 1;
    assert!(matches!(
        send(other, true).await,
        Reply::RenewalRefused {
            reason: renewal::Refused::UnsupportedEpoch,
            leader: None,
            ..
        }
    ));
    other = heartbeat;
    other.policy.duration.0 -= 1;
    assert!(matches!(
        send(other, true).await,
        Reply::RenewalRefused {
            reason: renewal::Refused::InvalidRequest,
            leader: None,
            ..
        }
    ));
    assert!(matches!(
        send(heartbeat, true).await,
        Reply::RenewalRefused {
            reason: renewal::Refused::NotAdmitted,
            leader: None,
            ..
        }
    ));
    assert_eq!(store.renewal_cutoff().await.unwrap(), None);
    stop.send(()).unwrap();
    server.await.unwrap();
    Arc::try_unwrap(store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

async fn first_attempt(store: &SqliteStore) -> renewal::Attempt {
    renewal::Attempt::new(store.leader_command_authority().await.unwrap().term, false)
}

pub(super) fn serve_renewal_listener(
    listener: TcpListener,
    store: Arc<SqliteStore>,
    directory: std::path::PathBuf,
    lane: Arc<renewal::Lane>,
) -> (tokio::sync::watch::Sender<()>, tokio::task::JoinHandle<()>) {
    let (stop, receiver) = tokio::sync::watch::channel(());
    let server = {
        tokio::spawn(async move {
            listen(
                Listener {
                    socket: Some(listener),
                    replicated: true,
                    renewal: OrdinaryRenewal::FixedEpoch,
                    test_renewal_lane: Some(lane),
                    ..Listener::new(None)
                },
                store,
                &directory,
                true,
                600,
                // Refresh the TLS membership when enrolment commits, before accepting the new certificate.
                Some(ChangeSignal::default()),
                receiver,
            )
            .await;
        })
    };
    (stop, server)
}

#[tokio::test]
async fn same_node_poll_requires_the_server_s_local_mesh_gate() {
    let fixture = RenewalFixture::start().await;
    let (local_probe, mut local_requests) = mesh::probe_channel();
    let subject = fixture.subject;
    let remaining = Arc::new(AtomicU64::new(0));
    let observed = remaining.clone();
    let local_worker = tokio::spawn(async move {
        while let Some((node, reply)) = local_requests.recv().await {
            assert_eq!(node, subject.node_id);
            let _ = reply.send(Some(observed.load(Ordering::Acquire)));
        }
    });
    let (client_probe, mut client_requests) = mesh::probe_channel();
    let client = tokio::spawn(async move {
        while let Some((_, reply)) = client_requests.recv().await {
            let _ = reply.send(Some(15_000));
        }
    });
    let mut listener = Listener {
        socket: Some(fixture.listener),
        ..Listener::new(None)
    };
    listener.set_replicated();
    listener
        .enable_ordinary_renewal(&fixture.store)
        .await
        .unwrap();
    listener.set_local_placement_probe(local_probe);
    let (stop, receiver) = tokio::sync::watch::channel(());
    let directory = fixture.directory.path();
    let server = listen(
        listener,
        fixture.store.clone(),
        directory,
        true,
        600,
        None,
        receiver,
    );
    let exercise = async {
        let mesh_key = mesh::LocalKey::generate().unwrap();
        let public_key = STANDARD
            .decode(mesh_key.public_string())
            .unwrap()
            .try_into()
            .unwrap();
        mesh::IdentityFile::open_or_create(directory, subject, Some(mesh_key)).unwrap();
        let state = MemberState::bootstrap(
            directory,
            subject,
            &STANDARD.encode(fixture.key.serialize_der()),
            fixture.checkpoint,
        )
        .await
        .unwrap();
        member::contact_mesh(
            &state,
            &fixture.key,
            mesh::Request {
                nonce: Uuid::new_v4(),
                public_key,
                endpoint: "192.0.2.33:51820".parse().unwrap(),
                publish_new_key: true,
                previous_public: None,
                floor: None,
                applied: None,
            },
        )
        .await
        .unwrap();
        let poll = || {
            member::contact_placement(
                &state,
                &fixture.key,
                placement::Request::Poll {
                    nonce: Uuid::new_v4(),
                    after: None,
                },
                client_probe.clone(),
            )
        };
        assert!(matches!(
            poll().await,
            Err(Failure::Api(ErrorCode::Unavailable))
        ));
        remaining.store(15_000, Ordering::Release);
        assert!(matches!(
            poll().await,
            Ok(placement::Reply::Dispatch { controller, recipient, dispatch: None, .. })
                if controller == subject.actor() && recipient == subject
        ));
        remaining.store(9_999, Ordering::Release);
        assert!(matches!(
            poll().await,
            Err(Failure::Api(ErrorCode::Unavailable))
        ));
        local_worker.abort();
        assert!(matches!(
            poll().await,
            Err(Failure::Api(ErrorCode::Unavailable))
        ));
        stop.send(()).unwrap();
    };
    tokio::join!(server, exercise);
    client.abort();
    Arc::try_unwrap(fixture.store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

#[tokio::test]
async fn same_term_retry_over_mtls_survives_queue_cancellation_and_reply_loss() {
    let fixture = RenewalFixture::start_with_compaction(CompactionOptions {
        entries: None,
        bytes: Some(1),
        retained_entries: 0,
    })
    .await;
    let heartbeat = heartbeat_for(fixture.subject, &fixture.checkpoint);
    assert_eq!(
        (heartbeat.policy.roster.term, heartbeat.policy.roster.index),
        (0, 0)
    );
    admit_heartbeat(&fixture.store, fixture.subject, heartbeat).await;
    let RenewalFixture {
        directory,
        store,
        listener,
        authority,
        key,
        issued,
        checkpoint,
        transport,
        ..
    } = fixture;
    let endpoint = listener.local_addr().unwrap();
    let lane = Arc::new(renewal::Lane::new(OrdinaryRenewal::FixedEpoch));
    let (stop, server) = serve_renewal_listener(
        listener,
        store.clone(),
        directory.path().to_owned(),
        lane.clone(),
    );
    let write = async |message: Heartbeat, attempt| {
        let mut stream = tokio::time::timeout(DEADLINE, async {
            let mut poll = tokio::time::interval(Duration::from_millis(20));
            loop {
                poll.tick().await;
                if let Ok(stream) = connect(
                    &[endpoint],
                    std::slice::from_ref(&authority.certificate),
                    Some((&key, &issued)),
                )
                .await
                {
                    break stream;
                }
            }
        })
        .await
        .unwrap();
        write_frame(
            &mut stream,
            &Request::Heartbeat {
                envelope: STANDARD.encode(Message::Request(message).encode().unwrap()),
                attempt,
            },
            REQUEST_LIMIT,
        )
        .await
        .unwrap();
        stream
    };
    let receive = async |mut stream| {
        tokio::time::timeout(DEADLINE, read_frame::<Reply>(&mut stream, REPLY_LIMIT))
            .await
            .unwrap()
            .unwrap()
    };
    let Reply::RenewalReady { term } = receive(write(heartbeat, None).await).await else {
        panic!("missing local leader term");
    };
    let retry = renewal::Attempt::new(term, true);
    let first = renewal::Attempt::new(term, false);
    let blocked = lane.pause().await;
    let queued = write(heartbeat, Some(first)).await;
    wait_for_renewal_slots(&lane, 63).await;
    drop(queued);
    wait_for_renewal_slots(&lane, 64).await;
    assert!(matches!(
        receive(
            write(
                heartbeat,
                Some(renewal::Attempt::with_budget(
                    term,
                    false,
                    Duration::from_millis(100)
                )),
            )
            .await
        )
        .await,
        Reply::RenewalRefused {
            reason: renewal::Refused::Unavailable,
            leader: None,
            ..
        }
    ));
    assert_eq!(store.renewal_cutoff().await.unwrap(), None);
    drop(blocked);
    // The host marked this term as submitted before the original write, even
    // though neither abandoned connection made it to the writer.
    let lost = write(heartbeat, Some(retry)).await;
    let committed = tokio::time::timeout(DEADLINE, async {
        let mut poll = tokio::time::interval(Duration::from_millis(20));
        loop {
            poll.tick().await;
            if let Some(cutoff) = store.renewal_cutoff().await.unwrap() {
                break cutoff.through;
            }
        }
    })
    .await
    .unwrap();
    drop(lost);
    let replayed = verified_grant(
        receive(write(heartbeat, Some(retry)).await).await,
        &checkpoint,
    );
    assert_eq!(replayed.heartbeat, heartbeat);
    assert_eq!(replayed.renewal.index, committed.index);
    assert_eq!(replayed.renewal.term, committed.term);
    let mut later = heartbeat;
    later.request.challenge += 1;
    later.request.sent.0 += 1;
    let later_grant = verified_grant(receive(write(later, Some(first)).await).await, &checkpoint);
    assert!(later_grant.renewal.index > committed.index);
    // Keep the remaining TLS attempts within the member's eight-request budget.
    let submit = |heartbeat, attempt| {
        renewal::grant(
            &store,
            &checkpoint,
            heartbeat,
            (&authority.certificate, &authority.private_key),
            attempt,
            &lane,
        )
    };
    assert!(matches!(
        submit(heartbeat, retry).await,
        Err(renewal::Refused::RequestExpired)
    ));
    assert_eq!(
        store.renewal_cutoff().await.unwrap().unwrap().through.index,
        later_grant.renewal.index
    );
    // A changed stamp for the same challenge cannot hit the retained command.
    let mut changed = later;
    changed.request.sent.0 += 1;
    assert!(matches!(
        receive(write(changed, Some(retry)).await).await,
        Reply::RenewalRefused {
            reason: renewal::Refused::RequestExpired,
            leader: None,
            ..
        }
    ));
    assert!(matches!(
        submit(changed, first).await,
        Err(renewal::Refused::RequestConflict)
    ));
    let mut other = heartbeat;
    other.execution.generation = Uuid::from_u128(95);
    admit_with_permit(&store, issued.subject, other, 9).await;
    for _ in 0..64 {
        let fresh = submit(other, first).await.unwrap();
        verified_grant(fresh, &checkpoint);
        other.request.challenge += 1;
        other.request.sent.0 += 1;
    }
    let frontier = store.renewal_cutoff().await.unwrap().unwrap();
    assert_eq!(
        verified_grant(receive(write(later, Some(retry)).await).await, &checkpoint),
        later_grant
    );
    assert_eq!(store.renewal_cutoff().await.unwrap().unwrap(), frontier);
    tokio::time::timeout(DEADLINE, async {
        let mut poll = tokio::time::interval(Duration::from_millis(20));
        loop {
            poll.tick().await;
            if store
                .health()
                .await
                .unwrap()
                .snapshot_last_index
                .is_some_and(|last| last >= frontier.through.index)
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    stop.send(()).unwrap();
    server.await.unwrap();
    let marker = store.marker();
    Arc::try_unwrap(store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
    let mut options = ReplicationOptions::new(transport);
    options.gate = Arc::new(ControlRenewalGate::new(OrdinaryRenewal::FixedEpoch));
    options.membership_domain_effect = Some(Arc::new(ControlDomainEffect));
    let reopened = Arc::new(
        SqliteStore::open_replicated(directory.path().join("store.sqlite3"), marker, options)
            .await
            .unwrap(),
    );
    let new_attempt = first_attempt(&reopened).await;
    assert!(new_attempt.term > term);
    assert!(matches!(
        renewal::grant(
            &reopened,
            &checkpoint,
            changed,
            (&authority.certificate, &authority.private_key),
            new_attempt,
            &lane
        )
        .await,
        Err(renewal::Refused::RequestConflict)
    ));
    verified_grant(
        renewal::grant(
            &reopened,
            &checkpoint,
            later,
            (&authority.certificate, &authority.private_key),
            new_attempt,
            &lane,
        )
        .await
        .unwrap(),
        &checkpoint,
    );
    Arc::try_unwrap(reopened)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

#[tokio::test]
async fn saturated_store_queue_refuses_without_submitting_over_mtls() {
    use super::renewal_replication_tests::{connect_heartbeat, send_heartbeat};
    use canaveral_store::replication::LeaderCommandError;
    use std::task::Poll;

    let fixture = RenewalFixture::start().await;
    let first = heartbeat_for(fixture.subject, &fixture.checkpoint);
    admit_heartbeat(&fixture.store, fixture.subject, first).await;
    let store = &fixture.store;
    let authority = store.leader_command_authority().await.unwrap();
    let attempt = renewal::Attempt::new(authority.term, false);
    let lane = Arc::new(renewal::Lane::new(OrdinaryRenewal::FixedEpoch));
    let granted = verified_grant(
        renewal::grant(
            store,
            &fixture.checkpoint,
            first,
            (
                &fixture.authority.certificate,
                &fixture.authority.private_key,
            ),
            attempt,
            &lane,
        )
        .await
        .unwrap(),
        &fixture.checkpoint,
    );
    let View::LeaseAdmission(Some(admission)) = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::LeaseAdmission {
                execution_generation: first.execution.generation,
            },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("missing committed admission")
    };
    let roster = roster_from_verified_checkpoint(&fixture.checkpoint).unwrap();
    let command = renewal::prepare(first, &roster, admission, authority).unwrap();
    let receipt = store
        .lookup_renewal_confirmation(attempt.term, &command)
        .await
        .unwrap();
    let signer_entered = tokio::sync::Notify::new();
    let mut signing = Box::pin(store.sign_renewal_with_check(
        &receipt,
        async {
            signer_entered.notify_one();
            std::future::pending::<Result<(), canaveral_store::replication::RenewalError>>().await
        },
        |_, _, ()| (),
    ));
    tokio::select! {
        result = &mut signing => panic!("signing left its gate: {result:?}"),
        result = tokio::time::timeout(DEADLINE, signer_entered.notified()) => result.unwrap(),
    }
    let queue_entry =
        || Box::pin(store.propose_leader_command_with_guard(authority, command.clone(), ()));
    let mut waiting = Vec::new();
    for _ in 0..7 {
        let mut queued = queue_entry();
        assert!(futures_util::poll!(&mut queued).is_pending());
        waiting.push(queued);
    }

    let endpoint = fixture.listener.local_addr().unwrap();
    let (stop, server) = serve_renewal_listener(
        fixture.listener,
        store.clone(),
        fixture.directory.path().to_owned(),
        lane.clone(),
    );
    let root = &fixture.authority.certificate;
    let client = (&fixture.key, &fixture.issued);
    let mut second = first;
    second.request.challenge += 1;
    second.request.sent.0 += 1;
    let mut abandoned = connect_heartbeat(endpoint, root, client).await;
    send_heartbeat(&mut abandoned, second, Some(attempt)).await;

    // Wait until the abandoned renewal owns the eighth store reservation.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let mut probe = queue_entry();
            if matches!(
                futures_util::poll!(&mut probe),
                Poll::Ready(Err(LeaderCommandError::QueueFull))
            ) {
                break;
            }
            drop(probe);
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    abandoned.shutdown().await.unwrap();
    wait_for_renewal_slots(&lane, 64).await;
    let mut freed = queue_entry();
    assert!(futures_util::poll!(&mut freed).is_pending());
    waiting.push(freed);

    let exchange = async || {
        let mut stream = connect_heartbeat(endpoint, root, client).await;
        send_heartbeat(&mut stream, second, Some(attempt)).await;
        tokio::time::timeout(DEADLINE, read_frame::<Reply>(&mut stream, REPLY_LIMIT))
            .await
            .unwrap()
            .unwrap()
    };
    assert!(matches!(
        exchange().await,
        Reply::RenewalRefused {
            reason: renewal::Refused::Unavailable,
            not_submitted: true,
            leader: None,
        }
    ));
    assert_eq!(
        store.renewal_cutoff().await.unwrap().unwrap().through.index,
        granted.renewal.index
    );
    drop(waiting);
    drop(signing);

    let grant = verified_grant(exchange().await, &fixture.checkpoint);
    assert_eq!(grant.heartbeat, second);
    assert!(grant.renewal.index > granted.renewal.index);
    stop.send(()).unwrap();
    server.await.unwrap();
    Arc::try_unwrap(fixture.store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

async fn wait_for_renewal_slots(lane: &renewal::Lane, expected: usize) {
    // The queue deadline is 4.75 s. Returning a disconnected caller's slot
    // must not depend on that deadline, even when the writer is blocked.
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut poll = tokio::time::interval(Duration::from_millis(5));
        while lane.available() != expected {
            poll.tick().await;
        }
    })
    .await
    .expect("renewal queue did not release its abandoned slot");
}

pub(super) async fn enrol_renewal_hosts(
    store: &SqliteStore,
    operator: Actor,
    issuer: &Authority,
    directory: &Path,
    checkpoint: &Checkpoint,
    count: u128,
) -> Vec<(KeyPair, Issued, Heartbeat)> {
    let issuer_subject = SubjectId {
        installation_id: issuer.installation,
        node_id: issuer.node.node_id,
        incarnation: issuer.node.incarnation,
    };
    let inventory = canaverald::inventory(directory, false).await.unwrap();
    let mut hosts = Vec::new();
    for index in 0..count {
        let subject = SubjectId {
            node_id: Uuid::from_u128(10_000 + index),
            ..issuer_subject
        };
        let codec = CredentialKind::Join;
        let verifier = codec.verifier(&codec.generate().unwrap()).unwrap();
        let client_key = key().unwrap();
        for (sequence, (actor, mutation)) in [
            (
                operator,
                Mutation::CreateJoinToken {
                    id: Uuid::from_u128(20_000 + index),
                    verifier,
                    ttl_seconds: None,
                    name: None,
                    roles: Some(NodeRoles {
                        control: false,
                        host: [HostRole::Vm].into_iter().collect(),
                    }),
                },
            ),
            (
                Actor::Join(verifier),
                Mutation::EnrolNode {
                    node_id: subject.node_id,
                    previous_incarnation: None,
                    name: format!("Host {index}"),
                    inventory: inventory.clone(),
                    mesh_public_key: format!("host-mesh-{index}"),
                    enrolment_public_key: Some(public_key(&client_key)),
                    endpoints: vec![],
                },
            ),
            (
                Actor::Node(issuer_subject.actor()),
                Mutation::ActivateNode {
                    node: subject.actor(),
                    certificate_fingerprint: format!("host-fingerprint-{index}"),
                    certificate_issuer: ControlCaIssuer {
                        node_id: issuer_subject.node_id,
                        ca_fingerprint: issuer.certificate.fingerprint().into(),
                    },
                    control_ca: None,
                },
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let id = Uuid::from_u128(40_000 + index * 3 + sequence as u128);
            let command = Command::V2(CommandV2 {
                actor,
                at: now(),
                operation: Some(Operation {
                    id,
                    fingerprint: Fingerprint::of(id.as_bytes()),
                }),
                if_match: None,
                mutation,
            });
            // Fixture enrolment happens before the measured wave. Reuse the
            // exact operation if a busy replica loses the reply during setup.
            let outcome = tokio::time::timeout(Duration::from_secs(30), async {
                let mut retry = tokio::time::interval(Duration::from_millis(20));
                loop {
                    retry.tick().await;
                    match store.propose(command.clone()).await {
                        Err(canaveral_domain::StoreError::Unavailable) => continue,
                        result => break result,
                    }
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!("host {index} enrolment operation {sequence} did not settle")
            })
            .unwrap();
            assert!(!matches!(outcome, Outcome::V1(Applied::Rejected(_))));
        }
        let mut heartbeat = heartbeat_for(subject, checkpoint);
        heartbeat.execution.generation = Uuid::from_u128(30_000 + index);
        admit_with_permit(store, subject, heartbeat, 100 + index as u64).await;
        let issued = issuer.issue(subject, &client_key, 600).unwrap();
        hosts.push((client_key, issued, heartbeat));
    }
    hosts
}

#[tokio::test]
async fn fifty_enrolled_hosts_share_the_fifo_renewal_lane() {
    let fixture = RenewalFixture::start().await;
    let hosts = enrol_renewal_hosts(
        &fixture.store,
        fixture.operator,
        &fixture.authority,
        fixture.directory.path(),
        &fixture.checkpoint,
        50,
    )
    .await;
    let lane = Arc::new(renewal::Lane::for_integration_test(
        OrdinaryRenewal::FixedEpoch,
    ));
    let attempt = Some(first_attempt(&fixture.store).await);
    let mut calls = JoinSet::new();
    let blocked = lane.pause().await;
    for (index, (_, issued, heartbeat)) in hosts.into_iter().enumerate() {
        let store = fixture.store.clone();
        let checkpoint = fixture.checkpoint.clone();
        let certificate = fixture.authority.certificate.clone();
        let private_key = fixture.authority.private_key.clone();
        let host_lane = lane.clone();
        calls.spawn(async move {
            let envelope = STANDARD.encode(Message::Request(heartbeat).encode().unwrap());
            let response = renewal::answer(
                &store,
                (OrdinaryRenewal::FixedEpoch, &host_lane),
                Some(&checkpoint),
                issued.subject,
                (&certificate, &private_key),
                &envelope,
                attempt,
            )
            .await;
            let grant = verified_grant(response, &checkpoint);
            assert_eq!(grant.heartbeat, heartbeat);
            (index, grant.renewal)
        });
        wait_for_renewal_slots(&lane, 63 - index).await;
    }
    assert_eq!(lane.available(), 14);
    drop(blocked);
    let mut positions = tokio::time::timeout(Duration::from_secs(20), async {
        let mut positions = Vec::new();
        while let Some(call) = calls.join_next().await {
            let (admission_order, grant) = call.unwrap();
            positions.push((
                admission_order,
                canaveral_store::replication::LogPosition {
                    term: grant.term,
                    index: grant.index,
                    leader: grant.leader,
                },
            ));
        }
        positions
    })
    .await
    .expect("renewal lane did not drain");
    assert_eq!(positions.len(), 50);
    // Each of the 50 executions has its own retained confirmation even
    // though all share a workload ID. The daemon queues outside the store.
    positions.sort_unstable_by_key(|(admitted, _)| *admitted);
    assert!(positions
        .windows(2)
        .all(|pair| pair[0].1.index < pair[1].1.index));
    for (_, position) in positions {
        assert!(fixture
            .store
            .renewal_commit_evidence(position)
            .await
            .unwrap()
            .is_some());
    }
    Arc::try_unwrap(fixture.store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

#[tokio::test]
async fn stale_term_and_stalled_signer_never_get_a_grant() {
    let fixture = RenewalFixture::start().await;
    let heartbeat = heartbeat_for(fixture.subject, &fixture.checkpoint);
    admit_heartbeat(&fixture.store, fixture.subject, heartbeat).await;
    let attempt = first_attempt(&fixture.store).await;
    assert!(attempt.term > 1);
    let ca = (
        &fixture.authority.certificate,
        fixture.authority.private_key.as_str(),
    );
    let mut lane = renewal::Lane::new(OrdinaryRenewal::FixedEpoch);
    lane.test_clock = Some(Arc::new(|| (Uuid::from_u128(99), LeaseInstant(100))));
    let stalled = Arc::new(lane);
    assert!(matches!(
        renewal::grant(
            &fixture.store,
            &fixture.checkpoint,
            heartbeat,
            ca,
            renewal::Attempt::new(attempt.term - 1, false),
            &stalled
        )
        .await,
        Err(renewal::Refused::Unavailable)
    ));
    assert_eq!(fixture.store.renewal_cutoff().await.unwrap(), None);
    assert!(matches!(
        renewal::grant(
            &fixture.store,
            &fixture.checkpoint,
            heartbeat,
            ca,
            attempt,
            &stalled
        )
        .await,
        Err(renewal::Refused::ClockUnavailable)
    ));
    let through = fixture.store.renewal_cutoff().await.unwrap();
    assert!(through.is_some());
    let lane = Arc::new(renewal::Lane::new(OrdinaryRenewal::FixedEpoch));
    assert!(renewal::grant(
        &fixture.store,
        &fixture.checkpoint,
        heartbeat,
        ca,
        renewal::Attempt::new(attempt.term, true),
        &lane
    )
    .await
    .is_ok());
    assert_eq!(fixture.store.renewal_cutoff().await.unwrap(), through);
    Arc::try_unwrap(fixture.store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

#[tokio::test]
async fn signing_requires_clock_progress_after_quorum() {
    let clock = TestSigningClock::new();
    let fixture = RenewalFixture::start_with_gate(Default::default(), Some(clock.clone())).await;
    let request = heartbeat_for(fixture.subject, &fixture.checkpoint);
    admit_heartbeat(&fixture.store, fixture.subject, request).await;
    let attempt = first_attempt(&fixture.store).await;
    let signer = (
        &fixture.authority.certificate,
        fixture.authority.private_key.as_str(),
    );

    let mut lane = renewal::Lane::new(OrdinaryRenewal::FixedEpoch);
    let test_clock = clock.clone();
    let before_quorum = Arc::new(AtomicU64::new(0));
    let early_samples = before_quorum.clone();
    lane.test_clock = Some(Arc::new(move || {
        let elapsed = if test_clock.post_quorum.load(Ordering::Acquire) {
            101
        } else {
            100 + early_samples.fetch_add(1, Ordering::AcqRel).min(1)
        };
        (Uuid::from_u128(99), LeaseInstant(elapsed))
    }));
    let refused = renewal::grant(
        &fixture.store,
        &fixture.checkpoint,
        request,
        signer,
        attempt,
        &Arc::new(lane),
    )
    .await;
    assert!(matches!(refused, Err(renewal::Refused::ClockUnavailable)));
    assert!(clock.post_quorum.load(Ordering::Acquire));
    assert_eq!(before_quorum.load(Ordering::Acquire), 0);

    Arc::try_unwrap(fixture.store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

#[tokio::test]
async fn same_boot_clock_regression_does_not_rebase_the_durable_cutoff() {
    let clock = TestSigningClock::new();
    let fixture = RenewalFixture::start_with_gate(Default::default(), Some(clock.clone())).await;
    let request = heartbeat_for(fixture.subject, &fixture.checkpoint);
    admit_heartbeat(&fixture.store, fixture.subject, request).await;
    let attempt = first_attempt(&fixture.store).await;
    let signer = (
        &fixture.authority.certificate,
        fixture.authority.private_key.as_str(),
    );
    let lane = Arc::new(renewal::Lane::new(OrdinaryRenewal::FixedEpoch));
    verified_grant(
        renewal::grant(
            &fixture.store,
            &fixture.checkpoint,
            request,
            signer,
            attempt,
            &lane,
        )
        .await
        .unwrap(),
        &fixture.checkpoint,
    );
    let cutoff = fixture.store.renewal_cutoff().await.unwrap().unwrap();
    assert_eq!(cutoff.at.elapsed_nanos, 120_000_000_000);
    let marker = fixture.store.marker();
    let database = fixture.directory.path().join("store.sqlite3");
    Arc::try_unwrap(fixture.store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();

    clock.elapsed.store(80_000_000_000, Ordering::Release);
    for _ in 0..2 {
        let mut options = ReplicationOptions::new(fixture.transport.clone());
        options.gate = clock.clone();
        options.membership_domain_effect = Some(Arc::new(ControlDomainEffect));
        let reopened = SqliteStore::open_replicated(&database, marker, options)
            .await
            .unwrap();
        assert_eq!(reopened.renewal_cutoff().await.unwrap(), None);
        reopened.shutdown().await.unwrap();
    }

    clock.elapsed.store(120_000_000_000, Ordering::Release);
    let mut options = ReplicationOptions::new(fixture.transport);
    options.gate = clock;
    options.membership_domain_effect = Some(Arc::new(ControlDomainEffect));
    let reopened = SqliteStore::open_replicated(database, marker, options)
        .await
        .unwrap();
    assert_eq!(reopened.renewal_cutoff().await.unwrap(), Some(cutoff));
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn signing_rechecks_retired_admission_after_confirmation() {
    let fixture = RenewalFixture::start().await;
    let store = &fixture.store;
    let request = heartbeat_for(fixture.subject, &fixture.checkpoint);
    admit_heartbeat(store, fixture.subject, request).await;
    let authority = store.leader_command_authority().await.unwrap();
    store
        .pin_renewal_roster(authority.membership)
        .await
        .unwrap();
    let execution_generation = request.execution.generation;
    let read = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::LeaseAdmission {
                execution_generation,
            },
        })
        .await
        .unwrap()
        .unwrap();
    let View::LeaseAdmission(Some(admission)) = read.value else {
        panic!("missing committed admission");
    };
    let roster = roster_from_verified_checkpoint(&fixture.checkpoint).unwrap();
    let command = renewal::prepare(request, &roster, admission, authority).unwrap();
    let receipt = store
        .propose_leader_command(authority, command.clone())
        .await
        .unwrap();
    assert_eq!(receipt.outcome, Outcome::V1(Applied::Empty));
    let evidence = store
        .renewal_commit_evidence(receipt.applied)
        .await
        .unwrap()
        .unwrap();
    let signer = key_from_base64(&fixture.authority.private_key).unwrap();
    for forged in [evidence; 2]
        .into_iter()
        .enumerate()
        .map(|(index, mut proof)| {
            proof.confirmation.term += 1;
            if index == 1 {
                proof.committing_term += 1;
            }
            proof
        })
    {
        assert!(matches!(
            renewal::sign_grant(forged, &command, &signer),
            Err(renewal::Refused::Unavailable)
        ));
    }

    use canaveral_store::replication::{ControlEndpoints, MembershipChange, MembershipIntent};
    let operation_id = Uuid::from_u128(600);
    let change = MembershipIntent {
        operation_id,
        expected_revision: authority.membership,
        change: MembershipChange::UpdateEndpoints {
            identity: fixture.subject.replication_identity(),
            endpoints: ControlEndpoints {
                api: Some(fixture.listener.local_addr().unwrap()),
                enrolment: vec![fixture.listener.local_addr().unwrap()],
                replication: vec!["127.0.0.1:1".parse().unwrap()],
            },
            leaf_spki: None,
        },
    };
    store.prepare_membership(change).await.unwrap();
    assert!(store
        .apply_membership(operation_id, authority.membership)
        .await
        .is_err());
    store.sign_renewal(&receipt, |_, _| ()).await.unwrap();
    let outcome = store
        .propose(Command::V2(CommandV2 {
            actor: Actor::Internal,
            at: 0,
            operation: None,
            if_match: None,
            mutation: Mutation::RetireProtectedExecution {
                execution_generation,
            },
        }))
        .await
        .unwrap();
    assert_eq!(outcome, Outcome::V1(Applied::Empty));
    assert!(matches!(
        store
            .lookup_renewal_confirmation(authority.term, &command)
            .await,
        Err(canaveral_store::replication::RenewalError::ConfirmationUnavailable)
    ));
    assert_eq!(
        store
            .renewal_commit_evidence(receipt.applied)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .sign_renewal(&receipt, |_, _| panic!("retired admission reached signing"))
            .await,
        Err::<(), _>(canaveral_store::replication::RenewalError::ConfirmationUnavailable)
    );
    let lane = Arc::new(renewal::Lane::new(OrdinaryRenewal::FixedEpoch));
    assert!(matches!(
        renewal::grant(
            store,
            &fixture.checkpoint,
            request,
            (
                &fixture.authority.certificate,
                &fixture.authority.private_key
            ),
            renewal::Attempt::new(authority.term, true),
            &lane
        )
        .await,
        Err(renewal::Refused::NotAdmitted)
    ));
    Arc::try_unwrap(fixture.store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

#[cfg(all(target_os = "linux", feature = "native-host-fixture"))]
#[path = "host_executor_native.rs"]
mod host_executor_native;

/// A project endpoint read runs as the host that authenticated it, on a
/// stable single-voter store. A host naming another node's consumer is
/// refused by the domain's caller binding; its own (here unknown) consumer
/// gets past that binding and is refused later, so the refusal above is the
/// binding and not an earlier gate.
#[tokio::test]
async fn project_endpoint_reads_run_as_the_authenticated_host() {
    use canaveral_domain::{
        Collection, NodeActor, Object, PermanentKind, PermanentProtection, PermanentWork,
        ProjectScope, ReportPermit,
    };
    let fixture = RenewalFixture::start().await;
    let RenewalFixture {
        directory,
        store,
        listener,
        authority,
        key,
        issued,
        subject,
        ..
    } = fixture;
    let endpoint = listener.local_addr().unwrap();
    let (stop, server) = serve_renewal_listener(
        listener,
        store.clone(),
        directory.path().to_owned(),
        Arc::new(renewal::Lane::new(OrdinaryRenewal::FixedEpoch)),
    );
    let consumer = |node: NodeActor| PermanentWork {
        object: Object {
            id: Uuid::from_u128(85),
            collection: Collection::Permanent {
                project: ProjectScope {
                    organisation_id: Uuid::from_u128(86),
                    project_id: Uuid::from_u128(87),
                },
                resource_kind: PermanentKind::Service,
            },
        },
        replica: 0,
        permit: ReportPermit {
            id: 1,
            reservation_revision: Some(1),
            protection: PermanentProtection::Local,
            node,
            generation: 1,
        },
    };
    let read = async |consumer: PermanentWork| {
        let mut stream = tokio::time::timeout(DEADLINE, async {
            loop {
                match connect(
                    &[endpoint],
                    std::slice::from_ref(&authority.certificate),
                    Some((&key, &issued)),
                )
                .await
                {
                    Ok(stream) => break stream,
                    Err(_) => tokio::task::yield_now().await,
                }
            }
        })
        .await
        .unwrap();
        write_frame(
            &mut stream,
            &Request::PlacementV1 {
                request: placement::Request::ProjectEndpoints {
                    nonce: Uuid::new_v4(),
                    consumer,
                },
            },
            REQUEST_LIMIT,
        )
        .await
        .unwrap();
        match tokio::time::timeout(DEADLINE, read_frame::<Reply>(&mut stream, REPLY_LIMIT))
            .await
            .unwrap()
            .unwrap()
        {
            Reply::Rejected { code } => code,
            _ => panic!("project endpoint read was not refused"),
        }
    };
    let other = NodeActor {
        node_id: Uuid::from_u128(101),
        incarnation: subject.incarnation,
    };
    assert_eq!(
        read(consumer(other)).await,
        ErrorCode::PermanentReportAuthority
    );
    assert_eq!(read(consumer(subject.actor())).await, ErrorCode::NotFound);
    stop.send(()).unwrap();
    server.await.unwrap();
    Arc::try_unwrap(store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

#[tokio::test]
async fn ingress_snapshot_uses_authenticated_ingress_node_over_mtls() {
    let RenewalFixture {
        directory,
        store,
        listener,
        authority,
        operator,
        ..
    } = RenewalFixture::start().await;
    let endpoint = listener.local_addr().unwrap();
    let (stop, server) = serve_renewal_listener(
        listener,
        store.clone(),
        directory.path().to_owned(),
        Arc::new(renewal::Lane::new(OrdinaryRenewal::FixedEpoch)),
    );
    let trusted = [authority.certificate.clone()];
    let mut inventory = canaverald::inventory(directory.path(), true).await.unwrap();
    inventory.platform = HostPlatform::Linux;
    inventory.architecture = "aarch64".into();
    let (key, leaf) = tests::enrol_host(
        &store,
        operator,
        &inventory,
        endpoint,
        &trusted,
        [47; 32],
        (canaveral_domain::HostRole::Ingress, None),
    )
    .await;
    let fetch = async |credentials| {
        let nonce = Uuid::new_v4();
        let reply = tokio::time::timeout(DEADLINE, async {
            let mut connection = connect(&[endpoint], &trusted, credentials)
                .await
                .expect("connect to ingress control listener over TLS");
            ingress::exchange(
                &mut connection,
                ingress::Request::Snapshot {
                    nonce,
                    observations: IngressObservations::Complete(Default::default()),
                    challenge_ack: None,
                },
            )
            .await
            .expect("exchange ingress snapshot over TLS")
        })
        .await
        .expect("ingress snapshot exchange timed out");
        (nonce, reply)
    };
    let (_, anonymous) = fetch(None).await;
    assert!(matches!(
        anonymous,
        Reply::Rejected {
            code: ErrorCode::InvalidCredentials
        }
    ));
    let (nonce, authenticated) = fetch(Some((&key, &leaf))).await;
    let reply = match authenticated {
        Reply::IngressV1 { reply } => reply,
        Reply::Rejected { code } => panic!("authenticated projection refused: {code:?}"),
        _ => panic!("unexpected authenticated projection reply"),
    };
    assert!(reply.matches(nonce, leaf.subject, authority.node, true));
    let projection = reply.projection.unwrap();
    assert_eq!(projection.node, leaf.subject.actor());
    assert!(projection.publications.is_empty());
    assert!(projection.preparations.is_empty());
    assert!(projection.withdrawals.is_empty());
    stop.send(()).unwrap();
    server.await.unwrap();
    Arc::try_unwrap(store)
        .unwrap_or_else(|_| panic!("fixture store still held"))
        .shutdown()
        .await
        .unwrap();
}

#[path = "hostname_challenge_tests.rs"]
mod hostname_challenge_tests;
