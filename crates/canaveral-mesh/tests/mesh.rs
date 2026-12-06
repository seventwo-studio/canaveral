use canaveral_mesh::memory::{Fault, MemoryAdapter, MemoryHandle, OverlayPacket};
use canaveral_mesh::*;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::rc::Rc;
use tempfile::tempdir;
use uuid::Uuid;

mod network;

#[derive(Clone, Default)]
struct Clock(Rc<Cell<Tick>>);

impl ContinuousClock for Clock {
    fn now(&self) -> Tick {
        self.0.get()
    }
}

impl Clock {
    fn set(&self, time: Tick) {
        assert!(time >= self.now());
        self.0.set(time);
    }
}

fn seconds(value: u64) -> Tick {
    Tick::from_secs(value)
}

fn scope() -> Scope {
    Scope {
        installation: Uuid::from_u128(99),
        epoch: 5,
    }
}

fn id(value: u8) -> NodeId {
    Uuid::from_u128(value.into())
}

fn overlay(value: u8) -> IpAddr {
    [10, 0, 0, value].into()
}

fn address(value: u8) -> SocketAddr {
    ([192, 0, 2, value], 4000 + u16::from(value)).into()
}

fn peer(value: u8, endpoint: SocketAddr) -> Peer {
    Peer {
        identity: PeerIdentity {
            node: id(value),
            incarnation: 1,
            public_key: [value; 32],
        },
        overlay_addresses: BTreeSet::from([overlay(value)]),
        candidate_endpoints: BTreeSet::from([endpoint]),
        may_relay: true,
        rotation: None,
    }
}

fn plan(revision: u64, peers: impl IntoIterator<Item = Peer>) -> PeerPlan {
    PeerPlan {
        installation: scope().installation,
        epoch: scope().epoch,
        revision,
        peers: peers
            .into_iter()
            .map(|peer| (peer.identity.node, peer))
            .collect(),
    }
}

fn config(local: u8, scope: Scope) -> InterfaceConfig {
    InterfaceConfig {
        scope,
        node: id(local),
        private_key: [local; 32],
        overlay_addresses: BTreeSet::from([overlay(local)]),
        listen: address(local),
    }
}

fn gate(required_revision: u64, deadline: u64) -> Gate {
    Gate {
        deadline: seconds(deadline),
        required_revision,
        epoch: scope().epoch,
    }
}

struct TestStore(RevisionState);

impl RevisionStore for TestStore {
    fn load(&mut self) -> io::Result<RevisionState> {
        Ok(self.0)
    }

    fn save(&mut self, state: RevisionState) -> io::Result<()> {
        self.0 = state;
        Ok(())
    }
}

type TestMesh = Mesh<MemoryAdapter<Clock>, Clock, TestStore>;

fn mesh(clock: &Clock, local: u8) -> (TestMesh, MemoryHandle<Clock>) {
    let (adapter, wire) = MemoryAdapter::new(clock.clone());
    let store = TestStore(RevisionState::empty(scope(), id(local)));
    (
        Mesh::new(adapter, clock.clone(), store, config(local, scope())).unwrap(),
        wire,
    )
}

fn packet(peer: PeerIdentity, revision: u64) -> OverlayPacket {
    OverlayPacket {
        revision: AppliedRevision {
            epoch: scope().epoch,
            revision,
        },
        peer,
        address: overlay(peer.public_key[0]),
        bytes: 42,
        ingress: true,
    }
}

#[test]
fn marks_only_live_read_back_as_applied() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let peer = peer(2, address(2));
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    wire.inject(Fault::ReadBackMismatch);
    assert!(matches!(
        mesh.apply(plan(1, [peer.clone()])),
        Err(MeshError::ReadBackMismatch)
    ));
    assert_eq!(mesh.enforced(), None);
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    assert!(!wire.release_overlay(packet(peer.identity, 1)));
    assert!(matches!(
        mesh.apply(plan(1, [peer.clone()])),
        Err(MeshError::StaleRevision)
    ));
    assert_eq!(
        mesh.apply(plan(2, [peer.clone()])).unwrap(),
        plan(2, []).stamp()
    );
    assert!(wire.release_overlay(packet(peer.identity, 2)));
}

