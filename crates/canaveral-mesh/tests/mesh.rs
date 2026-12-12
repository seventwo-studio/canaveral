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
struct Clock(Rc<Cell<Tick>>, Uuid);

impl ContinuousClock for Clock {
    fn now(&self) -> Tick {
        self.0.get()
    }

    fn boot_id(&self) -> Uuid {
        self.1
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
        project_prefixes: BTreeMap::new(),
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
        private_key: canaveral_mesh::PrivateKey::new([local; 32]),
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
        Ok(self.0.clone())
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
        Mesh::new(adapter, clock.clone(), || Ok(store), config(local, scope())).unwrap(),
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
fn unsupported_overlap_preserves_live_gate_and_does_not_reserve_revision() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    wire.disable_receive_overlap();
    assert!(!mesh.capabilities().receive_only_key_overlap);
    let old = peer(2, address(2));
    let stamp = mesh.apply(plan(1, [old.clone()])).unwrap();
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    let mut updated = old.clone();
    updated.identity.public_key = [22; 32];
    updated.rotation = Some(Rotation {
        id: 2,
        previous_key: old.identity.public_key,
        max_overlap: seconds(5),
    });
    assert!(matches!(
        mesh.apply(plan(2, [updated.clone()])),
        Err(MeshError::UnsupportedPlan)
    ));
    assert_eq!(mesh.enforced(), Some(stamp));
    assert!(wire.release_overlay(packet(old.identity, 1)));
    updated.rotation.as_mut().unwrap().max_overlap = Tick::ZERO;
    assert_eq!(mesh.apply(plan(2, [updated])).unwrap().revision, 2);
}

#[test]
fn mesh_exposes_native_listener_endpoint_and_uninstall_lifecycle() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let peer = peer(2, address(2));
    let stamp = mesh.apply(plan(1, [peer.clone()])).unwrap();
    // The memory adapter moves packets itself: there is no userspace driver.
    assert!(mesh.packet_driver().unwrap().is_none());
    let listener = address(10);
    mesh.bind_relay(listener).unwrap();
    let mut bytes = [0; MAX_DATAGRAM_BYTES + 1];
    assert!(mesh.receive_relay(listener, &mut bytes).unwrap().is_none());
    assert_eq!(
        mesh.kernel_endpoints().unwrap()[&peer.identity.public_key],
        None
    );
    mesh.observe_path(PathEvidence {
        scope: scope(),
        revision: stamp.revision,
        peer: peer.identity,
        path: Path::Direct(address(2)),
        sent_at: clock.now(),
    })
    .unwrap();
    assert_eq!(
        mesh.kernel_endpoints().unwrap()[&peer.identity.public_key],
        Some(address(2))
    );
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    mesh.uninstall().unwrap();
    assert!(mesh.enforced().is_none());
    assert!(mesh.kernel_endpoints().unwrap().is_empty());
    assert!(!wire.release_overlay(packet(peer.identity, 1)));
    assert!(mesh.receive_relay(listener, &mut bytes).is_err());
}

