use super::{
    renewal_tests::{
        admit_heartbeat, enrol_renewal_hosts, heartbeat_for, serve_renewal_listener, verified_grant,
    },
    *,
};
use crate::node_enrolment::member::connect;
use canaveral_store::{
    replication::{
        Clock, ConsensusGate, ControlEndpoints, DurableChange, FaultAction, MembershipChange,
        MembershipError, MembershipIntent, MemoryNetwork, Peer, ReplicationOptions, Task,
        TokioClock, TrustCheckpointArchive,
    },
    CompactionOptions, OpenOptions, StartupOptions, StoreMarker,
};
use canaveral_supervisor::renewal::{Heartbeat, Message};
use canaverald::{control_renewal::ControlRenewalGate, ControlDomainEffect};
use std::collections::BTreeSet;

const SEED: u64 = 9077;
const HELD_FRAME: Duration = Duration::from_secs(31);

// Each fixture runs three real stores with wall-clock election and request
// deadlines. Avoid competing with two more clusters on the same runner.
static CLUSTER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Default)]
struct FollowerDelay {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl Clock for FollowerDelay {
    fn now(&self) -> std::time::Instant {
        TokioClock.now()
    }

    fn sleep(&self, duration: Duration) -> Task<'_, ()> {
        if duration == HELD_FRAME {
            Box::pin(async {
                self.entered.notify_one();
                self.release.notified().await;
            })
        } else {
            TokioClock.sleep(duration)
        }
    }
}

struct BootstrapPurge(tokio::sync::watch::Sender<u64>);

impl ConsensusGate for BootstrapPurge {
    fn persisted(&self, change: &DurableChange<'_>) {
        if let DurableChange::Purge { through } = change {
            self.0.send_replace(through.index);
        }
    }
}

struct TestVoter {
    directory: tempfile::TempDir,
    subject: SubjectId,
    ca: Authority,
    leaf_key: KeyPair,
    issued: Issued,
    listener: Option<TcpListener>,
}

impl TestVoter {
    async fn new(id: u128, directory: tempfile::TempDir) -> Self {
        let subject = SubjectId {
            installation_id: Uuid::from_u128(77),
            node_id: Uuid::from_u128(id),
            incarnation: 1,
        };
        std::fs::create_dir(directory.path().join("store")).unwrap();
        let ca = Authority::generate(subject.actor(), subject.installation_id).unwrap();
        let leaf_key = key().unwrap();
        let issued = ca.issue(subject, &leaf_key, 600).unwrap();
        save(&directory.path().join(CA_FILE), &ca, false).unwrap();
        Self {
            directory,
            subject,
            ca,
            leaf_key,
            issued,
            listener: Some(TcpListener::bind("127.0.0.1:0").await.unwrap()),
        }
    }

    fn peer(&self) -> Peer {
        Peer {
            identity: self.subject.replication_identity(),
            addresses: vec![],
        }
    }

    fn address(&self) -> SocketAddr {
        self.listener.as_ref().unwrap().local_addr().unwrap()
    }

    fn path(&self) -> std::path::PathBuf {
        self.directory.path().join("store/store.sqlite3")
    }

    fn serve(
        &mut self,
        store: Arc<SqliteStore>,
    ) -> (tokio::sync::watch::Sender<()>, tokio::task::JoinHandle<()>) {
        self.serve_with(store, OrdinaryRenewal::FixedEpoch)
    }

