use super::*;
use crate::store::MemoryTransaction;
use std::collections::{BTreeMap, BTreeSet};

thread_local! {
    static CHECK_EPHEMERAL: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Applies a command, then checks the whole ephemeral and permanent state
/// against their invariants. Every command a test applies goes through here.
fn apply(tx: &mut MemoryTransaction, command: Command) -> StorageResult<Outcome> {
    let outcome = super::apply(tx, command)?;
    if CHECK_EPHEMERAL.get() {
        super::assert_invariants(tx, &outcome);
    }
    Ok(outcome)
}

/// Turns the per-command invariant check off for the rest of this test, for
/// timing tests that seed partial indexes directly or apply too many commands
/// to check the whole state after each.
fn skip_ephemeral_invariants() {
    CHECK_EPHEMERAL.set(false);
}

const AT: u64 = 10;
const CONTROL: NodeActor = NodeActor {
    node_id: Uuid::from_u128(1),
    incarnation: 1,
};
const HOST: NodeActor = NodeActor {
    node_id: Uuid::from_u128(2),
    incarnation: 1,
};
const SECOND: NodeActor = NodeActor {
    node_id: Uuid::from_u128(3),
    incarnation: 1,
};

fn id(id: u128) -> Uuid {
    Uuid::from_u128(id)
}

fn verifier(mark: u8) -> Verifier {
    let encoded = serde_json::to_value([mark; 32]).unwrap();
    serde_json::from_value(encoded).unwrap()
}

fn amounts(values: [u64; 4]) -> Resources {
    let [cpu_millicores, memory_bytes, disk_bytes, gpu_memory_bytes] = values;
    Resources {
        cpu_millicores,
        memory_bytes,
        disk_bytes,
        gpu_memory_bytes,
    }
}

fn dimensions(resources: Resources) -> [u64; 4] {
    [
        resources.cpu_millicores,
        resources.memory_bytes,
        resources.disk_bytes,
        resources.gpu_memory_bytes,
    ]
}

fn inventory(physical: [u64; 4], at: u64) -> NodeInventory {
    let [cpus, memory, disk, gpu] = physical;
    NodeInventory {
        platform: HostPlatform::Linux,
        architecture: "aarch64".into(),
        logical_cpus: u32::try_from(cpus).unwrap(),
        memory_bytes: memory,
        gpu_memory_bytes: Some(gpu),
        reported_at: at,
        disk: Some(DiskInventory {
            total_bytes: disk,
            available_bytes: disk,
        }),
        os_name: None,
        os_version: None,
        virtualisation: None,
        health: None,
    }
}

fn budgets() -> NodeBudgets {
    NodeBudgets {
        volume_bytes: 0,
        permanent: amounts([250, 320, 420, 510]),
        ephemeral: amounts([450, 480, 560, 610]),
        headroom: amounts([50, 60, 70, 80]),
        failover_reserve: Some(amounts([100, 110, 120, 130])),
    }
}

fn fixture_ca(index: u8) -> PublicControlCa {
    let encoded = match index {
        1 => include_str!("../../tests/fixtures/control-ca-1.b64"),
        2 => include_str!("../../tests/fixtures/control-ca-2.b64"),
        _ => panic!("missing CA fixture"),
    };
    PublicControlCa::from_base64(encoded).unwrap()
}

fn fixture_issuer() -> ControlCaIssuer {
    ControlCaIssuer {
        node_id: CONTROL.node_id,
        ca_fingerprint: fixture_ca(1).fingerprint().to_owned(),
    }
}

pub(super) fn node(actor: NodeActor, control: bool) -> Node {
    Node {
        id: actor.node_id,
        name: "Fixture node".into(),
        created_at: AT,
        version: 1,
        inventory: inventory([2, 1_500, 1_600, 1_700], AT),
        cluster: Box::new(NodeCluster {
            roles: NodeRoles {
                control,
                host: BTreeSet::from([HostRole::Vm]),
            },
            control_ca: control.then(|| fixture_ca(1)),
            budgets: budgets(),
            identity: PublicNodeIdentity {
                mesh_public_key: format!("public-{}", actor.node_id),
                enrolment_public_key: None,
                certificate_fingerprint: Some(format!("cert-{}", actor.node_id)),
                certificate_issuer: None,
                endpoints: vec![],
                revision: 1,
            },
            ..NodeCluster::default()
        }),
    }
}

fn put_resource(tx: &mut MemoryTransaction, subject: Subject, resource: Resource) {
    tx.put(RecordKey::Subject(subject), Record::Resource(resource))
        .unwrap();
}

#[test]
fn operator_node_usage_aggregates_charges_without_exposing_assignments() {
    let (mut tx, operator) = fixture();
    let reservation = ReservationRequest {
        workload_id: id(801),
        failover: true,
        organisation_id: Some(id(802)),
        workload_kind: WorkloadKind::General,
        preemptible: false,
        bucket: Bucket::Permanent,
        architecture: "aarch64".into(),
        role: HostRole::Vm,
        resources: amounts([275, 300, 410, 505]),
        borrowed: amounts([50, 10, 0, 0]),
    };
    tx.put(
        RecordKey::CapacityLedger(HOST.node_id),
        Record::CapacityLedger(CapacityLedger {
            revision: 7,
            reservations: [(id(803), reservation)].into_iter().collect(),
            volume_copies: BTreeMap::new(),
        }),
    )
    .unwrap();
    let query = Query {
        actor: operator,
        at: AT,
        kind: QueryKind::NodeUsage {
            node_id: HOST.node_id,
        },
    };
    let View::NodeUsage(usage) = read_view(&tx, query).unwrap().unwrap().value else {
        panic!("missing operator usage projection");
    };
    assert_eq!(usage.ledger_revision, 7);
    assert_eq!(usage.permanent.reserved, amounts([225, 290, 410, 505]));
    assert_eq!(usage.permanent.free, amounts([25, 30, 10, 5]));
    assert_eq!(usage.ephemeral.reserved, amounts([50, 10, 0, 0]));
    assert_eq!(usage.ephemeral.free, amounts([400, 470, 560, 610]));
    assert_eq!(usage.headroom, budgets().headroom);
    let json = serde_json::to_string(&usage).unwrap();
    for private in [id(801), id(802), id(803)] {
        assert!(!json.contains(&private.to_string()));
    }
}

fn put_node(tx: &mut MemoryTransaction, node: Node) {
    put_resource(
        tx,
        Subject::Object(obj(Collection::Nodes, node.id)),
        Resource::Node(node),
    );
}

fn put_person(tx: &mut MemoryTransaction, mark: u8, operator: bool) -> (Actor, Uuid) {
    let account = id(100 + u128::from(mark));
    put_resource(
        tx,
        Subject::Account(account),
        Resource::Account(Account {
            id: account,
            display_name: "Fixture account".into(),
            operator,
            created_at: AT,
            version: 1,
        }),
    );
    let verifier = verifier(mark);
    tx.put(
        RecordKey::Session(verifier),
        Record::Session {
            session: Session {
                id: account,
                account_id: account,
                created_at: AT,
                expires_at: 20_000,
            },
            revoked: false,
        },
    )
    .unwrap();
    (Actor::Session(verifier), account)
}

fn fixture() -> (MemoryTransaction, Actor) {
    let mut tx = MemoryTransaction::default();
    put_resource(
        &mut tx,
        Subject::Installation,
        Resource::Installation(Installation {
            id: id(90),
            name: "Fixture installation".into(),
            created_at: AT,
            version: 1,
        }),
    );
    put_node(&mut tx, node(CONTROL, true));
    put_node(&mut tx, node(HOST, false));
    put_node(&mut tx, node(SECOND, false));
    let (operator, _) = put_person(&mut tx, 1, true);
    (tx, operator)
}

fn fixture_node(tx: &impl Reader, actor: NodeActor) -> Node {
    mutation::current_node(tx, actor).unwrap_or_else(|_| panic!("missing fixture node"))
}

#[test]
fn protected_admission_is_internal_immutable_and_bound_to_the_active_execution() {
    let (mut tx, operator) = fixture();
    let position = LeasePosition {
        term: 1,
        index: 51,
        leader: CONTROL.node_id,
    };
    let execution = ProtectedExecution {
        installation_id: id(90),
        workload_id: id(91),
        node: HOST,
        generation: 3,
        execution_generation: id(92),
        epoch: LEASE_EPOCH,
        boot_origin: id(93),
        supervisor_origin: 5,
    };
    let admission = LeaseAdmission {
        binding: crate::LeaseBinding::Vm,
        execution,
        permit_id: 4,
        admission: LeasePosition {
            index: 52,
            ..position
        },
        required_revocation: 50,
        roster: position,
        voter_keys_digest: [7; 32],
    };
    let renewal = LeaseRenewal {
        execution,
        challenge: 11,
        sent_nanos: 19,
        roster: position,
        voter_keys_digest: [7; 32],
        duration_nanos: LEASE_DURATION_NS,
        term_floor: 1,
        permit_id: admission.permit_id,
        admission: admission.admission,
        required_revocation: admission.required_revocation,
    };
    let admit = Mutation::AdmitProtectedExecution { admission };
    let renew = Mutation::RenewProtectedExecution {
        renewal,
        committing_term: 1,
    };
    let retire = Mutation::RetireProtectedExecution {
        execution_generation: execution.execution_generation,
    };
    let query = QueryKind::LeaseAdmission {
        execution_generation: execution.execution_generation,
    };
    let propose = |tx: &mut MemoryTransaction, actor, mutation| {
        apply(
            tx,
            Command::V2(CommandV2 {
                actor,
                at: AT,
                operation: None,
                if_match: None,
                mutation,
            }),
        )
        .unwrap()
    };
    for actor in [
        operator,
        Actor::Anonymous,
        Actor::Node(HOST),
        Actor::Setup(verifier(61)),
        Actor::Join(verifier(62)),
        Actor::ProjectKey(verifier(63)),
    ] {
        assert!(read_as(&tx, actor, query.clone()).is_err());
        for mutation in [admit.clone(), renew.clone(), retire.clone()] {
            assert!(matches!(
                propose(&mut tx, actor, mutation),
                Outcome::V1(Applied::Rejected(_))
            ));
        }
    }
    assert_eq!(
        read_as(&tx, Actor::Internal, query.clone()),
        Ok(View::LeaseAdmission(None))
    );
    assert_eq!(
        propose(&mut tx, Actor::Internal, retire.clone()),
        Applied::Rejected(ErrorCode::NotFound).into()
    );
    tx.put(
        RecordKey::AssignmentNode(execution.workload_id),
        Record::AssignmentNode(HOST.node_id),
    )
    .unwrap();
    assert_eq!(
        check_lease_renewal(&tx, &renewal).unwrap(),
        Err(LeaseRefusal::NotAdmitted)
    );
    // The isolated index proves a reservation alone grants no lease authority.
    // Remove it before full-state invariant checks resume.
    tx.put(
        RecordKey::AssignmentNode(execution.workload_id),
        Record::Pruned,
    )
    .unwrap();
    let changes = tx.change_bounds().unwrap();
    assert_eq!(
        propose(&mut tx, Actor::Internal, admit.clone()),
        Applied::Empty.into()
    );
    assert_eq!(
        propose(&mut tx, Actor::Internal, admit.clone()),
        Applied::Empty.into()
    );
    let mut conflicting = admission;
    conflicting.permit_id += 1;
    assert_eq!(
        propose(
            &mut tx,
            Actor::Internal,
            Mutation::AdmitProtectedExecution {
                admission: conflicting
            }
        ),
        Applied::Rejected(ErrorCode::AlreadyExists).into()
    );
    let another_execution = LeaseAdmission {
        execution: ProtectedExecution {
            execution_generation: id(97),
            ..execution
        },
        ..admission
    };
    assert_eq!(
        propose(
            &mut tx,
            Actor::Internal,
            Mutation::AdmitProtectedExecution {
                admission: another_execution
            }
        ),
        Applied::Rejected(ErrorCode::AlreadyExists).into()
    );
    assert_eq!(
        read_as(&tx, Actor::Internal, query.clone()),
        Ok(View::LeaseAdmission(Some(admission)))
    );
    assert_eq!(
        propose(&mut tx, Actor::Internal, renew.clone()),
        Applied::Empty.into()
    );
    assert_eq!(
        propose(&mut tx, Actor::Internal, renew.clone()),
        Applied::Rejected(ErrorCode::AlreadyExists).into()
    );
    assert_eq!(
        propose(
            &mut tx,
            Actor::Internal,
            Mutation::RenewProtectedExecution {
                committing_term: 1,
                renewal: LeaseRenewal {
                    sent_nanos: renewal.sent_nanos + 1,
                    ..renewal
                },
            }
        ),
        Applied::Rejected(ErrorCode::OperationConflict).into()
    );
    let repropose = |tx: &mut MemoryTransaction, renewal, committing_term| {
        propose(
            tx,
            Actor::Internal,
            Mutation::RenewProtectedExecution {
                renewal,
                committing_term,
            },
        )
    };
    let ledger_key = RecordKey::LeaseAdmission(execution.execution_generation);
    let row = serde_json::to_vec(&tx.get(&ledger_key).unwrap().unwrap()).unwrap();
    tx.put(ledger_key, serde_json::from_slice(&row).unwrap())
        .unwrap();
    assert_eq!(
        repropose(&mut tx, renewal, 1),
        Applied::Rejected(ErrorCode::AlreadyExists).into()
    );
    assert_eq!(repropose(&mut tx, renewal, 2), Applied::Empty.into());
    let changed = LeaseRenewal {
        sent_nanos: renewal.sent_nanos + 1,
        ..renewal
    };
    assert_eq!(
        repropose(&mut tx, changed, 3),
        Applied::Rejected(ErrorCode::OperationConflict).into()
    );
    let next = LeaseRenewal {
        challenge: renewal.challenge + 1,
        ..renewal
    };
    assert_eq!(
        repropose(&mut tx, next, 2),
        Applied::Rejected(ErrorCode::OperationConflict).into()
    );
    let next = LeaseRenewal {
        sent_nanos: next.sent_nanos + 1,
        ..next
    };
    assert_eq!(repropose(&mut tx, next, 2), Applied::Empty.into());
    assert_eq!(
        repropose(
            &mut tx,
            LeaseRenewal {
                sent_nanos: next.sent_nanos + 1,
                ..renewal
            },
            3
        ),
        Applied::Rejected(ErrorCode::OperationConflict).into()
    );
    for (modified, reason) in [
        (
            LeaseRenewal {
                permit_id: admission.permit_id + 1,
                ..renewal
            },
            LeaseRefusal::ExecutionMismatch,
        ),
        (
            LeaseRenewal {
                execution: ProtectedExecution {
                    node: SECOND,
                    ..execution
                },
                ..renewal
            },
            LeaseRefusal::ExecutionMismatch,
        ),
        (
            LeaseRenewal {
                execution: ProtectedExecution {
                    generation: 99,
                    ..execution
                },
                ..renewal
            },
            LeaseRefusal::ExecutionMismatch,
        ),
        (
            LeaseRenewal {
                execution: ProtectedExecution {
                    boot_origin: id(999),
                    ..execution
                },
                ..renewal
            },
            LeaseRefusal::ExecutionMismatch,
        ),
        (
            LeaseRenewal {
                execution: ProtectedExecution {
                    supervisor_origin: 99,
                    ..execution
                },
                ..renewal
            },
            LeaseRefusal::ExecutionMismatch,
        ),
        (
            LeaseRenewal {
                execution: ProtectedExecution {
                    epoch: 2,
                    ..execution
                },
                ..renewal
            },
            LeaseRefusal::UnsupportedEpoch,
        ),
        (
            LeaseRenewal {
                duration_nanos: 1,
                ..renewal
            },
            LeaseRefusal::InvalidRequest,
        ),
        (
            LeaseRenewal {
                required_revocation: 0,
                ..renewal
            },
            LeaseRefusal::ExecutionMismatch,
        ),
        (
            LeaseRenewal {
                roster: LeasePosition {
                    index: 50,
                    ..position
                },
                ..renewal
            },
            LeaseRefusal::RosterMismatch,
        ),
        (
            LeaseRenewal {
                voter_keys_digest: [8; 32],
                ..renewal
            },
            LeaseRefusal::RosterMismatch,
        ),
    ] {
        assert_eq!(
            check_lease_renewal(&tx, &modified).unwrap(),
            Err(reason),
            "{modified:?}"
        );
    }
    assert_eq!(tx.change_bounds().unwrap(), changes);
    let active = fixture_node(&tx, HOST);
    let mut inactive = active.clone();
    inactive.cluster.state = NodeState::Joining;
    put_node(&mut tx, inactive);
    assert_eq!(
        check_lease_renewal(&tx, &renewal).unwrap(),
        Err(LeaseRefusal::NotAdmitted)
    );
    let mut reincarnated = active.clone();
    reincarnated.cluster.incarnation += 1;
    put_node(&mut tx, reincarnated);
    assert_eq!(
        check_lease_renewal(&tx, &renewal).unwrap(),
        Err(LeaseRefusal::NotAdmitted)
    );
    assert_eq!(
        propose(&mut tx, Actor::Internal, renew),
        Applied::Rejected(ErrorCode::InvalidRequest).into()
    );
    put_node(&mut tx, active);
    assert_eq!(
        propose(&mut tx, Actor::Internal, retire.clone()),
        Applied::Empty.into()
    );
    assert_eq!(
        propose(&mut tx, Actor::Internal, retire),
        Applied::Empty.into()
    );
    assert_eq!(
        read_as(&tx, Actor::Internal, query),
        Ok(View::LeaseAdmission(None))
    );
    assert_eq!(
        check_lease_renewal(&tx, &renewal).unwrap(),
        Err(LeaseRefusal::NotAdmitted)
    );
    assert_eq!(
        propose(&mut tx, Actor::Internal, admit),
        Applied::Rejected(ErrorCode::AlreadyExists).into()
    );
}

#[test]
fn operator_role_loss_refuses_established_installation_scope() {
    let (mut tx, operator) = fixture();
    let kind = QueryKind::WatchCheckpoint(WatchScope::Installation);
    let grant = read_as(&tx, operator, kind.clone()).unwrap();
    let View::WatchCheckpoint(grant) = grant else {
        panic!("installation watch grant missing")
    };
    let View::Me(me) = read_as(&tx, operator, QueryKind::Me).unwrap() else {
        panic!("operator account missing");
    };
    let subject = Subject::Account(me.account.id);
    let key = RecordKey::Subject(subject);
    let Some(Record::Resource(Resource::Account(mut account))) = tx.get(&key).unwrap() else {
        panic!("operator account missing");
    };
    account.operator = false;
    put_resource(&mut tx, subject, Resource::Account(account));
    assert!(matches!(
        read_as(&tx, operator, kind),
        Err(ErrorCode::Forbidden | ErrorCode::NotFound)
    ));
    let result = scan_changes(
        &tx,
        Scope {
            actor: operator,
            watch: WatchScope::Installation,
            grant,
            at: AT,
            limit: 1,
        },
        Cursor::default(),
    );
    assert!(matches!(
        result,
        Ok(Err(ErrorCode::Forbidden | ErrorCode::NotFound))
    ));
}

fn command(actor: Actor, seq: u64, version: Option<u64>, mutation: Mutation) -> CommandV2 {
    CommandV2 {
        actor,
        at: AT + seq,
        if_match: version,
        operation: Some(Operation {
            id: id(u128::from(seq)),
            fingerprint: Fingerprint::of(&seq.to_be_bytes()),
        }),
        mutation,
    }
}

fn run(tx: &mut MemoryTransaction, command: CommandV2) -> Applied {
    let at = maintenance::clock(tx).unwrap().at.max(command.at);
    maintenance::advance(tx, at).unwrap();
    let Outcome::V1(applied) = apply(tx, Command::V2(command)).unwrap();
    applied
}

fn read_as(tx: &impl Reader, actor: Actor, kind: QueryKind) -> Result<View, ErrorCode> {
    read_view(
        tx,
        Query {
            actor,
            at: AT,
            kind,
        },
    )
    .unwrap()
    .map(|view| view.value)
}

struct Rng(u64);

impl Rng {
    fn next(&mut self, bound: u64) -> u64 {
        // SplitMix64 output permutation. No low-bit alternation.
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        (x ^ (x >> 31)) % bound
    }

    fn dimensions(&mut self, max: [u64; 4]) -> [u64; 4] {
        max.map(|cap| self.next(cap + 1))
    }
}

#[derive(Clone, Debug)]
enum Step {
    Reserve {
        job: u64,
        target: NodeActor,
        bucket: Bucket,
        values: Resources,
        failover: bool,
        preemptible: bool,
        stale: bool,
    },
    Release {
        job: u64,
        target: NodeActor,
        stale: bool,
    },
    Hold {
        target: NodeActor,
        hold: PlacementHold,
    },
    Configure {
        role: Option<bool>,
        budgets: NodeBudgets,
        stale: bool,
    },
    SetDefaults {
        budgets: NodeBudgets,
        stale: bool,
    },
    Inventory([u64; 4]),
    Remove {
        force: bool,
        stale: bool,
    },
}

fn generated_budgets(rng: &mut Rng) -> NodeBudgets {
    let permanent = rng.dimensions([900, 850, 820, 810]);
    let ephemeral = rng.dimensions([900, 850, 820, 810]);
    NodeBudgets {
        volume_bytes: 0,
        permanent: amounts(permanent),
        ephemeral: amounts(ephemeral),
        headroom: amounts(rng.dimensions([100, 80, 90, 110])),
        failover_reserve: Some(amounts(rng.dimensions(ephemeral))),
    }
}

fn generate(seed: u64) -> Vec<Step> {
    let mut rng = Rng(seed);
    (0..96)
        .map(|_| {
            let stale = rng.next(8) == 0;
            let target = [HOST, SECOND, THIRD][rng.next(3) as usize];
            let job = rng.next(16);
            match rng.next(36) {
                0..=17 => {
                    let bucket = if rng.next(2) == 0 {
                        Bucket::Permanent
                    } else {
                        Bucket::Ephemeral
                    };
                    let sizes = rng.dimensions([500, 520, 525, 515]);
                    let failover = bucket == Bucket::Permanent && rng.next(2) == 0;
                    let preemptible = bucket == Bucket::Ephemeral && rng.next(2) == 0;
                    Step::Reserve {
                        job,
                        target,
                        bucket,
                        values: amounts(sizes),
                        failover,
                        preemptible,
                        stale,
                    }
                }
                18..=23 => Step::Release { job, target, stale },
                24..=26 => Step::Configure {
                    role: (rng.next(2) == 0).then(|| rng.next(2) == 0),
                    budgets: generated_budgets(&mut rng),
                    stale,
                },
                27..=28 => Step::SetDefaults {
                    budgets: generated_budgets(&mut rng),
                    stale,
                },
                29..=30 => Step::Inventory(rng.dimensions([3, 1500, 1700, 1800])),
                31..=32 => Step::Hold {
                    target,
                    hold: PlacementHold {
                        fenced: rng.next(2) == 0,
                        draining: rng.next(2) == 0,
                    },
                },
                _ => Step::Remove {
                    force: rng.next(2) == 0,
                    stale,
                },
            }
        })
        .collect()
}

fn expected_usage(
    reservations: &BTreeMap<Uuid, (Uuid, ReservationRequest)>,
    node: Uuid,
) -> [[u128; 4]; 3] {
    let mut totals = [[0; 4]; 3];
    for (owner, request) in reservations.values().filter(|(owner, _)| *owner == node) {
        assert_eq!(*owner, node);
        for (i, (size, loan)) in dimensions(request.resources)
            .into_iter()
            .zip(dimensions(request.borrowed))
            .enumerate()
        {
            if request.bucket == Bucket::Permanent {
                totals[0][i] += u128::from(size) - u128::from(loan);
                totals[1][i] += u128::from(loan);
                totals[2][i] += u128::from(loan);
            } else {
                totals[1][i] += u128::from(size);
            }
        }
    }
    totals
}

fn expected_non_preemptible(
    reservations: &BTreeMap<Uuid, (Uuid, ReservationRequest)>,
    node: Uuid,
) -> [u128; 4] {
    let mut total = [0; 4];
    for (_, item) in reservations.values().filter(|(owner, item)| {
        *owner == node && item.bucket == Bucket::Ephemeral && !item.preemptible
    }) {
        for (sum, size) in total.iter_mut().zip(dimensions(item.resources)) {
            *sum += u128::from(size);
        }
    }
    total
}

// Owner decision, 10 December 2026: non-preemptible ephemeral usage never
// exceeds the ephemeral budget minus the failover reserve, in any dimension.
fn breaches_reserve_cap(
    reservations: &BTreeMap<Uuid, (Uuid, ReservationRequest)>,
    node: Uuid,
    budgets: NodeBudgets,
) -> bool {
    let ephemeral = dimensions(budgets.ephemeral);
    let reserve = dimensions(budgets.failover_reserve.unwrap_or_default());
    expected_non_preemptible(reservations, node)
        .into_iter()
        .enumerate()
        .any(|(i, used)| used > u128::from(ephemeral[i].saturating_sub(reserve[i])))
}

fn assert_model(
    tx: &MemoryTransaction,
    model: &BTreeMap<Uuid, (Uuid, ReservationRequest)>,
    target: NodeActor,
) -> bool {
    let node = fixture_node(tx, target);
    let ledger = mutation::node_ledger(tx, target.node_id).unwrap();
    let expected = model
        .iter()
        .filter(|(_, (owner, _))| *owner == target.node_id)
        .map(|(id, (_, request))| (*id, request.clone()))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(ledger.reservations, expected);
    let actual = ledger.usage();
    let usage = [
        dimensions(actual.0),
        dimensions(actual.1),
        dimensions(actual.2),
    ];
    let oracle = expected_usage(model, target.node_id);
    assert_eq!(usage.map(|group| group.map(u128::from)), oracle);
    let budgets = node.cluster.budgets;
    assert!(
        !breaches_reserve_cap(model, target.node_id, budgets),
        "non-preemptible usage occupies the failover reserve"
    );
    let caps = dimensions(node.inventory.capacity());
    let over = (0..4).any(|i| {
        let [permanent, ephemeral, borrowed] = oracle.map(|totals| totals[i]);
        permanent > u128::from(dimensions(budgets.permanent)[i])
            || ephemeral > u128::from(dimensions(budgets.ephemeral)[i])
            || borrowed > u128::from(dimensions(budgets.failover_reserve.unwrap_or_default())[i])
            || permanent + ephemeral + u128::from(dimensions(budgets.headroom)[i])
                > u128::from(caps[i])
    });
    assert_eq!(node.cluster.over_committed, over);
    over
}

const THIRD: NodeActor = NodeActor {
    node_id: Uuid::from_u128(4),
    incarnation: 1,
};

fn check_sequence(seed: u64, sequence: &[Step]) -> [bool; 6] {
    let (mut tx, operator) = fixture();
    let mut cluster = Rng(seed ^ 0x1234_5678);
    put_node(&mut tx, node(THIRD, false));
    for actor in [HOST, SECOND, THIRD] {
        let mut candidate = fixture_node(&tx, actor);
        candidate.inventory = inventory(
            [
                2 + cluster.next(2),
                1_900 + cluster.next(400),
                1_900 + cluster.next(400),
                1_900 + cluster.next(400),
            ],
            AT,
        );
        candidate.cluster.budgets = generated_budgets(&mut cluster);
        if cluster.next(5) == 0 {
            candidate.cluster.roles.host.clear();
        }
        put_node(&mut tx, candidate);
    }
    let mut model = BTreeMap::new();
    let mut witnesses = [false; 6];
    for (step, entry) in sequence.iter().enumerate() {
        let seq = step as u64 + 1;
        let node = fixture_node(&tx, HOST);
        let stale_version = |stale| Some(node.version + u64::from(stale));
        let (actor, version, mut mutation, stale) = match *entry {
            Step::Reserve {
                job,
                target,
                bucket,
                values,
                failover,
                preemptible,
                stale,
            } => (
                Actor::Node(CONTROL),
                None,
                Mutation::Assign {
                    node: target,
                    expected_revision: mutation::node_ledger(&tx, target.node_id).unwrap().revision
                        + u64::from(stale),
                    workload_id: id(u128::from(job)),
                    request: PlacementRequest {
                        organisation_id: None,
                        workload_kind: WorkloadKind::General,
                        preemptible,
                        bucket,
                        architecture: "aarch64".into(),
                        role: HostRole::Vm,
                        resources: values,
                        failover,
                        required_node: None,
                        excluded_nodes: Default::default(),
                    },
                    slot: None,
                },
                stale,
            ),
            Step::Release { job, target, stale } => (
                Actor::Node(CONTROL),
                None,
                Mutation::Unassign {
                    node: target,
                    expected_revision: mutation::node_ledger(&tx, target.node_id).unwrap().revision
                        + u64::from(stale),
                    workload_id: id(u128::from(job)),
                },
                stale,
            ),
            Step::Hold { target, hold } => (
                Actor::Node(CONTROL),
                None,
                Mutation::SetPlacementHold {
                    node: target,
                    expected_revision: mutation::node_ledger(&tx, target.node_id).unwrap().revision,
                    hold,
                },
                false,
            ),
            Step::Configure {
                role,
                budgets,
                stale,
            } => (
                operator,
                stale_version(stale),
                Mutation::ConfigureNode {
                    tenancy: None,
                    node: HOST,
                    name: None,
                    roles: role.map(|vm| NodeRoles {
                        control: false,
                        host: vm.then_some(HostRole::Vm).into_iter().collect(),
                    }),
                    budgets: Some(budgets),
                },
                stale,
            ),
            Step::SetDefaults { budgets, stale } => (
                operator,
                Some(mutation::node_defaults(&tx).unwrap().version + u64::from(stale)),
                Mutation::SetNodeDefaults {
                    roles: NodeRoles::default(),
                    budgets,
                },
                stale,
            ),
            Step::Inventory(caps) => (
                Actor::Node(HOST),
                None,
                Mutation::ReportInventory {
                    node_id: HOST.node_id,
                    incarnation: HOST.incarnation,
                    inventory: inventory(caps, AT + seq),
                },
                false,
            ),
            Step::Remove { force, stale } => (
                operator,
                stale_version(stale),
                Mutation::RemoveNode { node: HOST, force },
                stale,
            ),
        };
        let planned = if let Mutation::Assign {
            node,
            expected_revision,
            workload_id,
            request,
            ..
        } = &mut mutation
        {
            if seq.is_multiple_of(2) {
                request.required_node = Some(node.node_id);
            }
            if cluster.next(3) == 0 {
                request
                    .excluded_nodes
                    .insert([HOST, SECOND, THIRD][cluster.next(3) as usize].node_id);
            }
            let hosts = [HOST, SECOND, THIRD].map(|actor| fixture_node(&tx, actor));
            let ledgers = [HOST, SECOND, THIRD]
                .map(|actor| mutation::node_ledger(&tx, actor.node_id).unwrap());
            let mut candidates = std::array::from_fn::<_, 3, _>(|i| PlacementNode {
                node: &hosts[i],
                ledger: &ledgers[i],
            });
            let assignment_reserved = model.contains_key(workload_id);
            let decision = place(PlacementSnapshot {
                nodes: &candidates,
                request,
                assignment_reserved,
            });
            let mut expected = Vec::new();
            for candidate in candidates {
                let oracle = if assignment_reserved {
                    Err(ErrorCode::AssignmentAlreadyReserved)
                } else {
                    oracle_general(request, candidate.node, &model)
                };
                let actual = place(PlacementSnapshot {
                    nodes: &[candidate],
                    request,
                    assignment_reserved,
                });
                match (oracle, actual) {
                    (Ok(loan), PlacementDecision::Place { borrowed, .. }) => {
                        assert_eq!(loan, borrowed)
                    }
                    (Err(expected_reason), PlacementDecision::Blocked { reason, .. }) => {
                        assert_eq!(expected_reason, reason)
                    }
                    result => panic!("oracle/placement mismatch: {result:?}"),
                }
                expected.push((candidate, oracle));
            }
            for i in (1..candidates.len()).rev() {
                candidates.swap(i, cluster.next((i + 1) as u64) as usize);
            }
            assert_eq!(
                decision,
                place(PlacementSnapshot {
                    nodes: &candidates,
                    request,
                    assignment_reserved
                })
            );
            match decision {
                PlacementDecision::Place {
                    node: chosen,
                    expected_revision: revision,
                    ..
                } => {
                    let best = expected
                        .iter()
                        .filter_map(|(candidate, result)| {
                            result
                                .ok()
                                .map(|loan| (loan != Resources::default(), candidate.node.id))
                        })
                        .min()
                        .unwrap();
                    assert_eq!(chosen.node_id, best.1);
                    *node = chosen;
                    *expected_revision = revision + u64::from(stale);
                }
                PlacementDecision::Blocked { reason, .. } => {
                    assert!(expected.iter().all(|(_, result)| result.is_err()));
                    let (candidate, _) = expected
                        .into_iter()
                        .find(|(_, result)| *result == Err(reason))
                        .unwrap();
                    *node = NodeActor {
                        node_id: candidate.node.id,
                        incarnation: candidate.node.cluster.incarnation,
                    };
                    *expected_revision = candidate.ledger.revision + u64::from(stale);
                }
            }
            Some(decision)
        } else {
            None
        };
        let cap_breach = matches!(&mutation, Mutation::ConfigureNode { budgets: Some(budgets), .. }
            if breaches_reserve_cap(&model, HOST.node_id, *budgets));
        let outcome = run(&mut tx, command(actor, seq, version, mutation.clone()));
        if outcome == Applied::Rejected(ErrorCode::FailoverReserveOccupied) {
            assert!(cap_breach);
            witnesses[5] = true;
        } else if cap_breach {
            assert!(matches!(outcome, Applied::Rejected(_)));
        }
        match planned {
            Some(_) if stale => {
                assert_eq!(outcome, Applied::Rejected(ErrorCode::VersionConflict))
            }
            Some(PlacementDecision::Place { node, borrowed, .. }) => {
                let Mutation::Assign { workload_id, .. } = mutation else {
                    unreachable!()
                };
                assert!(matches!(outcome, Applied::Resource(Resource::Node(_))));
                assert_eq!(
                    mutation::node_ledger(&tx, node.node_id)
                        .unwrap()
                        .reservations[&workload_id]
                        .borrowed,
                    borrowed
                );
            }
            Some(PlacementDecision::Blocked { reason, .. }) => {
                assert_eq!(outcome, Applied::Rejected(reason))
            }
            None => {}
        }
        if !matches!(outcome, Applied::Rejected(_)) {
            assert!(!stale);
            match mutation {
                Mutation::Assign {
                    workload_id, node, ..
                } => {
                    let actual = mutation::node_ledger(&tx, node.node_id)
                        .unwrap()
                        .reservations[&workload_id]
                        .clone();
                    assert!(model.insert(workload_id, (node.node_id, actual)).is_none());
                    assert!(!assert_model(&tx, &model, node));
                    witnesses[0] = true;
                }
                Mutation::Unassign {
                    node, workload_id, ..
                } => {
                    if model
                        .get(&workload_id)
                        .is_some_and(|(owner, _)| *owner == node.node_id)
                    {
                        model.remove(&workload_id);
                        assert_eq!(
                            tx.get(&RecordKey::AssignmentNode(workload_id)).unwrap(),
                            None
                        );
                        witnesses[1] = true;
                    }
                }
                Mutation::SetPlacementHold { node, hold, .. } if hold.fenced => {
                    model.retain(|_, (owner, _)| *owner != node.node_id);
                }
                Mutation::ReportInventory { .. } => witnesses[2] = true,
                Mutation::RemoveNode { force: true, .. } => {
                    witnesses[3] |= model.values().any(|(owner, _)| *owner == HOST.node_id);
                }
                _ => {}
            }
        }
        witnesses[4] |= assert_model(&tx, &model, HOST);
        assert_model(&tx, &model, SECOND);
        assert_model(&tx, &model, THIRD);
        for (&key, &(owner, _)) in &model {
            assert_eq!(
                tx.get(&RecordKey::AssignmentNode(key)).unwrap(),
                Some(Record::AssignmentNode(owner))
            );
        }
    }
    witnesses
}

#[test]
fn generated_cluster_commands_preserve_capacity() {
    // proptest is unavailable in the offline registry. Replay the printed seed
    // with CANAVERAL_LEDGER_SEED and bisect the sequence to isolate the failure.
    let requested = std::env::var("CANAVERAL_LEDGER_SEED")
        .ok()
        .map(|s| s.parse::<u64>().unwrap());
    let mut observed = [false; 6];
    for seed in requested.map_or_else(|| (72_001..72_193).collect::<Vec<_>>(), |seed| vec![seed]) {
        eprintln!("scheduler ledger seed {seed}");
        let mut sequence = generate(seed);
        match std::panic::catch_unwind(|| check_sequence(seed, &sequence)) {
            Ok(found) => {
                for (total, found) in observed.iter_mut().zip(found) {
                    *total |= found;
                }
            }
            Err(_) => {
                let mut keep = sequence.len() / 2;
                while keep > 0 {
                    let mut start = 0;
                    while start < sequence.len() {
                        let end = (start + keep).min(sequence.len());
                        let mut reduced = sequence.clone();
                        reduced.drain(start..end);
                        if std::panic::catch_unwind(|| check_sequence(seed, &reduced)).is_err() {
                            sequence = reduced;
                        } else {
                            start = end;
                        }
                    }
                    keep /= 2;
                }
                panic!(
                    "ledger property failed with seed {seed}, minimized sequence: {sequence:#?}"
                );
            }
        }
    }
    if requested.is_none() {
        assert!(observed.into_iter().all(|seen| seen), "{observed:?}");
    }
}

fn join_claim(node: Uuid, key: &str) -> Mutation {
    Mutation::EnrolNode {
        node_id: node,
        previous_incarnation: None,
        name: "Joining".into(),
        inventory: inventory([2, 1_500, 1_600, 1_700], AT),
        mesh_public_key: key.into(),
        enrolment_public_key: None,
        endpoints: vec![],
    }
}

fn token(tx: &mut MemoryTransaction, mark: u8, state: JoinTokenState, expires_at: u64) -> Actor {
    let token_id = id(u128::from(mark));
    let object = obj(Collection::JoinTokens, token_id);
    tx.put(
        RecordKey::JoinVerifier(verifier(mark)),
        Record::Grant(object),
    )
    .unwrap();
    put_resource(
        tx,
        Subject::Object(object),
        Resource::JoinToken(JoinToken {
            id: token_id,
            name: None,
            roles: None,
            state,
            used_by: None,
            created_at: AT,
            expires_at,
            version: 1,
        }),
    );
    Actor::Join(verifier(mark))
}

#[test]
fn enrolment_replays_only_matching_receipts_and_bindings() {
    let (mut tx, _) = fixture();
    let actor = token(&mut tx, 40, JoinTokenState::Available, 1000);
    let request = join_claim(id(41), "joining-key");
    let original = command(actor, 1, None, request.clone());
    let outcome = run(&mut tx, original.clone());
    assert!(matches!(outcome, Applied::Resource(Resource::Node(_))));
    assert_eq!(run(&mut tx, original.clone()), outcome);
    let mut changed = original;
    if let Mutation::EnrolNode { name, .. } = &mut changed.mutation {
        *name = "Different request".into();
    }
    changed.operation.as_mut().unwrap().fingerprint = Fingerprint::of(b"changed");
    assert_eq!(
        run(&mut tx, changed),
        Applied::Rejected(ErrorCode::OperationConflict)
    );
    assert_eq!(
        run(&mut tx, command(actor, 2, None, request.clone())),
        outcome
    );
    let fresh = token(&mut tx, 42, JoinTokenState::Available, 1000);
    assert_eq!(
        run(&mut tx, command(fresh, 3, None, request.clone())),
        Applied::Rejected(ErrorCode::InvalidCredentials)
    );
    let joined = NodeActor {
        node_id: id(41),
        incarnation: 1,
    };
    assert!(matches!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                4,
                None,
                Mutation::ActivateNode {
                    node: joined,
                    certificate_fingerprint: "issued".into(),
                    certificate_issuer: fixture_issuer(),
                    control_ca: None,
                }
            )
        ),
        Applied::Resource(Resource::Node(_))
    ));
    for (actor, seq) in [(actor, 1), (actor, 5), (fresh, 6)] {
        assert_eq!(
            run(&mut tx, command(actor, seq, None, request.clone())),
            Applied::Rejected(ErrorCode::InvalidCredentials)
        );
    }
    assert_eq!(fixture_node(&tx, joined).cluster.state, NodeState::Active);
}