#[test]
fn cuts_active_flow_and_backlog_on_removal() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let leaving = peer(2, address(2));
    let remaining = peer(3, address(3));
    mesh.apply(plan(1, [leaving.clone(), remaining.clone()]))
        .unwrap();
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    let buffered = packet(leaving.identity, 1);
    assert!(wire.release_overlay(buffered));
    assert_eq!(
        mesh.peer_stats(leaving.identity.node)
            .unwrap()
            .unwrap()
            .received_bytes,
        42
    );
    mesh.apply(plan(2, [remaining.clone()])).unwrap();
    assert!(!wire.release_overlay(buffered));
    assert!(!wire.release_overlay(packet(leaving.identity, 2)));
    assert!(wire.release_overlay(packet(remaining.identity, 2)));
    assert!(mesh.peer_stats(leaving.identity.node).unwrap().is_none());
}

#[test]
fn rotation_releases_only_fresh_inbound_sessions_and_cannot_extend_grace() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let old = peer(2, address(2));
    let mut next = old.clone();
    next.identity.public_key = [22; 32];
    next.rotation = Some(Rotation {
        previous_key: old.identity.public_key,
        deadline: seconds(31),
    });
    let old_session = packet(old.identity, 1);
    mesh.apply(plan(1, [old.clone()])).unwrap();
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    assert!(wire.release_overlay(old_session));
    assert!(matches!(
        mesh.apply(plan(2, [next.clone()])),
        Err(MeshError::InvalidPlan)
    ));
    clock.set(seconds(1));
    mesh.apply(plan(2, [next.clone()])).unwrap();
    assert!(!wire.release_overlay(old_session));
    let fresh_legacy = packet(old.identity, 2);
    assert!(!wire.release_overlay(OverlayPacket {
        ingress: false,
        ..fresh_legacy
    }));
    assert!(wire.release_overlay(fresh_legacy));
    let mut extend = next.clone();
    extend.rotation.as_mut().unwrap().deadline = seconds(32);
    clock.set(seconds(2));
    assert!(matches!(
        mesh.apply(plan(3, [extend])),
        Err(MeshError::InvalidPlan)
    ));
    mesh.apply(plan(3, [next.clone()])).unwrap();
    clock.set(seconds(31));
    assert!(!wire.release_overlay(packet(old.identity, 3)));
    assert!(wire.release_overlay(OverlayPacket {
        address: overlay(2),
        ..packet(next.identity, 3)
    }));
}

#[test]
fn revision_floor_survives_reopen_including_uncertain_apply_and_epoch_change() {
    let directory = tempdir().unwrap();
    let clock = Clock::default();
    let (adapter, wire) = MemoryAdapter::new(clock.clone());
    {
        let journal = FileRevisionStore::initialize(directory.path(), scope(), id(1)).unwrap();
        assert!(FileRevisionStore::open(directory.path()).is_err());
        let mut mesh = Mesh::new(adapter, clock.clone(), journal, config(1, scope())).unwrap();
        mesh.apply(plan(4, [])).unwrap();
        wire.inject(Fault::ReadBackMismatch);
        assert!(mesh.apply(plan(6, [])).is_err());
    }
    {
        let mut journal = FileRevisionStore::open(directory.path()).unwrap();
        assert_eq!(
            journal.load().unwrap(),
            RevisionState {
                scope: scope(),
                node: id(1),
                floor: Some(6),
                applied: Some(4),
            }
        );
        let (adapter, _) = MemoryAdapter::new(clock.clone());
        let mut mesh = Mesh::new(adapter, clock.clone(), journal, config(1, scope())).unwrap();
        mesh.set_gate(Some(gate(4, 100))).unwrap();
        assert_eq!(mesh.enforced(), None);
        for stale in [3, 4, 5, 6] {
            assert!(matches!(
                mesh.apply(plan(stale, [])),
                Err(MeshError::StaleRevision)
            ));
        }
        mesh.apply(plan(7, [])).unwrap();
    }
    let next_scope = Scope {
        epoch: 6,
        ..scope()
    };
    let (adapter, _) = MemoryAdapter::new(clock.clone());
    let journal = FileRevisionStore::open(directory.path()).unwrap();
    drop(Mesh::new(adapter, clock.clone(), journal, config(1, next_scope)).unwrap());
    let (adapter, _) = MemoryAdapter::new(clock.clone());
    let journal = FileRevisionStore::open(directory.path()).unwrap();
    assert!(matches!(
        Mesh::new(adapter, clock, journal, config(1, scope())),
        Err(MeshError::WrongScope)
    ));
}