    fn serve_with(
        &mut self,
        store: Arc<SqliteStore>,
        renewal: OrdinaryRenewal,
    ) -> (tokio::sync::watch::Sender<()>, tokio::task::JoinHandle<()>) {
        let (stop, receiver) = tokio::sync::watch::channel(());
        let socket = self.listener.take();
        let directory = self.directory.path().to_owned();
        let server = tokio::spawn(async move {
            listen(
                Listener {
                    socket,
                    replicated: true,
                    renewal,
                    test_renewal_lane: Some(Arc::new(renewal::Lane::for_integration_test(renewal))),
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
        });
        (stop, server)
    }

    /// Options for this voter's next store. `shutdown` stops the old store's
    /// sessions but does not wait for their detached tasks, which hold its
    /// transport until they finish, so a reopened voter waits for that
    /// endpoint to close as the store's own restart helper does.
    async fn options(
        &self,
        network: &MemoryNetwork,
        first: &Self,
        feature: OrdinaryRenewal,
    ) -> ReplicationOptions {
        let identity = self.peer().identity;
        let transport = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Ok(transport) = network.attach(identity) {
                    break transport;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("seed {SEED}: previous transport did not close"));
        let mut options = ReplicationOptions::new(transport);
        options.timing_seed = SEED;
        options.membership_domain_effect = Some(Arc::new(ControlDomainEffect));
        options.gate = Arc::new(ControlRenewalGate::new(feature));
        options.bootstrap_ca = Some(self.ca.certificate.clone());
        options.bootstrap_leaf_spki = Some(self.leaf_key.subject_public_key_info());
        options.bootstrap_control_endpoints = vec![self.address()];
        options.bootstrap_api_address = Some(self.address());
        if self.subject != first.subject {
            options.seed_peers = vec![first.peer()];
        }
        options
    }
}

fn operation(id: u128) -> Option<Operation> {
    Some(Operation {
        id: Uuid::from_u128(id),
        fingerprint: Fingerprint::of(&id.to_be_bytes()),
    })
}

async fn enrol_voter(
    store: &SqliteStore,
    operator: Actor,
    first: &TestVoter,
    voter: &TestVoter,
    index: u128,
) {
    let verifier = CredentialKind::Join
        .verifier(&CredentialKind::Join.generate().unwrap())
        .unwrap();
    let roles = NodeRoles {
        control: false,
        host: BTreeSet::from([HostRole::Vm]),
    };
    propose(
        store,
        None,
        operator,
        Mutation::CreateJoinToken {
            id: Uuid::from_u128(170 + index),
            verifier,
            ttl_seconds: None,
            name: None,
            roles: Some(roles.clone()),
        },
        operation(100 + index * 10),
    )
    .await
    .unwrap();
    propose(
        store,
        None,
        Actor::Join(verifier),
        Mutation::EnrolNode {
            node_id: voter.subject.node_id,
            previous_incarnation: None,
            name: format!("Control {index}"),
            inventory: canaverald::inventory(first.directory.path(), false)
                .await
                .unwrap(),
            mesh_public_key: format!("test-mesh-{index}"),
            enrolment_public_key: Some(public_key(&voter.leaf_key)),
            endpoints: vec![],
        },
        operation(101 + index * 10),
    )
    .await
    .unwrap();
    let activated = propose(
        store,
        None,
        Actor::Node(first.subject.actor()),
        Mutation::ActivateNode {
            node: voter.subject.actor(),
            certificate_fingerprint: format!("test-fingerprint-{index}"),
            certificate_issuer: ControlCaIssuer {
                node_id: first.subject.node_id,
                ca_fingerprint: first.ca.certificate.fingerprint().into(),
            },
            control_ca: None,
        },
        operation(102 + index * 10),
    )
    .await
    .unwrap();
    let Applied::Resource(Resource::Node(current)) = activated else {
        panic!("activation did not return the enrolled node");
    };
    let outcome = store
        .propose(Command::V2(CommandV2 {
            actor: operator,
            at: now(),
            operation: operation(103 + index * 10),
            if_match: Some(current.version),
            mutation: Mutation::ConfigureNode {
                node: voter.subject.actor(),
                name: None,
                budgets: None,
                tenancy: None,
                roles: Some(NodeRoles {
                    control: true,
                    ..roles
                }),
            },
        }))
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        Outcome::V1(Applied::Resource(Resource::Node(_)))
    ));
}

async fn commit_membership(
    store: &SqliteStore,
    change: MembershipChange,
    sequence: u128,
    voters: &[TestVoter],
) {
    let id = Uuid::from_u128(sequence);
    let mut revision = store.view().await.unwrap().committed.revision.unwrap();
    store
        .prepare_membership(MembershipIntent {
            operation_id: id,
            expected_revision: revision,
            change,
        })
        .await
        .unwrap();
    loop {
        match store.apply_membership(id, revision).await {
            Ok(_) => return,
            Err(MembershipError::CheckpointRequired(position)) => {
                let evidence = store.committed_trust_evidence(position).await.unwrap();
                let message = evidence
                    .checkpoint_bytes(evidence.predecessor_digest())
                    .unwrap();
                let previous = evidence.predecessor.as_ref().unwrap();
                assert_eq!(previous.voter_sets.len(), 1);
                let signatures = voters
                    .iter()
                    .filter(|voter| previous.voter_sets[0].contains(&voter.subject.node_id))
                    .map(|voter| {
                        (
                            voter.subject.node_id,
                            key_from_base64(&voter.ca.private_key)
                                .unwrap()
                                .sign(&message)
                                .unwrap(),
                        )
                    })
                    .collect();
                store
                    .archive_trust_checkpoint(TrustCheckpointArchive {
                        position,
                        signatures,
                    })
                    .await
                    .unwrap();
                revision = store.view().await.unwrap().committed.revision.unwrap();
            }
            Err(error) => panic!("seed {SEED}: membership did not commit: {error:?}"),
        }
    }
}