#[test]
fn direct_probes_need_a_current_gate_and_do_not_select_a_path() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let peer = peer(2, address(2));
    let stamp = mesh.apply(plan(11, [peer.clone()])).unwrap();
    assert!(mesh.stage_direct_probe(id(2), address(2)).is_err());
    mesh.set_gate(Some(gate(12, 4))).unwrap();
    assert!(mesh.stage_direct_probe(id(2), address(2)).is_err());
    mesh.set_gate(Some(gate(11, 4))).unwrap();
    assert!(mesh.stage_direct_probe(id(2), address(3)).is_err());
    assert!(mesh.stage_direct_probe(id(3), address(2)).is_err());
    assert_eq!(wire.path(id(2)), None);
    mesh.stage_direct_probe(id(2), address(2)).unwrap();
    assert_eq!(wire.path(id(2)), Some(Path::Direct(address(2))));
    assert_eq!(mesh.selected_path(id(2)), None);
    mesh.observe_path(PathEvidence {
        scope: scope(),
        revision: stamp.revision,
        peer: peer.identity,
        path: Path::Direct(address(2)),
        sent_at: clock.now(),
    })
    .unwrap();
    assert_eq!(mesh.selected_path(id(2)), Some(Path::Direct(address(2))));
    clock.set(seconds(4));
    assert!(mesh.stage_direct_probe(id(2), address(2)).is_err());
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
    assert!(mesh.peer(leaving.identity.node).is_none());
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
        id: 2,
        previous_key: old.identity.public_key,
        max_overlap: seconds(31),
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
    next.rotation.as_mut().unwrap().max_overlap = seconds(20);
    mesh.apply(plan(2, [next.clone()])).unwrap();
    assert!(!wire.release_overlay(old_session));
    let fresh_legacy = packet(old.identity, 2);
    assert!(!wire.release_overlay(OverlayPacket {
        ingress: false,
        ..fresh_legacy
    }));
    assert!(wire.release_overlay(fresh_legacy));
    let mut extend = next.clone();
    extend.rotation.as_mut().unwrap().max_overlap = seconds(30);
    clock.set(seconds(2));
    mesh.apply(plan(3, [extend])).unwrap();
    assert_eq!(
        wire.snapshot().unwrap().peers[&next.identity.public_key]
            .grace
            .unwrap()
            .deadline,
        seconds(21)
    );
    clock.set(seconds(20));
    assert!(wire.release_overlay(packet(old.identity, 3)));
    assert!(wire.release_overlay(OverlayPacket {
        address: overlay(2),
        ..packet(next.identity, 3)
    }));
    let mut retired = next.clone();
    retired.rotation = None;
    mesh.apply(plan(4, [retired])).unwrap();
    mesh.apply(plan(5, [next])).unwrap();
    assert!(!wire.release_overlay(packet(old.identity, 5)));
}

