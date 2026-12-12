use super::*;
use canaveral_mesh::{
    memory::{Fault, MemoryAdapter, MemoryHandle, OverlayPacket},
    FileRevisionStore, InterfaceConfig, RevisionState,
};
use std::{cell::Cell, io, os::unix::fs::MetadataExt, rc::Rc};

#[derive(Clone, Copy)]
struct Clock<'a>(&'a Cell<Duration>);

impl ContinuousClock for Clock<'_> {
    fn now(&self) -> Duration {
        self.0.get()
    }

    fn boot_id(&self) -> Uuid {
        Uuid::from_u128(77)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cut {
    AfterReserve,
    NativeInstall,
    ReadBack,
    AfterAcknowledge,
}

struct Journal {
    disk: FileRevisionStore,
    cut: Rc<Cell<Option<Cut>>>,
}

impl RevisionStore for Journal {
    fn load(&mut self) -> io::Result<RevisionState> {
        self.disk.load()
    }

    fn save(&mut self, state: RevisionState) -> io::Result<()> {
        let ack = state.applied == state.floor;
        self.disk.save(state)?;
        if self.cut.get()
            == Some(if ack {
                Cut::AfterAcknowledge
            } else {
                Cut::AfterReserve
            })
        {
            return Err(io::Error::other("test crash after journal commit"));
        }
        Ok(())
    }
}

pub(in crate::node_enrolment) struct Machine<'a> {
    running: Running<MemoryAdapter<Clock<'a>>, Clock<'a>, Journal>,
    data: MemoryHandle<Clock<'a>>,
    cut: Rc<Cell<Option<Cut>>>,
}

impl<'a> Machine<'a> {
    pub(in crate::node_enrolment) fn fresh(
        directory: &Path,
        subject: SubjectId,
        time: &'a Cell<Duration>,
    ) -> Self {
        let (adapter, data) = MemoryAdapter::new(Clock(time));
        Self::open(directory, subject, time, data, adapter, true, None)
    }

    fn open(
        directory: &Path,
        subject: SubjectId,
        time: &'a Cell<Duration>,
        data: MemoryHandle<Clock<'a>>,
        adapter: MemoryAdapter<Clock<'a>>,
        first: bool,
        cut: Option<Cut>,
    ) -> Self {
        let scope = Scope {
            installation: subject.installation_id,
            epoch: EPOCH,
        };
        let cut = Rc::new(Cell::new(cut));
        let mut disk = if first {
            FileRevisionStore::initialize(directory, scope, subject.node_id)
        } else {
            FileRevisionStore::open(directory)
        }
        .unwrap();
        let state = disk.load().unwrap();
        let clock = Clock(time);
        let mesh = Mesh::new(
            adapter,
            clock,
            {
                let cut = cut.clone();
                move || Ok(Journal { disk, cut })
            },
            InterfaceConfig {
                scope,
                node: subject.node_id,
                private_key: canaveral_mesh::PrivateKey::new([6; 32]),
                overlay_addresses: [overlay_address(subject.installation_id, subject.node_id)]
                    .into(),
                listen: "0.0.0.0:51820".parse().unwrap(),
            },
        )
        .unwrap();
        Self {
            data,
            cut,
            running: Running {
                mesh,
                clock,
                subject,
                floor: state.floor,
                applied: state.applied,
                verified: None,
                observed_revision: None,
                deadline: None,
                challenge: None,
                retry: RepairRetry::default(),
            },
        }
    }

    pub(in crate::node_enrolment) fn request(
        &mut self,
        key: [u8; 32],
        endpoint: SocketAddr,
    ) -> Request {
        Request {
            nonce: self.running.challenge(),
            public_key: key,
            endpoint,
            publish_new_key: true,
            previous_public: None,
            floor: self.running.floor,
            applied: self.running.applied,
        }
    }

    pub(in crate::node_enrolment) fn receive(
        &mut self,
        plan: Plan,
    ) -> Result<AppliedRevision, Refusal> {
        self.running.receive(plan)
    }

    pub(in crate::node_enrolment) fn peers(&self) -> BTreeSet<Uuid> {
        self.running.peers()
    }

    pub(in crate::node_enrolment) fn packet(
        &self,
        node: Uuid,
        key: [u8; 32],
        incarnation: u64,
    ) -> bool {
        self.data.snapshot().is_some_and(|snapshot| {
            self.data.release_overlay(OverlayPacket {
                revision: snapshot.stamp,
                peer: PeerIdentity {
                    node,
                    public_key: key,
                    incarnation,
                },
                address: overlay_address(self.running.subject.installation_id, node),
                bytes: 42,
                ingress: true,
            })
        })
    }
}

fn subject() -> SubjectId {
    SubjectId {
        installation_id: Uuid::from_u128(1),
        node_id: Uuid::from_u128(2),
        incarnation: 1,
    }
}