async fn three_fixed_voters() -> (
    Vec<TestVoter>,
    Vec<Arc<SqliteStore>>,
    MemoryNetwork,
    Heartbeat,
) {
    let (voters, stores, network, heartbeat, _) =
        three_fixed_voters_with_clock(Arc::new(TokioClock), tempfile::tempdir).await;
    (voters, stores, network, heartbeat)
}

async fn three_fixed_voters_with_clock(
    clock: Arc<dyn Clock>,
    directory: impl Fn() -> std::io::Result<tempfile::TempDir>,
) -> (
    Vec<TestVoter>,
    Vec<Arc<SqliteStore>>,
    MemoryNetwork,
    Heartbeat,
    Actor,
) {
    let voters = vec![
        TestVoter::new(78, directory().unwrap()).await,
        TestVoter::new(79, directory().unwrap()).await,
        TestVoter::new(80, directory().unwrap()).await,
    ];
    eprintln!("renewal Raft transport seed {SEED}");
    let network = MemoryNetwork::new(SEED, clock);
    let first = &voters[0];
    let disabled = OrdinaryRenewal::Disabled;
    let (purged, mut purged_through) = tokio::sync::watch::channel(0);
    let mut bootstrap = first.options(&network, first, disabled).await;
    bootstrap.gate = Arc::new(BootstrapPurge(purged));
    let leader = SqliteStore::create_replicated(
        first.path(),
        StartupOptions {
            identity: OpenOptions {
                installation_id: Some(first.subject.installation_id),
                node_id: Some(first.subject.node_id),
            },
            compaction: CompactionOptions {
                entries: None,
                bytes: Some(1),
                retained_entries: 0,
            },
        },
        bootstrap,
    )
    .await
    .unwrap();
    let operator = tests::bootstrap_operator(&leader, first.directory.path()).await;
    propose(
        &leader,
        None,
        Actor::Node(first.subject.actor()),
        Mutation::PublishControlCa {
            node: first.subject.actor(),
            ca: first.ca.certificate.clone(),
            enrolment_public_key: Some(public_key(&first.leaf_key)),
        },
        operation(105),
    )
    .await
    .unwrap();
    for (index, voter) in voters.iter().enumerate().skip(1) {
        enrol_voter(&leader, operator, first, voter, index as u128).await;
        commit_membership(
            &leader,
            MembershipChange::AddLearner {
                peer: voter.peer(),
                ca: voter.ca.certificate.clone(),
                endpoints: vec![voter.address()],
                leaf_spki: Some(voter.leaf_key.subject_public_key_info()),
            },
            200 + index as u128,
            &voters,
        )
        .await;
        commit_membership(
            &leader,
            MembershipChange::UpdateEndpoints {
                identity: voter.peer().identity,
                endpoints: ControlEndpoints {
                    replication: vec![],
                    enrolment: vec![voter.address()],
                    api: Some(voter.address()),
                },
                leaf_spki: None,
            },
            210 + index as u128,
            &voters,
        )
        .await;
    }
    let through = leader.leader_barrier().await.unwrap().through.index;
    // Wait for durable purge so an empty learner must install the snapshot.
    tokio::time::timeout(
        Duration::from_secs(30),
        purged_through.wait_for(|purged| *purged >= through),
    )
    .await
    .unwrap_or_else(|_| panic!("seed {SEED}: log through {through} was not purged"))
    .unwrap();
    let mut stores = Vec::new();
    for voter in &voters[1..] {
        let learner = SqliteStore::create_replicated_learner(
            voter.path(),
            StoreMarker {
                installation_id: voter.subject.installation_id,
                node_id: voter.subject.node_id,
                epoch: 1,
            },
            voter.options(&network, first, disabled).await,
        )
        .await
        .unwrap();
        wait_snapshot(&learner, through).await;
        stores.push(learner);
    }
    // Keep the installed learner snapshots older than the promoted roster.
    let marker = leader.marker();
    leader.shutdown().await.unwrap();
    let leader = SqliteStore::open_replicated(
        first.path(),
        marker,
        first.options(&network, first, disabled).await,
    )
    .await
    .unwrap();
    stores.insert(0, leader);
    let revision = stores[0].view().await.unwrap().committed.revision.unwrap();
    wait_applied(&stores, revision.index).await;
    let target: BTreeSet<_> = voters.iter().map(|voter| voter.subject.node_id).collect();
    commit_membership(
        &stores[0],
        MembershipChange::Transition {
            voters: target,
            departing: Default::default(),
        },
        205,
        &voters,
    )
    .await;
    let checkpoint = control_proof::current(&stores[0]).await.unwrap();
    wait_applied(&stores, checkpoint.position.index).await;
    let heartbeat = heartbeat_for(first.subject, &checkpoint);
    let markers = stores.iter().map(SqliteStore::marker).collect::<Vec<_>>();
    for store in stores {
        store.shutdown().await.unwrap();
    }
    let mut fixed = Vec::new();
    for (marker, voter) in markers.into_iter().zip(&voters) {
        fixed.push(
            SqliteStore::open_replicated(
                voter.path(),
                marker,
                voter
                    .options(&network, first, OrdinaryRenewal::FixedEpoch)
                    .await,
            )
            .await
            .unwrap(),
        );
    }
    for learner in &fixed[1..] {
        let snapshot = learner.health().await.unwrap().snapshot_last_index.unwrap();
        assert!(
            snapshot < checkpoint.position.index,
            "seed {SEED}: learner lost its pre-promotion snapshot"
        );
    }
    let mut fixed: Vec<_> = fixed.into_iter().map(Arc::new).collect();
    let leader = elected(&voters, &fixed, None).await;
    let lagging = (leader + 1) % voters.len();
    let lagging_id = voters[lagging].subject.node_id;
    for voter in voters
        .iter()
        .filter(|voter| voter.subject.node_id != lagging_id)
    {
        network.cut(voter.subject.node_id, lagging_id, true);
        network.cut(lagging_id, voter.subject.node_id, true);
    }
    admit_heartbeat(&fixed[leader], first.subject, heartbeat).await;
    let through = fixed[leader].leader_barrier().await.unwrap().through.index;
    assert!(fixed[lagging].health().await.unwrap().last_applied.unwrap() < through);
    let old = Arc::try_unwrap(fixed.remove(lagging)).ok().unwrap();
    let marker = old.marker();
    old.shutdown().await.unwrap();
    let learner = &voters[lagging];
    fixed.insert(
        lagging,
        Arc::new(
            SqliteStore::open_replicated(
                learner.path(),
                marker,
                learner
                    .options(&network, first, OrdinaryRenewal::FixedEpoch)
                    .await,
            )
            .await
            .unwrap(),
        ),
    );
    wait_applied(std::slice::from_ref(&*fixed[lagging]), through).await;
    (voters, fixed, network, heartbeat, operator)
}