#[test]
fn revision_floor_survives_reopen_including_uncertain_apply_and_epoch_change() {
    let directory = tempdir().unwrap();
    let clock = Clock::default();
    let (adapter, wire) = MemoryAdapter::new(clock.clone());
    {
        let journal = FileRevisionStore::initialize(directory.path(), scope(), id(1)).unwrap();
        assert!(FileRevisionStore::open(directory.path()).is_err());
        let mut mesh =
            Mesh::new(adapter, clock.clone(), || Ok(journal), config(1, scope())).unwrap();
        mesh.apply(plan(4, [])).unwrap();
        wire.inject(Fault::ReadBackMismatch);
        assert!(mesh.apply(plan(6, [])).is_err());
    }
    {
        let mut journal = FileRevisionStore::open(directory.path()).unwrap();
        let recorded = journal.load().unwrap();
        assert_eq!(recorded.scope, scope());
        assert_eq!(recorded.node, id(1));
        assert_eq!(recorded.floor, Some(6));
        assert_eq!(recorded.applied, Some(4));
        assert!(recorded.rotations.is_empty());
        let (adapter, _) = MemoryAdapter::new(clock.clone());
        let mut mesh =
            Mesh::new(adapter, clock.clone(), || Ok(journal), config(1, scope())).unwrap();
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
    drop(
        Mesh::new(
            adapter,
            clock.clone(),
            || Ok(journal),
            config(1, next_scope),
        )
        .unwrap(),
    );
    let (adapter, _) = MemoryAdapter::new(clock.clone());
    let journal = FileRevisionStore::open(directory.path()).unwrap();
    assert!(matches!(
        Mesh::new(adapter, clock, || Ok(journal), config(1, scope())),
        Err(MeshError::WrongScope)
    ));
}

#[test]
fn repairs_only_the_confirmed_projection_and_requires_a_fresh_gate() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let remote = peer(2, address(2));
    let remote_key = remote.identity.public_key;
    let project =
        ProjectPrefix::try_from("10.128.0.64".parse::<std::net::Ipv4Addr>().unwrap()).unwrap();
    let mut desired = plan(1, [remote.clone()]);
    desired.project_prefixes.insert(id(2), [project].into());
    let stamp = mesh.apply(desired).unwrap();
    let expected = wire.snapshot().unwrap();
    let packet = packet(remote.identity, 1);

    for edit_route in [true, false] {
        mesh.set_gate(Some(gate(1, 100))).unwrap();
        let queued = wire.queue_overlay(packet).unwrap();
        assert!(!mesh
            .reconcile(|_| panic!("healthy state diverged"))
            .unwrap());
        assert!(wire.release_queued(queued));
        if edit_route {
            wire.drift_routes();
        } else {
            wire.edit_native(|installed| {
                let peer = installed.peers.get_mut(&remote_key).unwrap();
                peer.project_prefixes.clear();
                peer.allowed_addresses.insert(overlay(3));
                let extra = peer.clone();
                installed.peers.insert([3; 32], extra);
            });
        }
        let mut alerts = 0;
        let data = wire.clone();
        wire.inject(Fault::PartialSuccess(Box::new(move || {
            assert!(!data.release_overlay(packet));
        })));
        assert!(matches!(
            mesh.reconcile(|_| alerts += 1),
            Err(MeshError::ReadBackMismatch)
        ));
        assert_eq!(mesh.enforced(), None);
        mesh.set_gate(Some(gate(1, 100))).unwrap();
        assert!(!wire.release_overlay(packet));
        assert!(mesh.reconcile(|_| alerts += 1).unwrap());
        assert_eq!(alerts, 1);
        assert_eq!(mesh.enforced(), Some(stamp));
        assert_eq!(wire.snapshot(), Some(expected.clone()));
        assert!(!wire.release_overlay(packet));
        // The gate offered while repair was pending admits nothing after it.
        assert!(matches!(
            mesh.stage_direct_probe(id(2), address(2)),
            Err(MeshError::InvalidEvidence)
        ));
        mesh.set_gate(Some(gate(1, 100))).unwrap();
        assert!(wire.release_overlay(packet));
        assert!(!wire.release_queued(queued));
    }
}

#[test]
fn drift_needing_an_operator_stays_fenced_without_rewrites() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let remote = peer(2, address(2));
    let stamp = mesh.apply(plan(1, [remote.clone()])).unwrap();
    let expected = wire.snapshot().unwrap();
    let packet = packet(remote.identity, 1);
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    assert!(wire.release_overlay(packet));
    let installs = wire.installs();

    wire.drift_host(true);
    let mut alerts = 0;
    assert!(matches!(
        mesh.reconcile(|_| alerts += 1),
        Err(MeshError::NeedsOperator(_))
    ));
    assert_eq!(alerts, 1);
    assert_eq!(mesh.enforced(), None);
    assert!(!wire.release_overlay(packet));
    for _ in 0..3 {
        assert!(matches!(
            mesh.reconcile(|_| panic!("reported twice")),
            Err(MeshError::NeedsOperator(_))
        ));
        mesh.set_gate(Some(gate(1, 100))).unwrap();
        assert!(!wire.release_overlay(packet));
    }
    // A newer plan is refused before it reserves a revision or rewrites.
    assert!(matches!(
        mesh.apply(plan(2, [remote.clone()])),
        Err(MeshError::NeedsOperator(_))
    ));
    assert_eq!(wire.installs(), installs);

    // Once an operator restores the host, the pending repair completes.
    wire.drift_host(false);
    assert!(mesh.reconcile(|_| panic!("already reported")).unwrap());
    assert_eq!(wire.installs(), installs + 1);
    assert_eq!(mesh.enforced(), Some(stamp));
    assert_eq!(wire.snapshot(), Some(expected));
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    assert!(wire.release_overlay(packet));
    assert_eq!(mesh.apply(plan(2, [remote])).unwrap().revision, 2);
}