fn plan(subject: SubjectId, revision: u64, nonce: Uuid) -> Plan {
    Plan {
        recipient: subject,
        scope: Scope {
            installation: subject.installation_id,
            epoch: EPOCH,
        },
        revision,
        nonce,
        project_networks: ProjectNetworkProjection::default(),
        peers: vec![PlannedPeer {
            node: Uuid::from_u128(3),
            incarnation: 9,
            public_key: STANDARD.encode([31; 32]),
            endpoint: "192.0.2.3:51820".parse().unwrap(),
        }],
    }
}

#[test]
fn plan_binding_replay_and_deadline_keep_the_gate_closed() {
    let temp = tempfile::tempdir().unwrap();
    let time = Cell::new(Duration::from_secs(3));
    let local = subject();
    let mut machine = Machine::fresh(temp.path(), local, &time);
    let peer = Uuid::from_u128(3);
    assert!(!machine.packet(peer, [31; 32], 9));
    for (field, invalid_plan) in [
        (
            "recipient",
            (|plan: &mut Plan| plan.recipient.node_id = Uuid::from_u128(8)) as fn(&mut Plan),
        ),
        ("incarnation", |plan: &mut Plan| {
            plan.recipient.incarnation += 1
        }),
        ("installation", |plan: &mut Plan| {
            plan.scope.installation = Uuid::from_u128(8)
        }),
        ("epoch", |plan: &mut Plan| plan.scope.epoch += 1),
        ("nonce", |plan: &mut Plan| plan.nonce = Uuid::from_u128(8)),
    ] {
        let mut candidate = plan(local, 10, machine.running.challenge());
        invalid_plan(&mut candidate);
        assert!(machine.receive(candidate).is_err(), "{field}");
        assert!(!machine.packet(peer, [31; 32], 9), "{field}");
    }
    let first = plan(local, 10, machine.running.challenge());
    time.set(Duration::from_secs(9));
    assert_eq!(machine.receive(first.clone()).unwrap().revision, 10);
    assert!(machine.packet(peer, [31; 32], 9));
    assert!(machine.receive(first.clone()).is_err());
    let _ = machine.running.challenge();
    assert!(machine.receive(first).is_err());
    let old = plan(local, 9, machine.running.challenge());
    assert!(machine.receive(old).is_err());
    time.set(Duration::from_secs(22));
    assert!(machine.packet(peer, [31; 32], 9));
    time.set(Duration::from_secs(23));
    assert!(!machine.packet(peer, [31; 32], 9));
    let delayed = plan(local, 11, machine.running.challenge());
    time.set(Duration::from_secs(43));
    assert!(machine.receive(delayed).is_err());
    assert!(!machine.packet(peer, [31; 32], 9));
    let fresh = plan(local, 11, machine.running.challenge());
    machine.receive(fresh).unwrap();
    assert!(machine.packet(peer, [31; 32], 9));
}

/// Runs `run` under a JSON subscriber and returns the level and condition of
/// each event that names one.
pub(crate) fn conditions<T>(run: impl FnOnce() -> T) -> (T, Vec<(String, String)>) {
    #[derive(Clone, Default)]
    struct Buffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let buffer = Buffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    let value = tracing::subscriber::with_default(subscriber, run);
    let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    let events = text
        .lines()
        .filter_map(|line| {
            let event: serde_json::Value = serde_json::from_str(line).ok()?;
            Some((
                event["level"].as_str()?.to_owned(),
                event["fields"]["condition"].as_str()?.to_owned(),
            ))
        })
        .collect();
    (value, events)
}

#[test]
fn repaired_mesh_waits_for_a_fresh_grant_at_the_same_revision() {
    let temp = tempfile::tempdir().unwrap();
    let time = Cell::new(Duration::from_secs(3));
    let local = subject();
    let mut machine = Machine::fresh(temp.path(), local, &time);
    let peer = Uuid::from_u128(3);
    let first = plan(local, 10, machine.running.challenge());
    machine.receive(first.clone()).unwrap();
    assert!(machine.packet(peer, [31; 32], 9));

    machine.data.drift_routes();
    machine.data.inject(Fault::Reject);
    let (changed, events) = conditions(|| machine.running.reconcile());
    assert!(changed);
    assert_eq!(
        events,
        [
            ("WARN", "mesh_enforcement_diverged"),
            ("WARN", "mesh_enforcement_repair_failed")
        ]
        .map(|(level, condition)| (level.to_owned(), condition.to_owned()))
    );
    assert_eq!(machine.running.mesh.enforced(), None);
    assert_eq!(machine.running.deadline, None);
    let before_repair = plan(local, 10, machine.running.challenge());
    assert!(machine.receive(before_repair.clone()).is_err());
    assert!(!machine.packet(peer, [31; 32], 9));

    let in_flight = plan(local, 10, machine.running.challenge());
    // The retry waits out the first backoff.
    let (changed, events) = conditions(|| machine.running.reconcile());
    assert!(!changed && events.is_empty());
    time.set(Duration::from_secs(3) + REPAIR_RETRY_FIRST);
    let (changed, events) = conditions(|| machine.running.reconcile());
    assert!(changed);
    // The divergence was reported once, when found.
    assert_eq!(
        events,
        [("WARN".to_owned(), "mesh_enforcement_repaired".to_owned())]
    );
    let (changed, events) = conditions(|| machine.running.reconcile());
    assert!(!changed && events.is_empty());
    assert_eq!(machine.running.mesh.enforced().unwrap().revision, 10);
    assert_eq!(machine.running.deadline, None);
    assert!(!machine.packet(peer, [31; 32], 9));
    assert!(machine.receive(in_flight).is_err());
    assert!(machine.receive(before_repair).is_err());
    assert!(machine.receive(first).is_err());
    assert_eq!(machine.running.floor, Some(10));
    assert_eq!(machine.running.applied, Some(10));

    time.set(Duration::from_secs(8));
    let fresh = plan(local, 10, machine.running.challenge());
    assert_eq!(machine.receive(fresh).unwrap().revision, 10);
    assert_eq!(machine.running.deadline, Some(time.get() + GRANT_DURATION));
    assert!(machine.packet(peer, [31; 32], 9));
}

