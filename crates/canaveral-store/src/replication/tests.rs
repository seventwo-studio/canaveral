use super::*;
mod tls_processes;
use crate::{
    tests::{bootstrap, edit, read_installation},
    CompactionOptions, OpenOptions, SqliteStore, StartupOptions,
};
use canaveral_domain::Store;
use openraft::{RaftLogReader, ServerState};
use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicBool, Ordering},
};

const TEST_TIMEOUT: Duration = Duration::from_secs(30);

struct Group {
    seed: u64,
    network: MemoryNetwork,
    directory: tempfile::TempDir,
    identities: Vec<PeerIdentity>,
    nodes: Vec<Option<SqliteStore>>,
    gates: Vec<Arc<TestGate>>,
}

#[derive(Default)]
struct TestGate {
    postpone_uniform: AtomicBool,
    postpone_campaign: AtomicBool,
    refuse_votes: AtomicBool,
    refuse_appends: AtomicBool,
    saw_command: AtomicBool,
}

impl ConsensusGate for TestGate {
    fn check<'a>(&'a self, request: GateRequest<'a>) -> Task<'a, GateDecision> {
        Box::pin(async move {
            if matches!(request, GateRequest::Campaign { .. })
                && self.postpone_campaign.load(Ordering::Acquire)
            {
                return GateDecision::Defer;
            }
            if matches!(request, GateRequest::Vote { .. })
                && self.refuse_votes.load(Ordering::Acquire)
            {
                return GateDecision::Refuse;
            }
            if let GateRequest::Append { entries, .. } = request {
                if entries.iter().any(|entry| entry.command.is_some()) {
                    self.saw_command.store(true, Ordering::Release);
                }
                if self.refuse_appends.load(Ordering::Acquire) {
                    return GateDecision::Refuse;
                }
                if self.postpone_uniform.load(Ordering::Acquire)
                    && entries
                        .iter()
                        .any(|entry| entry.voter_sets.is_some_and(|sets| sets.len() == 1))
                {
                    return GateDecision::Defer;
                }
            }
            GateDecision::Allow
        })
    }
}

impl Group {
    async fn start(seed: u64, count: usize) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let clock = Arc::new(TokioClock);
        let network = MemoryNetwork::new(seed, clock);
        let install = Uuid::from_u128(50_000 + u128::from(seed));
        let identities = (0..count)
            .map(|id| PeerIdentity {
                installation_id: install,
                node_id: Uuid::from_u128(100 + id as u128),
                epoch: 1,
                incarnation: 1,
            })
            .collect::<Vec<_>>();
        let mut group = Self {
            seed,
            network,
            directory,
            identities,
            nodes: (0..count).map(|_| None).collect(),
            gates: (0..count).map(|_| Arc::new(TestGate::default())).collect(),
        };
        let leader = group.id(0);
        let options = group.options(0);
        let bootstrap_options = StartupOptions {
            identity: OpenOptions::default(),
            compaction: CompactionOptions {
                entries: None,
                bytes: None,
                retained_entries: 0,
            },
        };
        let first = SqliteStore::create_replicated(group.path(0), bootstrap_options, options)
            .await
            .unwrap_or_else(|error| panic!("seed {seed}: bootstrap {error}"));
        bootstrap(&first).await;
        group.nodes[0] = Some(first);