#[test]
fn bound_join_replays_recover_after_token_expiry_only_with_the_bound_key() {
    let (mut tx, _) = fixture();
    // Commands run at AT + seq, so these tokens expire after sequence 4.
    let expires_at = AT + 5;
    let keyed = token(&mut tx, 40, JoinTokenState::Available, expires_at);
    let keyless = token(&mut tx, 50, JoinTokenState::Available, expires_at);
    let unused = token(&mut tx, 60, JoinTokenState::Available, expires_at);
    let node = NodeActor {
        node_id: id(41),
        incarnation: 1,
    };
    let with_key = |key: Option<&str>| {
        let mut claim = join_claim(node.node_id, "joining-mesh-key");
        let Mutation::EnrolNode {
            enrolment_public_key,
            ..
        } = &mut claim
        else {
            unreachable!()
        };
        *enrolment_public_key = key.map(str::to_owned);
        claim
    };
    let bound = with_key(Some("bound-enrolment-key"));
    let Applied::Resource(Resource::Node(joining)) =
        run(&mut tx, command(keyed, 1, None, bound.clone()))
    else {
        panic!("claim failed")
    };
    assert_eq!(joining.cluster.state, NodeState::Joining);
    assert!(matches!(
        run(
            &mut tx,
            command(keyless, 2, None, join_claim(id(51), "keyless-mesh-key"))
        ),
        Applied::Resource(Resource::Node(_))
    ));

    // The tokens have expired. New claims stay refused, and a replay of a
    // bound claim needs the bound enrolment key.
    assert_eq!(
        run(
            &mut tx,
            command(unused, 10, None, join_claim(id(61), "late-mesh-key"))
        ),
        Applied::Rejected(ErrorCode::InvalidCredentials)
    );
    assert_eq!(
        run(
            &mut tx,
            command(keyless, 11, None, join_claim(id(51), "keyless-mesh-key"))
        ),
        Applied::Rejected(ErrorCode::InvalidCredentials)
    );
    for claim in [with_key(Some("other-key")), with_key(None)] {
        assert_eq!(
            run(&mut tx, command(keyed, 12, None, claim)),
            Applied::Rejected(ErrorCode::InvalidCredentials)
        );
    }
    let Applied::Resource(Resource::Node(resumed)) =
        run(&mut tx, command(keyed, 13, None, bound.clone()))
    else {
        panic!("bound claim did not resume after expiry")
    };
    assert_eq!(resumed.cluster.state, NodeState::Joining);
    assert_eq!(resumed.cluster.incarnation, joining.cluster.incarnation);

    // Activation commits and its reply is lost. After expiry the bound key
    // still recovers the committed identity without another write.
    let Applied::Resource(Resource::Node(active)) = run(
        &mut tx,
        command(
            Actor::Node(CONTROL),
            14,
            None,
            Mutation::ActivateNode {
                node,
                certificate_fingerprint: "first-leaf".into(),
                certificate_issuer: fixture_issuer(),
                control_ca: None,
            },
        ),
    ) else {
        panic!("activation failed")
    };
    let bounds = tx.change_bounds().unwrap();
    assert_eq!(
        run(&mut tx, command(keyed, 15, None, bound)),
        Applied::Resource(Resource::Node(active))
    );
    assert_eq!(
        run(
            &mut tx,
            command(keyed, 16, None, with_key(Some("other-key")))
        ),
        Applied::Rejected(ErrorCode::InvalidCredentials)
    );
    assert_eq!(tx.change_bounds().unwrap(), bounds);
}