#[test]
fn repair_retries_back_off_and_keep_the_challenge_for_a_newer_plan() {
    let temp = tempfile::tempdir().unwrap();
    let time = Cell::new(Duration::from_secs(3));
    let local = subject();
    let mut machine = Machine::fresh(temp.path(), local, &time);
    let peer = Uuid::from_u128(3);
    let first = plan(local, 10, machine.running.challenge());
    machine.receive(first).unwrap();
    let failed = [(
        "WARN".to_owned(),
        "mesh_enforcement_repair_failed".to_owned(),
    )];

    machine.data.drift_routes();
    machine.data.inject(Fault::Reject);
    let (changed, events) = conditions(|| machine.running.reconcile());
    assert!(changed);
    assert_eq!(events[1..], failed);
    // The authority's answer to this challenge arrives after more retries.
    let pending = machine.running.challenge();

    // Each failure doubles the wait before the next attempt. The episode
    // was reported on its first failure, so retries report nothing.
    let mut at = Duration::from_secs(3);
    for wait in [REPAIR_RETRY_FIRST, REPAIR_RETRY_FIRST * 2] {
        time.set(at + wait - Duration::from_millis(1));
        let (changed, events) = conditions(|| machine.running.reconcile());
        assert!(!changed && events.is_empty(), "{wait:?}");
        at += wait;
        time.set(at);
        machine.data.inject(Fault::Reject);
        let (changed, events) = conditions(|| machine.running.reconcile());
        assert!(changed);
        assert!(events.is_empty(), "{events:?}");
    }
    assert!(!machine.packet(peer, [31; 32], 9));

    // A newer plan answers the challenge issued before the failed retries.
    assert_eq!(
        machine.receive(plan(local, 11, pending)).unwrap().revision,
        11
    );
    assert!(machine.packet(peer, [31; 32], 9));

    // The newer plan ended the backoff: the next divergence is checked now.
    machine.data.drift_routes();
    machine.data.inject(Fault::Reject);
    let (changed, events) = conditions(|| machine.running.reconcile());
    assert!(changed);
    assert_eq!(events.len(), 2);
}