        for index in 1..count {
            let identity = group.identities[index];
            let marker = StoreMarker {
                installation_id: install,
                node_id: identity.node_id,
                epoch: 1,
            };
            let learner = SqliteStore::create_replicated_learner(
                group.path(index),
                marker,
                group.options(index),
            )
            .await
            .unwrap_or_else(|error| panic!("seed {seed}: start learner {index}: {error}"));
            let rev = group
                .node(0)
                .view()
                .await
                .unwrap()
                .effective
                .revision
                .unwrap();
            let enrolled = group
                .node(0)
                .add_learner(group.peer(index), rev)
                .await
                .unwrap_or_else(|error| panic!("seed {seed}: add learner {index}: {error:?}"));
            group.nodes[index] = Some(learner);
            group.applied(index, enrolled.index).await;
        }
        let rev = group
            .node(0)
            .view()
            .await
            .unwrap()
            .effective
            .revision
            .unwrap();
        let target = group
            .identities
            .iter()
            .map(|identity| identity.node_id)
            .collect::<BTreeSet<_>>();
        let final_revision = group
            .node(0)
            .transition(vec![target.clone()], rev)
            .await
            .unwrap_or_else(|error| panic!("seed {seed}: promote learners: {error:?}"));
        for index in 0..count {
            group.applied(index, final_revision.index).await;
        }
        let mut reader = crate::raft::Backend(group.node(0).database.clone());
        let logs = reader.try_get_log_entries(..).await.unwrap();
        let configs = logs
            .iter()
            .filter_map(|entry| match &entry.payload {
                EntryPayload::Membership(membership) => Some(membership.get_joint_config()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            configs[configs.len() - 2].as_slice(),
            [BTreeSet::from([leader]), target.clone()],
            "seed {seed}"
        );
        assert_eq!(configs.last().unwrap().as_slice(), [target], "seed {seed}");
        assert_eq!(
            group
                .node(0)
                .transition(vec![BTreeSet::from([leader])], rev)
                .await,
            Err(MembershipError::StaleRevision),
            "seed {seed}"
        );
        group
    }

    fn id(&self, index: usize) -> Uuid {
        self.identities[index].node_id
    }

    fn peer(&self, index: usize) -> Peer {
        Peer {
            identity: self.identities[index],
            addresses: Vec::new(),
        }
    }

    fn marker(&self, index: usize) -> StoreMarker {
        let identity = self.identities[index];
        StoreMarker {
            installation_id: identity.installation_id,
            node_id: identity.node_id,
            epoch: identity.epoch,
        }
    }

    fn options(&self, index: usize) -> ReplicationOptions {
        let transport = self.network.attach(self.identities[index]).unwrap();
        let mut options = ReplicationOptions::new(transport);
        options.timing_seed = self.seed;
        options.gate = self.gates[index].clone();
        if index != 0 {
            options.seed_peers = vec![self.peer(0)];
        }
        options
    }

    fn path(&self, index: usize) -> std::path::PathBuf {
        let dir = self.directory.path().join(index.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("state.db")
    }

    fn node(&self, index: usize) -> &SqliteStore {
        self.nodes[index].as_ref().unwrap()
    }

    async fn stop(&mut self, index: usize) {
        self.nodes[index]
            .take()
            .unwrap()
            .shutdown()
            .await
            .unwrap_or_else(|error| panic!("seed {}: stop {index}: {error:?}", self.seed));
    }

    async fn restart(&mut self, index: usize) {
        let transport = {
            let seed = self.seed;
            tokio::time::timeout(TEST_TIMEOUT, async {
                loop {
                    if let Ok(transport) = self.network.attach(self.identities[index]) {
                        break transport;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("seed {seed}: transport did not close"))
        };
        let mut options = ReplicationOptions::new(transport);
        options.timing_seed = self.seed;
        options.gate = self.gates[index].clone();
        if index != 0 {
            options.seed_peers = vec![self.peer(0)];
        }
        self.nodes[index] = Some(
            SqliteStore::open_replicated(self.path(index), self.marker(index), options)
                .await
                .unwrap_or_else(|error| panic!("seed {}: restart {index}: {error}", self.seed)),
        );
    }

    async fn applied(&self, index: usize, position: u64) {
        self.node(index)
            .raft
            .wait(Some(TEST_TIMEOUT))
            .applied_index_at_least(Some(position), "replication test")
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "seed {}: applied {index} through {position}: {error}",
                    self.seed
                )
            });
    }

    async fn leader(&self, except: usize) -> usize {
        use std::{future::Future, pin::Pin};
        let waiters: Vec<Pin<Box<dyn Future<Output = usize> + '_>>> = self
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(index, store)| {
                let store = store.as_ref().filter(|_| index != except)?;
                let seed = self.seed;
                let future = async move {
                    store
                        .raft
                        .wait(Some(TEST_TIMEOUT))
                        .metrics(
                            |metrics| {
                                metrics.state == ServerState::Leader
                                    && metrics.last_applied.is_some_and(|applied| {
                                        applied.committed_leader_id().term() == metrics.current_term
                                    })
                            },
                            "replication election and committed first entry",
                        )
                        .await
                        .unwrap_or_else(|error| {
                            panic!("seed {seed}: election at {index}: {error}")
                        });
                    index
                };
                Some(Box::pin(future) as Pin<Box<dyn Future<Output = usize>>>)
            })
            .collect();
        futures_util::future::select_all(waiters).await.0
    }

    async fn converge(&self, leader: usize) {
        let position = self
            .node(leader)
            .health()
            .await
            .unwrap()
            .last_applied
            .unwrap();
        let mut canonical = None;
        for index in 0..self.nodes.len() {
            if self.nodes[index].is_none() {
                continue;
            }
            self.applied(index, position).await;
            let mut image = snapshot::build(&self.node(index).database)
                .await
                .unwrap_or_else(|error| panic!("seed {}: build {index}: {error}", self.seed));
            use std::io::Read;
            let mut bytes = Vec::new();
            image.snapshot.read_to_end(&mut bytes).unwrap();
            if let Some(first) = &canonical {
                assert!(
                    first == &bytes,
                    "seed {}: canonical snapshots differ at node {index}",
                    self.seed
                );
            } else {
                canonical = Some(bytes);
            }
        }
    }

    async fn close(mut self) {
        for index in 0..self.nodes.len() {
            if self.nodes[index].is_some() {
                self.stop(index).await;
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn elect_forward_and_restart_three() {
    let mut group = Group::start(1, 3).await;
    let first = group
        .node(1)
        .propose(edit(1))
        .await
        .expect("seed 1: forwarded write");
    assert_eq!(
        read_installation(group.node(2)).await,
        read_installation(group.node(0)).await,
        "seed 1: forwarded read"
    );
    group.stop(0).await;
    let leader = group.leader(0).await;
    let replay = group
        .node(leader)
        .propose(edit(1))
        .await
        .expect("seed 1: replay after election");
    assert_eq!(first, replay, "seed 1");
    group
        .node(leader)
        .propose(edit(2))
        .await
        .expect("seed 1: write after election");
    group.restart(0).await;
    group.converge(leader).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn five_nodes_recover_from_one_way_cut_and_lost_reply() {
    for seed in 11..27 {
        one_way_schedule(seed).await;
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "extended seeded partition soak"]
async fn seeded_replication_soak() {
    for seed in 100..164 {
        one_way_schedule(seed).await;
    }
}

async fn one_way_schedule(seed: u64) {
    use canaveral_domain::{Actor, Query, QueryKind, Subject};
    let mut group = Group::start(seed, 5).await;
    group
        .network
        .fault_next(group.id(0), group.id(1), FaultAction::DropProposalReply)
        .unwrap();
    assert_eq!(
        group.node(1).propose(edit(1)).await,
        Err(StoreError::Unavailable),
        "seed {seed}: reply should have been lost"
    );
    assert_eq!(
        group.network.pending_faults(group.id(0), group.id(1)),
        0,
        "seed {seed}"
    );
    let lost = group
        .node(0)
        .propose(edit(1))
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: replay {error:?}"));
    for node in 1..5 {
        group.network.cut(group.id(0), group.id(node), true);
    }
    let read = group.node(0).read(Query {
        actor: Actor::Internal,
        at: 10,
        kind: QueryKind::Get(Subject::Installation),
    });
    let propose = group.node(0).propose(edit(2));
    let (read, propose) = tokio::join!(read, propose);
    assert_eq!(
        read,
        Err(StoreError::Unavailable),
        "seed {seed}: stale leader read"
    );
    assert_eq!(
        propose,
        Err(StoreError::Unavailable),
        "seed {seed}: stale leader write"
    );
    let new_leader = group.leader(0).await;
    assert_eq!(
        group.node(new_leader).propose(edit(1)).await.unwrap(),
        lost,
        "seed {seed}: receipt changed"
    );

    // Briefly flap a second directional link, then restart its receiver.
    let lagging = (1..5).find(|node| *node != new_leader).unwrap();
    group
        .network
        .cut(group.id(new_leader), group.id(lagging), true);
    group
        .node(new_leader)
        .propose(edit(2))
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: write while follower cut: {error:?}"));
    group
        .network
        .cut(group.id(new_leader), group.id(lagging), false);
    group
        .network
        .fault_next(
            group.id(lagging),
            group.id(new_leader),
            FaultAction::DropAppendReply,
        )
        .unwrap();
    let applied = group
        .node(new_leader)
        .health()
        .await
        .unwrap()
        .last_applied
        .unwrap();
    group.applied(lagging, applied).await;
    group.stop(lagging).await;
    group.restart(lagging).await;
    for node in 1..5 {
        group.network.cut(group.id(0), group.id(node), false);
    }
    group.converge(new_leader).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn lagging_member_restarts_cut_snapshot_stream() {
    let seed = 41;
    let group = Group::start(seed, 3).await;
    let leader = group.node(0);
    group.network.cut(group.id(0), group.id(2), true);
    for seq in 1..=12 {
        leader
            .propose(edit(seq))
            .await
            .unwrap_or_else(|error| panic!("seed {seed}: proposal {seq}: {error:?}"));
    }
    // At least two chunks must reach the stream so the cut happens after
    // the receiver has staged bytes in its private file.
    write_inventory(leader, group.id(0), 3, 32 * 1024, 20, seed).await;
    let end = leader.health().await.unwrap().last_applied.unwrap();
    leader.raft.trigger().snapshot().await.unwrap();
    leader
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| metrics.purged.is_some_and(|id| id.index >= end),
            "purged through intended snapshot",
        )
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: snapshot compaction {error}"));
    group
        .network
        .fault_next(group.id(0), group.id(2), FaultAction::CutSnapshot)
        .unwrap();
    group.network.cut(group.id(0), group.id(2), false);
    group.applied(2, end).await;
    assert_eq!(
        group.network.pending_faults(group.id(0), group.id(2)),
        0,
        "seed {seed}: snapshot fault was not reached"
    );
    assert_eq!(
        group.node(2).health().await.unwrap().snapshot_last_index,
        Some(end),
        "seed {seed}: learner did not install the snapshot"
    );
    group.converge(0).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn resume_joint_configuration_after_leader_restart() {
    let seed = 81;
    let mut group = Group::start(seed, 3).await;
    let voters = BTreeSet::from([group.id(0), group.id(1)]);
    let rev = group
        .node(0)
        .view()
        .await
        .unwrap()
        .effective
        .revision
        .unwrap();
    group.gates[0]
        .postpone_uniform
        .store(true, Ordering::Release);
    assert_eq!(
        group.node(0).transition(vec![voters.clone()], rev).await,
        Err(MembershipError::Unavailable),
        "seed {seed}: uniform entry should defer"
    );
    let joint = group.node(0).view().await.unwrap().committed;
    assert_eq!(joint.voter_sets.len(), 2, "seed {seed}");
    let revision = joint.revision.unwrap();
    group.applied(1, revision.index).await;
    group.applied(2, revision.index).await;
    group.gates[2]
        .postpone_campaign
        .store(true, Ordering::Release);
    group.stop(0).await;
    group.gates[0]
        .postpone_uniform
        .store(false, Ordering::Release);
    group.restart(0).await;
    let leader = group.leader(2).await;
    let completed = group
        .node(leader)
        .transition(vec![voters.clone()], revision)
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: resume membership: {error:?}"));
    let cfg = group.node(leader).view().await.unwrap();
    assert_eq!(cfg.committed.voter_sets, vec![voters], "seed {seed}");
    assert!(
        !cfg.effective.learners.contains_key(&group.id(2)),
        "seed {seed}"
    );
    let mut reader = crate::raft::Backend(group.node(leader).database.clone());
    let resumed = reader
        .try_get_log_entries(revision.index + 1..=completed.index)
        .await
        .unwrap();
    assert_eq!(
        resumed
            .iter()
            .filter(|entry| matches!(entry.payload, EntryPayload::Membership(_)))
            .count(),
        1,
        "seed {seed}: resumed transition must only append the final configuration"
    );
    // A leader may finish its committed removal before the removed node applies it.
    group.stop(2).await;
    group.converge(leader).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn frame_and_membership_identity_are_checked_before_dispatch() {
    let seed = 23;
    let group = Group::start(seed, 3).await;
    let lane = group.node(0).replication.as_ref().unwrap();
    let sender = group.identities[1];
    let wrong = [
        PeerIdentity {
            incarnation: 2,
            ..sender
        },
        PeerIdentity { epoch: 2, ..sender },
        PeerIdentity {
            installation_id: Uuid::nil(),
            ..sender
        },
        PeerIdentity {
            node_id: Uuid::nil(),
            ..sender
        },
    ];
    let wrong_destinations = [
        PeerIdentity {
            incarnation: 2,
            ..lane.local
        },
        PeerIdentity {
            epoch: 2,
            ..lane.local
        },
        PeerIdentity {
            installation_id: Uuid::nil(),
            ..lane.local
        },
        PeerIdentity {
            node_id: Uuid::nil(),
            ..lane.local
        },
    ];
    for peer in wrong {
        let frame = wire::Envelope::encode_request(1, peer, lane.local, Request::Barrier).unwrap();
        assert_eq!(
            wire::Envelope::parse(&frame)
                .unwrap()
                .check(sender, lane.local)
                .unwrap_err()
                .to_string(),
            REFUSED,
            "seed {seed}"
        );
        assert_eq!(
            lane.authorize(peer).await.unwrap_err().to_string(),
            REFUSED,
            "seed {seed}"
        );
    }
    for destination in wrong_destinations {
        let frame =
            wire::Envelope::encode_request(1, sender, destination, Request::Barrier).unwrap();
        assert_eq!(
            wire::Envelope::parse(&frame)
                .unwrap()
                .check(sender, lane.local)
                .unwrap_err()
                .to_string(),
            REFUSED,
            "seed {seed}"
        );
    }
    let node = lane.node().unwrap();
    let before = node
        .with_raft_state(|state| *state.vote_ref())
        .await
        .unwrap();
    let high_vote = Vote::new(1_000, Uuid::nil());
    let request = VoteRequest {
        vote: high_vote,
        last_log_id: None,
        leadership_transfer_from: None,
    };
    let result = lane
        .dispatch(
            sender,
            Request::Vote {
                request,
                pre_vote: false,
            },
            &mut None,
        )
        .await;
    assert_eq!(
        result.err().unwrap().to_string(),
        REFUSED,
        "seed {seed}: impersonated candidate"
    );
    assert_eq!(
        node.with_raft_state(|state| *state.vote_ref())
            .await
            .unwrap(),
        before,
        "seed {seed}: unauthorized vote changed state"
    );
    group.converge(0).await;
    group.close().await;
}

async fn write_inventory(
    store: &SqliteStore,
    node_id: Uuid,
    count: u64,
    size: usize,
    base: u64,
    seed: u64,
) {
    use canaveral_domain::{
        Actor, Applied, CommandV1, HostPlatform, Mutation, NodeInventory, Resource,
    };
    let label = (size > 0).then(|| "x".repeat(size));
    for seq in 1..=count {
        let reported_at = base + seq;
        let command = Command::V1(CommandV1 {
            actor: Actor::Internal,
            at: 10,
            operation: None,
            if_match: None,
            mutation: Mutation::ReportInventory {
                node_id,
                inventory: NodeInventory {
                    platform: HostPlatform::Linux,
                    architecture: "aarch64".into(),
                    logical_cpus: 1,
                    memory_bytes: 4096,
                    reported_at,
                    disk: None,
                    os_name: label.clone(),
                    os_version: None,
                    virtualisation: None,
                    health: None,
                },
            },
        });
        assert!(
            matches!(
                store.propose(command).await,
                Ok(Outcome::V1(Applied::Resource(Resource::Node(_))))
            ),
            "seed {seed}: inventory write {seq}"
        );
    }
}

#[tokio::test]
#[ignore = "local durable replication measurement"]
async fn measure_three_memory_nodes() {
    let seed = 91;
    let mut group = Group::start(seed, 3).await;
    let start = std::time::Instant::now();
    write_inventory(group.node(0), group.id(0), 1_000, 0, 20, seed).await;
    let index = group.node(0).health().await.unwrap().last_applied.unwrap();
    group.applied(1, index).await;
    group.applied(2, index).await;
    println!(
        "seed {seed}: 1000 writes to three memory replicas {:?}",
        start.elapsed()
    );
    let election = std::time::Instant::now();
    group.stop(0).await;
    let leader = group.leader(0).await;
    println!("seed {seed}: memory re-election {:?}", election.elapsed());
    group.restart(0).await;
    group.converge(leader).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn authenticated_leader_is_gated_and_failed_preflight_cannot_change_vote() {
    let seed = 28;
    let group = Group::start(seed, 3).await;
    group
        .node(0)
        .propose(edit(1))
        .await
        .expect("seed 28: fixture command");
    let gate = &group.gates[1];
    let follower = group.node(1);
    let source = group.identities[0];
    let lane = follower.replication.as_ref().unwrap();
    let node = lane.node().unwrap();
    let original = node
        .with_raft_state(|state| *state.vote_ref())
        .await
        .unwrap();
    let mut incoming = None;
    gate.refuse_votes.store(true, Ordering::Release);
    let candidate = VoteRequest {
        vote: Vote::new(900, source.node_id),
        last_log_id: None,
        leadership_transfer_from: None,
    };
    for pre_vote in [true, false] {
        let reply = lane
            .dispatch(
                source,
                Request::Vote {
                    request: candidate.clone(),
                    pre_vote,
                },
                &mut incoming,
            )
            .await;
        assert_eq!(
            reply.err().unwrap().to_string(),
            "consensus gate refused",
            "seed {seed}"
        );
    }
    let mut reader = crate::raft::Backend(group.node(0).database.clone());
    let last = reader.try_get_log_entries(..).await.unwrap().pop().unwrap();
    gate.saw_command.store(false, Ordering::Release);
    gate.refuse_appends.store(true, Ordering::Release);
    let vote = Vote::new_committed(900, source.node_id);
    let append = AppendEntriesRequest {
        vote,
        prev_log_id: None,
        entries: vec![last],
        leader_commit: None,
    };
    let reply = lane
        .dispatch(source, Request::Append(append), &mut incoming)
        .await;
    assert_eq!(
        reply.err().unwrap().to_string(),
        "consensus gate refused",
        "seed {seed}"
    );
    assert!(
        gate.saw_command.load(Ordering::Acquire),
        "seed {seed}: gate did not see append entries"
    );
    let image = snapshot::build(&group.node(0).database).await.unwrap();
    let too_large = Request::SnapshotBegin {
        vote,
        meta: image.meta.clone(),
        size: SnapshotLimits::default().total_bytes + 1,
    };
    assert!(
        lane.dispatch(source, too_large, &mut incoming)
            .await
            .is_err(),
        "seed {seed}: accepted excessive total"
    );
    assert!(
        incoming.is_none(),
        "seed {seed}: excessive total opened a receive file"
    );
    let start = Request::SnapshotBegin {
        vote,
        meta: image.meta,
        size: 8,
    };
    assert!(
        lane.dispatch(source, start, &mut incoming).await.is_ok(),
        "seed {seed}"
    );
    let bogus = Request::SnapshotChunk {
        offset: 0,
        bytes: b"bad file".to_vec(),
    };
    assert!(
        lane.dispatch(source, bogus, &mut incoming).await.is_ok(),
        "seed {seed}"
    );
    assert!(
        lane.dispatch(source, Request::SnapshotFinish, &mut incoming)
            .await
            .is_err(),
        "seed {seed}: malformed snapshot reached Raft"
    );
    assert_eq!(
        node.with_raft_state(|state| *state.vote_ref())
            .await
            .unwrap(),
        original,
        "seed {seed}: rejected RPC advanced vote"
    );

    gate.refuse_appends.store(false, Ordering::Release);
    gate.refuse_votes.store(false, Ordering::Release);
    group.converge(0).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn local_campaign_can_defer_bootstrap() {
    let seed = 29;
    let clock = Arc::new(TokioClock);
    let network = MemoryNetwork::new(seed, clock);
    let identity = PeerIdentity {
        installation_id: Uuid::from_u128(29),
        node_id: Uuid::from_u128(30),
        incarnation: 1,
        epoch: 1,
    };
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.db");
    let transport = network.attach(identity).unwrap();
    let mut options = ReplicationOptions::new(transport.clone());
    let gate = Arc::new(TestGate::default());
    gate.postpone_campaign.store(true, Ordering::Release);
    options.gate = gate;
    assert_eq!(
        SqliteStore::create_replicated(&db, OpenOptions::default(), options)
            .await
            .err(),
        Some(crate::OpenError::RaftStartup),
        "seed {seed}"
    );
    let marker = StoreMarker {
        installation_id: identity.installation_id,
        node_id: identity.node_id,
        epoch: identity.epoch,
    };
    assert_eq!(
        SqliteStore::open(&db, marker).await.err(),
        Some(crate::OpenError::BootstrapPending),
        "seed {seed}: denied candidacy still initialized membership"
    );
    let store = SqliteStore::create_replicated(
        &db,
        OpenOptions::default(),
        ReplicationOptions::new(transport),
    )
    .await
    .unwrap();
    assert_eq!(
        store.marker(),
        marker,
        "seed {seed}: resumed bootstrap identity"
    );
    store.shutdown().await.unwrap();
}