#[test]
fn repair_journal_uncertainty_requires_new_authority() {
    struct FailingRepairStore(FileRevisionStore, Rc<Cell<Option<usize>>>);

    impl RevisionStore for FailingRepairStore {
        fn load(&mut self) -> io::Result<RevisionState> {
            self.0.load()
        }

        fn save(&mut self, state: RevisionState) -> io::Result<()> {
            self.0.save(state)?;
            match self.1.get() {
                Some(1) => {
                    self.1.set(None);
                    Err(io::Error::other("uncertain repair journal write"))
                }
                Some(remaining) => {
                    self.1.set(Some(remaining - 1));
                    Ok(())
                }
                None => Ok(()),
            }
        }
    }

    // Cut 1 persists the repair intent and cut 2 the completed repair, each
    // with an uncertain outcome. Either the live worker carries on or it
    // restarts from that persisted marker; both need authority above it.
    for (cut, marker) in [(1, "\"repairing\":true"), (2, "\"repairing\":false")] {
        for reopen in [false, true] {
            let directory = tempdir().unwrap();
            let clock = Clock::default();
            let (adapter, wire) = MemoryAdapter::new(clock.clone());
            let fault = Rc::new(Cell::new(None));
            let store = FailingRepairStore(
                FileRevisionStore::initialize(directory.path(), scope(), id(1)).unwrap(),
                fault.clone(),
            );
            let mut mesh =
                Mesh::new(adapter, clock.clone(), || Ok(store), config(1, scope())).unwrap();
            let remote = peer(2, address(2));
            let desired = plan(1, [remote.clone()]);
            mesh.apply(desired.clone()).unwrap();
            mesh.set_gate(Some(gate(1, 100))).unwrap();
            wire.edit_native(|projection| projection.peers.clear());
            fault.set(Some(cut));
            assert!(matches!(mesh.reconcile(|_| {}), Err(MeshError::Journal(_))));
            assert_eq!(wire.snapshot().unwrap().peers.is_empty(), cut == 1);
            let record = std::fs::read(directory.path().join("mesh-revision")).unwrap();
            assert!(
                String::from_utf8_lossy(&record).contains(marker),
                "cut {cut} persisted no {marker} marker"
            );
            if reopen {
                drop(mesh);
                let journal = FailingRepairStore(
                    FileRevisionStore::open(directory.path()).unwrap(),
                    Rc::new(Cell::new(None)),
                );
                mesh = Mesh::new(
                    wire.reconnect(),
                    clock.clone(),
                    || Ok(journal),
                    config(1, scope()),
                )
                .unwrap();
            }
            assert_eq!(mesh.enforced(), None, "cut {cut} reopen {reopen}");
            assert!(!mesh
                .reconcile(|_| panic!("retry after uncertain write"))
                .unwrap());
            assert!(matches!(mesh.apply(desired), Err(MeshError::StaleRevision)));
            mesh.set_gate(Some(gate(1, 100))).unwrap();
            assert!(!wire.release_overlay(packet(remote.identity, 1)));
            mesh.apply(plan(2, [remote.clone()])).unwrap();
            mesh.set_gate(Some(gate(2, 100))).unwrap();
            assert!(wire.release_overlay(packet(remote.identity, 2)));
        }
    }
}