#[test]
fn repair_failures_are_reported_once_per_episode_with_a_bounded_reminder() {
    let temp = tempfile::tempdir().unwrap();
    let time = Cell::new(Duration::from_secs(3));
    let local = subject();
    let mut machine = Machine::fresh(temp.path(), local, &time);
    let first = plan(local, 10, machine.running.challenge());
    machine.receive(first).unwrap();
    let event = |condition: &str| ("WARN".to_owned(), condition.to_owned());
    let failed = event("mesh_enforcement_repair_failed");

    machine.data.drift_routes();
    machine.data.inject(Fault::Reject);
    let (_, events) = conditions(|| machine.running.reconcile());
    assert_eq!(events, [event("mesh_enforcement_diverged"), failed.clone()]);
    // Check every second for ten minutes while each attempt fails.
    let mut reports = vec![time.get()];
    let end = time.get() + Duration::from_secs(600);
    while time.get() < end {
        time.set(time.get() + Duration::from_secs(1));
        machine.data.inject(Fault::Reject);
        let (_, events) = conditions(|| machine.running.reconcile());
        if !events.is_empty() {
            assert_eq!(events, std::slice::from_ref(&failed));
            reports.push(time.get());
        }
    }
    // A reminder follows at least a reminder period after the last report
    // and no later than the first attempt after it.
    assert!(reports.len() >= 6, "{reports:?}");
    for pair in reports.windows(2) {
        let gap = pair[1] - pair[0];
        assert!(
            (REPAIR_REMINDER..=REPAIR_REMINDER + REPAIR_RETRY_MAX + Duration::from_secs(1))
                .contains(&gap),
            "{gap:?}"
        );
    }

    // A successful repair ends the episode: the next failure reports at once.
    time.set(time.get() + REPAIR_RETRY_MAX);
    let (_, events) = conditions(|| machine.running.reconcile());
    assert_eq!(events, [event("mesh_enforcement_repaired")]);
    machine.data.drift_routes();
    machine.data.inject(Fault::Reject);
    let (_, events) = conditions(|| machine.running.reconcile());
    assert_eq!(events, [event("mesh_enforcement_diverged"), failed]);
}
#[test]
fn drift_needing_an_operator_is_reported_once_and_never_rewritten() {
    let temp = tempfile::tempdir().unwrap();
    let time = Cell::new(Duration::from_secs(3));
    let local = subject();
    let mut machine = Machine::fresh(temp.path(), local, &time);
    let peer = Uuid::from_u128(3);
    let first = plan(local, 10, machine.running.challenge());
    machine.receive(first).unwrap();
    let needs_operator = (
        "WARN".to_owned(),
        "mesh_enforcement_needs_operator".to_owned(),
    );

    for revision in [11, 12] {
        let installs = machine.data.installs();
        machine.data.drift_host(true);
        let (changed, events) = conditions(|| machine.running.reconcile());
        assert!(changed);
        assert_eq!(
            events,
            [
                ("WARN".to_owned(), "mesh_enforcement_diverged".to_owned()),
                needs_operator.clone(),
            ]
        );
        assert!(!machine.packet(peer, [31; 32], 9));
        // Later checks, at once and past any backoff, report and rewrite
        // nothing while the drift stays.
        for step in [0, 1, 60] {
            time.set(time.get() + Duration::from_secs(step));
            let (_, events) = conditions(|| machine.running.reconcile());
            assert!(events.is_empty(), "{events:?}");
            assert_eq!(machine.data.installs(), installs);
        }
        assert!(!machine.packet(peer, [31; 32], 9));
        // The next check after an operator restores the host repairs it,
        // and a later drift is a new episode reported again.
        machine.data.drift_host(false);
        let (changed, events) = conditions(|| machine.running.reconcile());
        assert!(changed);
        assert_eq!(
            events,
            [("WARN".to_owned(), "mesh_enforcement_repaired".to_owned())]
        );
        assert_eq!(machine.data.installs(), installs + 1);
        let renewal = plan(local, revision, machine.running.challenge());
        machine.receive(renewal).unwrap();
        assert!(machine.packet(peer, [31; 32], 9));
    }
}

#[test]
fn a_journal_fault_during_repair_admits_an_observed_revision_above_the_floor() {
    let temp = tempfile::tempdir().unwrap();
    let time = Cell::new(Duration::from_secs(3));
    let local = subject();
    let mut machine = Machine::fresh(temp.path(), local, &time);
    let peer = Uuid::from_u128(3);
    let first = plan(local, 10, machine.running.challenge());
    machine.receive(first).unwrap();
    // Revision 11 renews the unchanged plan without reserving it.
    time.set(Duration::from_secs(5));
    let renewal = plan(local, 11, machine.running.challenge());
    let renewed = machine.receive(renewal).unwrap();
    assert_eq!(renewed.revision, 10);
    assert_eq!(machine.running.observed_revision, Some(11));
    assert_eq!(machine.running.floor, Some(10));

    // Recording the repair intent has an uncertain outcome.
    machine.data.drift_routes();
    machine.cut.set(Some(Cut::AfterAcknowledge));
    let (changed, events) = conditions(|| machine.running.reconcile());
    assert!(changed);
    assert_eq!(
        events,
        [
            ("WARN", "mesh_enforcement_diverged"),
            ("WARN", "mesh_enforcement_repair_failed")
        ]
        .map(|(level, condition)| (level.to_owned(), condition.to_owned()))
    );
    machine.cut.set(None);
    assert_eq!(machine.running.mesh.enforced(), None);
    assert!(!machine.packet(peer, [31; 32], 9));

    // The confirmed revision cannot reopen, even after the backoff.
    time.set(Duration::from_secs(5) + REPAIR_RETRY_FIRST);
    assert!(!machine.running.reconcile());
    let stale = plan(local, 10, machine.running.challenge());
    assert!(machine.receive(stale).is_err());
    assert!(!machine.packet(peer, [31; 32], 9));
    // Revision 11 was observed but never reserved, so it is above the floor.
    let next = plan(local, 11, machine.running.challenge());
    assert_eq!(machine.receive(next).unwrap().revision, 11);
    assert_eq!(machine.running.floor, Some(11));
    assert!(machine.packet(peer, [31; 32], 9));
}