#[test]
fn activated_join_recovery_requires_the_original_token_and_current_enrolled_key() {
    let (mut tx, _) = fixture();
    let join = token(&mut tx, 40, JoinTokenState::Available, 1000);
    let node = NodeActor {
        node_id: id(41),
        incarnation: 1,
    };
    let mut request = join_claim(node.node_id, "joining-mesh-key");
    let Mutation::EnrolNode {
        enrolment_public_key,
        ..
    } = &mut request
    else {
        unreachable!()
    };
    *enrolment_public_key = Some("original-enrolled-key".into());
    let original = command(join, 1, None, request.clone());
    let first = run(&mut tx, original.clone());
    assert!(matches!(first, Applied::Resource(Resource::Node(_))));
    let applied = run(
        &mut tx,
        command(
            Actor::Node(CONTROL),
            2,
            None,
            Mutation::ActivateNode {
                node,
                certificate_fingerprint: "first-leaf".into(),
                certificate_issuer: fixture_issuer(),
                control_ca: None,
            },
        ),
    );
    let Applied::Resource(Resource::Node(active)) = applied else {
        panic!("activation failed")
    };
    let bounds = tx.change_bounds().unwrap();
    assert_eq!(run(&mut tx, original.clone()), first);
    assert_eq!(
        run(&mut tx, command(join, 3, None, request.clone())),
        Applied::Resource(Resource::Node(active.clone()))
    );
    assert_eq!(tx.change_bounds().unwrap(), bounds);
    let mut wrong = request.clone();
    let Mutation::EnrolNode {
        enrolment_public_key,
        ..
    } = &mut wrong
    else {
        unreachable!()
    };
    *enrolment_public_key = Some("wrong-key".into());
    assert_eq!(
        run(&mut tx, command(join, 4, None, wrong)),
        Applied::Rejected(ErrorCode::InvalidCredentials)
    );

    let mut other = fixture_node(&tx, HOST);
    other.cluster.identity.enrolment_public_key = Some("already-enrolled".into());
    put_node(&mut tx, other);
    let replace = |key: &str| Mutation::ReplaceNodeEnrolmentKey {
        node,
        previous_key: "original-enrolled-key".into(),
        replacement_key: key.into(),
    };
    assert_eq!(
        run(
            &mut tx,
            command(Actor::Node(CONTROL), 5, None, replace("already-enrolled"))
        ),
        Applied::Rejected(ErrorCode::NodeIdentityInUse)
    );
    let result = run(
        &mut tx,
        command(Actor::Node(CONTROL), 6, None, replace("new-enrolled-key")),
    );
    let Applied::Resource(Resource::Node(rotated)) = result else {
        panic!("replacement failed")
    };
    assert_eq!(
        rotated.cluster.identity.enrolment_public_key.as_deref(),
        Some("new-enrolled-key")
    );
    assert_eq!(
        rotated.cluster.identity.certificate_fingerprint,
        active.cluster.identity.certificate_fingerprint
    );
    assert_eq!(
        run(&mut tx, original),
        Applied::Rejected(ErrorCode::InvalidCredentials)
    );
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Lookup {
    Verifier,
    Token,
    Binding,
    Node,
    Other,
}

struct Counting<'a> {
    base: &'a mut MemoryTransaction,
    lookups: std::cell::RefCell<Vec<Lookup>>,
}

impl Reader for Counting<'_> {
    fn get(&self, key: &RecordKey) -> StorageResult<Option<Record>> {
        self.lookups.borrow_mut().push(match key {
            RecordKey::JoinVerifier(_) => Lookup::Verifier,
            RecordKey::Subject(Subject::Object(Object {
                collection: Collection::JoinTokens,
                ..
            })) => Lookup::Token,
            RecordKey::JoinBinding(_) => Lookup::Binding,
            RecordKey::Subject(Subject::Object(Object {
                collection: Collection::Nodes,
                ..
            })) => Lookup::Node,
            _ => Lookup::Other,
        });
        self.base.get(key)
    }
    fn objects(
        &self,
        collection: Collection,
        after: Option<Uuid>,
        limit: usize,
    ) -> StorageResult<Vec<(Object, Record)>> {
        panic!("credential rejection must not scan {collection:?} {after:?} {limit}");
    }
    fn change_bounds(&self) -> StorageResult<(Cursor, Cursor)> {
        self.base.change_bounds()
    }
    fn change_rows(&self, after: Cursor, limit: usize) -> StorageResult<Vec<ChangeRecord>> {
        self.base.change_rows(after, limit)
    }
}

impl Transaction for Counting<'_> {
    fn put(&mut self, key: RecordKey, record: Record) -> StorageResult<()> {
        self.base.put(key, record)
    }
    fn append_change(&mut self, subject: Subject, change: Change) -> StorageResult<()> {
        self.base.append_change(subject, change)
    }
}

#[test]
fn rejected_join_claims_use_equal_lookup_sequences() {
    let (mut tx, _) = fixture();
    let revoked = token(&mut tx, 40, JoinTokenState::Revoked, 1000);
    let expired = token(&mut tx, 41, JoinTokenState::Available, AT);
    let used = token(&mut tx, 42, JoinTokenState::Available, 1000);
    assert!(matches!(
        run(
            &mut tx,
            command(used, 1, None, join_claim(id(50), "bound-key"))
        ),
        Applied::Resource(Resource::Node(_))
    ));
    for actor in [Actor::Join(verifier(99)), revoked, expired, used] {
        let mut counting = Counting {
            base: &mut tx,
            lookups: Default::default(),
        };
        assert_eq!(
            apply_command(
                &mut counting,
                &command(actor, 2, None, join_claim(id(50), "wrong-key"))
            )
            .unwrap_or_else(|error| match error {
                Failure::Rejected(code) => Applied::Rejected(code).into(),
                Failure::Store(error) => panic!("{error:?}"),
            }),
            Applied::Rejected(ErrorCode::InvalidCredentials).into()
        );
        assert_eq!(
            counting.lookups.into_inner(),
            [
                Lookup::Verifier,
                Lookup::Token,
                Lookup::Binding,
                Lookup::Node
            ]
        );
    }
}

#[test]
fn identity_changes_require_issuance_authority_and_unique_material() {
    let (mut tx, operator) = fixture();
    let original = fixture_node(&tx, HOST);
    for (actor, seq) in [(Actor::Node(HOST), 1), (operator, 2)] {
        let mut identity = original.cluster.identity.clone();
        identity.certificate_fingerprint = Some("forged".into());
        assert_eq!(
            run(
                &mut tx,
                command(
                    actor,
                    seq,
                    Some(1),
                    Mutation::RotateNodeIdentity {
                        node: HOST,
                        identity,
                    }
                )
            ),
            Applied::Rejected(ErrorCode::CertificateChangeForbidden)
        );
    }
    let mut identity = original.cluster.identity.clone();
    identity.mesh_public_key = fixture_node(&tx, SECOND)
        .cluster
        .identity
        .mesh_public_key
        .clone();
    assert_eq!(
        run(
            &mut tx,
            command(
                Actor::Node(HOST),
                3,
                Some(1),
                Mutation::RotateNodeIdentity {
                    node: HOST,
                    identity,
                }
            )
        ),
        Applied::Rejected(ErrorCode::NodeIdentityInUse)
    );
    assert_eq!(fixture_node(&tx, HOST), original);
    let mut joining = fixture_node(&tx, SECOND);
    joining.cluster.state = NodeState::Joining;
    put_node(&mut tx, joining);
    let fingerprint = original
        .cluster
        .identity
        .certificate_fingerprint
        .clone()
        .unwrap();
    assert_eq!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                4,
                None,
                Mutation::ActivateNode {
                    node: SECOND,
                    certificate_fingerprint: fingerprint,
                    certificate_issuer: fixture_issuer(),
                    control_ca: None,
                }
            )
        ),
        Applied::Rejected(ErrorCode::NodeIdentityInUse)
    );
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum AccessCase {
    Report,
    Configure,
    Defaults,
    CreateToken,
    RevokeToken,
    Enrol,
    Activate,
    PublishCa,
    ConfirmSet,
    ReplaceKey,
    Remove,
    Rotate,
    Assign,
    Unassign,
    Hold,
    EditNode,
}