#[test]
fn missing_and_corrupt_journal_never_bootstrap_on_reopen() {
    let directory = tempdir().unwrap();
    assert!(FileRevisionStore::open(directory.path()).is_err());
    drop(FileRevisionStore::initialize(directory.path(), scope(), id(1)).unwrap());
    std::fs::write(directory.path().join("mesh-revision"), b"CMR1").unwrap();
    assert!(FileRevisionStore::open(directory.path()).is_err());
    assert!(FileRevisionStore::initialize(directory.path(), scope(), id(1)).is_err());
}

#[test]
fn scope_mismatch_and_old_incarnation_do_not_disturb_current_plan() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let mut current = peer(2, address(2));
    current.identity.incarnation = 3;
    mesh.apply(plan(1, [current.clone()])).unwrap();
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    let mut foreign = plan(2, []);
    foreign.installation = Uuid::from_u128(77);
    assert!(matches!(mesh.apply(foreign), Err(MeshError::WrongScope)));
    for epoch in [scope().epoch - 1, scope().epoch + 1] {
        let mut foreign = plan(2, []);
        foreign.epoch = epoch;
        assert!(matches!(mesh.apply(foreign), Err(MeshError::WrongScope)));
    }
    assert!(matches!(
        mesh.apply(plan(2, [peer(2, address(2))])),
        Err(MeshError::InvalidPlan)
    ));
    assert!(wire.release_overlay(packet(current.identity, 1)));
}

#[test]
fn gate_waits_for_required_revision_and_drops_after_simulated_suspend() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let peer = peer(2, address(2));
    mesh.apply(plan(1, [peer.clone()])).unwrap();
    let packet_for_next_revision = packet(peer.identity, 2);
    assert!(!wire.release_overlay(packet(peer.identity, 1)));
    mesh.set_gate(Some(gate(2, 20))).unwrap();
    assert!(!wire.release_overlay(packet(peer.identity, 1)));
    mesh.apply(plan(2, [peer.clone()])).unwrap();
    let queued = wire.queue_overlay(packet_for_next_revision).unwrap();
    assert!(wire.release_overlay(packet_for_next_revision));
    clock.set(seconds(20));
    assert!(!wire.release_queued(queued));
    assert!(!wire.release_overlay(packet_for_next_revision));
    mesh.set_gate(Some(gate(2, 40))).unwrap();
    assert!(wire.release_overlay(packet_for_next_revision));
    assert!(!wire.release_queued(queued));
    let queued = wire.queue_overlay(packet_for_next_revision).unwrap();
    mesh.set_gate(None).unwrap();
    mesh.set_gate(Some(gate(2, 40))).unwrap();
    assert!(!wire.release_queued(queued));
    assert!(!admits(
        seconds(1),
        mesh.enforced(),
        Some(Gate {
            epoch: 77,
            ..gate(2, 20)
        })
    ));
}

#[test]
fn slow_install_closes_old_traffic_and_observes_elapsed_deadline() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let peer = peer(2, address(2));
    mesh.apply(plan(1, [peer.clone()])).unwrap();
    mesh.set_gate(Some(gate(1, 2))).unwrap();
    let checking = wire.clone();
    let advancing = clock.clone();
    let old_packet = packet(peer.identity, 1);
    wire.inject(Fault::Slow(Box::new(move || {
        assert_eq!(checking.snapshot().unwrap().revision, 1);
        assert!(!checking.release_overlay(old_packet));
        advancing.set(seconds(20));
    })));
    assert_eq!(mesh.apply(plan(2, [peer.clone()])).unwrap().revision, 2);
    assert!(!wire.release_overlay(packet(peer.identity, 2)));
}