#[test]
fn journal_cuts_require_a_new_revision_before_reopening() {
    for cut in [
        Cut::AfterReserve,
        Cut::NativeInstall,
        Cut::ReadBack,
        Cut::AfterAcknowledge,
    ] {
        let temp = tempfile::tempdir().unwrap();
        let time = Cell::new(Duration::from_secs(3));
        let local = subject();
        let (adapter, data) = MemoryAdapter::new(Clock(&time));
        let mut first = Machine::open(
            temp.path(),
            local,
            &time,
            data.clone(),
            adapter,
            true,
            Some(cut),
        );
        match cut {
            Cut::NativeInstall => data.inject(Fault::CrashBetweenPeers),
            Cut::ReadBack => data.inject(Fault::ReadBackMismatch),
            _ => {}
        }
        let candidate = plan(local, 10, first.running.challenge());
        assert!(first.receive(candidate).is_err());
        assert!(!first.packet(Uuid::from_u128(3), [31; 32], 9));
        drop(first);
        let mut recovered = Machine::open(
            temp.path(),
            local,
            &time,
            data.clone(),
            data.reconnect(),
            false,
            None,
        );
        assert_eq!(recovered.running.floor, Some(10));
        assert_eq!(
            recovered.running.applied,
            (cut == Cut::AfterAcknowledge).then_some(10)
        );
        for revision in [9, 10] {
            let stale = plan(local, revision, recovered.running.challenge());
            assert!(recovered.receive(stale).is_err());
            assert!(!recovered.packet(Uuid::from_u128(3), [31; 32], 9));
        }
        let fresh = plan(local, 11, recovered.running.challenge());
        recovered.receive(fresh).unwrap();
        assert!(recovered.packet(Uuid::from_u128(3), [31; 32], 9));
    }
}

#[test]
fn mesh_public_key_matches_rfc7748() {
    // Alice's public-key derivation in the RFC 7748 X25519 example.
    let private = STANDARD
        .decode("dwdtCnMYpX08FsFyUbJmRd9ML4frwJkqsXf7pR25LCo=")
        .unwrap()
        .try_into()
        .unwrap();
    let key = LocalKey {
        private,
        pending: true,
        first_use: true,
        previous_public: None,
    };
    assert_eq!(
        key.public_string(),
        "hSDwCYkwp1R0i33ctD73Wg2/Og0mOBr066SpjqqbTmo="
    );
}

#[test]
fn durable_mesh_identity_rotates_without_disclosing_the_private_key() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("state");
    private_file::private_state_dir(&directory).unwrap();
    let local = subject();
    let mut first = IdentityFile::open_or_create(&directory, local, None).unwrap();
    let public = first.key.public();
    assert_ne!(public, first.key.private);
    assert_eq!(
        directory.join(KEY_FILE).metadata().unwrap().mode() & 0o777,
        0o600
    );
    let reopened = IdentityFile::open_or_create(&directory, local, None).unwrap();
    assert_eq!(reopened.key.public(), public);
    first.published(&directory).unwrap();
    IdentityFile::rotate(&directory).unwrap();
    let rotated = IdentityFile::open_or_create(&directory, local, None).unwrap();
    assert_ne!(rotated.key.public(), public);
    assert_eq!(rotated.key.previous_public, Some(public));
    assert!(!rotated.key.first_use && rotated.key.pending);
    assert!(IdentityFile::open_or_create(
        &directory,
        SubjectId {
            incarnation: 2,
            ..local
        },
        None
    )
    .is_err());
}

#[test]
fn mesh_settings_refuse_invalid_names_and_endpoints() {
    let mut config = Config {
        advertise: None,
        listen_port: 51820,
        interface: "cnvwg0".into(),
        socket: "mesh.sock".into(),
    };
    config.validate().unwrap();
    config.advertise = Some("192.0.2.1:51820".parse().unwrap());
    config.validate().unwrap();
    for endpoint in [
        "0.0.0.0:51820",
        "127.0.0.1:51820",
        "192.0.2.1:0",
        "[::ffff:192.0.2.1]:51820",
    ] {
        config.advertise = Some(endpoint.parse().unwrap());
        assert!(config.validate().is_err(), "{endpoint}");
    }
    config.advertise = None;
    for interface in ["", "wireguard-toolong-name", "cnv/mesh", "cnv mesh"] {
        config.interface = interface.into();
        assert!(config.validate().is_err(), "{interface}");
    }
    config.interface = "cnvwg0".into();
    for port in [0, 51821] {
        config.listen_port = port;
        assert!(config.validate().is_err());
    }
}

fn plan_node(identity: SubjectId, public_key: [u8; 32], endpoint: &str) -> Node {
    Node {
        id: identity.node_id,
        name: "Fixture node".into(),
        created_at: 1,
        version: 1,
        inventory: NodeInventory {
            platform: HostPlatform::Linux,
            architecture: "aarch64".into(),
            logical_cpus: 1,
            memory_bytes: 1024,
            gpu_memory_bytes: None,
            reported_at: 1,
            disk: None,
            os_name: None,
            os_version: None,
            virtualisation: None,
            health: None,
        },
        cluster: Box::new(NodeCluster {
            incarnation: identity.incarnation,
            identity: PublicNodeIdentity {
                mesh_public_key: STANDARD.encode(public_key),
                endpoints: vec![format!("wg://{endpoint}")],
                ..PublicNodeIdentity::default()
            },
            ..NodeCluster::default()
        }),
    }
}

