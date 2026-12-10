use super::*;
use crate::store::MemoryTransaction;
use std::collections::{BTreeMap, BTreeSet};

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

fn node(actor: NodeActor, control: bool) -> Node {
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
        borrowed: Resources,
        stale: bool,
    },
    Release {
        job: u64,
        target: NodeActor,
        stale: bool,
    },
    Configure {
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
            let target = if rng.next(4) == 0 { SECOND } else { HOST };
            let job = rng.next(16);
            match rng.next(32) {
                0..=17 => {
                    let bucket = if rng.next(2) == 0 {
                        Bucket::Permanent
                    } else {
                        Bucket::Ephemeral
                    };
                    let sizes = rng.dimensions([500, 520, 525, 515]);
                    let borrowed = if bucket == Bucket::Permanent {
                        rng.dimensions(sizes)
                    } else {
                        [0; 4]
                    };
                    Step::Reserve {
                        job,
                        target,
                        bucket,
                        values: amounts(sizes),
                        borrowed: amounts(borrowed),
                        stale,
                    }
                }
                18..=23 => Step::Release { job, target, stale },
                24..=26 => Step::Configure {
                    budgets: generated_budgets(&mut rng),
                    stale,
                },
                27..=28 => Step::SetDefaults {
                    budgets: generated_budgets(&mut rng),
                    stale,
                },
                29..=30 => Step::Inventory(rng.dimensions([3, 1500, 1700, 1800])),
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

fn check_sequence(sequence: &[Step]) -> [bool; 5] {
    let (mut tx, operator) = fixture();
    let mut model = BTreeMap::new();
    let mut witnesses = [false; 5];
    for (step, entry) in sequence.iter().enumerate() {
        let seq = step as u64 + 1;
        let node = fixture_node(&tx, HOST);
        let stale_version = |stale| Some(node.version + u64::from(stale));
        let (actor, version, mutation, stale) = match *entry {
            Step::Reserve {
                job,
                target,
                bucket,
                values,
                borrowed,
                stale,
            } => (
                Actor::Internal,
                None,
                Mutation::Reserve {
                    node: target,
                    expected_revision: mutation::node_ledger(&tx, target.node_id).unwrap().revision
                        + u64::from(stale),
                    request: ReservationRequest {
                        workload_id: id(u128::from(job)),
                        bucket,
                        architecture: "aarch64".into(),
                        role: HostRole::Vm,
                        resources: values,
                        borrowed,
                    },
                },
                stale,
            ),
            Step::Release { job, target, stale } => (
                Actor::Internal,
                None,
                Mutation::Release {
                    node: target,
                    expected_revision: mutation::node_ledger(&tx, target.node_id).unwrap().revision
                        + u64::from(stale),
                    workload_id: id(u128::from(job)),
                },
                stale,
            ),
            Step::Configure { budgets, stale } => (
                operator,
                stale_version(stale),
                Mutation::ConfigureNode {
                    node: HOST,
                    name: None,
                    roles: None,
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
        let outcome = run(&mut tx, command(actor, seq, version, mutation.clone()));
        if !matches!(outcome, Applied::Rejected(_)) {
            assert!(!stale);
            match mutation {
                Mutation::Reserve { request, node, .. } => {
                    assert!(model
                        .insert(request.workload_id, (node.node_id, request))
                        .is_none());
                    assert!(!assert_model(&tx, &model, node));
                    witnesses[0] = true;
                }
                Mutation::Release {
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
                Mutation::ReportInventory { .. } => witnesses[2] = true,
                Mutation::RemoveNode { force: true, .. } => {
                    witnesses[3] |= model.values().any(|(owner, _)| *owner == HOST.node_id);
                }
                _ => {}
            }
        }
        witnesses[4] |= assert_model(&tx, &model, HOST);
        assert_model(&tx, &model, SECOND);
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
    let mut observed = [false; 5];
    for seed in requested.map_or_else(|| (72_001..72_129).collect::<Vec<_>>(), |seed| vec![seed]) {
        eprintln!("cluster ledger seed {seed}");
        let mut sequence = generate(seed);
        match std::panic::catch_unwind(|| check_sequence(&sequence)) {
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
                        if std::panic::catch_unwind(|| check_sequence(&reduced)).is_err() {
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
    ReplaceKey,
    Remove,
    Rotate,
    Reserve,
    Release,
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
        Mutation::ReplaceNodeEnrolmentKey { .. } => ReplaceKey,
        Mutation::RemoveNode { .. } => Remove,
        Mutation::RotateNodeIdentity { .. } => Rotate,
        Mutation::Reserve { .. } => Reserve,
        Mutation::Release { .. } => Release,
        Mutation::EditNode { .. } => EditNode,
        Mutation::Initialise { .. }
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
        | Mutation::SignOut => return None,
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
        (AccessCase::Report | AccessCase::Rotate, Who::SelfNode)
        | (AccessCase::Activate | AccessCase::PublishCa | AccessCase::ReplaceKey, Who::Control)
        | (AccessCase::Reserve | AccessCase::Release, Who::Internal)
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
        (AccessCase::Report | AccessCase::Rotate, Who::StaleNode) => {
            Err(ErrorCode::StaleIncarnation)
        }
        (AccessCase::Report, Who::OtherNode | Who::Control) => Err(ErrorCode::NotFound),
        (AccessCase::PublishCa, Who::SelfNode | Who::OtherNode | Who::StaleNode) => {
            Err(ErrorCode::NotFound)
        }
        (AccessCase::Activate | AccessCase::ReplaceKey, Who::StaleNode) => {
            Err(ErrorCode::StaleIncarnation)
        }
        (AccessCase::Activate | AccessCase::ReplaceKey, Who::SelfNode | Who::OtherNode) => {
            Err(ErrorCode::Forbidden)
        }
        (AccessCase::Enrol, _) => Err(ErrorCode::InvalidCredentials),
        (
            AccessCase::Report
            | AccessCase::Activate
            | AccessCase::PublishCa
            | AccessCase::ReplaceKey
            | AccessCase::Reserve
            | AccessCase::Release,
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
        (Mutation::RemoveNode { node, force: false }, Some(1)),
        (
            Mutation::RotateNodeIdentity {
                node,
                identity: node_fixture_identity(node),
            },
            Some(1),
        ),
        (
            Mutation::Reserve {
                node,
                expected_revision: 1,
                request: ReservationRequest {
                    workload_id: id(57),
                    bucket: Bucket::Permanent,
                    architecture: "aarch64".into(),
                    role: HostRole::Vm,
                    resources: amounts([1, 2, 3, 4]),
                    borrowed: Resources::default(),
                },
            },
            None,
        ),
        (
            Mutation::Release {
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
        14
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
            let request = ReservationRequest {
                workload_id: id(90),
                bucket,
                architecture: "aarch64".into(),
                role: HostRole::Vm,
                resources: amounts(size),
                borrowed: Resources::default(),
            };
            assert_eq!(
                run(
                    &mut tx,
                    command(
                        Actor::Internal,
                        seq,
                        None,
                        Mutation::Reserve {
                            node: HOST,
                            expected_revision: 1,
                            request,
                        }
                    )
                ),
                Applied::Rejected(code)
            );
            seq += 1;
        }
    }
    let request = ReservationRequest {
        workload_id: id(90),
        bucket: Bucket::Permanent,
        architecture: "aarch64".into(),
        role: HostRole::Vm,
        resources: amounts([1, 2, 3, 4]),
        borrowed: Resources::default(),
    };
    assert!(matches!(
        run(
            &mut tx,
            command(
                Actor::Internal,
                seq,
                None,
                Mutation::Reserve {
                    node: HOST,
                    expected_revision: 1,
                    request: request.clone(),
                }
            )
        ),
        Applied::Resource(Resource::Node(_))
    ));
    assert_eq!(
        run(
            &mut tx,
            command(
                Actor::Internal,
                seq + 1,
                None,
                Mutation::Reserve {
                    node: SECOND,
                    expected_revision: 1,
                    request: request.clone(),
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
                Actor::Internal,
                seq + 3,
                None,
                Mutation::Release {
                    node: HOST,
                    expected_revision: 2,
                    workload_id: request.workload_id,
                }
            )
        ),
        Applied::Resource(Resource::Node(_))
    ));
    assert!(matches!(
        run(
            &mut tx,
            command(
                Actor::Internal,
                seq + 4,
                None,
                Mutation::Reserve {
                    node: SECOND,
                    expected_revision: 1,
                    request,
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
                        ca: fixture_ca(1)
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

#[test]
fn node_admission_rejections_leave_capacity_and_changes_unchanged() {
    let (base, operator) = fixture();
    let request = ReservationRequest {
        workload_id: id(90),
        bucket: Bucket::Permanent,
        architecture: "aarch64".into(),
        role: HostRole::Vm,
        resources: amounts([101, 2, 3, 4]),
        borrowed: Resources::default(),
    };
    for (state, request, reason) in [
        (
            NodeState::Joining,
            request.clone(),
            ErrorCode::NodeNotActive,
        ),
        (
            NodeState::Active,
            ReservationRequest {
                role: HostRole::Container,
                ..request.clone()
            },
            ErrorCode::NoRole,
        ),
        (
            NodeState::Active,
            ReservationRequest {
                architecture: "x86_64".into(),
                ..request.clone()
            },
            ErrorCode::ArchitectureMismatch,
        ),
        (
            NodeState::Active,
            ReservationRequest {
                borrowed: amounts([101, 0, 0, 0]),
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
        let allocation = RecordKey::AssignmentNode(request.workload_id);
        assert_eq!(
            run(
                &mut tx,
                command(
                    Actor::Internal,
                    1,
                    None,
                    Mutation::Reserve {
                        node: HOST,
                        expected_revision: 1,
                        request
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