async fn wait_snapshot(store: &SqliteStore, index: u64) {
    let result = tokio::time::timeout(Duration::from_secs(30), async {
        let mut poll = tokio::time::interval(Duration::from_millis(20));
        loop {
            poll.tick().await;
            if store
                .health()
                .await
                .unwrap()
                .snapshot_last_index
                .is_some_and(|last| last >= index)
            {
                return;
            }
        }
    })
    .await;
    if result.is_err() {
        panic!(
            "seed {SEED}: node {} has no snapshot through {index}: {:?}",
            store.identity().node_id,
            store.health().await.unwrap()
        );
    }
}

async fn wait_applied(stores: &[SqliteStore], index: u64) {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let mut poll = tokio::time::interval(Duration::from_millis(20));
        loop {
            poll.tick().await;
            let mut all_applied = true;
            for store in stores {
                all_applied &= store
                    .health()
                    .await
                    .unwrap()
                    .last_applied
                    .is_some_and(|last| last >= index);
            }
            if all_applied {
                return;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("seed {SEED}: controls did not apply through {index}"));
}

async fn assert_follower_refuses(
    voters: &[TestVoter],
    follower: &SqliteStore,
    leader: (Uuid, SocketAddr),
    follower_index: usize,
    endpoint: SocketAddr,
    heartbeat: Heartbeat,
) {
    let cutoff = follower.renewal_cutoff().await.unwrap();
    let reply = heartbeat_exchange(
        endpoint,
        &voters[follower_index].ca.certificate,
        &voters[0],
        heartbeat,
        None,
    )
    .await;
    let Reply::RenewalRefused {
        reason: renewal::Refused::NotLeader,
        leader: Some(hint),
        ..
    } = reply
    else {
        panic!("seed {SEED}: follower did not return a leader hint");
    };
    assert_eq!((hint.id, hint.address), leader);
    assert_eq!(follower.renewal_cutoff().await.unwrap(), cutoff);
}

#[tokio::test]
async fn follower_and_deposed_leader_refuse_and_successor_keeps_send_stamp() {
    let _cluster = CLUSTER.lock().await;
    let (mut voters, stores, network, heartbeat) = three_fixed_voters().await;
    let old = elected(&voters, &stores, None).await;
    let checkpoint = control_proof::current(&stores[old]).await.unwrap();
    let client = voters[0].subject;
    let endpoints = voters.iter().map(TestVoter::address).collect::<Vec<_>>();
    let follower = (old + 1) % voters.len();
    let mut servers = vec![voters[follower].serve(stores[follower].clone())];
    assert_follower_refuses(
        &voters,
        &stores[follower],
        (voters[old].subject.node_id, endpoints[old]),
        follower,
        endpoints[follower],
        heartbeat,
    )
    .await;
    servers.push(voters[old].serve(stores[old].clone()));
    let before = verified_grant(
        propose_over_mtls(&voters, old, endpoints[old], heartbeat, None).await,
        &checkpoint,
    );
    let old_authority = stores[old].leader_command_authority().await.unwrap();
    let stored = stores[old]
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::LeaseAdmission {
                execution_generation: heartbeat.execution.generation,
            },
        })
        .await
        .unwrap()
        .unwrap();
    let View::LeaseAdmission(Some(admission)) = stored.value else {
        panic!("seed {SEED}: missing applied admission");
    };
    let roster = canaverald::control_renewal::roster_from_verified_checkpoint(&checkpoint).unwrap();
    let command = renewal::prepare(heartbeat, &roster, admission, old_authority).unwrap();
    let old_receipt = stores[old]
        .lookup_renewal_confirmation(old_authority.term, &command)
        .await
        .unwrap();
    let mut stream =
        heartbeat_connection(endpoints[old], &voters[old].ca.certificate, &voters[0]).await;
    let old_id = voters[old].subject.node_id;
    for (index, voter) in voters.iter().enumerate() {
        if index != old {
            network.cut(old_id, voter.subject.node_id, true);
            network.cut(voter.subject.node_id, old_id, true);
        }
    }
    let new = elected(&voters, &stores, Some(old)).await;
    assert!(stores[old]
        .sign_renewal(&old_receipt, |_, _| {
            panic!("seed {SEED}: deposed replica reached the signer");
        })
        .await
        .is_err());
    let former = &voters[old].ca;
    let request = STANDARD.encode(Message::Request(heartbeat).encode().unwrap());
    let previous = Some(renewal::Attempt::new(before.renewal.term, true));
    // The isolated leader cannot emit a grant even to an already connected host.
    if write_frame(
        &mut stream,
        &Request::Heartbeat {
            envelope: request.clone(),
            attempt: previous,
        },
        REQUEST_LIMIT,
    )
    .await
    .is_ok()
    {
        let reply =
            tokio::time::timeout(DEADLINE, read_frame::<Reply>(&mut stream, REPLY_LIMIT)).await;
        if let Ok(Ok(reply)) = reply {
            assert!(matches!(
                reply,
                Reply::Rejected {
                    code: ErrorCode::Unavailable
                } | Reply::RenewalRefused {
                    reason: renewal::Refused::Unavailable,
                    leader: None,
                    ..
                }
            ));
        }
    }
    let refused = renewal::answer(
        &stores[old],
        (
            OrdinaryRenewal::FixedEpoch,
            &Arc::new(renewal::Lane::new(OrdinaryRenewal::FixedEpoch)),
        ),
        Some(&checkpoint),
        client,
        (&former.certificate, &former.private_key),
        &request,
        previous,
    )
    .await;
    assert!(matches!(
        refused,
        Reply::RenewalRefused {
            reason: renewal::Refused::Unavailable,
            leader: None,
            ..
        }
    ));
    if new != follower {
        servers.push(voters[new].serve(stores[new].clone()));
    }
    let stale = heartbeat_exchange(
        endpoints[new],
        &voters[new].ca.certificate,
        &voters[0],
        heartbeat,
        Some(renewal::Attempt::new(old_authority.term, false)),
    )
    .await;
    assert!(matches!(
        stale,
        Reply::RenewalRefused {
            reason: renewal::Refused::Unavailable,
            leader: None,
            ..
        }
    ));
    let after = verified_grant(
        propose_over_mtls(
            &voters,
            new,
            endpoints[new],
            heartbeat,
            Some(before.renewal.term),
        )
        .await,
        &checkpoint,
    );
    assert_eq!(before.heartbeat, heartbeat);
    assert_eq!(after.heartbeat, heartbeat);
    assert_eq!(before.required_revocation, after.required_revocation);
    assert!(after.renewal.term > before.renewal.term);
    assert!(after.renewal.index > before.renewal.index);
    assert_eq!(after.issuer, voters[new].subject.node_id);
    for (stop, server) in servers {
        stop.send(()).unwrap();
        server.await.unwrap();
    }
    for store in stores {
        Arc::try_unwrap(store)
            .ok()
            .unwrap()
            .shutdown()
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn disabled_voter_applies_renewal_and_refuses_heartbeat_authority() {
    let _cluster = CLUSTER.lock().await;
    let (mut voters, mut stores, network, heartbeat) = three_fixed_voters().await;
    let leader = elected(&voters, &stores, None).await;
    let disabled = (leader + 1) % voters.len();
    let old = Arc::try_unwrap(stores.remove(disabled)).ok().unwrap();
    let marker = old.marker();
    old.shutdown().await.unwrap();
    let store = SqliteStore::open_replicated(
        voters[disabled].path(),
        marker,
        voters[disabled]
            .options(&network, &voters[0], OrdinaryRenewal::Disabled)
            .await,
    )
    .await
    .unwrap();
    stores.insert(disabled, Arc::new(store));
    let endpoints = voters.iter().map(TestVoter::address).collect::<Vec<_>>();
    let (stop_disabled, disabled_server) =
        voters[disabled].serve_with(stores[disabled].clone(), OrdinaryRenewal::Disabled);
    let (stop_leader, leader_server) = voters[leader].serve(stores[leader].clone());
    let checkpoint = control_proof::current(&stores[leader]).await.unwrap();
    let grant = verified_grant(
        propose_over_mtls(&voters, leader, endpoints[leader], heartbeat, None).await,
        &checkpoint,
    );
    wait_applied(
        std::slice::from_ref(&*stores[disabled]),
        grant.renewal.index,
    )
    .await;
    assert_eq!(
        stores[disabled]
            .renewal_cutoff()
            .await
            .unwrap()
            .unwrap()
            .through
            .index,
        grant.renewal.index
    );
    for attempt in [None, Some(renewal::Attempt::new(grant.renewal.term, true))] {
        assert!(matches!(
            heartbeat_exchange(
                endpoints[disabled],
                &voters[disabled].ca.certificate,
                &voters[0],
                heartbeat,
                attempt
            )
            .await,
            Reply::RenewalRefused {
                reason: renewal::Refused::Disabled,
                leader: None,
                ..
            }
        ));
    }
    stop_disabled.send(()).unwrap();
    stop_leader.send(()).unwrap();
    disabled_server.await.unwrap();
    leader_server.await.unwrap();
    for store in stores {
        Arc::try_unwrap(store)
            .ok()
            .unwrap()
            .shutdown()
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn delayed_quorum_does_not_drop_mtls_renewals_or_release_the_active_writer() {
    const HOST_BUDGET: Duration = Duration::from_millis(1583);
    let _cluster = CLUSTER.lock().await;
    let delay = Arc::new(FollowerDelay::default());
    // Measure the injected quorum delay independently of shared runner disk
    // latency. Keep real SQLite files, Raft replication and mTLS. The other
    // voter tests (including restart and replay) use the default filesystem.
    let (mut voters, stores, network, _, operator) =
        three_fixed_voters_with_clock(delay.clone(), || {
            #[cfg(target_os = "linux")]
            if let Ok(directory) = tempfile::tempdir_in("/dev/shm") {
                return Ok(directory);
            }
            tempfile::tempdir()
        })
        .await;
    let leader = elected(&voters, &stores, None).await;
    let leader_id = voters[leader].subject.node_id;
    let follower = voters[(leader + 1) % voters.len()].subject.node_id;
    let offline = voters[(leader + 2) % voters.len()].subject.node_id;
    let store = &stores[leader];
    let checkpoint = Arc::new(control_proof::current(store).await.unwrap());
    let authority = &voters[0].ca;
    let mut hosts = enrol_renewal_hosts(
        store,
        operator,
        authority,
        voters[leader].directory.path(),
        &checkpoint,
        18,
    )
    .await;
    let mut lane = renewal::Lane::new(OrdinaryRenewal::FixedEpoch);
    let fault = network.clone();
    let first = std::sync::atomic::AtomicBool::new(true);
    lane.before_write = Some(Arc::new(move || {
        if first.swap(false, std::sync::atomic::Ordering::AcqRel) {
            fault
                .fault_next(follower, leader_id, FaultAction::Delay(HELD_FRAME))
                .unwrap();
        }
    }));
    let lane = Arc::new(lane);
    let listener = voters[leader].listener.take().unwrap();
    let endpoint = listener.local_addr().unwrap();
    let (stop, server) = serve_renewal_listener(
        listener,
        store.clone(),
        voters[leader].directory.path().to_owned(),
        lane.clone(),
    );
    let certificate = &voters[leader].ca.certificate;
    let (first_key, first_issued, first_request) = hosts.pop().unwrap();
    let (next_key, next_issued, next_request) = hosts.pop().unwrap();
    let mut first = connect_heartbeat(endpoint, certificate, (&first_key, &first_issued)).await;
    let mut streams = Vec::new();
    for (key, issued, heartbeat) in &hosts {
        let stream = connect_heartbeat(endpoint, certificate, (key, issued)).await;
        streams.push((stream, *heartbeat));
    }
    for node in [leader_id, follower] {
        network.cut(node, offline, true);
        network.cut(offline, node, true);
    }
    let term = store.leader_command_authority().await.unwrap().term;
    send_heartbeat(
        &mut first,
        first_request,
        Some(renewal::Attempt::with_budget(
            term,
            false,
            HOST_BUDGET - Duration::from_millis(75),
        )),
    )
    .await;
    tokio::time::timeout(HOST_BUDGET, delay.entered.notified())
        .await
        .expect("seed 9077: renewal did not reach the follower needed for quorum");
    first.shutdown().await.unwrap();
    let closed = tokio::time::timeout(HOST_BUDGET, first.read(&mut [0]))
        .await
        .expect("seed 9077: disconnected client still owns the request");
    assert!(
        matches!(closed, Ok(0))
            || closed.is_err_and(|e| e.kind() == std::io::ErrorKind::UnexpectedEof)
    );
    drop(first);
    assert!(
        lane.writer_active(),
        "the quorum write still owns the renewal lane"
    );
    assert_eq!(lane.available(), 63);

    let mut requests = JoinSet::new();
    for (index, (mut stream, heartbeat)) in streams.into_iter().enumerate() {
        let checkpoint = checkpoint.clone();
        requests.spawn(async move {
            let budget = if index == 0 {
                Duration::from_millis(75)
            } else {
                HOST_BUDGET - Duration::from_millis(75)
            };
            let reply = tokio::time::timeout(HOST_BUDGET, async {
                send_heartbeat(
                    &mut stream,
                    heartbeat,
                    Some(renewal::Attempt::with_budget(term, false, budget)),
                )
                .await;
                read_frame::<Reply>(&mut stream, REPLY_LIMIT).await.unwrap()
            })
            .await
            .expect("seed 9077: host got neither grant nor refusal inside its budget");
            let granted = match reply {
                Reply::Renewal { .. } => {
                    assert_eq!(verified_grant(reply, &checkpoint).heartbeat, heartbeat);
                    true
                }
                Reply::RenewalRefused {
                    reason: renewal::Refused::Unavailable | renewal::Refused::Busy,
                    ..
                } => false,
                _ => panic!("seed 9077: host got a non-retryable response"),
            };
            (index, granted)
        });
    }
    // Keep the delayed frame held until one short-budget caller is explicitly
    // refused. The other callers may then be served or refused by their deadline.
    let mut answered = 0;
    while let Some(answer) = requests.join_next().await {
        let (index, granted) = answer.unwrap();
        if index == 0 {
            assert!(!granted);
            delay.release.notify_one();
        }
        answered += 1;
    }
    assert_eq!(answered, 16);
    let mut next = connect_heartbeat(endpoint, certificate, (&next_key, &next_issued)).await;
    let started = tokio::time::Instant::now();
    let mut drained = None;
    let granted = tokio::time::timeout(HOST_BUDGET, async {
        // A refusal can reach its caller while the store still owns the
        // writer. Observe its release inside the same recovery deadline.
        lane.drain().await;
        drained = Some(started.elapsed());
        assert_eq!(lane.available(), 64, "seed 9077: renewal slots still held");
        send_heartbeat(
            &mut next,
            next_request,
            Some(renewal::Attempt::with_budget(
                term,
                true,
                HOST_BUDGET - Duration::from_millis(75),
            )),
        )
        .await;
        read_frame::<Reply>(&mut next, REPLY_LIMIT).await.unwrap()
    })
    .await
    .unwrap_or_else(|_| panic!("seed {SEED}: renewal timed out, writer drained at {drained:?}"));
    if let Reply::RenewalRefused { reason, .. } = &granted {
        let elapsed = started.elapsed();
        let current = store.leader_command_authority().await.map(|a| a.term);
        panic!("seed {SEED}: {reason:?} after {elapsed:?}, sent term {term}, now {current:?}");
    }
    assert_eq!(verified_grant(granted, &checkpoint).heartbeat, next_request);
    stop.send(()).unwrap();
    server.await.unwrap();
    for store in stores {
        Arc::try_unwrap(store)
            .ok()
            .unwrap()
            .shutdown()
            .await
            .unwrap();
    }
}

async fn propose_over_mtls(
    voters: &[TestVoter],
    leader: usize,
    endpoint: SocketAddr,
    heartbeat: Heartbeat,
    previous_term: Option<u64>,
) -> Reply {
    let ca = &voters[leader].ca.certificate;
    let client = &voters[0];
    // A loaded leader can refuse the quorum write as busy or unavailable.
    // Like a host, retry the same heartbeat, marking the attempt as a retry
    // once a refusal no longer proves it stayed out of the store's queue.
    // Every other reply, grant or final refusal, goes back to the caller.
    let mut submitted = None;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let Reply::RenewalReady { term } =
                heartbeat_exchange(endpoint, ca, client, heartbeat, None).await
            else {
                panic!("seed {SEED}: missing local leader term");
            };
            assert!(previous_term.is_none_or(|previous| term > previous));
            let attempt = renewal::Attempt::new(term, submitted == Some(term));
            let reply = heartbeat_exchange(endpoint, ca, client, heartbeat, Some(attempt)).await;
            match reply {
                Reply::RenewalRefused {
                    reason: renewal::Refused::Busy,
                    ..
                } => {}
                Reply::RenewalRefused {
                    reason: renewal::Refused::Unavailable,
                    not_submitted,
                    ..
                } => {
                    if !not_submitted {
                        submitted = Some(term);
                    }
                }
                reply => return reply,
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("seed {SEED}: the leader stayed busy or unavailable"))
}

async fn heartbeat_exchange(
    endpoint: SocketAddr,
    ca: &PublicControlCa,
    client: &TestVoter,
    heartbeat: Heartbeat,
    attempt: Option<renewal::Attempt>,
) -> Reply {
    let mut stream = heartbeat_connection(endpoint, ca, client).await;
    send_heartbeat(&mut stream, heartbeat, attempt).await;
    tokio::time::timeout(DEADLINE, read_frame::<Reply>(&mut stream, REPLY_LIMIT))
        .await
        .unwrap()
        .unwrap()
}

pub(super) async fn send_heartbeat(
    stream: &mut tokio_rustls::client::TlsStream<TcpStream>,
    heartbeat: Heartbeat,
    attempt: Option<renewal::Attempt>,
) {
    write_frame(
        stream,
        &Request::Heartbeat {
            envelope: STANDARD.encode(Message::Request(heartbeat).encode().unwrap()),
            attempt,
        },
        REQUEST_LIMIT,
    )
    .await
    .unwrap();
}

async fn heartbeat_connection(
    endpoint: SocketAddr,
    root: &PublicControlCa,
    client: &TestVoter,
) -> tokio_rustls::client::TlsStream<TcpStream> {
    connect_heartbeat(endpoint, root, (&client.leaf_key, &client.issued)).await
}

pub(super) async fn connect_heartbeat(
    endpoint: SocketAddr,
    root: &PublicControlCa,
    identity: (&KeyPair, &Issued),
) -> tokio_rustls::client::TlsStream<TcpStream> {
    tokio::time::timeout(DEADLINE, async {
        loop {
            if let Ok(stream) =
                connect(&[endpoint], std::slice::from_ref(root), Some(identity)).await
            {
                return stream;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("seed 9077: renewal listener did not become ready")
}

async fn elected(
    voters: &[TestVoter],
    stores: &[Arc<SqliteStore>],
    excluded: Option<usize>,
) -> usize {
    let result = tokio::time::timeout(Duration::from_secs(45), async {
        let mut poll = tokio::time::interval(Duration::from_millis(20));
        loop {
            poll.tick().await;
            for (index, (voter, store)) in voters.iter().zip(stores).enumerate() {
                if Some(index) != excluded
                    && store.leader_command_authority().await.is_ok()
                    && store
                        .leader_barrier()
                        .await
                        .is_ok_and(|leader| leader.leader.node_id == voter.subject.node_id)
                {
                    return index;
                }
            }
        }
    })
    .await;
    if let Ok(index) = result {
        return index;
    }
    for (index, store) in stores.iter().enumerate() {
        let health = store.health().await.unwrap();
        let revision = store.view().await.map(|view| view.effective.revision);
        eprintln!(
            "seed {SEED}: voter {index}, running {}, applied {:?}, roster {revision:?}",
            health.raft_running, health.last_applied,
        );
    }
    panic!("seed {SEED}: no quorum-backed leader with {excluded:?} isolated");
}