/// A binary from before projections loads a record and saves its own shape,
/// erasing the projection under the same floor. CMR2 stays: the newer reader
/// opens that record closed, cannot repair from it and needs a revision above
/// the floor.
#[test]
fn an_older_writer_erasing_the_projection_leaves_the_newer_reader_closed() {
    let directory = tempdir().unwrap();
    let clock = Clock::default();
    let (adapter, wire) = MemoryAdapter::new(clock.clone());
    let remote = peer(2, address(2));
    let first = packet(remote.identity, 1);
    let journal = FileRevisionStore::initialize(directory.path(), scope(), id(1)).unwrap();
    let mut mesh = Mesh::new(adapter, clock.clone(), || Ok(journal), config(1, scope())).unwrap();
    mesh.apply(plan(1, [remote.clone()])).unwrap();
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    assert!(wire.release_overlay(first));
    drop(mesh);

    let path = directory.path().join("mesh-revision");
    let record = std::fs::read(&path).unwrap();
    assert!(record.starts_with(b"CMR2"));
    let mut state: serde_json::Value =
        serde_json::from_slice(&record[4..record.len() - 4]).unwrap();
    assert!(state
        .as_object_mut()
        .unwrap()
        .remove("projection")
        .is_some());
    let mut older = b"CMR2".to_vec();
    serde_json::to_writer(&mut older, &state).unwrap();
    older.extend(crc32fast::hash(&older).to_be_bytes());
    std::fs::write(&path, older).unwrap();

    let journal = FileRevisionStore::open(directory.path()).unwrap();
    let mut mesh = Mesh::new(wire.reconnect(), clock, || Ok(journal), config(1, scope())).unwrap();
    assert_eq!(mesh.enforced(), None);
    // The gate the earlier run left open admits nothing after reopen.
    assert!(!wire.release_overlay(first));
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    assert!(!wire.release_overlay(first));
    // Without a recorded projection there is nothing to repair from.
    wire.edit_native(|projection| projection.peers.clear());
    assert!(!mesh
        .reconcile(|_| panic!("repaired without a projection"))
        .unwrap());
    assert!(matches!(
        mesh.apply(plan(1, [remote.clone()])),
        Err(MeshError::StaleRevision)
    ));
    assert!(!wire.release_overlay(first));
    mesh.apply(plan(2, [remote.clone()])).unwrap();
    mesh.set_gate(Some(gate(2, 100))).unwrap();
    assert!(wire.release_overlay(packet(remote.identity, 2)));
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
        assert_eq!(checking.snapshot().unwrap().stamp.revision, 1);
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
fn random_plans_and_fault_schedules_never_admit_a_partial_plan_or_absent_peer() {
    for seed in 1..=256 {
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
                let fault = match random.sample(6) {
                    5 if expected.peers.is_empty() => 0,
                    fault => fault,
                };
                match fault {
                    1 => wire.inject(Fault::Reject),
                    2 => wire.inject(Fault::ReadBackMismatch),
                    3 => wire.inject(Fault::CrashBetweenPeers),
                    4 => wire.inject(Fault::Slow(Box::new(|| {}))),
                    5 => wire.inject(Fault::PartialSuccess(Box::new(|| {}))),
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
                    if matches!(fault, 0 | 2 | 4 | 5) {
                        let mut native = Enforcement {
                            stamp: expected.stamp(),
                            peers: expected
                                .peers
                                .into_values()
                                .map(|peer| {
                                    (
                                        peer.identity.public_key,
                                        EnforcedPeer {
                                            allowed_addresses: peer.overlay_addresses,
                                            project_prefixes: BTreeSet::new(),
                                            grace: None,
                                        },
                                    )
                                })
                                .collect(),
                        };
                        if fault == 5 {
                            native.peers.pop_last();
                            assert_eq!(mesh.enforced(), None);
                        }
                        last_installed = Some(native);
                    }
                }
                let physical = wire.snapshot();
                assert_eq!(physical, last_installed);
                for node in 2..=8 {
                    let peer = peer(node, address(node));
                    for checked_revision in [revision, revision.saturating_sub(1)] {
                        if wire.release_overlay(packet(peer.identity, checked_revision)) {
                            let plan = physical.as_ref().unwrap();
                            assert!(plan.peers.contains_key(&peer.identity.public_key));
                            assert_eq!(mesh.enforced(), Some(plan.stamp));
                            assert_eq!(plan.stamp.revision, checked_revision);
                        }
                    }
                }
            }
        });
    }
}