fn access_case(mutation: &Mutation) -> Option<AccessCase> {
    use AccessCase::*;
    Some(match mutation {
        Mutation::ReportInventory { .. } => Report,
        Mutation::ConfigureNode { .. } => Configure,
        Mutation::SetNodeDefaults { .. } => Defaults,
        Mutation::CreateJoinToken { .. } => CreateToken,
        Mutation::RevokeJoinToken { .. } => RevokeToken,
        Mutation::EnrolNode { .. } => Enrol,
        Mutation::ActivateNode { .. } => Activate,
        Mutation::PublishControlCa { .. } => PublishCa,
        Mutation::ConfirmControlSet { .. } => ConfirmSet,
        Mutation::ReplaceNodeEnrolmentKey { .. } => ReplaceKey,
        Mutation::RemoveNode { .. } => Remove,
        Mutation::RotateNodeIdentity { .. } => Rotate,
        Mutation::Assign { .. } | Mutation::AssignPermanent { .. } => Assign,
        Mutation::Unassign { .. } => Unassign,
        Mutation::SetPlacementHold { .. } => Hold,
        Mutation::EditNode { .. } => EditNode,
        Mutation::ObserveHost { .. }
        | Mutation::AdmitProtectedExecution { .. }
        | Mutation::RenewProtectedExecution { .. }
        | Mutation::RetireProtectedExecution { .. }
        | Mutation::Initialise { .. }
        | Mutation::RefreshOperatorSetup { .. }
        | Mutation::EditInstallation { .. }
        | Mutation::CreateOrganisation { .. }
        | Mutation::EditOrganisation { .. }
        | Mutation::CreateOrganisationMember { .. }
        | Mutation::EditOrganisationMember { .. }
        | Mutation::IssueSetup { .. }
        | Mutation::IssueFirstOwnerSetup { .. }
        | Mutation::CreateProject { .. }
        | Mutation::EditProject { .. }
        | Mutation::CreateProjectMember { .. }
        | Mutation::EditProjectMember { .. }
        | Mutation::CreateProjectKey { .. }
        | Mutation::Delete { .. }
        | Mutation::EditMe { .. }
        | Mutation::RedeemSetup { .. }
        | Mutation::AcceptSetup { .. }
        | Mutation::SignIn { .. }
        | Mutation::SignOut
        | Mutation::CreateVolume { .. }
        | Mutation::GrowVolume { .. }
        | Mutation::DeleteVolume { .. }
        | Mutation::AllocateVolume { .. }
        | Mutation::GrantVolumeAttachments { .. }
        | Mutation::RefreshPermanentVolumes { .. }
        | Mutation::BeginVolumeOperation { .. }
        | Mutation::ReportVolume { .. }
        | Mutation::ClearVolumeHold { .. }
        | Mutation::DiscardVolumeCopy { .. }
        | Mutation::CreatePermanent { .. }
        | Mutation::EditPermanent { .. }
        | Mutation::DeletePermanent { .. }
        | Mutation::ManagePermanent { .. }
        | Mutation::PermitPermanentReport { .. }
        | Mutation::ReportPermanent { .. }
        | Mutation::SetPermanentProtection { .. }
        | Mutation::FinishServiceScaleDown { .. }
        | Mutation::ReportServiceProbe { .. }
        | Mutation::RefreshServiceReadiness { .. }
        | Mutation::UpdatePermanentRun { .. }
        | Mutation::FencePermanentExecution { .. }
        | Mutation::ConfirmPermanentRemoval { .. }
        | Mutation::RelativeTime { .. }
        | Mutation::AdvanceClock { .. }
        | Mutation::SetEphemeralCeiling { .. }
        | Mutation::SetEphemeralPolicy { .. }
        | Mutation::SubmitEphemeral { .. }
        | Mutation::CancelEphemeral { .. }
        | Mutation::AdmitEphemeral { .. }
        | Mutation::ReadyEphemeral { .. }
        | Mutation::RenewEphemeral { .. }
        | Mutation::ReleaseEphemeral { .. }
        | Mutation::ExpireEphemeral { .. }
        | Mutation::NoticeEphemeralPreemption { .. }
        | Mutation::CancelEphemeralPreemption { .. }
        | Mutation::FinishEphemeralPreemption { .. }
        | Mutation::FailEphemeral { .. }
        | Mutation::IssueLeaseKey { .. }
        | Mutation::RemotePlacement { .. }
        | Mutation::SetHostnameLimits { .. }
        | Mutation::SetSharedWebListeners { .. }
        | Mutation::ClaimHostname { .. }
        | Mutation::VerifyHostname { .. }
        | Mutation::RefreshHostnameProof { .. }
        | Mutation::WithdrawHostname { .. }
        | Mutation::AuthorizeHostnameServing { .. }
        | Mutation::ObserveHostnameNode { .. }
        | Mutation::CheckHostnameWrappingKey { .. }
        | Mutation::UpdateHostnameAcmeAccount { .. }
        | Mutation::BeginHostnameOrder { .. }
        | Mutation::UpdateHostnameOrder { .. }
        | Mutation::FinishHostnameOrder { .. }
        | Mutation::IssueIngressProjection { .. }
        | Mutation::SetIngressLimits { .. }
        | Mutation::SetIngressAddresses { .. }
        | Mutation::SetIngressDelegation { .. }
        | Mutation::SetIngressPermission { .. }
        | Mutation::PublishIngress { .. }
        | Mutation::WithdrawIngress { .. }
        | Mutation::ConfirmIngressWithdrawal { .. }
        | Mutation::DestroyEphemeral { .. } => return None,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Who {
    Operator,
    Owner,
    Member,
    Viewer,
    Key,
    ForeignOwner,
    Anonymous,
    Revoked,
    SelfNode,
    OtherNode,
    StaleNode,
    Control,
    Internal,
    Join,
}

fn put_tenant(
    tx: &mut MemoryTransaction,
    project: ProjectScope,
    people: &[(Uuid, OrganisationRole, ProjectRole)],
) {
    put_resource(
        tx,
        Subject::Object(obj(Collection::Organisations, project.organisation_id)),
        Resource::Organisation(Organisation {
            id: project.organisation_id,
            name: "Fixture organisation".into(),
            state: OrganisationState::Active,
            owner_setup: OwnerSetup::Complete,
            created_at: AT,
            version: 1,
            member_count: people.len() as u64,
            project_count: 1,
        }),
    );
    put_resource(
        tx,
        Subject::Object(project_object(project)),
        Resource::Project(Project {
            id: project.project_id,
            project,
            name: "Fixture project".into(),
            created_at: AT,
            version: 1,
        }),
    );
    for &(account, organisation_role, project_role) in people {
        let member = obj(
            Collection::OrganisationMembers {
                organisation_id: project.organisation_id,
            },
            account,
        );
        put_resource(
            tx,
            Subject::Object(member),
            Resource::OrganisationMember(OrganisationMember {
                id: account,
                organisation_id: project.organisation_id,
                account_id: Some(account),
                display_name: None,
                role: organisation_role,
                created_at: AT,
                version: 1,
            }),
        );
        tx.put(
            RecordKey::OrganisationGrant(project.organisation_id, account),
            Record::Grant(member),
        )
        .unwrap();
        let grant = obj(Collection::ProjectMembers { project }, account);
        put_resource(
            tx,
            Subject::Object(grant),
            Resource::ProjectMember(ProjectMember {
                id: account,
                project,
                organisation_member_id: account,
                role: project_role,
                display_name: None,
                created_at: AT,
                version: 1,
            }),
        );
        tx.put(
            RecordKey::ProjectGrant(project, account),
            Record::Grant(grant),
        )
        .unwrap();
    }
}

fn actors(tx: &mut MemoryTransaction, operator: Actor) -> Vec<(Who, Actor)> {
    let (owner, owner_id) = put_person(tx, 2, false);
    let (member, member_id) = put_person(tx, 3, false);
    let (viewer, viewer_id) = put_person(tx, 4, false);
    let (foreign, foreign_id) = put_person(tx, 5, false);
    let project = ProjectScope {
        organisation_id: id(300),
        project_id: id(301),
    };
    put_tenant(
        tx,
        project,
        &[
            (owner_id, OrganisationRole::Owner, ProjectRole::Owner),
            (member_id, OrganisationRole::Member, ProjectRole::Member),
            (viewer_id, OrganisationRole::Member, ProjectRole::Viewer),
        ],
    );
    put_tenant(
        tx,
        ProjectScope {
            organisation_id: id(400),
            ..project
        },
        &[(foreign_id, OrganisationRole::Owner, ProjectRole::Owner)],
    );
    let key_id = id(302);
    let key = obj(Collection::ProjectKeys { project }, key_id);
    put_resource(
        tx,
        Subject::Object(key),
        Resource::ProjectKey(ProjectKey {
            id: key_id,
            project,
            name: "Fixture key".into(),
            actions: vec![KeyAction::ProjectRead],
            created_at: AT,
            version: 1,
        }),
    );
    tx.put(RecordKey::ProjectKey(verifier(6)), Record::Grant(key))
        .unwrap();
    let join = token(tx, 7, JoinTokenState::Available, 1000);
    vec![
        (Who::Operator, operator),
        (Who::Owner, owner),
        (Who::Member, member),
        (Who::Viewer, viewer),
        (Who::Key, Actor::ProjectKey(verifier(6))),
        (Who::ForeignOwner, foreign),
        (Who::Anonymous, Actor::Anonymous),
        (Who::Revoked, Actor::Session(verifier(99))),
        (Who::SelfNode, Actor::Node(HOST)),
        (Who::OtherNode, Actor::Node(SECOND)),
        (
            Who::StaleNode,
            Actor::Node(NodeActor {
                incarnation: 0,
                ..HOST
            }),
        ),
        (Who::Control, Actor::Node(CONTROL)),
        (Who::Internal, Actor::Internal),
        (Who::Join, join),
    ]
}

fn http_denial(who: Who) -> ErrorCode {
    if matches!(who, Who::Anonymous | Who::Revoked | Who::Join) {
        ErrorCode::Unauthenticated
    } else {
        ErrorCode::NotFound
    }
}

fn expected(case: AccessCase, who: Who) -> Result<(), ErrorCode> {
    match (case, who) {
        (AccessCase::Report | AccessCase::Rotate | AccessCase::ConfirmSet, Who::SelfNode)
        | (AccessCase::Activate | AccessCase::ReplaceKey | AccessCase::PublishCa, Who::Control)
        | (AccessCase::Assign | AccessCase::Unassign | AccessCase::Hold, Who::Control)
        | (AccessCase::Enrol, Who::Join)
        | (
            AccessCase::Configure
            | AccessCase::Defaults
            | AccessCase::CreateToken
            | AccessCase::RevokeToken
            | AccessCase::Remove
            | AccessCase::Rotate
            | AccessCase::EditNode,
            Who::Operator,
        ) => Ok(()),
        (AccessCase::Report | AccessCase::Rotate | AccessCase::ConfirmSet, Who::StaleNode) => {
            Err(ErrorCode::StaleIncarnation)
        }
        (AccessCase::Report | AccessCase::ConfirmSet, Who::OtherNode | Who::Control) => {
            Err(ErrorCode::NotFound)
        }
        (AccessCase::PublishCa, Who::SelfNode | Who::OtherNode | Who::StaleNode) => {
            Err(ErrorCode::NotFound)
        }
        (
            AccessCase::Activate
            | AccessCase::ReplaceKey
            | AccessCase::Assign
            | AccessCase::Unassign
            | AccessCase::Hold,
            Who::StaleNode,
        ) => Err(ErrorCode::StaleIncarnation),
        (
            AccessCase::Activate
            | AccessCase::ReplaceKey
            | AccessCase::Assign
            | AccessCase::Unassign
            | AccessCase::Hold,
            Who::SelfNode | Who::OtherNode,
        ) => Err(ErrorCode::Forbidden),
        (AccessCase::Enrol, _) => Err(ErrorCode::InvalidCredentials),
        (
            AccessCase::Report
            | AccessCase::ConfirmSet
            | AccessCase::Activate
            | AccessCase::PublishCa
            | AccessCase::ReplaceKey
            | AccessCase::Assign
            | AccessCase::Unassign
            | AccessCase::Hold,
            _,
        ) => Err(ErrorCode::Unauthenticated),
        (
            AccessCase::Configure
            | AccessCase::Defaults
            | AccessCase::CreateToken
            | AccessCase::RevokeToken
            | AccessCase::Remove
            | AccessCase::Rotate
            | AccessCase::EditNode,
            _,
        ) => Err(http_denial(who)),
    }
}

fn command_rows() -> Vec<(Mutation, Option<u64>)> {
    let node = HOST;
    vec![
        (
            Mutation::ReportInventory {
                node_id: node.node_id,
                incarnation: node.incarnation,
                inventory: inventory([2, 1_500, 1_600, 1_700], AT + 1),
            },
            None,
        ),
        (
            Mutation::ConfigureNode {
                tenancy: None,
                node,
                name: Some("Other name".into()),
                roles: None,
                budgets: None,
            },
            Some(1),
        ),
        (
            Mutation::SetNodeDefaults {
                roles: NodeRoles::default(),
                budgets: budgets(),
            },
            Some(1),
        ),
        (
            Mutation::CreateJoinToken {
                id: id(57),
                verifier: verifier(57),
                ttl_seconds: None,
                name: None,
                roles: None,
            },
            None,
        ),
        (Mutation::RevokeJoinToken { id: id(7) }, Some(1)),
        (join_claim(id(51), "distinct"), None),
        (
            Mutation::ActivateNode {
                node: SECOND,
                certificate_fingerprint: "new-cert".into(),
                certificate_issuer: fixture_issuer(),
                control_ca: None,
            },
            None,
        ),
        (
            Mutation::PublishControlCa {
                node: CONTROL,
                ca: fixture_ca(1),
                enrolment_public_key: None,
            },
            None,
        ),
        (
            Mutation::ReplaceNodeEnrolmentKey {
                node,
                previous_key: "old-enrolment-key".into(),
                replacement_key: "replacement".into(),
            },
            None,
        ),
        (
            Mutation::ConfirmControlSet {
                node,
                confirmation: ControlSetConfirmation {
                    epoch: 1,
                    term: 1,
                    index: 4,
                    leader: CONTROL.node_id,
                    voter_sets: vec![[CONTROL.node_id].into_iter().collect()],
                },
            },
            None,
        ),
        (Mutation::RemoveNode { node, force: false }, Some(1)),
        (
            Mutation::RotateNodeIdentity {
                node,
                identity: node_fixture_identity(node),
            },
            Some(1),
        ),
        (
            Mutation::Assign {
                node,
                expected_revision: 1,
                workload_id: id(57),
                request: PlacementRequest {
                    organisation_id: None,
                    workload_kind: WorkloadKind::General,
                    preemptible: false,
                    bucket: Bucket::Permanent,
                    architecture: "aarch64".into(),
                    role: HostRole::Vm,
                    resources: amounts([1, 2, 3, 4]),
                    failover: false,
                    required_node: None,
                    excluded_nodes: Default::default(),
                },
                slot: None,
            },
            None,
        ),
        (
            Mutation::SetPlacementHold {
                node,
                expected_revision: 1,
                hold: PlacementHold {
                    fenced: true,
                    draining: false,
                },
            },
            None,
        ),
        (
            Mutation::Unassign {
                node,
                expected_revision: 1,
                workload_id: id(57),
            },
            None,
        ),
        (
            Mutation::EditNode {
                node_id: node.node_id,
                incarnation: node.incarnation,
                name: "Other name".into(),
            },
            Some(1),
        ),
    ]
}

fn node_fixture_identity(actor: NodeActor) -> PublicNodeIdentity {
    node(actor, false).cluster.identity.clone()
}

fn applied_result(outcome: Applied) -> Result<(), ErrorCode> {
    if let Applied::Rejected(code) = outcome {
        Err(code)
    } else {
        Ok(())
    }
}

#[test]
fn cluster_authority_matrix_and_indistinguishable_node_errors() {
    let (mut base, operator) = fixture();
    let actors = actors(&mut base, operator);
    let rows = command_rows();
    assert_eq!(
        rows.iter()
            .filter_map(|(mutation, _)| access_case(mutation))
            .collect::<BTreeSet<_>>()
            .len(),
        16
    );
    let forbidden = serde_json::to_vec(&Problem::from(ErrorCode::NotFound)).unwrap();
    for (who, actor) in actors {
        for (mutation, version) in &rows {
            let case = access_case(mutation).unwrap();
            let mut tx = base.clone();
            if case == AccessCase::ReplaceKey {
                let mut host = fixture_node(&tx, HOST);
                host.cluster.identity.enrolment_public_key = Some("old-enrolment-key".into());
                put_node(&mut tx, host);
            }
            if case == AccessCase::Activate {
                let mut joining = fixture_node(&tx, SECOND);
                joining.cluster.state = NodeState::Joining;
                put_node(&mut tx, joining);
            }
            let actual =
                applied_result(run(&mut tx, command(actor, 1, *version, mutation.clone())));
            assert_eq!(actual, expected(case, who), "{who:?} {case:?}");
        }
        let existing = QueryKind::Get(Subject::Object(obj(Collection::Nodes, HOST.node_id)));
        let query = read_as(&base, actor, existing);
        if who == Who::Operator {
            assert!(matches!(query, Ok(View::Resource(Resource::Node(_)))));
        } else {
            let actual = query.unwrap_err();
            assert_eq!(actual, http_denial(who));
            let missing = read_as(
                &base,
                actor,
                QueryKind::Get(Subject::Object(obj(Collection::Nodes, id(999)))),
            )
            .unwrap_err();
            let bytes = serde_json::to_vec(&Problem::from(actual)).unwrap();
            assert_eq!(bytes, serde_json::to_vec(&Problem::from(missing)).unwrap());
            if actual == ErrorCode::NotFound {
                assert_eq!(bytes, forbidden);
            }
        }
        for kind in [
            QueryKind::ExplainPlacement(placement_request()),
            QueryKind::NodeDefaults,
            QueryKind::List {
                collection: Collection::JoinTokens,
                after: None,
                limit: 1,
            },
            QueryKind::List {
                collection: Collection::Nodes,
                after: None,
                limit: 1,
            },
        ] {
            let actual = read_as(&base, actor, kind).map(|_| ());
            assert_eq!(
                actual,
                if who == Who::Operator {
                    Ok(())
                } else {
                    Err(http_denial(who))
                }
            );
        }
        let lookup = read_as(
            &base,
            actor,
            QueryKind::AssignmentNode {
                workload_id: id(90),
            },
        )
        .map(|_| ());
        let planning = read_as(
            &base,
            actor,
            QueryKind::PlanPlacement {
                workload_id: id(90),
                request: placement_request(),
            },
        )
        .map(|_| ());
        let expected = match who {
            Who::Control => Ok(()),
            Who::SelfNode | Who::OtherNode => Err(ErrorCode::Forbidden),
            Who::StaleNode => Err(ErrorCode::StaleIncarnation),
            _ => Err(ErrorCode::Unauthenticated),
        };
        assert_eq!(planning, expected, "{who:?}");
        assert_eq!(lookup, expected, "{who:?}");
        for kind in [
            QueryKind::LocalNode {
                node_id: HOST.node_id,
            },
            QueryKind::CapacityLedger { node: HOST },
            QueryKind::LocalCluster,
        ] {
            let actual = read_as(&base, actor, kind).map(|_| ());
            let expected = match who {
                Who::Internal => Ok(()),
                Who::Operator
                | Who::Owner
                | Who::Member
                | Who::Viewer
                | Who::Key
                | Who::ForeignOwner => Err(ErrorCode::Forbidden),
                _ => Err(ErrorCode::Unauthenticated),
            };
            assert_eq!(actual, expected, "{who:?}");
        }
    }
}

#[test]
fn reservations_distinguish_dimensions_guard_roles_and_have_one_owner() {
    let (mut tx, operator) = fixture();
    let errors = [
        ErrorCode::InsufficientCpu,
        ErrorCode::InsufficientMemory,
        ErrorCode::InsufficientDisk,
        ErrorCode::InsufficientGpuMemory,
    ];
    let mut seq = 1;
    for (bucket, limit) in [
        (Bucket::Permanent, budgets().permanent),
        (Bucket::Ephemeral, budgets().ephemeral),
    ] {
        for (i, code) in errors.into_iter().enumerate() {
            let mut size = [1; 4];
            size[i] = dimensions(limit)[i] + 1;
            let request = PlacementRequest {
                organisation_id: None,
                workload_kind: WorkloadKind::General,
                preemptible: false,
                bucket,
                architecture: "aarch64".into(),
                role: HostRole::Vm,
                resources: amounts(size),
                failover: false,
                required_node: None,
                excluded_nodes: Default::default(),
            };
            assert_eq!(
                run(
                    &mut tx,
                    command(
                        Actor::Node(CONTROL),
                        seq,
                        None,
                        Mutation::Assign {
                            node: HOST,
                            expected_revision: 1,
                            workload_id: id(90),
                            request,
                            slot: None,
                        }
                    )
                ),
                Applied::Rejected(code)
            );
            seq += 1;
        }
    }
    let request = PlacementRequest {
        organisation_id: None,
        workload_kind: WorkloadKind::General,
        preemptible: false,
        bucket: Bucket::Permanent,
        architecture: "aarch64".into(),
        role: HostRole::Vm,
        resources: amounts([1, 2, 3, 4]),
        failover: false,
        required_node: None,
        excluded_nodes: Default::default(),
    };
    assert!(matches!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                seq,
                None,
                Mutation::Assign {
                    node: HOST,
                    expected_revision: 1,
                    workload_id: id(90),
                    request: request.clone(),
                    slot: None,
                }
            )
        ),
        Applied::Resource(Resource::Node(_))
    ));
    assert_eq!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                seq + 1,
                None,
                Mutation::Assign {
                    node: SECOND,
                    expected_revision: 1,
                    workload_id: id(90),
                    request: request.clone(),
                    slot: None,
                }
            )
        ),
        Applied::Rejected(ErrorCode::AssignmentAlreadyReserved)
    );
    assert_eq!(
        run(
            &mut tx,
            command(
                operator,
                seq + 2,
                Some(2),
                Mutation::ConfigureNode {
                    tenancy: None,
                    node: HOST,
                    name: None,
                    roles: Some(NodeRoles::default()),
                    budgets: None,
                }
            )
        ),
        Applied::Rejected(ErrorCode::RoleHasReservations)
    );
    assert!(matches!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                seq + 3,
                None,
                Mutation::Unassign {
                    node: HOST,
                    expected_revision: 2,
                    workload_id: id(90),
                }
            )
        ),
        Applied::Recorded { .. }
    ));
    assert!(matches!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                seq + 4,
                None,
                Mutation::Assign {
                    node: SECOND,
                    expected_revision: 1,
                    workload_id: id(90),
                    request,
                    slot: None,
                }
            )
        ),
        Applied::Resource(Resource::Node(_))
    ));
}