#[test]
fn path_evidence_is_bound_to_the_current_plan_identity_candidate_and_time() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let peer = peer(2, address(2));
    mesh.apply(plan(1, [peer.clone()])).unwrap();
    let evidence = PathEvidence {
        scope: scope(),
        revision: 1,
        peer: peer.identity,
        path: Path::Direct(address(2)),
        sent_at: Tick::ZERO,
    };
    for invalid in [
        PathEvidence {
            revision: 2,
            ..evidence
        },
        PathEvidence {
            path: Path::Direct(address(3)),
            ..evidence
        },
        PathEvidence {
            sent_at: seconds(1),
            ..evidence
        },
        PathEvidence {
            peer: PeerIdentity {
                incarnation: 2,
                ..peer.identity
            },
            ..evidence
        },
    ] {
        assert!(matches!(
            mesh.observe_path(invalid),
            Err(MeshError::InvalidEvidence)
        ));
    }
    assert_eq!(wire.path(peer.identity.node), None);
    mesh.observe_path(evidence).unwrap();
    assert_eq!(wire.path(peer.identity.node), Some(evidence.path));
    clock.set(DIRECT_FRESHNESS);
    assert!(matches!(
        mesh.observe_path(evidence),
        Err(MeshError::InvalidEvidence)
    ));
    assert_eq!(mesh.refresh_path(peer.identity.node).unwrap(), None);
}

struct Seed(u64);

impl Seed {
    fn sample(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }
}

fn seeded(seed: u64, scenario: impl FnOnce(Seed)) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scenario(Seed(seed)))).is_err() {
        panic!("failing mesh simulation seed: {seed:#x}");
    }
}

#[test]
fn random_plans_and_fault_schedules_never_publish_a_mix_or_forward_absent_peers() {
    for seed in 1..=128 {
        seeded(seed, |mut random| {
            let clock = Clock::default();
            let (mut mesh, wire) = mesh(&clock, 1);
            let mut last_installed = None;
            let mut floor = 0;
            for step in 1..=96 {
                clock.set(seconds(step));
                let revision = if random.sample(6) == 0 && floor > 0 {
                    floor
                } else {
                    floor + 1
                };
                let expected = plan(
                    revision,
                    (2..=8)
                        .filter(|_| random.sample(2) == 1)
                        .map(|node| peer(node, address(node))),
                );
                let fault = random.sample(5);
                match fault {
                    1 => wire.inject(Fault::Reject),
                    2 => wire.inject(Fault::ReadBackMismatch),
                    3 => wire.inject(Fault::CrashBetweenPeers),
                    4 => wire.inject(Fault::Slow(Box::new(|| {}))),
                    _ => {}
                }
                mesh.set_gate(Some(gate(floor, 200))).unwrap();
                let result = mesh.apply(expected.clone());
                if revision <= floor {
                    assert!(matches!(result, Err(MeshError::StaleRevision)));
                    // Stale inputs never call install or consume injected faults.
                    wire.inject(Fault::Slow(Box::new(|| {})));
                } else {
                    floor = revision;
                    assert_eq!(result.is_ok(), matches!(fault, 0 | 4));
                    if matches!(fault, 0 | 2 | 4) {
                        last_installed = Some(expected);
                    }
                }
                let physical = wire.snapshot();
                assert_eq!(physical, last_installed);
                for node in 2..=8 {
                    let peer = peer(node, address(node));
                    for checked_revision in [revision, revision.saturating_sub(1)] {
                        if wire.release_overlay(packet(peer.identity, checked_revision)) {
                            let plan = physical.as_ref().unwrap();
                            assert!(plan.peers.contains_key(&peer.identity.node));
                            assert_eq!(mesh.enforced(), Some(plan.stamp()));
                            assert_eq!(plan.revision, checked_revision);
                        }
                    }
                }
            }
        });
    }
}