#[test]
fn malformed_legacy_peer_cannot_withdraw_other_nodes_plans() {
    let own = subject();
    let peer = SubjectId {
        node_id: Uuid::from_u128(3),
        ..own
    };
    let invalid = SubjectId {
        node_id: Uuid::from_u128(4),
        ..own
    };
    let scope = Scope {
        installation: own.installation_id,
        epoch: EPOCH,
    };
    let nodes = [
        plan_node(own, [16; 32], "192.0.2.2:51820"),
        plan_node(peer, [17; 32], "192.0.2.3:51820"),
        plan_node(invalid, [18; 32], "127.0.0.1:51820"),
    ];
    let request = Request {
        nonce: Uuid::new_v4(),
        public_key: [16; 32],
        endpoint: "192.0.2.2:51820".parse().unwrap(),
        publish_new_key: false,
        previous_public: None,
        floor: None,
        applied: None,
    };
    let plan = Plan::project(own, scope, 1, &nodes, &request).unwrap();
    assert_eq!(
        plan.peers.iter().map(|peer| peer.node).collect::<Vec<_>>(),
        [peer.node_id]
    );
    let previous = SubjectId {
        incarnation: own.incarnation + 1,
        ..own
    };
    assert!(Plan::project(previous, scope, 1, &nodes, &request).is_err());
}

#[test]
fn mesh_key_replacement_requires_exact_predecessor() {
    let own = subject();
    let endpoint = "192.0.2.2:51820";
    let node = plan_node(own, [16; 32], endpoint);
    let mut request = Request {
        nonce: Uuid::new_v4(),
        public_key: [17; 32],
        endpoint: endpoint.parse().unwrap(),
        publish_new_key: true,
        previous_public: None,
        floor: None,
        applied: None,
    };
    for previous in [None, Some([17; 32]), Some([18; 32])] {
        request.previous_public = previous;
        assert!(matches!(
            replacement(&node, &request),
            Err(Failure::Api(ErrorCode::InvalidCredentials))
        ));
    }
    request.previous_public = Some([16; 32]);
    assert_eq!(
        replacement(&node, &request)
            .unwrap()
            .unwrap()
            .mesh_public_key,
        STANDARD.encode([17; 32])
    );
}

#[test]
fn project_prefix_projection_is_versioned_and_binds_the_exact_incarnation() {
    let subject = subject();
    let nonce = Uuid::from_u128(100);
    let mut candidate = plan(subject, 10, nonce);
    let node = NodeActor {
        node_id: candidate.peers[0].node,
        incarnation: candidate.peers[0].incarnation,
    };
    let prefix = canaveral_mesh::ProjectPrefix::try_from(
        "10.128.0.64".parse::<std::net::Ipv4Addr>().unwrap(),
    )
    .unwrap();
    let route = ProjectNetworkRoute { node, prefix };
    candidate.project_networks.routes.push(route);
    let projection = candidate.clone().for_request(subject, nonce).unwrap();
    assert_eq!(projection.project_prefixes[&node.node_id], [prefix].into());

    let mut wrong = candidate.clone();
    wrong.project_networks.version += 1;
    assert!(wrong.for_request(subject, nonce).is_err());
    let mut duplicate = candidate.clone();
    duplicate.project_networks.routes.push(route);
    assert!(duplicate.for_request(subject, nonce).is_err());
    candidate.project_networks.routes[0].node.incarnation += 1;
    assert!(candidate.for_request(subject, nonce).is_err());
}

/// The resolver and the ingress grant use a report only while the daemon
/// keeps refreshing it: a gate the worker closed reaches both within the
/// report's freshness even though the kernel deadline it last reported is
/// still ahead.
#[test]
fn installed_prefixes_need_a_fresh_report_with_an_open_gate() {
    let runtime = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let time = Cell::new(Duration::from_secs(100));
    let clock = Clock(&time);
    let boot = clock.boot_id();
    let prefix = canaveral_mesh::ProjectPrefix::try_from(
        "10.128.0.64".parse::<std::net::Ipv4Addr>().unwrap(),
    )
    .unwrap();
    let peer = |node: u128, direct: bool| PeerStatus {
        node_id: Uuid::from_u128(node),
        node_incarnation: 9,
        overlay_address: overlay_address(Uuid::from_u128(1), Uuid::from_u128(node)),
        revision_applied: 10,
        last_handshake_age_ms: None,
        direct_path_verified: direct,
        project_prefixes: vec![prefix],
        endpoint: None,
        underlay_route_missing: false,
    };
    let write = |gate: GateState, fresh_until: Option<(Uuid, Duration)>| {
        let report = StatusReport {
            state_directory: state.path().canonicalize().unwrap(),
            observed_at: now(),
            fresh_until,
            status: Status {
                condition: Condition::MeshEnforced,
                gate,
                peers: vec![peer(3, true), peer(4, false)],
                kernel_deadline: Some((boot, Duration::from_secs(120))),
                needs_operator: None,
            },
        };
        crate::private_file::write(
            &runtime.path().join(STATUS_FILE),
            &serde_json::to_vec(&report).unwrap(),
            true,
        )
        .unwrap();
    };
    let read = || installed_project_prefixes_at(runtime.path(), state.path(), Some(clock));
    let grant = |node: u128| {
        runtime_grant_at(
            runtime.path(),
            state.path(),
            subject(),
            Uuid::from_u128(node),
            &clock,
        )
    };
    let fresh = Some((boot, time.get() + REPORT_FRESHNESS));
    let expected = BTreeSet::from([(
        NodeActor {
            node_id: Uuid::from_u128(3),
            incarnation: 9,
        },
        prefix,
    )]);

    write(GateState::Open, fresh);
    assert_eq!(read(), expected, "only verified direct paths count");
    assert_eq!(grant(2), Some(20_000), "a local controller has no peer");
    assert_eq!(
        grant(3),
        Some(20_000),
        "the kernel deadline bounds the grant"
    );
    assert_eq!(
        grant(4),
        None,
        "the controller needs a verified direct path"
    );
    assert!(installed_project_prefixes_at(runtime.path(), state.path(), None::<Clock>).is_empty());
    // A refresh that stops leaves the report stale before the grant ends.
    time.set(Duration::from_secs(100) + REPORT_FRESHNESS);
    assert!(read().is_empty());
    assert_eq!(grant(3), None);
    assert_eq!(grant(2), None);
    let fresh = Some((boot, time.get() + REPORT_FRESHNESS));
    write(GateState::Open, fresh);
    assert_eq!(read(), expected);
    // The next refresh after a repair reports the gate closed.
    write(GateState::Closed, fresh);
    assert!(read().is_empty());
    assert_eq!(grant(3), None);
    assert_eq!(grant(2), None);
    // Reports from before the freshness bound, or another boot, never count.
    write(GateState::Open, None);
    assert!(read().is_empty());
    assert_eq!(grant(3), None);
    assert_eq!(grant(2), None);
    write(
        GateState::Open,
        Some((Uuid::from_u128(5), time.get() + REPORT_FRESHNESS)),
    );
    assert!(read().is_empty());
    assert_eq!(grant(3), None);
    assert_eq!(grant(2), None);
    // The kernel deadline still bounds a fresh report.
    time.set(Duration::from_secs(120));
    write(GateState::Open, Some((boot, time.get() + REPORT_FRESHNESS)));
    assert!(read().is_empty());
    // The kernel deadline is exclusive for both local and remote controllers.
    assert_eq!(grant(3), None);
    assert_eq!(grant(2), None);
}