#[test]
fn control_ca_follows_activation_and_control_membership() {
    for remove in [false, true] {
        let (mut tx, operator) = fixture();
        let mut joining = fixture_node(&tx, SECOND);
        joining.cluster.state = NodeState::Joining;
        joining.cluster.roles.control = true;
        put_node(&mut tx, joining);
        let activation = |certificate_issuer, control_ca| Mutation::ActivateNode {
            node: SECOND,
            certificate_fingerprint: "second-control-leaf".into(),
            certificate_issuer,
            control_ca,
        };
        let ca = fixture_ca(2);
        let unknown = ControlCaIssuer {
            ca_fingerprint: ca.fingerprint().to_owned(),
            ..fixture_issuer()
        };
        let wrong_node = ControlCaIssuer {
            node_id: HOST.node_id,
            ..fixture_issuer()
        };
        for (sequence, issuer) in [(1, unknown), (2, wrong_node)] {
            assert_eq!(
                run(
                    &mut tx,
                    command(
                        Actor::Node(CONTROL),
                        sequence,
                        None,
                        activation(issuer, Some(ca.clone()))
                    )
                ),
                Applied::Rejected(ErrorCode::UntrustedCertificateIssuer)
            );
        }
        let mut control = fixture_node(&tx, CONTROL);
        control.cluster.control_ca = None;
        put_node(&mut tx, control);
        assert_eq!(
            run(
                &mut tx,
                command(
                    Actor::Node(CONTROL),
                    3,
                    None,
                    activation(fixture_issuer(), Some(ca.clone()))
                )
            ),
            Applied::Rejected(ErrorCode::UntrustedCertificateIssuer)
        );
        assert!(matches!(
            run(
                &mut tx,
                command(
                    Actor::Node(CONTROL),
                    4,
                    None,
                    Mutation::PublishControlCa {
                        node: CONTROL,
                        ca: fixture_ca(1),
                        enrolment_public_key: None,
                    }
                )
            ),
            Applied::Resource(Resource::Node(_))
        ));
        assert_eq!(
            run(
                &mut tx,
                command(
                    Actor::Node(CONTROL),
                    5,
                    None,
                    activation(fixture_issuer(), None)
                )
            ),
            Applied::Rejected(ErrorCode::InvalidRequest)
        );
        assert_eq!(
            run(
                &mut tx,
                command(
                    Actor::Node(CONTROL),
                    6,
                    None,
                    activation(fixture_issuer(), Some(fixture_ca(1)))
                )
            ),
            Applied::Rejected(ErrorCode::NodeIdentityInUse)
        );
        let Applied::Resource(Resource::Node(active)) = run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                7,
                None,
                activation(fixture_issuer(), Some(ca.clone())),
            ),
        ) else {
            panic!("expected active control")
        };
        assert_eq!(
            active.cluster.identity.certificate_issuer,
            Some(fixture_issuer())
        );
        let get_second = QueryKind::Get(Subject::Object(obj(Collection::Nodes, SECOND.node_id)));
        assert!(
            matches!(read_as(&tx, operator, get_second.clone()), Ok(View::Resource(Resource::Node(node))) if node.cluster.control_ca == Some(ca.clone()))
        );
        assert_eq!(
            read_as(&tx, Actor::Anonymous, get_second.clone()),
            Err(ErrorCode::Unauthenticated)
        );

        let drop = if remove {
            Mutation::RemoveNode {
                node: SECOND,
                force: false,
            }
        } else {
            Mutation::ConfigureNode {
                tenancy: None,
                node: SECOND,
                name: None,
                roles: Some(NodeRoles::default()),
                budgets: None,
            }
        };
        assert!(applied_result(run(
            &mut tx,
            command(operator, 8, Some(active.version), drop)
        ))
        .is_ok());
        let dropped = fixture_node(&tx, SECOND);
        assert_eq!(dropped.cluster.control_ca, None);
        assert_eq!(
            dropped.cluster.identity.certificate_issuer,
            Some(fixture_issuer())
        );
        assert_eq!(
            fixture_node(&tx, CONTROL).cluster.control_ca,
            Some(fixture_ca(1))
        );
    }
}

#[test]
fn public_ca_requires_a_single_x509_ca_and_matching_fingerprint() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let ca = fixture_ca(1);
    let mut der = STANDARD.decode(ca.certificate()).unwrap();
    der.push(0);
    assert_eq!(
        PublicControlCa::from_base64(&STANDARD.encode(der)),
        Err(ErrorCode::InvalidRequest)
    );
    assert_eq!(
        PublicControlCa::from_base64("-----BEGIN PRIVATE KEY-----"),
        Err(ErrorCode::InvalidRequest)
    );
    let mut wire = serde_json::to_value(ca).unwrap();
    wire["fingerprint"] = serde_json::Value::String(fixture_ca(2).fingerprint().to_owned());
    assert!(serde_json::from_value::<PublicControlCa>(wire).is_err());
}

fn placement_request() -> PlacementRequest {
    PlacementRequest {
        organisation_id: None,
        workload_kind: WorkloadKind::General,
        preemptible: false,
        architecture: "aarch64".into(),
        role: HostRole::Vm,
        bucket: Bucket::Permanent,
        resources: amounts([1, 2, 3, 4]),
        failover: false,
        required_node: None,
        excluded_nodes: Default::default(),
    }
}

fn one_node(request: &PlacementRequest, node: &Node, ledger: &CapacityLedger) -> PlacementDecision {
    place(PlacementSnapshot {
        request,
        nodes: &[PlacementNode { node, ledger }],
        assignment_reserved: false,
    })
}

#[test]
fn placement_examples_reach_every_contract_refusal() {
    let contract: serde_json::Value =
        serde_yaml_ng::from_str(include_str!("../../../../api/openapi.yaml")).unwrap();
    let expected: BTreeSet<_> = contract["components"]["schemas"]["PlacementProblem"]["allOf"][1]
        ["properties"]["code"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    let mut reached = BTreeSet::new();
    let mut record = |decision| {
        let PlacementDecision::Blocked { reason, .. } = decision else {
            panic!("expected placement refusal: {decision:?}");
        };
        reached.insert(reason.code());
        reason
    };
    let default = placement_request();
    let node = node(HOST, false);
    let ledger = CapacityLedger::default();
    for (reason, request, candidate) in [
        (
            ErrorCode::NodeAffinityMismatch,
            PlacementRequest {
                required_node: Some(SECOND.node_id),
                ..default.clone()
            },
            node.clone(),
        ),
        (
            ErrorCode::NodeExcluded,
            PlacementRequest {
                excluded_nodes: BTreeSet::from([HOST.node_id]),
                ..default.clone()
            },
            node.clone(),
        ),
        (
            ErrorCode::ArchitectureMismatch,
            PlacementRequest {
                organisation_id: None,
                workload_kind: WorkloadKind::General,
                preemptible: false,
                architecture: "x86_64".into(),
                ..default.clone()
            },
            node.clone(),
        ),
        (
            ErrorCode::NoRole,
            PlacementRequest {
                role: HostRole::Container,
                ..default.clone()
            },
            node.clone(),
        ),
        (
            ErrorCode::InsufficientFailoverReserve,
            PlacementRequest {
                failover: true,
                resources: amounts([351, 2, 3, 4]),
                ..default.clone()
            },
            node.clone(),
        ),
    ] {
        assert_eq!(record(one_node(&request, &candidate, &ledger)), reason);
    }
    for (reason, change) in [
        (ErrorCode::NodeNotActive, 0),
        (ErrorCode::NodeDraining, 1),
        (ErrorCode::NodeFenced, 2),
    ] {
        let mut candidate = node.clone();
        match change {
            0 => candidate.cluster.state = NodeState::Removed,
            1 => candidate.cluster.placement.draining = true,
            _ => candidate.cluster.placement.fenced = true,
        }
        assert_eq!(record(one_node(&default, &candidate, &ledger)), reason);
    }
    for (index, reason) in [
        ErrorCode::InsufficientCpu,
        ErrorCode::InsufficientMemory,
        ErrorCode::InsufficientDisk,
        ErrorCode::InsufficientGpuMemory,
    ]
    .into_iter()
    .enumerate()
    {
        let mut size = [1, 2, 3, 4];
        size[index] = dimensions(budgets().permanent)[index] + 1;
        let request = PlacementRequest {
            resources: amounts(size),
            ..default.clone()
        };
        assert_eq!(record(one_node(&request, &node, &ledger)), reason);
    }
    for (reserved, reason) in [
        (false, ErrorCode::NoEligibleNode),
        (true, ErrorCode::AssignmentAlreadyReserved),
    ] {
        assert_eq!(
            record(place(PlacementSnapshot {
                request: &default,
                nodes: &[],
                assignment_reserved: reserved
            })),
            reason
        );
    }
    // The remaining codes have dedicated transition tests below.
    let dedicated = [
        ErrorCode::ReservationLimitExceeded,
        ErrorCode::NodeOverCommitted,
        ErrorCode::NodeTenancyMismatch,
        ErrorCode::PlatformMismatch,
        ErrorCode::MacosGuestLimit,
        ErrorCode::PreemptionRequired,
    ]
    .into_iter()
    .map(ErrorCode::code);
    reached.extend(dedicated);
    assert_eq!(reached, expected);
}

#[test]
fn failover_prefers_free_permanent_budget_and_never_uses_occupied_ephemeral_space() {
    let mut host = node(HOST, false);
    let mut other = node(SECOND, false);
    let empty = CapacityLedger::default();
    let request = PlacementRequest {
        failover: true,
        resources: amounts([300, 330, 430, 520]),
        ..placement_request()
    };
    let borrowed = amounts([50, 10, 10, 10]);
    assert!(matches!(one_node(&request, &host, &empty),
        PlacementDecision::Place { borrowed: amount, .. } if amount == borrowed));
    other.cluster.budgets.permanent = request.resources;
    let choose = |a: &Node, b: &Node| {
        place(PlacementSnapshot {
            request: &request,
            nodes: &[
                PlacementNode {
                    node: a,
                    ledger: &empty,
                },
                PlacementNode {
                    node: b,
                    ledger: &empty,
                },
            ],
            assignment_reserved: false,
        })
    };
    assert!(matches!(
        choose(&host, &other),
        PlacementDecision::Place { node: SECOND, .. }
    ));
    host.cluster.budgets.permanent = request.resources;
    assert!(matches!(
        choose(&other, &host),
        PlacementDecision::Place { node: HOST, .. }
    ));

    host.cluster.budgets = budgets();
    // Fill the ephemeral budget: non-preemptible work up to the cap and
    // preemptible work in the reserve. The failover does not take that space;
    // it reports the preemption it needs instead.
    let mut ledger = CapacityLedger::default();
    let reserve = budgets().failover_reserve.unwrap();
    let ephemeral = |workload_id, preemptible, resources| ReservationRequest {
        organisation_id: None,
        workload_kind: WorkloadKind::General,
        preemptible,
        workload_id,
        bucket: Bucket::Ephemeral,
        architecture: request.architecture.clone(),
        role: request.role,
        resources,
        borrowed: Resources::default(),
        failover: false,
    };
    let capped = budgets().ephemeral.subtract(reserve).unwrap();
    // The ledger itself refuses non-preemptible usage beyond the cap.
    assert_eq!(
        ledger.reserve(
            &host,
            1,
            ephemeral(id(801), false, capped.add(amounts([1, 0, 0, 0]))),
        ),
        Err(ErrorCode::FailoverReserveOccupied)
    );
    ledger
        .reserve(&host, 1, ephemeral(id(801), false, capped))
        .unwrap();
    ledger
        .reserve(&host, 2, ephemeral(id(802), true, reserve))
        .unwrap();
    assert_eq!(
        one_node(&request, &host, &ledger),
        PlacementDecision::Blocked {
            reason: ErrorCode::PreemptionRequired,
            preemption: Some(borrowed),
        }
    );
    assert_eq!(ledger.reservations.len(), 2);
    let regular = PlacementRequest {
        failover: false,
        ..request
    };
    assert_eq!(
        one_node(&regular, &host, &empty),
        PlacementDecision::blocked(ErrorCode::InsufficientCpu)
    );

    // A report shrinks physical capacity even though the configured budget is unchanged.
    host.inventory = inventory([2, 1, 1_600, 1_700], AT);
    assert_eq!(
        one_node(&placement_request(), &host, &ledger),
        PlacementDecision::blocked(ErrorCode::NodeOverCommitted)
    );
    assert_eq!(ledger.reservations.len(), 2);
    host.inventory = inventory([2, 100, 1_600, 1_700], AT);
    let headroom = PlacementRequest {
        resources: amounts([1, 41, 3, 4]),
        ..placement_request()
    };
    assert_eq!(
        one_node(&headroom, &host, &empty),
        PlacementDecision::blocked(ErrorCode::InsufficientMemory)
    );
}

#[test]
fn placement_revisions_and_scheduler_receipts_survive_interleaved_commands() {
    let (mut tx, _) = fixture();
    let request = placement_request();
    let workload_id = id(811);
    let assign = |node, expected_revision| Mutation::Assign {
        node,
        expected_revision,
        workload_id,
        request: request.clone(),
        slot: None,
    };
    let actor = Actor::Node(CONTROL);
    let hold = |expected_revision, draining| Mutation::SetPlacementHold {
        node: HOST,
        expected_revision,
        hold: PlacementHold {
            fenced: false,
            draining,
        },
    };
    assert!(matches!(
        run(&mut tx, command(actor, 1, None, hold(1, true))),
        Applied::Resource(_)
    ));
    assert_eq!(
        run(&mut tx, command(actor, 2, None, assign(HOST, 1))),
        Applied::Rejected(ErrorCode::VersionConflict)
    );
    assert_eq!(
        run(&mut tx, command(actor, 3, None, assign(HOST, 2))),
        Applied::Rejected(ErrorCode::NodeDraining)
    );
    assert!(matches!(
        run(&mut tx, command(actor, 4, None, hold(2, false))),
        Applied::Resource(_)
    ));
    let original = command(actor, 5, None, assign(HOST, 3));
    let recorded = run(&mut tx, original.clone());
    assert!(matches!(recorded, Applied::Resource(_)));
    let mut conflicting = command(actor, 8, None, assign(SECOND, 1));
    conflicting.operation.as_mut().unwrap().id = original.operation.as_ref().unwrap().id;
    assert_eq!(
        run(&mut tx, conflicting),
        Applied::Rejected(ErrorCode::OperationConflict)
    );
    let release = Mutation::Unassign {
        node: HOST,
        expected_revision: 4,
        workload_id,
    };
    assert!(matches!(
        run(&mut tx, command(actor, 6, None, release)),
        Applied::Recorded { .. }
    ));
    assert!(matches!(
        read_as(
            &tx,
            actor,
            QueryKind::PlanPlacement {
                workload_id,
                request: request.clone()
            }
        ),
        Ok(View::PlacementDecision(PlacementDecision::Place { .. }))
    ));
    for op in 7..=307 {
        let noop = Mutation::Unassign {
            node: HOST,
            expected_revision: 5,
            workload_id,
        };
        let mut noop = command(actor, op, None, noop);
        noop.at = AT + 10;
        assert_eq!(run(&mut tx, noop), Applied::Empty);
    }
    assert_eq!(run(&mut tx, original.clone()), recorded);
    let mut expired = original;
    expired.at += 309;
    let mut before_expiry = tx.clone();
    assert_eq!(run(&mut before_expiry, expired.clone()), recorded);
    expired.at += 1;
    // The bounded scheduler queue prunes independently of the unexpired hold receipts.
    assert_eq!(
        run(&mut tx, expired),
        Applied::Rejected(ErrorCode::VersionConflict)
    );
    assert!(tx
        .get(&RecordKey::AssignmentNode(workload_id))
        .unwrap()
        .is_none());
    assert!(matches!(
        run(&mut tx, command(actor, 1, None, hold(1, true))),
        Applied::Resource(_)
    ));
}

#[test]
fn placement_at_cluster_scale() {
    // All candidates qualify so the evaluation inspects every ledger entry.
    let mut nodes = Vec::new();
    let mut ledgers = Vec::new();
    for index in 1..=1_000u128 {
        let actor = NodeActor {
            node_id: id(index),
            incarnation: 1,
        };
        nodes.push(node(actor, false));
        let reservations = (0..100u128)
            .map(|job| {
                let workload_id = id(100_000 + 100 * index + job);
                (
                    workload_id,
                    ReservationRequest {
                        organisation_id: None,
                        workload_kind: WorkloadKind::General,
                        preemptible: false,
                        workload_id,
                        architecture: "aarch64".into(),
                        role: HostRole::Vm,
                        bucket: Bucket::Permanent,
                        resources: amounts([1, 1, 1, 1]),
                        borrowed: Resources::default(),
                        failover: false,
                    },
                )
            })
            .collect();
        ledgers.push(CapacityLedger {
            volume_copies: Default::default(),
            revision: 101,
            reservations,
        });
    }
    let candidates: Vec<_> = nodes
        .iter()
        .zip(&ledgers)
        .map(|(node, ledger)| PlacementNode { node, ledger })
        .collect();
    let request = placement_request();
    let start = std::time::Instant::now();
    for _ in 0..10 {
        let decision = place(PlacementSnapshot {
            request: std::hint::black_box(&request),
            nodes: std::hint::black_box(&candidates),
            assignment_reserved: false,
        });
        assert!(
            matches!(decision, PlacementDecision::Place { node, expected_revision: 101, .. } if node.node_id == id(1))
        );
    }
    eprintln!(
        "1000 nodes, 100000 reservations, 10 placement evaluations: {:?}",
        start.elapsed()
    );
}

#[test]
fn placement_explanation_wire_golden() {
    let (mut tx, operator) = fixture();
    let request = placement_request();
    let workload_id = id(809);
    assert!(matches!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                300,
                None,
                Mutation::Assign {
                    node: HOST,
                    expected_revision: 1,
                    workload_id,
                    request: request.clone(),
                    slot: None,
                },
            )
        ),
        Applied::Resource(_)
    ));
    let View::Placement(explanation) = read_as(
        &tx,
        operator,
        QueryKind::ExplainPlacement(PlacementRequest {
            excluded_nodes: BTreeSet::from([HOST.node_id]),
            ..request
        }),
    )
    .unwrap() else {
        panic!("expected placement explanation")
    };
    let encoded = serde_json::to_value(&explanation).unwrap();
    let expected = serde_json::json!({
        "decision": {
            "kind": "place",
            "node": {"nodeId": CONTROL.node_id, "incarnation": 1},
            "expectedRevision": 1,
            "resources": {"cpuMillicores": 1, "memoryBytes": 2, "diskBytes": 3, "gpuMemoryBytes": 4},
            "borrowed": {"cpuMillicores": 0, "memoryBytes": 0, "diskBytes": 0, "gpuMemoryBytes": 0}
        },
        "nodes": [
            {
                "node": {"nodeId": CONTROL.node_id, "incarnation": 1},
                "decision": {
                    "kind": "place",
                    "node": {"nodeId": CONTROL.node_id, "incarnation": 1},
                    "expectedRevision": 1,
                    "resources": {"cpuMillicores": 1, "memoryBytes": 2, "diskBytes": 3, "gpuMemoryBytes": 4},
                    "borrowed": {"cpuMillicores": 0, "memoryBytes": 0, "diskBytes": 0, "gpuMemoryBytes": 0}
                }
            },
            {
                "node": {"nodeId": HOST.node_id, "incarnation": 1},
                "decision": {"kind": "blocked", "reason": "node_excluded"}
            },
            {
                "node": {"nodeId": SECOND.node_id, "incarnation": 1},
                "decision": {
                    "kind": "place",
                    "node": {"nodeId": SECOND.node_id, "incarnation": 1},
                    "expectedRevision": 1,
                    "resources": {"cpuMillicores": 1, "memoryBytes": 2, "diskBytes": 3, "gpuMemoryBytes": 4},
                    "borrowed": {"cpuMillicores": 0, "memoryBytes": 0, "diskBytes": 0, "gpuMemoryBytes": 0}
                }
            }
        ]
    });
    assert_eq!(encoded, expected);
    assert_eq!(
        serde_json::from_value::<PlacementExplanation>(encoded).unwrap(),
        explanation
    );
}