#[test]
fn partial_native_publication_reports_success_but_stays_fenced() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let a = peer(2, address(2));
    let b = peer(3, address(3));
    mesh.apply(plan(1, [a.clone()])).unwrap();
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    let first = packet(a.identity, 2);
    let observing = wire.clone();
    wire.inject(Fault::PartialSuccess(Box::new(move || {
        let partial = observing.snapshot().unwrap();
        assert_eq!(partial.peers.len(), 1);
        assert_eq!(partial.stamp, first.revision);
        assert!(!observing.release_overlay(first));
    })));
    assert!(matches!(
        mesh.apply(plan(2, [a.clone(), b.clone()])),
        Err(MeshError::ReadBackMismatch)
    ));
    mesh.set_gate(Some(gate(2, 100))).unwrap();
    assert!(!wire.release_overlay(first));
    assert_eq!(mesh.enforced(), None);
    mesh.apply(plan(3, [a.clone(), b.clone()])).unwrap();
    assert!(wire.release_overlay(packet(a.identity, 3)));
    assert!(wire.release_overlay(packet(b.identity, 3)));
}

#[test]
fn rotation_retries_after_failed_install_and_survives_same_boot_restart() {
    let directory = tempdir().unwrap();
    let clock = Clock::default();
    let (adapter, wire) = MemoryAdapter::new(clock.clone());
    let old = peer(2, address(2));
    let mut next = old.clone();
    next.identity.public_key = [22; 32];
    next.rotation = Some(Rotation {
        id: 2,
        previous_key: old.identity.public_key,
        max_overlap: seconds(10),
    });
    let store = FileRevisionStore::initialize(directory.path(), scope(), id(1)).unwrap();
    let mut mesh = Mesh::new(adapter, clock.clone(), || Ok(store), config(1, scope())).unwrap();
    mesh.apply(plan(1, [old.clone()])).unwrap();
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    clock.set(seconds(5));
    wire.inject(Fault::Reject);
    assert!(matches!(
        mesh.apply(plan(2, [next.clone()])),
        Err(MeshError::Adapter(_))
    ));
    clock.set(seconds(8));
    mesh.set_gate(Some(gate(2, 100))).unwrap();
    mesh.apply(plan(3, [next.clone()])).unwrap();
    assert!(wire.release_overlay(packet(old.identity, 3)));
    drop(mesh);
    // The independently running adapter retains its stamp and old grant.
    assert!(wire.release_overlay(packet(old.identity, 3)));
    let store = FileRevisionStore::open(directory.path()).unwrap();
    let mut mesh = Mesh::new(
        wire.reconnect(),
        clock.clone(),
        || Ok(store),
        config(1, scope()),
    )
    .unwrap();
    mesh.set_gate(Some(gate(3, 100))).unwrap();
    assert_eq!(wire.snapshot().unwrap().stamp.revision, 3);
    assert!(!wire.release_overlay(packet(old.identity, 3)));
    mesh.apply(plan(4, [next.clone()])).unwrap();
    clock.set(seconds(14));
    assert!(wire.release_overlay(packet(old.identity, 4)));
    clock.set(seconds(15));
    assert!(!wire.release_overlay(packet(old.identity, 4)));
    drop(mesh);

    let reboot = Clock(Rc::default(), id(55));
    let (adapter, wire) = MemoryAdapter::new(reboot.clone());
    let store = FileRevisionStore::open(directory.path()).unwrap();
    let mut mesh = Mesh::new(adapter, reboot, || Ok(store), config(1, scope())).unwrap();
    mesh.set_gate(Some(gate(5, 100))).unwrap();
    mesh.apply(plan(5, [next.clone()])).unwrap();
    assert!(!wire.release_overlay(packet(old.identity, 5)));
    assert!(wire.release_overlay(OverlayPacket {
        address: overlay(2),
        ..packet(next.identity, 5)
    }));
}