/// A refused plan names its reason, including the adapter's own cause,
/// instead of a generic unavailable error.
#[test]
fn refused_plans_name_their_reason() {
    let temp = tempfile::tempdir().unwrap();
    let time = Cell::new(Duration::from_secs(3));
    let local = subject();
    let mut machine = Machine::fresh(temp.path(), local, &time);
    let reason = |result: Result<AppliedRevision, Refusal>| result.unwrap_err().to_string();

    assert_eq!(
        reason(machine.receive(plan(local, 10, Uuid::from_u128(8)))),
        "no challenge is outstanding for this answer"
    );
    let mut foreign = plan(local, 10, machine.running.challenge());
    foreign.recipient.node_id = Uuid::from_u128(8);
    assert_eq!(
        reason(machine.receive(foreign)),
        "plan does not match this host's challenge, identity or scope"
    );
    let late = plan(local, 10, machine.running.challenge());
    time.set(Duration::from_secs(3) + GRANT_DURATION);
    assert_eq!(
        reason(machine.receive(late)),
        "answer arrived outside its grant window"
    );
    machine.data.inject(Fault::Reject);
    let rejected = plan(local, 10, machine.running.challenge());
    assert_eq!(
        reason(machine.receive(rejected)),
        "install and read back peer plan: mesh adapter failed: injected mesh apply failure"
    );
    let stale = plan(local, 10, machine.running.challenge());
    assert_eq!(
        reason(machine.receive(stale)),
        "revision 10 is not above the durable floor 10"
    );
    let first = plan(local, 12, machine.running.challenge());
    machine.receive(first).unwrap();
    let older = plan(local, 11, machine.running.challenge());
    assert_eq!(
        reason(machine.receive(older)),
        "revision 11 is older than observed revision 12"
    );
    machine.data.inject(Fault::CloseGate);
    // A changed peer needs a fresh apply, which closes the gate first.
    let mut closing = plan(local, 13, machine.running.challenge());
    closing.peers[0].incarnation = 10;
    assert!(reason(machine.receive(closing)).starts_with("close the gate before applying: "));
}