#[test]
fn node_admission_rejections_leave_capacity_and_changes_unchanged() {
    let (base, operator) = fixture();
    let request = PlacementRequest {
        organisation_id: None,
        workload_kind: WorkloadKind::General,
        preemptible: false,
        required_node: None,
        excluded_nodes: Default::default(),
        bucket: Bucket::Permanent,
        architecture: "aarch64".into(),
        role: HostRole::Vm,
        resources: amounts([101, 2, 3, 4]),
        failover: false,
    };
    for (state, request, reason) in [
        (
            NodeState::Joining,
            request.clone(),
            ErrorCode::NodeNotActive,
        ),
        (
            NodeState::Active,
            PlacementRequest {
                role: HostRole::Container,
                ..request.clone()
            },
            ErrorCode::NoRole,
        ),
        (
            NodeState::Active,
            PlacementRequest {
                architecture: "x86_64".into(),
                ..request.clone()
            },
            ErrorCode::ArchitectureMismatch,
        ),
        (
            NodeState::Active,
            PlacementRequest {
                resources: amounts([351, 2, 3, 4]),
                failover: true,
                ..request
            },
            ErrorCode::InsufficientFailoverReserve,
        ),
    ] {
        let mut tx = base.clone();
        let mut node = fixture_node(&tx, HOST);
        node.cluster.state = state;
        put_node(&mut tx, node.clone());
        let before = tx.change_bounds().unwrap();
        let allocation = RecordKey::AssignmentNode(id(90));
        assert_eq!(
            run(
                &mut tx,
                command(
                    Actor::Node(CONTROL),
                    1,
                    None,
                    Mutation::Assign {
                        node: HOST,
                        expected_revision: 1,
                        workload_id: id(90),
                        request,
                        slot: None,
                    }
                )
            ),
            Applied::Rejected(reason)
        );
        assert_eq!(fixture_node(&tx, HOST), node);
        assert_eq!(
            mutation::node_ledger(&tx, HOST.node_id).unwrap(),
            CapacityLedger::default()
        );
        assert_eq!(tx.get(&allocation).unwrap(), None);
        assert_eq!(tx.change_bounds().unwrap(), before);
    }

    let mut tx = base;
    let node = fixture_node(&tx, HOST);
    let before = tx.change_bounds().unwrap();
    let limits = dimensions(node.inventory.capacity());
    let mut invalid = Vec::new();
    for (dimension, reason) in [
        ErrorCode::BudgetCpuExceeded,
        ErrorCode::BudgetMemoryExceeded,
        ErrorCode::BudgetDiskExceeded,
        ErrorCode::BudgetGpuMemoryExceeded,
    ]
    .into_iter()
    .enumerate()
    {
        let mut values = [0; 4];
        values[dimension] = limits[dimension] + 1;
        invalid.push((
            NodeBudgets {
                permanent: amounts(values),
                ..NodeBudgets::default()
            },
            reason,
        ));
    }
    invalid.push((
        NodeBudgets {
            failover_reserve: Some(amounts([1, 0, 0, 0])),
            ..NodeBudgets::default()
        },
        ErrorCode::InvalidFailoverReserve,
    ));
    for (index, (budgets, reason)) in invalid.into_iter().enumerate() {
        assert_eq!(
            run(
                &mut tx,
                command(
                    operator,
                    2 + index as u64,
                    Some(node.version),
                    Mutation::ConfigureNode {
                        tenancy: None,
                        node: HOST,
                        name: None,
                        roles: None,
                        budgets: Some(budgets)
                    }
                )
            ),
            Applied::Rejected(reason)
        );
        assert_eq!(fixture_node(&tx, HOST), node);
        assert_eq!(
            mutation::node_ledger(&tx, HOST.node_id).unwrap(),
            CapacityLedger::default()
        );
        assert_eq!(tx.change_bounds().unwrap(), before);
    }
}

// Independent admission oracle for the generated general-workload subset.
// It uses wide scalar arithmetic over the model's admitted assignments.
fn oracle_general(
    request: &PlacementRequest,
    node: &Node,
    model: &BTreeMap<Uuid, (Uuid, ReservationRequest)>,
) -> Result<Resources, ErrorCode> {
    if request.required_node.is_some_and(|id| id != node.id) {
        return Err(ErrorCode::NodeAffinityMismatch);
    }
    if request.excluded_nodes.contains(&node.id) {
        return Err(ErrorCode::NodeExcluded);
    }
    if node.cluster.state != NodeState::Active {
        return Err(ErrorCode::NodeNotActive);
    }
    if node.cluster.placement.fenced {
        return Err(ErrorCode::NodeFenced);
    }
    if node.cluster.placement.draining {
        return Err(ErrorCode::NodeDraining);
    }
    if !node.cluster.roles.host.contains(&request.role) {
        return Err(ErrorCode::NoRole);
    }
    if request.resources == Resources::default() {
        return Err(ErrorCode::InvalidRequest);
    }
    let [p, e, r] = expected_usage(model, node.id);
    let non_preemptible = expected_non_preemptible(model, node.id);
    let b = node.cluster.budgets;
    let [bp, be, br, head, cap, ask] = [
        b.permanent,
        b.ephemeral,
        b.failover_reserve.unwrap_or_default(),
        b.headroom,
        node.inventory.capacity(),
        request.resources,
    ]
    .map(|r| dimensions(r).map(u128::from));
    let reasons = [
        ErrorCode::InsufficientCpu,
        ErrorCode::InsufficientMemory,
        ErrorCode::InsufficientDisk,
        ErrorCode::InsufficientGpuMemory,
    ];
    if breaches_reserve_cap(model, node.id, b)
        || (0..4)
            .any(|i| p[i] > bp[i] || e[i] > be[i] || r[i] > br[i] || p[i] + e[i] + head[i] > cap[i])
    {
        return Err(ErrorCode::NodeOverCommitted);
    }
    let loan: [u128; 4] = std::array::from_fn(|i| match request.bucket {
        Bucket::Permanent if request.failover => (p[i] + ask[i]).saturating_sub(bp[i]),
        _ => 0,
    });
    if (0..4).any(|i| r[i] + loan[i] > br[i]) {
        return Err(ErrorCode::InsufficientFailoverReserve);
    }
    if request.bucket == Bucket::Permanent && request.failover {
        // A failover that fits once preemptible environments are evicted
        // reports the shortfall instead of a dimension refusal.
        let shortfall: [u128; 4] = std::array::from_fn(|i| {
            (e[i] + loan[i])
                .saturating_sub(be[i])
                .max((p[i] + e[i] + ask[i] + head[i]).saturating_sub(cap[i]))
        });
        let preemptible: [u128; 4] = std::array::from_fn(|i| e[i] - r[i] - non_preemptible[i]);
        if shortfall.iter().any(|&short| short > 0)
            && (0..4).all(|i| shortfall[i] <= preemptible[i])
        {
            return Err(ErrorCode::PreemptionRequired);
        }
    }
    for i in 0..4 {
        let permanent = if request.bucket == Bucket::Permanent {
            ask[i] - loan[i]
        } else {
            0
        };
        let ephemeral = if request.bucket == Bucket::Ephemeral {
            ask[i]
        } else {
            loan[i]
        };
        // Only preemptible environments may occupy the failover reserve.
        let reserve_cap = request.bucket == Bucket::Ephemeral
            && !request.preemptible
            && non_preemptible[i] + ask[i] > be[i].saturating_sub(br[i]);
        if p[i] + permanent > bp[i] || e[i] + ephemeral > be[i] || reserve_cap {
            return Err(reasons[i]);
        }
    }
    for i in 0..4 {
        if p[i] + e[i] + ask[i] + head[i] > cap[i] {
            return Err(reasons[i]);
        }
    }
    Ok(amounts(loan.map(|n| u64::try_from(n).unwrap())))
}

#[test]
fn overall_refusal_prefers_the_node_that_reached_capacity() {
    let a = node(HOST, false);
    let b = node(SECOND, false);
    let ledger = CapacityLedger::default();
    let nodes = [&a, &b].map(|node| PlacementNode {
        node,
        ledger: &ledger,
    });
    for request in [
        PlacementRequest {
            required_node: Some(SECOND.node_id),
            resources: amounts([251, 1, 1, 1]),
            ..placement_request()
        },
        PlacementRequest {
            excluded_nodes: BTreeSet::from([HOST.node_id]),
            resources: amounts([251, 1, 1, 1]),
            ..placement_request()
        },
    ] {
        for nodes in [nodes, [nodes[1], nodes[0]]] {
            assert_eq!(
                place(PlacementSnapshot {
                    request: &request,
                    nodes: &nodes,
                    assignment_reserved: false
                }),
                PlacementDecision::blocked(ErrorCode::InsufficientCpu)
            );
        }
    }
}

#[test]
fn preemptible_capacity_is_reported_without_evicting() {
    let (mut tx, _) = fixture();
    let actor = Actor::Node(CONTROL);
    let workload_id = id(800);
    let reserve = |workload_id, expected_revision, request| Mutation::Assign {
        node: HOST,
        workload_id,
        expected_revision,
        request,
        slot: None,
    };
    let request = PlacementRequest {
        bucket: Bucket::Ephemeral,
        resources: amounts([400, 0, 0, 0]),
        preemptible: true,
        ..placement_request()
    };
    assert!(matches!(
        run(
            &mut tx,
            command(actor, 1, None, reserve(workload_id, 1, request))
        ),
        Applied::Resource(_)
    ));
    let ledger = mutation::node_ledger(&tx, HOST.node_id).unwrap();
    assert!(ledger.reservations[&workload_id].preemptible);
    let failover = PlacementRequest {
        failover: true,
        resources: amounts([350, 0, 0, 0]),
        ..placement_request()
    };
    assert_eq!(
        one_node(&failover, &fixture_node(&tx, HOST), &ledger),
        PlacementDecision::Blocked {
            reason: ErrorCode::PreemptionRequired,
            preemption: Some(amounts([50, 0, 0, 0]))
        }
    );
    let bounds = tx.change_bounds().unwrap();
    assert_eq!(
        run(
            &mut tx,
            command(actor, 2, None, reserve(id(801), 2, failover))
        ),
        Applied::Rejected(ErrorCode::PreemptionRequired)
    );
    assert_eq!(mutation::node_ledger(&tx, HOST.node_id).unwrap(), ledger);
    assert_eq!(tx.change_bounds().unwrap(), bounds);
}