#[test]
fn failed_journal_saves_never_allow_forwarding_or_acknowledge() {
    struct FailingStore {
        inner: TestStore,
        remaining: usize,
    }

    impl RevisionStore for FailingStore {
        fn load(&mut self) -> io::Result<RevisionState> {
            self.inner.load()
        }

        fn save(&mut self, state: RevisionState) -> io::Result<()> {
            self.remaining -= 1;
            if self.remaining == 0 {
                return Err(io::Error::other("injected journal save failure"));
            }
            self.inner.save(state)
        }
    }

    for failing_save in [1, 2] {
        let clock = Clock::default();
        let (adapter, wire) = MemoryAdapter::new(clock.clone());
        let store = FailingStore {
            inner: TestStore(RevisionState::empty(scope(), id(1))),
            remaining: failing_save,
        };
        let mut mesh = Mesh::new(adapter, clock, || Ok(store), config(1, scope())).unwrap();
        let peer = peer(2, address(2));
        mesh.set_gate(Some(gate(1, 100))).unwrap();
        assert!(matches!(
            mesh.apply(plan(1, [peer.clone()])),
            Err(MeshError::Journal(_))
        ));
        assert_eq!(wire.snapshot().is_some(), failing_save == 2);
        mesh.set_gate(Some(gate(1, 100))).unwrap();
        assert!(!wire.release_overlay(packet(peer.identity, 1)));
        assert_eq!(mesh.enforced(), None);
    }
}

#[test]
fn gate_close_and_path_mutation_errors_invalidate_verified_state() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let peer = peer(2, address(2));
    mesh.apply(plan(1, [peer.clone()])).unwrap();
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    wire.inject(Fault::CloseGate);
    assert!(matches!(
        mesh.apply(plan(2, [peer.clone()])),
        Err(MeshError::Adapter(_))
    ));
    assert_eq!(wire.snapshot().unwrap().stamp.revision, 1);
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    assert!(!wire.release_overlay(packet(peer.identity, 1)));
    assert_eq!(mesh.enforced(), None);

    mesh.apply(plan(2, [peer.clone()])).unwrap();
    wire.inject(Fault::SetPath);
    assert!(matches!(
        mesh.observe_path(PathEvidence {
            scope: scope(),
            revision: 2,
            peer: peer.identity,
            path: Path::Direct(address(2)),
            sent_at: Tick::ZERO,
        }),
        Err(MeshError::Adapter(_))
    ));
    mesh.set_gate(Some(gate(2, 100))).unwrap();
    assert!(!wire.release_overlay(packet(peer.identity, 2)));
    assert_eq!(mesh.enforced(), None);
}

#[test]
fn startup_fences_live_adapter_before_corrupt_journal_reopen() {
    let directory = tempdir().unwrap();
    let clock = Clock::default();
    let (adapter, wire) = MemoryAdapter::new(clock.clone());
    let mut mesh = Mesh::new(
        adapter,
        clock.clone(),
        || FileRevisionStore::initialize(directory.path(), scope(), id(1)),
        config(1, scope()),
    )
    .unwrap();
    let peer = peer(2, address(2));
    mesh.apply(plan(8, [peer.clone()])).unwrap();
    mesh.set_gate(Some(gate(8, 100))).unwrap();
    let packet = packet(peer.identity, 8);
    drop(mesh);
    assert!(wire.release_overlay(packet));

    let filename = directory.path().join("mesh-revision");
    let mut bytes = std::fs::read(&filename).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&filename, bytes).unwrap();
    assert!(matches!(
        Mesh::new(
            wire.reconnect(),
            clock.clone(),
            || {
                assert!(!wire.release_overlay(packet));
                FileRevisionStore::open(directory.path())
            },
            config(1, scope())
        ),
        Err(MeshError::Journal(_))
    ));
    assert!(!wire.release_overlay(packet));

    let recovered = tempdir().unwrap();
    let mut mesh = Mesh::new(
        wire.reconnect(),
        clock,
        || FileRevisionStore::initialize_reconciled(recovered.path(), scope(), id(1), 8),
        config(1, scope()),
    )
    .unwrap();
    assert!(matches!(
        mesh.apply(plan(8, [peer.clone()])),
        Err(MeshError::StaleRevision)
    ));
    mesh.apply(plan(9, [peer])).unwrap();
}

