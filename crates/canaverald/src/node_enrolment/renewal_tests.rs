use super::*;
use crate::node_enrolment::member::connect;
use canaveral_store::{
    replication::{EnrolledPeers, ReplicationOptions, TlsTransport},
    OpenOptions,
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
}

impl RenewalFixture {
    async fn start() -> Self {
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
        let options = |feature| {
            let mut options = ReplicationOptions::new(transport.clone());
            options.bootstrap_ca = Some(authority.certificate.clone());
            options.bootstrap_leaf_spki = Some(key.subject_public_key_info());
            options.bootstrap_control_endpoints = vec![endpoint];
            options.bootstrap_api_address = Some(endpoint);
            options.membership_domain_effect = Some(Arc::new(ControlDomainEffect));
            options.gate = Arc::new(ControlRenewalGate::new(feature));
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
        canaverald::initialise_durable(
            &store,
            directory.path(),
            "Fixture",
            "Control",
            false,
            |_| Ok(()),
        )
        .await
        .unwrap();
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
            SqliteStore::open_replicated(&path, marker, options(OrdinaryRenewal::FixedEpoch))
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
    let through = store.leader_barrier().await.unwrap().through;
    let roster = heartbeat.policy.roster;
    let admission = LeaseAdmission {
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
        permit_id: 8,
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
    assert_eq!(
        store
            .propose(Command::V2(CommandV2 {
                actor: Actor::Internal,
                at: 0,
                operation: None,
                if_match: None,
                mutation: Mutation::AdmitProtectedExecution { admission }
            }))
            .await
            .unwrap(),
        Outcome::V1(Applied::Empty)
    );
}

pub(super) fn verified_grant(reply: Reply, checkpoint: &Checkpoint) -> RenewalGrant {
    let Reply::Renewal {
        envelope,
        signature,
    } = reply
    else {
        panic!("grant missing");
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
    assert!(matches!(
        renewal::answer(
            &fixture.store,
            OrdinaryRenewal::default(),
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
            leader: None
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
            &fixture.authority.certificate,
            &fixture.authority.private_key,
            attempt,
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
            &foreign_issuer.certificate,
            &fixture.authority.private_key,
            attempt,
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
            &fixture.authority.certificate,
            &fixture.authority.private_key,
            attempt,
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
                &fixture.authority.certificate,
                &fixture.authority.private_key,
                attempt,
            )
            .await,
            Err(renewal::Refused::NotAdmitted)
        ));
    }
    let reply = renewal::grant(
        &fixture.store,
        &fixture.checkpoint,
        request,
        &fixture.authority.certificate,
        &fixture.authority.private_key,
        attempt,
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
    let (stop, server) =
        serve_renewal_listener(listener, store.clone(), directory.path().to_owned());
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
            leader: None
        }
    ));
    other = heartbeat;
    other.execution.placement.incarnation += 1;
    assert!(matches!(
        send(other, true).await,
        Reply::RenewalRefused {
            reason: renewal::Refused::WrongNode,
            leader: None
        }
    ));
    other = heartbeat;
    other.execution.placement.epoch += 1;
    assert!(matches!(
        send(other, true).await,
        Reply::RenewalRefused {
            reason: renewal::Refused::UnsupportedEpoch,
            leader: None
        }
    ));
    other = heartbeat;
    other.policy.duration.0 -= 1;
    assert!(matches!(
        send(other, true).await,
        Reply::RenewalRefused {
            reason: renewal::Refused::InvalidRequest,
            leader: None
        }
    ));
    assert!(matches!(
        send(heartbeat, true).await,
        Reply::RenewalRefused {
            reason: renewal::Refused::NotAdmitted,
            leader: None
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
    renewal::Attempt {
        term: store.leader_command_authority().await.unwrap().term,
        retry: false,
    }
}

fn serve_renewal_listener(
    listener: TcpListener,
    store: Arc<SqliteStore>,
    directory: std::path::PathBuf,
) -> (tokio::sync::watch::Sender<()>, tokio::task::JoinHandle<()>) {
    let (stop, receiver) = tokio::sync::watch::channel(());
    let server = {
        tokio::spawn(async move {
            listen(
                Listener {
                    socket: Some(listener),
                    replicated: true,
                    renewal: OrdinaryRenewal::FixedEpoch,
                    ..Listener::new(None)
                },
                store,
                &directory,
                true,
                600,
                None,
                receiver,
            )
            .await;
        })
    };
    (stop, server)
}

#[tokio::test]
async fn same_term_retry_over_mtls_recovers_a_lost_reply_and_refuses_a_miss() {
    let fixture = RenewalFixture::start().await;
    let heartbeat = heartbeat_for(fixture.subject, &fixture.checkpoint);
    admit_heartbeat(&fixture.store, fixture.subject, heartbeat).await;
    let RenewalFixture {
        directory,
        store,
        listener,
        authority,
        key,
        issued,
        checkpoint,
        ..
    } = fixture;
    let endpoint = listener.local_addr().unwrap();
    let (stop, server) =
        serve_renewal_listener(listener, store.clone(), directory.path().to_owned());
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
    let retry = Some(renewal::Attempt { term, retry: true });
    assert!(matches!(
        receive(write(heartbeat, retry).await).await,
        Reply::RenewalRefused {
            reason: renewal::Refused::RequestExpired,
            leader: None
        }
    ));
    assert_eq!(store.renewal_cutoff().await.unwrap(), None);
    let first = Some(renewal::Attempt { term, retry: false });
    // Deliver the request, then drop the socket without consuming the reply.
    drop(write(heartbeat, first).await);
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
    let mut later = heartbeat;
    later.request.challenge += 1;
    later.request.sent.0 += 1;
    let later_grant = verified_grant(receive(write(later, first).await).await, &checkpoint);
    assert!(later_grant.renewal.index > committed.index);
    let replayed = verified_grant(receive(write(heartbeat, retry).await).await, &checkpoint);
    assert_eq!(replayed.heartbeat, heartbeat);
    assert_eq!(replayed.renewal.index, committed.index);
    assert_eq!(replayed.renewal.term, committed.term);
    assert_eq!(
        store.renewal_cutoff().await.unwrap().unwrap().through.index,
        later_grant.renewal.index
    );
    // A changed stamp for the same challenge cannot hit the retained command.
    let mut changed = heartbeat;
    changed.request.sent.0 += 1;
    assert!(matches!(
        receive(write(changed, retry).await).await,
        Reply::RenewalRefused {
            reason: renewal::Refused::RequestExpired,
            leader: None
        }
    ));
    stop.send(()).unwrap();
    server.await.unwrap();
    Arc::try_unwrap(store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}