#[test]
fn only_preemptible_environments_may_occupy_the_failover_reserve() {
    // Ephemeral budget 450 CPU with a failover reserve of 100: non-preemptible
    // environments stop at 350, so a failover is never blocked until their deadline.
    let (mut tx, _) = fixture();
    let actor = Actor::Node(CONTROL);
    let seq = std::cell::Cell::new(0);
    let next = || {
        seq.set(seq.get() + 1);
        seq.get()
    };
    let assign = |tx: &mut _, workload_id, request| {
        let expected_revision = mutation::node_ledger(tx, HOST.node_id).unwrap().revision;
        run(
            tx,
            command(
                actor,
                next(),
                None,
                Mutation::Assign {
                    node: HOST,
                    expected_revision,
                    workload_id,
                    request,
                    slot: None,
                },
            ),
        )
    };
    let ephemeral = |cpu, preemptible| PlacementRequest {
        bucket: Bucket::Ephemeral,
        resources: amounts([cpu, 0, 0, 0]),
        preemptible,
        ..placement_request()
    };
    let failover = PlacementRequest {
        failover: true,
        resources: amounts([350, 0, 0, 0]),
        ..placement_request()
    };
    let current = |tx: &_| {
        (
            fixture_node(tx, HOST),
            mutation::node_ledger(tx, HOST.node_id).unwrap(),
        )
    };

    // A non-preemptible request that would enter the reserve is refused at
    // admission and leaves the ledger unchanged; the ephemeral queue waits.
    let (host, empty) = current(&tx);
    assert_eq!(
        one_node(&ephemeral(351, false), &host, &empty),
        PlacementDecision::blocked(ErrorCode::InsufficientCpu)
    );
    assert_eq!(
        assign(&mut tx, id(830), ephemeral(351, false)),
        Applied::Rejected(ErrorCode::InsufficientCpu)
    );
    assert_eq!(mutation::node_ledger(&tx, HOST.node_id).unwrap(), empty);
    assert!(matches!(
        assign(&mut tx, id(831), ephemeral(350, false)),
        Applied::Resource(_)
    ));
    let (host, ledger) = current(&tx);
    assert_eq!(
        one_node(&ephemeral(1, false), &host, &ledger),
        PlacementDecision::blocked(ErrorCode::InsufficientCpu)
    );

    // With only non-preemptible environments present, the whole reserve is
    // free for a failover.
    assert!(matches!(
        one_node(&failover, &host, &ledger),
        PlacementDecision::Place { borrowed, .. } if borrowed == amounts([100, 0, 0, 0])
    ));

    // A preemptible environment may fill the reserve while it is free.
    assert!(matches!(
        assign(&mut tx, id(832), ephemeral(100, true)),
        Applied::Resource(_)
    ));
    let (host, ledger) = current(&tx);
    assert_eq!(
        one_node(&failover, &host, &ledger),
        PlacementDecision::Blocked {
            reason: ErrorCode::PreemptionRequired,
            preemption: Some(amounts([100, 0, 0, 0])),
        }
    );
    assert!(matches!(
        run(
            &mut tx,
            command(
                actor,
                next(),
                None,
                Mutation::Unassign {
                    node: HOST,
                    expected_revision: ledger.revision,
                    workload_id: id(832),
                },
            ),
        ),
        Applied::Empty | Applied::Recorded { .. }
    ));
    assert!(matches!(
        assign(&mut tx, id(833), failover),
        Applied::Resource(_)
    ));
    let ledger = mutation::node_ledger(&tx, HOST.node_id).unwrap();
    assert_eq!(
        ledger.reservations[&id(833)].borrowed,
        amounts([100, 0, 0, 0])
    );
}

#[test]
fn budget_changes_cannot_push_non_preemptible_usage_into_the_reserve() {
    // Ephemeral budget 450 CPU, 350 non-preemptible CPU in use, reserve 100.
    // Raising the reserve to 200 would leave a failover that borrows 200 with
    // only 100 free and nothing to preempt, so the change is refused.
    let (mut tx, operator) = fixture();
    let control = Actor::Node(CONTROL);
    let seq = std::cell::Cell::new(0);
    let next = || {
        seq.set(seq.get() + 1);
        seq.get()
    };
    let assign = |tx: &mut MemoryTransaction, workload_id, request| {
        let expected_revision = mutation::node_ledger(tx, HOST.node_id).unwrap().revision;
        run(
            tx,
            command(
                control,
                next(),
                None,
                Mutation::Assign {
                    node: HOST,
                    expected_revision,
                    workload_id,
                    request,
                    slot: None,
                },
            ),
        )
    };
    let configure = |tx: &mut MemoryTransaction, budgets| {
        let version = fixture_node(tx, HOST).version;
        run(
            tx,
            command(
                operator,
                next(),
                Some(version),
                Mutation::ConfigureNode {
                    node: HOST,
                    name: None,
                    roles: None,
                    budgets: Some(budgets),
                    tenancy: None,
                },
            ),
        )
    };
    let ephemeral = |values, preemptible| PlacementRequest {
        bucket: Bucket::Ephemeral,
        resources: amounts(values),
        preemptible,
        ..placement_request()
    };
    // 350 CPU and 370 memory fill both caps (450 - 100 and 480 - 110).
    assert!(matches!(
        assign(&mut tx, id(840), ephemeral([350, 370, 0, 0], false)),
        Applied::Resource(_)
    ));
    let before = (
        fixture_node(&tx, HOST),
        mutation::node_ledger(&tx, HOST.node_id).unwrap(),
    );
    let with = |ephemeral: [u64; 4], reserve: [u64; 4]| NodeBudgets {
        ephemeral: amounts(ephemeral),
        failover_reserve: Some(amounts(reserve)),
        ..budgets()
    };
    for refused in [
        // The finding's example: the reserve grows from 100 to 200 CPU.
        with([450, 480, 560, 610], [200, 110, 120, 130]),
        // The ephemeral budget shrinks under the same reserve.
        with([400, 480, 560, 610], [100, 110, 120, 130]),
        // Every tracked dimension is checked, not only CPU.
        with([450, 480, 560, 610], [100, 111, 120, 130]),
        with([450, 479, 560, 610], [100, 110, 120, 130]),
    ] {
        let bounds = tx.change_bounds().unwrap();
        assert_eq!(
            configure(&mut tx, refused),
            Applied::Rejected(ErrorCode::FailoverReserveOccupied)
        );
        assert_eq!(fixture_node(&tx, HOST), before.0);
        assert_eq!(mutation::node_ledger(&tx, HOST.node_id).unwrap(), before.1);
        assert_eq!(tx.change_bounds().unwrap(), bounds);
    }

    // Preemptible usage does not count: it can be preempted for a failover.
    assert!(matches!(
        assign(&mut tx, id(841), ephemeral([100, 0, 0, 0], true)),
        Applied::Resource(_)
    ));
    // Growing the budget with the reserve keeps the cap at 350 and is allowed.
    let grown = with([550, 480, 560, 610], [200, 110, 120, 130]);
    assert!(matches!(configure(&mut tx, grown), Applied::Resource(_)));
    let host = fixture_node(&tx, HOST);
    assert_eq!(host.cluster.budgets, grown);
    assert!(!host.cluster.over_committed);
    let ledger = mutation::node_ledger(&tx, HOST.node_id).unwrap();
    assert_eq!(ledger.check_reserve_cap(grown), Ok(()));

    // A failover that borrows the whole new reserve of 200 needs only to
    // preempt the preemptible environment, then fits.
    let failover = PlacementRequest {
        failover: true,
        resources: amounts([450, 0, 0, 0]),
        ..placement_request()
    };
    assert_eq!(
        one_node(&failover, &host, &ledger),
        PlacementDecision::Blocked {
            reason: ErrorCode::PreemptionRequired,
            preemption: Some(amounts([100, 0, 0, 0])),
        }
    );
    assert!(matches!(
        run(
            &mut tx,
            command(
                control,
                next(),
                None,
                Mutation::Unassign {
                    node: HOST,
                    expected_revision: ledger.revision,
                    workload_id: id(841),
                },
            ),
        ),
        Applied::Recorded { .. }
    ));
    assert!(matches!(
        assign(&mut tx, id(842), failover),
        Applied::Resource(_)
    ));
    assert_eq!(
        mutation::node_ledger(&tx, HOST.node_id)
            .unwrap()
            .reservations[&id(842)]
            .borrowed,
        amounts([200, 0, 0, 0])
    );
}

#[test]
fn dedicated_nodes_and_macos_guest_slots_constrain_placement() {
    let (mut tx, _) = fixture();
    let actor = Actor::Node(CONTROL);
    let mut mac = fixture_node(&tx, HOST);
    let mut request = PlacementRequest {
        workload_kind: WorkloadKind::MacosGuest,
        organisation_id: Some(id(44)),
        ..placement_request()
    };
    let empty = CapacityLedger::default();
    assert_eq!(
        one_node(&request, &mac, &empty),
        PlacementDecision::blocked(ErrorCode::PlatformMismatch)
    );
    mac.inventory.platform = HostPlatform::Macos;
    mac.cluster.tenancy = NodeTenancy::Dedicated {
        organisation_id: id(45),
    };
    assert_eq!(
        one_node(&request, &mac, &empty),
        PlacementDecision::blocked(ErrorCode::NodeTenancyMismatch)
    );
    request.organisation_id = Some(id(45));
    mac.cluster.roles.host.insert(HostRole::MobileDevice);
    let ios = PlacementRequest {
        workload_kind: WorkloadKind::IosSimulator,
        role: HostRole::MobileDevice,
        ..request.clone()
    };
    assert!(matches!(
        one_node(&ios, &mac, &empty),
        PlacementDecision::Place { .. }
    ));
    let mut shared_mac = mac.clone();
    shared_mac.cluster.tenancy = NodeTenancy::Shared;
    assert_eq!(
        one_node(&ios, &shared_mac, &empty),
        PlacementDecision::blocked(ErrorCode::NodeTenancyMismatch)
    );

    put_node(&mut tx, mac);
    for seq in 1..=3 {
        let outcome = run(
            &mut tx,
            command(
                actor,
                seq,
                None,
                Mutation::Assign {
                    node: HOST,
                    expected_revision: seq,
                    workload_id: id(u128::from(seq) + 100),
                    request: request.clone(),
                    slot: None,
                },
            ),
        );
        if seq == 3 {
            assert_eq!(outcome, Applied::Rejected(ErrorCode::MacosGuestLimit));
        } else {
            assert!(matches!(outcome, Applied::Resource(_)));
        }
    }
}

#[test]
fn assignment_lookup_and_fencing_reconcile_pruned_receipts() {
    let (mut tx, operator) = fixture();
    let actor = Actor::Node(CONTROL);
    let workload_id = id(801);
    let assign = |node| Mutation::Assign {
        node,
        expected_revision: 1,
        workload_id,
        request: placement_request(),
        slot: None,
    };
    let lookup = QueryKind::AssignmentNode { workload_id };
    assert_eq!(
        read_as(&tx, operator, lookup.clone()),
        Err(ErrorCode::Unauthenticated)
    );
    assert!(matches!(
        run(&mut tx, command(actor, 1, None, assign(HOST))),
        Applied::Resource(_)
    ));
    assert_eq!(
        read_as(&tx, actor, lookup.clone()),
        Ok(View::AssignmentNode(Some(HOST)))
    );
    let mut retry = command(actor, 2, None, assign(SECOND));
    assert_eq!(
        run(&mut tx, retry.clone()),
        Applied::Rejected(ErrorCode::AssignmentAlreadyReserved)
    );
    assert_eq!(
        run(
            &mut tx,
            command(
                operator,
                3,
                Some(2),
                Mutation::RemoveNode {
                    node: HOST,
                    force: true
                }
            )
        ),
        Applied::Empty
    );
    assert_eq!(
        read_as(&tx, actor, lookup.clone()),
        Ok(View::AssignmentNode(Some(HOST)))
    );
    assert!(matches!(
        run(
            &mut tx,
            command(
                actor,
                4,
                None,
                Mutation::SetPlacementHold {
                    node: HOST,
                    expected_revision: 3,
                    hold: PlacementHold {
                        fenced: true,
                        draining: false
                    }
                }
            )
        ),
        Applied::Recorded { .. }
    ));
    assert_eq!(
        read_as(&tx, actor, lookup.clone()),
        Ok(View::AssignmentNode(None))
    );
    assert!(mutation::node_ledger(&tx, HOST.node_id)
        .unwrap()
        .reservations
        .is_empty());
    assert_eq!(
        run(&mut tx, retry.clone()),
        Applied::Rejected(ErrorCode::AssignmentAlreadyReserved)
    );
    retry.at += 310;
    assert!(matches!(run(&mut tx, retry), Applied::Resource(_)));
    assert_eq!(
        read_as(&tx, actor, lookup),
        Ok(View::AssignmentNode(Some(SECOND)))
    );
}

#[test]
fn one_principal_cannot_hold_back_another_principals_budget() {
    let (mut tx, _) = fixture();
    // SECOND fills its scheduler budget first, so its 60,000 receipts come
    // before control's in the shared prune queue.
    fill_budget(&mut tx, ReceiptBudget::Scheduler(SECOND), AT);
    fill_budget(&mut tx, ReceiptBudget::Scheduler(CONTROL), AT + 1);
    let assign = |seq, at| {
        let mut command = command(
            Actor::Node(CONTROL),
            seq,
            None,
            Mutation::Assign {
                node: HOST,
                expected_revision: 1,
                workload_id: id(802),
                request: placement_request(),
                slot: None,
            },
        );
        command.at = at;
        command
    };
    assert_eq!(
        run(&mut tx, assign(1, AT + 1)),
        Applied::Rejected(ErrorCode::ReceiptQuotaExceeded)
    );
    // One window later the shared queue has pruned at most one tick's worth
    // of SECOND's receipts, yet control's own oldest receipt has left its
    // window, so control is admitted.
    let at = issuer_deadline(AT + 1, maintenance::SCHEDULER_RECEIPT_WINDOW).unwrap();
    assert!(matches!(
        run(&mut tx, assign(2, at)),
        Applied::Resource(Resource::Node(_))
    ));
    assert!(
        maintenance::count(&tx, ReceiptBudget::Scheduler(SECOND)).unwrap()
            >= u64::from(maintenance::SCHEDULER_RECEIPT_QUOTA) - PRUNE_LIMIT as u64
    );
    // Background pruning still reaches an idle budget and removes all of it.
    let idle = ReceiptBudget::Ordinary(ReceiptPrincipal::Node(SECOND));
    fill_budget(&mut tx, idle, at);
    let mut tick = issuer_deadline(at, maintenance::RECEIPT_REPLAY_WINDOW).unwrap();
    while maintenance::count(&tx, idle).unwrap() > 0 {
        maintenance::advance(&mut tx, tick).unwrap();
        tick += 1;
        assert!(tick < at + maintenance::RECEIPT_REPLAY_WINDOW + 64);
    }
    assert_eq!(tx.get(&RecordKey::ReceiptQueue(idle)).unwrap(), None);
    super::assert_invariants(&tx, &"the idle budget's last prune");
}

#[test]
fn scheduler_quota_is_separate_from_node_actions() {
    let (mut tx, _) = fixture();
    let actor = Actor::Node(CONTROL);
    fill_budget(&mut tx, ReceiptBudget::Scheduler(CONTROL), AT);
    assert_eq!(
        run(
            &mut tx,
            command(
                actor,
                1,
                None,
                Mutation::Assign {
                    node: HOST,
                    expected_revision: 1,
                    workload_id: id(801),
                    request: placement_request(),
                    slot: None,
                }
            )
        ),
        Applied::Rejected(ErrorCode::ReceiptQuotaExceeded)
    );
    assert!(matches!(
        run(
            &mut tx,
            command(
                actor,
                2,
                None,
                Mutation::SetPlacementHold {
                    node: HOST,
                    expected_revision: 1,
                    hold: PlacementHold {
                        draining: true,
                        fenced: false
                    }
                }
            )
        ),
        Applied::Resource(_)
    ));
}

/// Fills `budget` to its quota with real receipts recorded at `at`, so
/// admission and the receipt invariants both see a full budget.
fn fill_budget(tx: &mut MemoryTransaction, budget: ReceiptBudget, at: Timestamp) {
    let principal = match budget {
        ReceiptBudget::Ordinary(principal) => principal,
        ReceiptBudget::Scheduler(node)
        | ReceiptBudget::Observation(node)
        | ReceiptBudget::Terminal(node) => ReceiptPrincipal::Node(node),
    };
    let quota = u64::from(maintenance::quota(budget).expect("metered budget"));
    let mut visits = Vec::new();
    for index in maintenance::count(tx, budget).unwrap()..quota {
        let key = ReceiptKey {
            principal,
            method: "FILL".into(),
            path: format!("{budget:?}"),
            operation_id: Uuid::from_u128((1 << 100) + u128::from(index)),
        };
        tx.put(
            RecordKey::Receipt(key.clone()),
            Record::Receipt {
                at,
                fingerprint: Fingerprint::of(b"fill"),
                outcome: Applied::Empty.into(),
            },
        )
        .unwrap();
        visits.extend(maintenance::record(tx, key, budget, at).unwrap());
    }
    maintenance::schedule(tx, visits, at).unwrap();
}

fn unit_reservation(workload_id: Uuid, bucket: Bucket) -> ReservationRequest {
    ReservationRequest {
        workload_id,
        organisation_id: None,
        workload_kind: WorkloadKind::General,
        preemptible: false,
        bucket,
        architecture: "aarch64".into(),
        role: HostRole::Vm,
        resources: amounts([1, 0, 0, 0]),
        borrowed: Resources::default(),
        failover: false,
    }
}