/// The provisioner's host routes to mesh endpoints can vanish without a
/// route notification, for example when a network manager restart removes
/// the uplink address. The daemon looks them up on each status refresh:
/// a missing route marks the affected paths unverified and names a
/// condition for the operator, once per episode with a reminder.
#[test]
fn a_missing_underlay_route_is_named_and_marks_its_paths_unverified() {
    use std::{cell::RefCell, collections::BTreeMap, net::Ipv4Addr};
    let local: SocketAddr = "198.18.124.2:51820".parse().unwrap();
    let endpoint = |last: u8| SocketAddr::from((Ipv4Addr::new(198, 18, 124, last), 51820));
    let peer = |node: u128, last: u8| PeerStatus {
        node_id: Uuid::from_u128(node),
        node_incarnation: 1,
        overlay_address: overlay_address(Uuid::from_u128(1), Uuid::from_u128(node)),
        revision_applied: 3,
        last_handshake_age_ms: Some(10),
        direct_path_verified: true,
        project_prefixes: Vec::new(),
        endpoint: Some(endpoint(last)),
        underlay_route_missing: false,
    };
    let status = || Status {
        condition: Condition::MeshEnforced,
        gate: GateState::Open,
        peers: vec![peer(3, 1), peer(4, 3)],
        kernel_deadline: None,
        needs_operator: None,
    };
    let owned = HostRoute {
        prefix: 32,
        protocol: OWNED_ROUTE_PROTOCOL,
        unicast: true,
    };
    // The routes this namespace holds, by endpoint; absent means the
    // lookup falls through to the default route.
    let routes = RefCell::new(BTreeMap::<Ipv4Addr, Result<HostRoute, ()>>::new());
    let lookup = |destination: Ipv4Addr| match routes.borrow().get(&destination) {
        Some(Ok(route)) => Ok(Some(*route)),
        Some(Err(())) => Err(io::Error::other("lookup failed")),
        None => Ok(Some(HostRoute {
            prefix: 0,
            protocol: 16,
            unicast: true,
        })),
    };
    let start = std::time::Instant::now();
    let mut underlay = Underlay::default();
    let mut check = |at: Duration| {
        let mut status = status();
        let (_, events) = conditions(|| underlay.check(local, &mut status, lookup, start + at));
        (status, events)
    };
    let flags = |status: &Status| {
        status
            .peers
            .iter()
            .map(|peer| (peer.direct_path_verified, peer.underlay_route_missing))
            .collect::<Vec<_>>()
    };
    let missing = ("WARN".to_owned(), UNDERLAY_ROUTE_MISSING.to_owned());

    // A namespace without the provisioned local endpoint route is not the
    // provisioned host namespace: nothing is checked.
    let (checked, events) = check(Duration::ZERO);
    assert_eq!(flags(&checked), [(true, false), (true, false)]);
    assert!(checked.needs_operator.is_none() && events.is_empty());

    for last in [1, 2, 3] {
        routes
            .borrow_mut()
            .insert(Ipv4Addr::new(198, 18, 124, last), Ok(owned));
    }
    let (checked, events) = check(Duration::from_secs(1));
    assert_eq!(flags(&checked), [(true, false), (true, false)]);
    assert!(checked.needs_operator.is_none() && events.is_empty());

    // The uplink address flap removes one peer route.
    routes.borrow_mut().remove(&Ipv4Addr::new(198, 18, 124, 1));
    let (checked, events) = check(Duration::from_secs(2));
    assert_eq!(flags(&checked), [(false, true), (true, false)]);
    assert_eq!(
        checked.needs_operator.as_deref(),
        Some(UNDERLAY_ROUTE_MISSING)
    );
    assert_eq!(events, std::slice::from_ref(&missing));
    let report = serde_json::to_value(&checked).unwrap();
    assert_eq!(report["needsOperator"], UNDERLAY_ROUTE_MISSING);
    assert_eq!(report["peers"][0]["underlayRouteMissing"], true);
    assert!(report["peers"][1].get("underlayRouteMissing").is_none());
    // Unchanged, it is reported again only after the reminder period.
    let (_, events) = check(Duration::from_secs(2) + REPAIR_REMINDER - Duration::from_millis(1));
    assert!(events.is_empty());
    let (_, events) = check(Duration::from_secs(2) + REPAIR_REMINDER);
    assert_eq!(events, std::slice::from_ref(&missing));
    // Another /32 of a foreign protocol, or a failed lookup, is no
    // provisioned route either; a changed set is reported at once.
    routes.borrow_mut().insert(
        Ipv4Addr::new(198, 18, 124, 1),
        Ok(HostRoute {
            protocol: 4,
            ..owned
        }),
    );
    routes
        .borrow_mut()
        .insert(Ipv4Addr::new(198, 18, 124, 3), Err(()));
    let (checked, events) = check(Duration::from_secs(100));
    assert_eq!(flags(&checked), [(false, true), (false, true)]);
    assert_eq!(events, std::slice::from_ref(&missing));
    // Losing the local endpoint route cuts every path.
    for last in [1, 3] {
        routes
            .borrow_mut()
            .insert(Ipv4Addr::new(198, 18, 124, last), Ok(owned));
    }
    routes.borrow_mut().remove(&Ipv4Addr::new(198, 18, 124, 2));
    let (checked, events) = check(Duration::from_secs(101));
    assert_eq!(flags(&checked), [(false, true), (false, true)]);
    assert_eq!(events, std::slice::from_ref(&missing));

    // Restoring the routes ends the episode.
    routes
        .borrow_mut()
        .insert(Ipv4Addr::new(198, 18, 124, 2), Ok(owned));
    let (checked, events) = check(Duration::from_secs(102));
    assert_eq!(flags(&checked), [(true, false), (true, false)]);
    assert!(checked.needs_operator.is_none());
    assert_eq!(
        events,
        [("INFO".to_owned(), "mesh_underlay_route_restored".to_owned())]
    );
    let (_, events) = check(Duration::from_secs(103));
    assert!(events.is_empty());
}