#[test]
fn native_address_projection_rejects_wider_and_invalid_prefixes() {
    for (address, exact, wide) in [(overlay(2), 32, 24), ("fd00::2".parse().unwrap(), 128, 64)] {
        assert!(require_host_prefix(address, exact).is_ok());
        assert!(require_host_prefix(address, wide).is_err());
        assert!(require_host_prefix(address, exact + 1).is_err());
    }
}

#[test]
fn private_key_is_redacted_and_only_lent_to_the_adapter() {
    let key = canaveral_mesh::PrivateKey::new([0x5a; 32]);
    assert_eq!(key.expose(), &[0x5a; 32]);
    let shown = format!("{key:?}");
    assert_eq!(shown, "PrivateKey(redacted)");
    assert!(!shown.contains("90") && !shown.contains("5a"));
    let config = config(1, scope());
    assert_eq!(format!("{:?}", config.private_key), "PrivateKey(redacted)");
}

#[test]
fn routed_prefixes_follow_their_peer_key_and_mesh_gate() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let first = peer(2, address(2));
    let second = peer(3, address(3));
    let prefix =
        ProjectPrefix::try_from("10.128.0.64".parse::<std::net::Ipv4Addr>().unwrap()).unwrap();
    let mut scoped = plan(1, [first.clone(), second.clone()]);
    scoped
        .project_prefixes
        .insert(first.identity.node, BTreeSet::from([prefix]));
    assert!(ProjectPrefix::try_from("10.128.0.65".parse::<std::net::Ipv4Addr>().unwrap()).is_err());
    assert!(ProjectPrefix::try_from("10.127.0.0".parse::<std::net::Ipv4Addr>().unwrap()).is_err());
    let mut conflicting = scoped.clone();
    conflicting
        .project_prefixes
        .insert(second.identity.node, BTreeSet::from([prefix]));
    assert!(matches!(
        mesh.apply(conflicting),
        Err(MeshError::InvalidPlan)
    ));
    // An overlay address inside a routed project slice would make a mesh
    // packet ambiguous between host and project traffic.
    let mut overlapping = scoped.clone();
    let mut inside = second.clone();
    inside.overlay_addresses = BTreeSet::from(["10.128.0.70".parse().unwrap()]);
    overlapping.peers.insert(inside.identity.node, inside);
    assert!(matches!(
        mesh.apply(overlapping),
        Err(MeshError::InvalidPlan)
    ));

    mesh.apply(scoped).unwrap();
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    let on_route = "10.128.0.66".parse().unwrap();
    assert!(wire.release_overlay(OverlayPacket {
        address: on_route,
        ..packet(first.identity, 1)
    }));
    assert!(!wire.release_overlay(OverlayPacket {
        address: on_route,
        ..packet(second.identity, 1)
    }));
    assert!(!wire.release_overlay(OverlayPacket {
        address: "10.128.0.129".parse().unwrap(),
        ..packet(first.identity, 1)
    }));
    mesh.set_gate(None).unwrap();
    assert!(!wire.release_overlay(OverlayPacket {
        address: on_route,
        ..packet(first.identity, 1)
    }));

    mesh.apply(plan(2, [first.clone(), second])).unwrap();
    mesh.set_gate(Some(gate(2, 100))).unwrap();
    assert!(!wire.release_overlay(OverlayPacket {
        address: on_route,
        ..packet(first.identity, 2)
    }));
    assert!(wire.release_overlay(packet(first.identity, 2)));
}