/// Writes `count` one-millicore ordinary permanent reservations straight into
/// the host's ledger, with their assignment index rows, bypassing admission.
fn fill_ledger(tx: &mut MemoryTransaction, count: usize) {
    let mut ledger = CapacityLedger::default();
    for index in 1..=count {
        let workload_id = id(index as u128);
        ledger.reservations.insert(
            workload_id,
            unit_reservation(workload_id, Bucket::Permanent),
        );
        tx.put(
            RecordKey::AssignmentNode(workload_id),
            Record::AssignmentNode(HOST.node_id),
        )
        .unwrap();
        tx.put(
            RecordKey::AssignmentRevision(workload_id),
            Record::ExecutionRevision(ledger.revision),
        )
        .unwrap();
    }
    tx.put(
        RecordKey::CapacityLedger(HOST.node_id),
        Record::CapacityLedger(ledger),
    )
    .unwrap();
}

fn slot_host(tx: &mut MemoryTransaction, budgets: NodeBudgets) {
    let mut host = fixture_node(tx, HOST);
    host.cluster.budgets = budgets;
    put_node(tx, host);
}

fn assign_unit(
    tx: &mut MemoryTransaction,
    seq: u64,
    workload_id: Uuid,
    request: &PlacementRequest,
) -> Applied {
    let expected_revision = mutation::node_ledger(tx, HOST.node_id).unwrap().revision;
    run(
        tx,
        command(
            Actor::Node(CONTROL),
            seq,
            None,
            Mutation::Assign {
                node: HOST,
                workload_id,
                expected_revision,
                request: request.clone(),
                slot: None,
            },
        ),
    )
}

fn fence_host(tx: &mut MemoryTransaction, seq: u64) -> Applied {
    let expected_revision = mutation::node_ledger(tx, HOST.node_id).unwrap().revision;
    run(
        tx,
        command(
            Actor::Node(CONTROL),
            seq,
            None,
            Mutation::SetPlacementHold {
                node: HOST,
                expected_revision,
                hold: PlacementHold {
                    fenced: true,
                    draining: false,
                },
            },
        ),
    )
}

/// Permanent budget for the full ordinary limit plus `free` millicores, and
/// a failover reserve of `reserve` millicores inside the ephemeral budget.
fn limit_budgets(free: u64, reserve: u64) -> NodeBudgets {
    NodeBudgets {
        volume_bytes: 0,
        permanent: amounts([MAX_NODE_RESERVATIONS as u64 + free, 0, 0, 0]),
        ephemeral: amounts([300, 0, 0, 0]),
        headroom: Resources::default(),
        failover_reserve: Some(amounts([reserve, 0, 0, 0])),
    }
}

#[test]
fn ordinary_reservations_stop_at_the_limit_and_failover_claims_are_exempt() {
    let (mut tx, _) = fixture();
    slot_host(&mut tx, limit_budgets(8, 100));
    fill_ledger(&mut tx, MAX_NODE_RESERVATIONS - 1);
    let permanent = PlacementRequest {
        resources: amounts([1, 0, 0, 0]),
        ..placement_request()
    };
    // The last ordinary slot is admitted.
    assert!(matches!(
        assign_unit(&mut tx, 1, id(MAX_NODE_RESERVATIONS as u128), &permanent),
        Applied::Resource(_)
    ));
    // Every other ordinary reservation, preemptible or not, stops there even
    // with free budget.
    let environment = PlacementRequest {
        bucket: Bucket::Ephemeral,
        ..permanent.clone()
    };
    let preemptible = PlacementRequest {
        preemptible: true,
        ..environment.clone()
    };
    let host = fixture_node(&tx, HOST);
    let ledger = mutation::node_ledger(&tx, HOST.node_id).unwrap();
    assert_eq!(ledger.ordinary_reservations(), MAX_NODE_RESERVATIONS);
    let bounds = tx.change_bounds().unwrap();
    for (seq, request) in [(2, &environment), (3, &preemptible), (4, &permanent)] {
        assert_eq!(
            one_node(request, &host, &ledger),
            PlacementDecision::blocked(ErrorCode::ReservationLimitExceeded)
        );
        assert_eq!(
            assign_unit(&mut tx, seq, id(5_000 + u128::from(seq)), request),
            Applied::Rejected(ErrorCode::ReservationLimitExceeded)
        );
    }
    assert_eq!(tx.change_bounds().unwrap(), bounds);
    assert_eq!(mutation::node_ledger(&tx, HOST.node_id).unwrap(), ledger);
    assert_eq!(fixture_node(&tx, HOST), host);

    // Failover claims take the free permanent budget, then borrow the whole
    // reserve, past the ordinary limit and without a fixed slot count.
    let failover = PlacementRequest {
        failover: true,
        ..permanent.clone()
    };
    let claims = 8 + 100;
    for claim in 0..claims {
        let ledger = mutation::node_ledger(&tx, HOST.node_id).unwrap();
        assert!(matches!(
            one_node(&failover, &fixture_node(&tx, HOST), &ledger),
            PlacementDecision::Place { .. }
        ));
        assert!(matches!(
            assign_unit(
                &mut tx,
                100 + claim,
                id(10_000 + u128::from(claim)),
                &failover
            ),
            Applied::Resource(_)
        ));
    }
    let full = mutation::node_ledger(&tx, HOST.node_id).unwrap();
    assert_eq!(
        full.reservations.len(),
        MAX_NODE_RESERVATIONS + claims as usize
    );
    assert_eq!(full.ordinary_reservations(), MAX_NODE_RESERVATIONS);
    assert_eq!(full.usage().2, amounts([100, 0, 0, 0]));
    // Provenance is stored on the reservation itself.
    assert!(full.reservations[&id(10_000)].failover);
    assert!(!full.reservations[&id(1)].failover);
    // A further claim is bounded by capacity, not by a slot.
    assert_eq!(
        assign_unit(&mut tx, 1_000, id(20_000), &failover),
        Applied::Rejected(ErrorCode::InsufficientFailoverReserve)
    );
    // Ordinary reservations are still counted by provenance alone.
    assert_eq!(
        assign_unit(&mut tx, 1_001, id(20_001), &environment),
        Applied::Rejected(ErrorCode::ReservationLimitExceeded)
    );

    // One fencing commit clears the whole ledger, failover claims included.
    assert!(matches!(
        fence_host(&mut tx, 1_002),
        Applied::Recorded { .. }
    ));
    assert!(mutation::node_ledger(&tx, HOST.node_id)
        .unwrap()
        .reservations
        .is_empty());
    for workload in full.reservations.keys() {
        assert_eq!(tx.get(&RecordKey::AssignmentNode(*workload)).unwrap(), None);
    }
}

#[test]
fn reserve_enforces_the_limit_and_the_claim_rule_without_the_scheduler() {
    let (mut tx, _) = fixture();
    slot_host(&mut tx, limit_budgets(8, 100));
    let host = fixture_node(&tx, HOST);
    let mut ledger = CapacityLedger::default();
    for index in 1..=MAX_NODE_RESERVATIONS {
        let workload_id = id(index as u128);
        ledger.reservations.insert(
            workload_id,
            unit_reservation(workload_id, Bucket::Permanent),
        );
    }
    let next = |index: usize, bucket| unit_reservation(id(index as u128), bucket);
    let claim = |index: usize| ReservationRequest {
        failover: true,
        ..next(index, Bucket::Permanent)
    };
    // Only a non-preemptible permanent reservation can be a failover claim,
    // and only a failover claim can borrow. Marking anything else as a claim
    // is refused before the limit could be skipped.
    let before = ledger.clone();
    for invalid in [
        ReservationRequest {
            failover: true,
            ..next(5_000, Bucket::Ephemeral)
        },
        ReservationRequest {
            failover: true,
            preemptible: true,
            ..next(5_001, Bucket::Ephemeral)
        },
        ReservationRequest {
            preemptible: true,
            ..claim(5_002)
        },
        ReservationRequest {
            borrowed: amounts([1, 0, 0, 0]),
            ..next(5_003, Bucket::Permanent)
        },
    ] {
        assert_eq!(
            ledger.reserve(&host, before.revision, invalid),
            Err(ErrorCode::InvalidRequest)
        );
    }
    assert_eq!(ledger, before);
    assert_eq!(
        ledger.reserve(&host, 1, next(5_100, Bucket::Ephemeral)),
        Err(ErrorCode::ReservationLimitExceeded)
    );
    assert_eq!(ledger, before);
    // Failover claims fit past the ordinary limit.
    for index in 6_000..6_008 {
        let revision = ledger.revision;
        ledger.reserve(&host, revision, claim(index)).unwrap();
    }
    assert_eq!(ledger.reservations.len(), MAX_NODE_RESERVATIONS + 8);
    let revision = ledger.revision;
    assert_eq!(
        ledger.reserve(&host, revision, next(5_101, Bucket::Ephemeral)),
        Err(ErrorCode::ReservationLimitExceeded)
    );
    // Releasing one ordinary reservation frees an ordinary slot even though
    // the ledger still holds more than the limit in total.
    ledger.release(id(1), revision).unwrap();
    let revision = ledger.revision;
    ledger
        .reserve(&host, revision, next(5_102, Bucket::Ephemeral))
        .unwrap();
    assert_eq!(ledger.ordinary_reservations(), MAX_NODE_RESERVATIONS);

    // The committed path applies the same rule to a placement request.
    let environment = PlacementRequest {
        bucket: Bucket::Ephemeral,
        failover: true,
        resources: amounts([1, 0, 0, 0]),
        ..placement_request()
    };
    assert_eq!(
        assign_unit(&mut tx, 1, id(7_000), &environment),
        Applied::Rejected(ErrorCode::InvalidRequest)
    );
    assert_eq!(
        assign_unit(
            &mut tx,
            2,
            id(7_001),
            &PlacementRequest {
                preemptible: true,
                ..environment
            }
        ),
        Applied::Rejected(ErrorCode::InvalidRequest)
    );
}

#[test]
fn fencing_completes_on_a_ledger_past_the_limit() {
    // No admission or restore path writes more ordinary reservations than
    // the limit. If such a ledger exists anyway, a committed fence must still
    // apply and clear it.
    let (mut tx, _) = fixture();
    slot_host(
        &mut tx,
        NodeBudgets {
            permanent: amounts([2_000, 0, 0, 0]),
            ..NodeBudgets::default()
        },
    );
    fill_ledger(&mut tx, MAX_NODE_RESERVATIONS + 1);
    assert!(matches!(fence_host(&mut tx, 1), Applied::Recorded { .. }));
    assert!(mutation::node_ledger(&tx, HOST.node_id)
        .unwrap()
        .reservations
        .is_empty());
    for index in 1..=MAX_NODE_RESERVATIONS + 1 {
        assert_eq!(
            tx.get(&RecordKey::AssignmentNode(id(index as u128)))
                .unwrap(),
            None
        );
    }
}

#[path = "ephemeral_tests.rs"]
mod ephemeral_tests;

#[path = "permanent_tests.rs"]
mod permanent_tests;

#[path = "storage_tests.rs"]
mod storage_tests;

#[test]
fn operator_cannot_commit_a_malformed_or_conflicting_mesh_endpoint() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let (mut tx, operator) = fixture();
    let original = fixture_node(&tx, HOST);
    let common = "192.0.2.90:51820";
    let key = STANDARD.encode([96; 32]);
    let first = PublicNodeIdentity {
        endpoints: vec![format!("wg://{common}")],
        mesh_public_key: key.clone(),
        ..original.cluster.identity.clone()
    };
    for (serial, invalid) in [
        (
            31,
            PublicNodeIdentity {
                endpoints: vec!["wg://127.0.0.1:51820".into()],
                ..first.clone()
            },
        ),
        (
            32,
            PublicNodeIdentity {
                endpoints: vec![format!("wg://{common}"), "wg://192.0.2.91:51820".into()],
                ..first.clone()
            },
        ),
        (
            33,
            PublicNodeIdentity {
                mesh_public_key: "not-a-wireguard-key".into(),
                ..first.clone()
            },
        ),
        (
            34,
            PublicNodeIdentity {
                mesh_public_key: STANDARD.encode([0; 32]),
                ..first.clone()
            },
        ),
        (
            35,
            PublicNodeIdentity {
                endpoints: vec![format!("wg://{common}"), common.into()],
                ..first.clone()
            },
        ),
    ] {
        assert_eq!(
            run(
                &mut tx,
                command(
                    operator,
                    serial,
                    Some(original.version),
                    Mutation::RotateNodeIdentity {
                        node: HOST,
                        identity: invalid,
                    }
                )
            ),
            Applied::Rejected(ErrorCode::InvalidRequest),
            "malformed identity {serial}"
        );
        assert_eq!(fixture_node(&tx, HOST), original);
    }
    let replacement = PublicNodeIdentity {
        endpoints: vec!["192.0.2.92:51820".into()],
        ..original.cluster.identity.clone()
    };
    assert_eq!(
        run(
            &mut tx,
            command(
                Actor::Node(HOST),
                36,
                Some(original.version),
                Mutation::RotateNodeIdentity {
                    node: HOST,
                    identity: replacement
                }
            )
        ),
        Applied::Rejected(ErrorCode::Forbidden)
    );

    let mut other = fixture_node(&tx, SECOND);
    for (serial, endpoint) in [(37, format!("wg://{common}")), (38, common.to_string())] {
        other.cluster.identity.endpoints = vec![endpoint];
        other.cluster.identity.mesh_public_key = STANDARD.encode([97; 32]);
        put_node(&mut tx, other.clone());
        assert_eq!(
            run(
                &mut tx,
                command(
                    operator,
                    serial,
                    Some(original.version),
                    Mutation::RotateNodeIdentity {
                        node: HOST,
                        identity: first.clone()
                    },
                ),
            ),
            Applied::Rejected(ErrorCode::NodeIdentityInUse)
        );
    }

    other.cluster.state = NodeState::Removed;
    put_node(&mut tx, other);
    assert!(matches!(
        run(
            &mut tx,
            command(
                operator,
                39,
                Some(original.version),
                Mutation::RotateNodeIdentity {
                    node: HOST,
                    identity: first
                }
            )
        ),
        Applied::Resource(Resource::Node(_))
    ));
}

#[test]
fn host_contact_is_incarnation_bound_and_replay_safe() {
    let (mut tx, operator) = fixture();
    let query = QueryKind::HostContact { node: HOST };
    assert_eq!(
        read_as(&tx, Actor::Internal, query.clone()),
        Ok(View::HostContact(None))
    );
    let contact = |actor, seq, revision| {
        command(
            Actor::Node(actor),
            seq,
            None,
            Mutation::ObserveHost {
                node: HOST,
                received_at: AT + seq,
                previous_revision: revision,
                inventory: inventory([4, 4096, 4096, 0], 1),
            },
        )
    };
    assert!(matches!(
        run(&mut tx, contact(SECOND, 10, 0)),
        Applied::Rejected(_)
    ));
    assert_eq!(run(&mut tx, contact(HOST, 10, 0)), Applied::Empty);
    assert_eq!(
        run(&mut tx, contact(HOST, 15, 0)),
        Applied::Rejected(ErrorCode::VersionConflict)
    );
    assert_eq!(
        run(&mut tx, contact(HOST, 11, 1)),
        Applied::Rejected(ErrorCode::RateLimited)
    );
    assert_eq!(run(&mut tx, contact(HOST, 15, 1)), Applied::Empty);
    assert_eq!(
        read_as(&tx, Actor::Internal, query.clone()),
        Ok(View::HostContact(Some(HostContact {
            node: HOST,
            revision: 2,
            last_report_at: Some(25),
        })))
    );
    assert!(read_as(&tx, operator, query).is_err());
    let mut node = fixture_node(&tx, HOST);
    node.cluster.placement.fenced = true;
    put_node(&mut tx, node.clone());
    assert_eq!(
        run(&mut tx, contact(HOST, 20, 2)),
        Applied::Rejected(ErrorCode::Forbidden)
    );
    node.cluster.placement.fenced = false;
    node.cluster.placement.draining = true;
    put_node(&mut tx, node.clone());
    // Draining stops new placements. Existing workloads can still renew.
    assert!(crate::host_contact::observe(&tx, HOST, None)
        .unwrap()
        .is_ok());
    let mut report = contact(HOST, 20, 2);
    let Mutation::ObserveHost {
        received_at,
        inventory,
        ..
    } = &mut report.mutation
    else {
        unreachable!()
    };
    *received_at = 3;
    inventory.reported_at = node.inventory.reported_at + 1;
    let committed = maintenance::clock(&tx).unwrap().at;
    let result = apply(&mut tx, Command::V2(report)).unwrap();
    assert!(!matches!(result, Outcome::V1(Applied::Rejected(_))));
    node = fixture_node(&tx, HOST);
    assert_eq!(node.cluster.updated_at, committed);
    let recorded = crate::host_contact::read(&tx, HOST).unwrap().unwrap();
    assert_eq!((recorded.revision, recorded.last_report_at), (3, Some(3)));
    assert_eq!(
        crate::host_contact::observe(&tx, HOST, Some((3, 4))).unwrap(),
        Err(ErrorCode::RateLimited)
    );
    node.cluster.placement.draining = false;
    node.cluster.state = NodeState::Removed;
    put_node(&mut tx, node.clone());
    assert!(matches!(
        run(&mut tx, contact(HOST, 20, 2)),
        Applied::Rejected(_)
    ));
    node.cluster.state = NodeState::Active;
    node.cluster.incarnation += 1;
    put_node(&mut tx, node);
    assert!(matches!(
        run(&mut tx, contact(HOST, 20, 2)),
        Applied::Rejected(_)
    ));
}
