use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};

const HOST_KEY: &str = "fixture-host-spki";
const SAMPLE: PlacementTime = PlacementTime {
    boot: Uuid::from_u128(123),
    elapsed_nanos: 10,
};

fn remote(tx: &mut MemoryTransaction, controller: NodeActor, action: RemotePlacement) -> Applied {
    let Outcome::V1(applied) = apply(
        tx,
        Command::V2(CommandV2 {
            actor: Actor::Internal,
            at: 0,
            operation: None,
            if_match: None,
            mutation: Mutation::RemotePlacement {
                controller,
                time: SAMPLE,
                action: Box::new(action),
            },
        }),
    )
    .unwrap();
    applied
}

fn fixture_with_service() -> (MemoryTransaction, Object, Actor, PermanentSpec) {
    fixture_with_restart_policy(None)
}

fn fixture_with_restart_policy(
    restart_policy: Option<RestartPolicy>,
) -> (MemoryTransaction, Object, Actor, PermanentSpec) {
    fixture_with_restart_policies(restart_policy.map(|policy| [policy; 2]))
}

fn fixture_with_restart_policies(
    policies: Option<[RestartPolicy; 2]>,
) -> (MemoryTransaction, Object, Actor, PermanentSpec) {
    fixture_with_hosts(&[HOST, SECOND], 2, policies)
}

fn fixture_with_hosts(
    hosts: &[NodeActor],
    replicas: u16,
    policies: Option<[RestartPolicy; 2]>,
) -> (MemoryTransaction, Object, Actor, PermanentSpec) {
    let (mut tx, _, owner, project) = fixture_with_project();
    for &host in hosts {
        if mutation::current_node(&tx, host).is_err() {
            put_node(&mut tx, node(host, false));
        }
        let mut node = fixture_node(&tx, host);
        node.cluster.roles.host.insert(HostRole::Container);
        node.cluster.tenancy = NodeTenancy::Dedicated {
            organisation_id: project.organisation_id,
        };
        node.cluster.identity.enrolment_public_key = Some(HOST_KEY.into());
        node.cluster.identity.mesh_public_key = STANDARD.encode([host.node_id.as_bytes()[15]; 32]);
        node.cluster.identity.endpoints = vec![format!(
            "wg://192.0.2.{}:51820",
            host.node_id.as_bytes()[15]
        )];
        put_node(&mut tx, node);
    }
    let object = object(project, PermanentKind::Service, 1_401);
    let mut desired = spec(PermanentKind::Service, 16);
    if let PermanentConfig::Service(service) = &mut desired.workload {
        service.replicas = replicas;
        if let Some(policies) = policies {
            for (member, policy) in service.containers.iter_mut().zip(policies) {
                member.restart_policy = policy;
            }
        }
    }
    resource_reply(run(
        &mut tx,
        command(
            owner,
            1,
            None,
            create(object, desired.clone(), PermanentManager::Direct),
        ),
    ));
    (tx, object, owner, desired)
}

fn images() -> ServiceImages {
    let manifest = RegistryBlob {
        digest: format!("sha256:{}", "a1".repeat(32)),
        size: 642,
        media_type: "application/vnd.oci.image.manifest.v1+json".into(),
    };
    [(
        id(990),
        RegistryImageDescriptor {
            name: RegistryRepository {
                registry: "registry.example".into(),
                repository: "fixture/hello".into(),
            },
            root: manifest.clone(),
            manifest,
            platform: RegistryPlatform::Arm64,
        },
    )]
    .into()
}

fn attest(tx: &mut MemoryTransaction, node: NodeActor) {
    let identity_revision = fixture_node(tx, node).cluster.identity.revision;
    let expires_at = maintenance::clock(tx).unwrap().at + 5;
    assert_eq!(
        remote(
            tx,
            CONTROL,
            RemotePlacement::AttestMesh {
                node,
                identity_revision,
                expires_at,
                observed: SAMPLE,
            },
        ),
        Applied::Empty
    );
}

fn placement(tx: &MemoryTransaction, object: Object, replica: u16) -> View {
    read_as(
        tx,
        Actor::Node(CONTROL),
        QueryKind::ServicePlacement {
            object,
            replica,
            time: SAMPLE,
        },
    )
    .unwrap()
}

fn place_replica(tx: &mut MemoryTransaction, object: Object, replica: u16) -> NodeActor {
    let node = reserve_replica(tx, object, replica);
    assert!(matches!(
        remote(
            tx,
            CONTROL,
            RemotePlacement::Offer {
                object,
                replica,
                generation: 1,
                node,
            }
        ),
        Applied::PermanentPermit(_)
    ));
    node
}

/// Commit the reservation only: the replica is admitted, not yet offered.
fn reserve_replica(tx: &mut MemoryTransaction, object: Object, replica: u16) -> NodeActor {
    let View::ServicePlacement {
        decision:
            PlacementDecision::Place {
                node,
                expected_revision,
                ..
            },
        images_pinned: true,
        registry_allowed: true,
    } = placement(tx, object, replica)
    else {
        panic!("no placement: {:?}", placement(tx, object, replica));
    };
    assert!(matches!(
        remote(
            tx,
            CONTROL,
            RemotePlacement::Reserve {
                object,
                replica,
                generation: 1,
                node,
                ledger_revision: expected_revision,
            }
        ),
        Applied::Resource(Resource::Node(_))
    ));
    node
}

fn dispatch(
    tx: &MemoryTransaction,
    node: NodeActor,
    after: Option<Uuid>,
) -> (Option<Box<RemoteDispatch>>, Option<Uuid>) {
    let View::RemoteDispatch {
        dispatch,
        next_after,
    } = read_as(
        tx,
        Actor::Node(node),
        QueryKind::RemoteDispatch {
            after,
            enrolment_key: HOST_KEY.into(),
            controller: CONTROL,
            time: SAMPLE,
        },
    )
    .unwrap()
    else {
        panic!("no dispatch view");
    };
    (dispatch, next_after)
}

#[test]
fn pin_precedes_every_permit_and_resolution_failure_holds() {
    let (mut tx, object, owner, _) = fixture_with_service();
    attest(&mut tx, HOST);
    attest(&mut tx, SECOND);
    let revision = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    assert_eq!(
        remote(
            &mut tx,
            CONTROL,
            RemotePlacement::Reserve {
                object,
                replica: 0,
                generation: 1,
                node: HOST,
                ledger_revision: revision
            }
        ),
        Applied::Rejected(ErrorCode::PermanentReportAuthority)
    );
    let resolve = |images| RemotePlacement::ResolveImages {
        object,
        generation: 1,
        images,
    };
    let failed = resource_reply(remote(&mut tx, CONTROL, resolve(None)));
    assert!(failed
        .conditions
        .iter()
        .any(|entry| entry.reason == "registry_resolution_unconfirmed"));
    assert!(dispatch(&tx, HOST, None).0.is_none());
    assert_eq!(
        remote(&mut tx, HOST, resolve(Some(images()))),
        Applied::Rejected(ErrorCode::Forbidden)
    );

    let (_, descriptor) = images().pop_first().unwrap();
    let wrong_key = [(id(991), descriptor)].into();
    assert_eq!(
        remote(&mut tx, CONTROL, resolve(Some(wrong_key))),
        Applied::Rejected(ErrorCode::InvalidRequest)
    );
    let pinned = resource_reply(remote(&mut tx, CONTROL, resolve(Some(images()))));
    assert_ne!(pinned.version, failed.version);
    assert!(!pinned
        .conditions
        .iter()
        .any(|entry| entry.reason == "registry_resolution_unconfirmed"));
    assert_eq!(
        remote(&mut tx, CONTROL, resolve(Some(images()))),
        Applied::Empty
    );
    let mut different = images();
    different.get_mut(&id(990)).unwrap().manifest.size += 1;
    assert_eq!(
        remote(&mut tx, CONTROL, resolve(Some(different))),
        Applied::Rejected(ErrorCode::OperationConflict)
    );

    assert_eq!(place_replica(&mut tx, object, 0), HOST);
    assert_eq!(place_replica(&mut tx, object, 1), SECOND);
    let (first, next) = dispatch(&tx, HOST, None);
    assert!(dispatch(&tx, HOST, next).0.is_none());
    let (second, _) = dispatch(&tx, SECOND, None);
    assert_eq!(first.unwrap().images, images());
    assert_eq!(second.unwrap().images, images());
    assert!(matches!(
        read_resource(&tx, owner, object),
        Ok(View::Resource(_))
    ));
}

#[test]
fn only_current_committed_qualified_host_is_chosen() {
    let (mut tx, object, _, _) = fixture_with_service();
    let host = fixture_node(&tx, HOST);
    let winner = |tx: &MemoryTransaction| match placement(tx, object, 0) {
        View::ServicePlacement {
            decision: PlacementDecision::Place { node, .. },
            ..
        } => Some(node),
        _ => None,
    };
    assert_eq!(winner(&tx), None);
    attest(&mut tx, HOST);
    attest(&mut tx, SECOND);
    assert_eq!(winner(&tx), Some(HOST));
    let variants: [fn(&mut Node); 9] = [
        |node| node.cluster.placement.fenced = true,
        |node| node.cluster.placement.draining = true,
        |node| node.cluster.state = NodeState::Removed,
        |node| node.cluster.tenancy = NodeTenancy::Shared,
        |node| node.cluster.roles.host.clear(),
        |node| node.cluster.identity.enrolment_public_key = None,
        |node| node.cluster.identity.revision += 1,
        |node| node.cluster.budgets.permanent = Resources::default(),
        |node| node.inventory.architecture = "x86_64".into(),
    ];
    for variant in variants {
        let mut node = host.clone();
        variant(&mut node);
        put_node(&mut tx, node);
        assert_eq!(winner(&tx), Some(SECOND));
    }

    put_node(&mut tx, host);
    for time in [
        PlacementTime {
            boot: id(124),
            ..SAMPLE
        },
        PlacementTime {
            elapsed_nanos: SAMPLE.elapsed_nanos + 5_000_000_000,
            ..SAMPLE
        },
        PlacementTime {
            elapsed_nanos: SAMPLE.elapsed_nanos - 1,
            ..SAMPLE
        },
    ] {
        let view = read_as(
            &tx,
            Actor::Node(CONTROL),
            QueryKind::ServicePlacement {
                object,
                replica: 0,
                time,
            },
        )
        .unwrap();
        assert!(matches!(
            view,
            View::ServicePlacement {
                decision: PlacementDecision::Blocked { .. },
                ..
            }
        ));
    }
    let later = maintenance::clock(&tx).unwrap().at + 5;
    maintenance::advance(&mut tx, later).unwrap();
    assert_eq!(winner(&tx), None);
}

/// Container hosts, each attested to `CONTROL`, and a service whose images are
/// pinned, so placement depends only on eligibility, capacity and spreading.
fn spread_fixture(hosts: &[NodeActor], replicas: u16) -> (MemoryTransaction, Object) {
    let (mut tx, object, _, _) = fixture_with_hosts(hosts, replicas, None);
    for &host in hosts {
        attest(&mut tx, host);
    }
    resource_reply(remote(
        &mut tx,
        CONTROL,
        RemotePlacement::ResolveImages {
            object,
            generation: 1,
            images: Some(images()),
        },
    ));
    (tx, object)
}

fn chosen(tx: &MemoryTransaction, object: Object, replica: u16) -> Option<NodeActor> {
    match placement(tx, object, replica) {
        View::ServicePlacement {
            decision: PlacementDecision::Place { node, .. },
            ..
        } => Some(node),
        _ => None,
    }
}

fn assigned(tx: &MemoryTransaction, object: Object, replica: u16) -> Option<Uuid> {
    match tx
        .get(&RecordKey::AssignmentNode(permanent_assignment(
            object, replica,
        )))
        .unwrap()
    {
        Some(Record::AssignmentNode(node)) => Some(node),
        None => None,
        other => panic!("unexpected assignment record {other:?}"),
    }
}

#[test]
fn three_replicas_spread_over_three_hosts() {
    let (mut tx, object) = spread_fixture(&[HOST, SECOND, THIRD], 3);
    assert_eq!(place_replica(&mut tx, object, 0), HOST);
    assert_eq!(place_replica(&mut tx, object, 1), SECOND);
    assert_eq!(place_replica(&mut tx, object, 2), THIRD);

    // The rule depends on what each host holds, not on the slot number.
    let (mut tx, object) = spread_fixture(&[HOST, SECOND, THIRD], 3);
    assert_eq!(place_replica(&mut tx, object, 2), HOST);
    assert_eq!(place_replica(&mut tx, object, 0), SECOND);
    assert_eq!(place_replica(&mut tx, object, 1), THIRD);
}

#[test]
fn three_replicas_on_two_hosts_land_two_and_one() {
    let (mut tx, object) = spread_fixture(&[HOST, SECOND], 3);
    // An admitted replica (reservation committed, no permit yet) counts the
    // same as one that has been offered to its host.
    assert_eq!(reserve_replica(&mut tx, object, 0), HOST);
    assert_eq!(chosen(&tx, object, 1), Some(SECOND));
    // A slot never counts against itself, so re-reading the admitted slot
    // still names the host it holds.
    assert_eq!(chosen(&tx, object, 0), Some(HOST));
    assert_eq!(place_replica(&mut tx, object, 1), SECOND);
    // With fewer eligible hosts than replicas, hosts are shared, starting
    // again from the existing order.
    assert_eq!(place_replica(&mut tx, object, 2), HOST);
    let layout: Vec<_> = (0..3)
        .map(|replica| assigned(&tx, object, replica))
        .collect();
    assert_eq!(
        layout,
        [Some(HOST.node_id), Some(SECOND.node_id), Some(HOST.node_id)]
    );
}

#[test]
fn spreading_never_chooses_an_ineligible_host() {
    let (mut tx, object) = spread_fixture(&[HOST, SECOND], 2);
    assert_eq!(place_replica(&mut tx, object, 0), HOST);
    let second = fixture_node(&tx, SECOND);
    assert_eq!(chosen(&tx, object, 1), Some(SECOND));
    let variants: [fn(&mut Node); 10] = [
        // Tenancy.
        |node| node.cluster.tenancy = NodeTenancy::Shared,
        |node| {
            node.cluster.tenancy = NodeTenancy::Dedicated {
                organisation_id: id(4_040),
            }
        },
        // Capacity budget: none at all, then one millicore short of a replica.
        |node| node.cluster.budgets.permanent = Resources::default(),
        |node| node.cluster.budgets.permanent = amounts([31, 320, 420, 510]),
        // Gates: the mesh admission no longer matches, holds, removal, role.
        |node| node.cluster.identity.revision += 1,
        |node| node.cluster.placement.draining = true,
        |node| node.cluster.placement.fenced = true,
        |node| node.cluster.state = NodeState::Removed,
        |node| {
            node.cluster.roles.host.remove(&HostRole::Container);
        },
        |node| node.inventory.architecture = "x86_64".into(),
    ];
    for variant in variants {
        let mut node = second.clone();
        variant(&mut node);
        put_node(&mut tx, node);
        assert_eq!(chosen(&tx, object, 1), Some(HOST));
    }
    put_node(&mut tx, second);
    assert_eq!(chosen(&tx, object, 1), Some(SECOND));
}

fn spread_replay() -> (MemoryTransaction, Object) {
    let (mut tx, object) = spread_fixture(&[HOST, SECOND, THIRD], 5);
    for replica in [3, 0, 4, 1, 2] {
        place_replica(&mut tx, object, replica);
    }
    (tx, object)
}

#[test]
fn spread_placement_is_a_pure_function_of_committed_state() {
    // Replaying the same committed commands gives the same placement and the
    // same capacity ledgers.
    let (first, object) = spread_replay();
    let (second, _) = spread_replay();
    let layout = |tx: &MemoryTransaction| -> Vec<_> {
        (0..5)
            .map(|replica| assigned(tx, object, replica))
            .collect()
    };
    assert_eq!(
        layout(&first),
        [
            Some(SECOND.node_id),
            Some(HOST.node_id),
            Some(SECOND.node_id),
            Some(HOST.node_id),
            Some(THIRD.node_id),
        ]
    );
    assert_eq!(layout(&first), layout(&second));
    for host in [HOST, SECOND, THIRD] {
        assert_eq!(
            mutation::node_ledger(&first, host.node_id).unwrap(),
            mutation::node_ledger(&second, host.node_id).unwrap()
        );
    }

    // `Reserve` derives the choice again from committed state when it applies.
    // A controller that read before another replica committed cannot place
    // on the host that now holds it, even with that host's current revision.
    let (mut tx, object) = spread_fixture(&[HOST, SECOND], 2);
    assert_eq!(chosen(&tx, object, 1), Some(HOST));
    assert_eq!(reserve_replica(&mut tx, object, 0), HOST);
    assert_eq!(chosen(&tx, object, 1), chosen(&tx, object, 1));
    let revision = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    assert_eq!(
        remote(
            &mut tx,
            CONTROL,
            RemotePlacement::Reserve {
                object,
                replica: 1,
                generation: 1,
                node: HOST,
                ledger_revision: revision,
            }
        ),
        Applied::Rejected(ErrorCode::NoEligibleNode)
    );
    assert_eq!(assigned(&tx, object, 1), None);
    assert_eq!(reserve_replica(&mut tx, object, 1), SECOND);
}

#[test]
fn replacement_after_host_loss_prefers_a_host_without_a_replica() {
    let (mut tx, object) = spread_fixture(&[HOST, SECOND, THIRD], 2);
    assert_eq!(place_replica(&mut tx, object, 0), HOST);
    assert_eq!(place_replica(&mut tx, object, 1), SECOND);
    // Losing SECOND: the committed fence releases its reservations.
    fence(&mut tx, 2, SECOND);
    assert_eq!(assigned(&tx, object, 1), None);
    // HOST comes first in the existing order but already runs replica 0.
    assert_eq!(chosen(&tx, object, 1), Some(THIRD));
    assert_eq!(reserve_replica(&mut tx, object, 1), THIRD);
    // The surviving replica is never moved to rebalance.
    assert_eq!(assigned(&tx, object, 0), Some(HOST.node_id));
}

fn fence(tx: &mut MemoryTransaction, seq: u64, node: NodeActor) {
    let revision = mutation::node_ledger(tx, node.node_id).unwrap().revision;
    assert!(matches!(
        run(
            tx,
            command(
                Actor::Node(CONTROL),
                seq,
                None,
                Mutation::SetPlacementHold {
                    node,
                    expected_revision: revision,
                    hold: PlacementHold {
                        fenced: true,
                        draining: false,
                    },
                },
            ),
        ),
        Applied::Resource(Resource::Node(_))
    ));
}

#[test]
fn a_retiring_replica_counts_until_its_release() {
    let (mut tx, object, owner, _) = fixture_with_hosts(&[HOST, SECOND, THIRD], 2, None);
    for host in [HOST, SECOND, THIRD] {
        attest(&mut tx, host);
    }
    resource_reply(remote(
        &mut tx,
        CONTROL,
        RemotePlacement::ResolveImages {
            object,
            generation: 1,
            images: Some(images()),
        },
    ));
    assert_eq!(reserve_replica(&mut tx, object, 0), HOST);
    assert_eq!(reserve_replica(&mut tx, object, 1), SECOND);
    let version = permanent::row(&tx, object).ok().unwrap().version;
    let scaled = resource_reply(run(
        &mut tx,
        command(
            owner,
            3,
            Some(version),
            patch_spec(
                object,
                serde_json::json!({"workload":{"config":{"replicas":1}}}),
            ),
        ),
    ));
    assert_eq!(
        permanent::retiring_replica(&tx, object, &scaled).unwrap(),
        Some(1)
    );
    fence(&mut tx, 4, HOST);
    assert_eq!(assigned(&tx, object, 0), None);
    // Replica 1 is retiring but still holds SECOND.
    assert_eq!(chosen(&tx, object, 0), Some(THIRD));
    assert!(matches!(
        remote(
            &mut tx,
            CONTROL,
            RemotePlacement::Release { object, replica: 1 }
        ),
        Applied::Resource(Resource::Node(_))
    ));
    assert_eq!(assigned(&tx, object, 1), None);
    assert_eq!(chosen(&tx, object, 0), Some(SECOND));
}

#[test]
fn container_lease_binds_accepted_work_without_vm_fallback() {
    let (mut tx, object, _, _) = fixture_with_service();
    attest(&mut tx, HOST);
    remote(
        &mut tx,
        CONTROL,
        RemotePlacement::ResolveImages {
            object,
            generation: 1,
            images: Some(images()),
        },
    );
    assert_eq!(place_replica(&mut tx, object, 0), HOST);
    let offered = dispatch(&tx, HOST, None).0.unwrap();
    let work = offered.work;
    let launch = container_launch_digest(&offered.spec, &offered.images);
    let position = LeasePosition {
        term: 1,
        index: 20,
        leader: CONTROL.node_id,
    };
    let admission = LeaseAdmission {
        binding: LeaseBinding::Container { work, launch },
        execution: ProtectedExecution {
            installation_id: id(90),
            workload_id: permanent_assignment(work.object, work.replica),
            node: work.node(),
            generation: work.generation(),
            execution_generation: id(33),
            epoch: LEASE_EPOCH,
            boot_origin: id(34),
            supervisor_origin: 1,
        },
        permit_id: work.permit.id,
        admission: position,
        required_revocation: 0,
        roster: position,
        voter_keys_digest: [8; 32],
    };
    let check = |tx: &MemoryTransaction, admission: &LeaseAdmission| {
        crate::lease::check_admission(tx, admission).unwrap()
    };
    assert_eq!(check(&tx, &admission), Err(LeaseRefusal::NotAdmitted));
    assert_eq!(
        remote(
            &mut tx,
            CONTROL,
            RemotePlacement::Report {
                enrolment_key: HOST_KEY.into(),
                progress: RemoteProgress {
                    work,
                    sequence: 1,
                    result: RemoteResult::Accepted
                },
            },
        ),
        Applied::Empty
    );
    let original = fixture_node(&tx, HOST);
    let mut node = original.clone();
    node.cluster.roles.host.remove(&HostRole::Vm);
    put_node(&mut tx, node);
    assert_eq!(check(&tx, &admission), Ok(()));
    assert_eq!(
        check(
            &tx,
            &LeaseAdmission {
                binding: LeaseBinding::Vm,
                ..admission
            }
        ),
        Err(LeaseRefusal::NotAdmitted)
    );
    for changed in [
        PermanentWork { replica: 1, ..work },
        PermanentWork {
            permit: ReportPermit {
                reservation_revision: Some(999),
                ..work.permit
            },
            ..work
        },
        PermanentWork {
            permit: ReportPermit {
                id: 999,
                ..work.permit
            },
            ..work
        },
    ] {
        assert!(check(
            &tx,
            &LeaseAdmission {
                binding: LeaseBinding::Container {
                    work: changed,
                    launch,
                },
                ..admission
            }
        )
        .is_err());
    }
    // A lane that substitutes the command, arguments or image pins cannot
    // obtain or keep the container admission.
    let substituted = |change: &dyn Fn(&mut ServiceContainer)| {
        let mut spec = offered.spec.clone();
        let PermanentConfig::Service(service) = &mut spec.workload else {
            unreachable!()
        };
        change(&mut service.containers[0]);
        container_launch_digest(&spec, &offered.images)
    };
    let mut pins = offered.images.clone();
    pins.values_mut().next().unwrap().manifest.size += 1;
    for other in [
        substituted(&|container| container.command = Some(vec!["/bin/sh".into()])),
        substituted(&|container| container.args = Some(vec!["-c".into()])),
        substituted(&|container| container.args = Some(Vec::new())),
        container_launch_digest(&offered.spec, &pins),
    ] {
        assert_ne!(other, launch);
        assert_eq!(
            check(
                &tx,
                &LeaseAdmission {
                    binding: LeaseBinding::Container {
                        work,
                        launch: other
                    },
                    ..admission
                }
            ),
            Err(LeaseRefusal::NotAdmitted)
        );
    }
    // The replica count is not launch content and keeps the generation.
    assert_eq!(
        container_launch_digest(&offered.spec.with_replica_count(7), &offered.images),
        launch
    );

    let mut dual = original;
    dual.cluster.roles.host.insert(HostRole::Vm);
    put_node(&mut tx, dual.clone());
    assert_eq!(
        apply(
            &mut tx,
            Command::V2(CommandV2 {
                actor: Actor::Internal,
                at: 0,
                operation: None,
                if_match: None,
                mutation: Mutation::AdmitProtectedExecution { admission },
            })
        )
        .unwrap(),
        Applied::Empty.into()
    );
    let renewal = LeaseRenewal {
        execution: admission.execution,
        challenge: 15,
        sent_nanos: 100,
        roster: admission.roster,
        voter_keys_digest: admission.voter_keys_digest,
        duration_nanos: LEASE_DURATION_NS,
        term_floor: 1,
        permit_id: admission.permit_id,
        admission: admission.admission,
        required_revocation: admission.required_revocation,
    };
    assert_eq!(check_lease_renewal(&tx, &renewal).unwrap(), Ok(()));
    let scope = EphemeralScope::Project {
        project: object.collection.project().unwrap(),
    };
    let allowed = ephemeral::policy(&tx, scope).ok().unwrap();
    let mut denied = allowed.clone();
    denied.image_sources.remove(&ImageSource::Registry);
    tx.put(
        RecordKey::EphemeralPolicy(scope),
        Record::EphemeralPolicy(denied),
    )
    .unwrap();
    assert_eq!(check(&tx, &admission), Err(LeaseRefusal::NotAdmitted));
    tx.put(
        RecordKey::EphemeralPolicy(scope),
        Record::EphemeralPolicy(allowed),
    )
    .unwrap();

    let mut shared = dual.clone();
    shared.cluster.tenancy = NodeTenancy::Shared;
    put_node(&mut tx, shared);
    assert_eq!(
        check_lease_renewal(&tx, &renewal).unwrap(),
        Err(LeaseRefusal::SharedContainerHost)
    );
    let mut foreign = dual.clone();
    foreign.cluster.tenancy = NodeTenancy::Dedicated {
        organisation_id: id(99),
    };
    put_node(&mut tx, foreign);
    assert_eq!(
        check_lease_renewal(&tx, &renewal).unwrap(),
        Err(LeaseRefusal::NotAdmitted)
    );
    let mut mac = dual.clone();
    mac.inventory.platform = HostPlatform::Macos;
    put_node(&mut tx, mac);
    assert_eq!(
        check_lease_renewal(&tx, &renewal).unwrap(),
        Err(LeaseRefusal::NotAdmitted)
    );

    put_node(&mut tx, dual);
    tx.put(
        RecordKey::PermanentReservation(admission.execution.workload_id),
        Record::Pruned,
    )
    .unwrap();
    assert_eq!(
        check_lease_renewal(&tx, &renewal).unwrap(),
        Err(LeaseRefusal::NotAdmitted)
    );
    let id = admission.execution.execution_generation;
    let floor = |tx: &MemoryTransaction, node| {
        read_as(
            tx,
            Actor::Internal,
            QueryKind::ContainerFenceFloor {
                node,
                executions: vec![id, id, Uuid::nil()],
            },
        )
        .unwrap()
    };
    assert_eq!(floor(&tx, HOST), View::ContainerFenceFloor(Vec::new()));
    tx.put(
        RecordKey::PermanentDrain(HOST),
        Record::ExecutionRevision(work.permit.id),
    )
    .unwrap();
    assert_eq!(floor(&tx, HOST), View::ContainerFenceFloor(vec![id]));
    tx.put(
        RecordKey::PermanentDrain(HOST),
        Record::ExecutionRevision(0),
    )
    .unwrap();

    let old = permanent::row(&tx, object).ok().unwrap();
    let mut newer = old.clone();
    newer.generation += 1;
    let key = RecordKey::Subject(Subject::Object(object));
    tx.put(
        key.clone(),
        Record::Resource(Resource::Permanent(Box::new(newer))),
    )
    .unwrap();
    assert_eq!(floor(&tx, HOST), View::ContainerFenceFloor(vec![id]));
    tx.put(key, Record::Resource(Resource::Permanent(Box::new(old))))
        .unwrap();
    assert_eq!(floor(&tx, HOST), View::ContainerFenceFloor(Vec::new()));
    tx.put(
        RecordKey::PermanentExecutionFence(work.permit.id),
        Record::ExecutionRevision(work.permit.id),
    )
    .unwrap();
    assert_eq!(floor(&tx, HOST), View::ContainerFenceFloor(vec![id]));
    assert_eq!(floor(&tx, SECOND), View::ContainerFenceFloor(Vec::new()));
    tx.put(
        RecordKey::PermanentExecutionFence(work.permit.id),
        Record::Pruned,
    )
    .unwrap();
    assert_eq!(floor(&tx, HOST), View::ContainerFenceFloor(Vec::new()));
    assert_eq!(
        apply(
            &mut tx,
            Command::V2(CommandV2 {
                actor: Actor::Internal,
                at: 0,
                if_match: None,
                operation: None,
                mutation: Mutation::RetireProtectedExecution {
                    execution_generation: id
                },
            })
        )
        .unwrap(),
        Applied::Empty.into()
    );
    assert_eq!(floor(&tx, HOST), View::ContainerFenceFloor(vec![id]));
}

#[test]
fn remote_dispatch_stops_serving_rededicated_reservation() {
    let (mut tx, object, _, _) = fixture_with_service();
    attest(&mut tx, HOST);
    let _ = remote(
        &mut tx,
        CONTROL,
        RemotePlacement::ResolveImages {
            object,
            generation: 1,
            images: Some(images()),
        },
    );
    assert_eq!(place_replica(&mut tx, object, 0), HOST);
    assert!(dispatch(&tx, HOST, None).0.is_some());

    let mut node = fixture_node(&tx, HOST);
    node.cluster.tenancy = NodeTenancy::Dedicated {
        organisation_id: id(1_502),
    };
    put_node(&mut tx, node.clone());
    let View::PermanentExecution(view) = read_as(
        &tx,
        Actor::Node(HOST),
        QueryKind::PermanentExecution { object, replica: 0 },
    )
    .unwrap() else {
        panic!("no execution view")
    };
    let rededicated = (view.runnable, dispatch(&tx, HOST, None).0.is_some());

    // A compatible reservation alone is insufficient for the initial
    // remote service path, which requires a dedicated Linux host.
    node.cluster.tenancy = NodeTenancy::Shared;
    let request = view
        .resource
        .spec
        .placement_for(view.resource.project, &node)
        .unwrap();
    put_node(&mut tx, node);
    let mut ledger = mutation::node_ledger(&tx, HOST.node_id).unwrap();
    let reservation = ledger
        .reservations
        .get_mut(&permanent_assignment(object, 0))
        .unwrap();
    reservation.workload_kind = request.workload_kind;
    reservation.resources = request.resources;
    tx.put(
        RecordKey::CapacityLedger(HOST.node_id),
        Record::CapacityLedger(ledger),
    )
    .unwrap();
    let shared_runnable = matches!(
        read_as(&tx, Actor::Node(HOST), QueryKind::PermanentExecution { object, replica: 0 }),
        Ok(View::PermanentExecution(view)) if view.runnable
    );
    let shared = (shared_runnable, dispatch(&tx, HOST, None).0.is_some());
    assert_eq!(
        (rededicated, shared),
        ((false, false), (true, false)),
        "(reservation runnable, remote dispatch) for foreign-dedicated and shared"
    );
}

#[test]
fn remote_outcome_replays_bind_permit_incarnation_and_enrolled_key() {
    let (mut tx, object, owner, _) = fixture_with_service();
    attest(&mut tx, HOST);
    let _ = remote(
        &mut tx,
        CONTROL,
        RemotePlacement::ResolveImages {
            object,
            generation: 1,
            images: Some(images()),
        },
    );
    assert_eq!(place_replica(&mut tx, object, 0), HOST);
    let work = dispatch(&tx, HOST, None).0.unwrap().work;
    let report = |work, sequence, result, key: &str| RemotePlacement::Report {
        progress: RemoteProgress {
            work,
            sequence,
            result,
        },
        enrolment_key: key.to_owned(),
    };
    let refused = Applied::Rejected(ErrorCode::PermanentReportAuthority);
    let mut forged = work;
    forged.permit.id += 1;
    assert_eq!(
        remote(
            &mut tx,
            CONTROL,
            report(forged, 1, RemoteResult::Accepted, HOST_KEY)
        ),
        refused
    );
    assert_eq!(
        remote(
            &mut tx,
            CONTROL,
            report(work, 1, RemoteResult::Accepted, "wrong")
        ),
        refused
    );
    assert_eq!(
        remote(
            &mut tx,
            CONTROL,
            report(work, 2, RemoteResult::Started, HOST_KEY)
        ),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    let accepted = report(work, 1, RemoteResult::Accepted, HOST_KEY);
    assert_eq!(remote(&mut tx, CONTROL, accepted.clone()), Applied::Empty);
    assert_eq!(remote(&mut tx, CONTROL, accepted), Applied::Empty);
    for sequence in [1, 3] {
        assert_eq!(
            remote(
                &mut tx,
                CONTROL,
                report(work, sequence, RemoteResult::Started, HOST_KEY)
            ),
            Applied::Rejected(ErrorCode::PermanentReportStale)
        );
    }

    let held = resource_reply(remote(
        &mut tx,
        CONTROL,
        report(work, 2, RemoteResult::Unknown, HOST_KEY),
    ));
    assert!(held.observed.is_empty());
    assert!(held
        .conditions
        .iter()
        .any(|entry| entry.reason == PermanentHold::Start.reason()));
    let outcome = remote(
        &mut tx,
        CONTROL,
        report(work, 3, RemoteResult::Started, HOST_KEY),
    );
    let value = resource_reply(outcome);
    assert_eq!(value.observed.len(), 1);
    let mut node = fixture_node(&tx, HOST);
    node.cluster.placement.fenced = true;
    put_node(&mut tx, node.clone());
    let exit = report(
        work,
        4,
        RemoteResult::Exited {
            container: 0,
            exit_status: 2,
        },
        HOST_KEY,
    );
    assert_eq!(remote(&mut tx, CONTROL, exit.clone()), refused);
    node.cluster.placement.fenced = false;
    node.cluster.state = NodeState::Removed;
    put_node(&mut tx, node.clone());
    assert_eq!(remote(&mut tx, CONTROL, exit.clone()), refused);
    node.cluster.state = NodeState::Active;
    node.cluster.incarnation += 1;
    put_node(&mut tx, node);
    assert!(matches!(
        remote(&mut tx, CONTROL, exit),
        Applied::Rejected(ErrorCode::PermanentReportAuthority | ErrorCode::StaleIncarnation)
    ));
    assert_ne!(read_resource(&tx, owner, object), Err(ErrorCode::NotFound));
}

#[test]
fn remote_exit_evidence_and_no_executor_refusals_are_durable() {
    for terminal in [
        RemoteResult::Exited {
            container: 0,
            exit_status: 17,
        },
        RemoteResult::Refused {
            reason: RemoteRefusal::NoExecutor,
        },
        RemoteResult::Refused {
            reason: RemoteRefusal::ExecutorRefused,
        },
    ] {
        let (mut tx, object, _, _) = fixture_with_service();
        attest(&mut tx, HOST);
        let _ = remote(
            &mut tx,
            CONTROL,
            RemotePlacement::ResolveImages {
                object,
                generation: 1,
                images: Some(images()),
            },
        );
        assert_eq!(place_replica(&mut tx, object, 0), HOST);
        let work = dispatch(&tx, HOST, None).0.unwrap().work;
        let report = |sequence, result| RemotePlacement::Report {
            progress: RemoteProgress {
                work,
                sequence,
                result,
            },
            enrolment_key: HOST_KEY.into(),
        };
        assert_eq!(
            remote(&mut tx, CONTROL, report(1, RemoteResult::Accepted)),
            Applied::Empty
        );
        let applied = resource_reply(remote(&mut tx, CONTROL, report(2, terminal)));
        assert_eq!(
            remote(&mut tx, CONTROL, report(2, terminal)),
            Applied::Empty
        );
        assert!(
            matches!(tx.get(&RecordKey::RemoteProgress(object, 0)).unwrap(),
            Some(Record::RemoteProgress(progress)) if progress.work == work && progress.result == terminal)
        );
        if let RemoteResult::Refused { reason } = terminal {
            let code = match reason {
                RemoteRefusal::NoExecutor => "no_executor",
                RemoteRefusal::ExecutorRefused => "remote_executor_refused",
            };
            assert!(applied.conditions.iter().any(|entry| entry.reason == code));
            assert!(applied.observed.is_empty());
        }
    }
}

#[test]
fn committed_terminal_report_retires_only_the_exact_container_admission() {
    for (terminal, pre_retired) in [
        (
            RemoteResult::Exited {
                container: 0,
                exit_status: 0,
            },
            false,
        ),
        (
            RemoteResult::Exited {
                container: 0,
                exit_status: 17,
            },
            true,
        ),
        (
            RemoteResult::Refused {
                reason: RemoteRefusal::ExecutorRefused,
            },
            false,
        ),
        (RemoteResult::Absent, false),
    ] {
        let (mut tx, object, _, _) = fixture_with_service();
        attest(&mut tx, HOST);
        remote(
            &mut tx,
            CONTROL,
            RemotePlacement::ResolveImages {
                object,
                generation: 1,
                images: Some(images()),
            },
        );
        assert_eq!(place_replica(&mut tx, object, 0), HOST);
        let dispatched = dispatch(&tx, HOST, None).0.unwrap();
        let work = dispatched.work;
        let launch = container_launch_digest(&dispatched.spec, &dispatched.images);
        let report = |key: &str, sequence, result| RemotePlacement::Report {
            enrolment_key: key.into(),
            progress: RemoteProgress {
                work,
                sequence,
                result,
            },
        };
        assert_eq!(
            remote(
                &mut tx,
                CONTROL,
                report(HOST_KEY, 1, RemoteResult::Accepted)
            ),
            Applied::Empty
        );
        let position = LeasePosition {
            term: 1,
            index: 20,
            leader: CONTROL.node_id,
        };
        let id = id(33);
        let admission = LeaseAdmission {
            binding: LeaseBinding::Container { work, launch },
            execution: ProtectedExecution {
                installation_id: Uuid::from_u128(90),
                workload_id: permanent_assignment(work.object, work.replica),
                node: work.node(),
                generation: work.generation(),
                execution_generation: id,
                epoch: LEASE_EPOCH,
                boot_origin: Uuid::from_u128(34),
                supervisor_origin: 1,
            },
            permit_id: work.permit.id,
            admission: position,
            required_revocation: 0,
            roster: position,
            voter_keys_digest: [8; 32],
        };
        assert_eq!(
            apply(
                &mut tx,
                Command::V2(CommandV2 {
                    actor: Actor::Internal,
                    at: 0,
                    operation: None,
                    if_match: None,
                    mutation: Mutation::AdmitProtectedExecution { admission },
                })
            )
            .unwrap(),
            Applied::Empty.into()
        );
        assert_eq!(
            remote(&mut tx, CONTROL, report("wrong host key", 2, terminal)),
            Applied::Rejected(ErrorCode::PermanentReportAuthority)
        );
        assert_eq!(crate::retired_container_execution(&tx, work).unwrap(), None);
        assert!(matches!(
            remote(&mut tx, CONTROL, report(HOST_KEY, 2, RemoteResult::Unknown)),
            Applied::Resource(_)
        ));
        assert_eq!(crate::lease_admission(&tx, id).unwrap(), Some(admission));
        if pre_retired {
            let fence = RecordKey::PermanentExecutionFence(work.permit.id);
            tx.put(fence.clone(), Record::ExecutionRevision(work.permit.id))
                .unwrap();
            assert_eq!(
                remote(&mut tx, CONTROL, report(HOST_KEY, 3, terminal)),
                Applied::Rejected(ErrorCode::PermanentReportAuthority)
            );
            tx.put(fence, Record::Pruned).unwrap();
            assert_eq!(
                apply(
                    &mut tx,
                    Command::V2(CommandV2 {
                        actor: Actor::Internal,
                        at: 0,
                        operation: None,
                        if_match: None,
                        mutation: Mutation::RetireProtectedExecution {
                            execution_generation: id
                        },
                    })
                )
                .unwrap(),
                Applied::Empty.into()
            );
            assert_eq!(
                remote(
                    &mut tx,
                    CONTROL,
                    report(
                        HOST_KEY,
                        3,
                        RemoteResult::Exited {
                            container: u16::MAX,
                            exit_status: 17
                        }
                    ),
                ),
                Applied::Rejected(ErrorCode::InvalidRequest)
            );
        }
        assert!(matches!(
            remote(&mut tx, CONTROL, report(HOST_KEY, 3, terminal)),
            Applied::Resource(_)
        ));
        assert_eq!(crate::lease_admission(&tx, id).unwrap(), None);
        assert_eq!(
            crate::retired_container_execution(&tx, work).unwrap(),
            Some(id)
        );
        assert_eq!(
            crate::retired_container_execution(&tx, PermanentWork { replica: 1, ..work }).unwrap(),
            None
        );
        assert_eq!(
            remote(&mut tx, CONTROL, report(HOST_KEY, 3, terminal)),
            Applied::Empty
        );
        if pre_retired {
            assert_eq!(
                tx.get(&RecordKey::RemoteProgress(work.object, work.replica))
                    .unwrap(),
                Some(Record::RemoteProgress(RemoteProgress {
                    work,
                    sequence: 3,
                    result: RemoteResult::Absent,
                })),
            );
            assert_eq!(
                tx.get(&RecordKey::PermanentRestart(work.object, work.replica))
                    .unwrap(),
                None
            );
            continue;
        }
        // A replay of the exact committed terminal report still retires an
        // admission the first report left in place, such as one committed
        // by a release that did not retire on report.
        let mut ledger = crate::lease::lease_ledger(&tx, id).unwrap().unwrap();
        ledger.retired = false;
        tx.put(
            RecordKey::LeaseAdmission(id),
            Record::LeaseLedger(Box::new(ledger)),
        )
        .unwrap();
        assert_eq!(crate::lease_admission(&tx, id).unwrap(), Some(admission));
        assert_eq!(
            remote(&mut tx, CONTROL, report(HOST_KEY, 3, terminal)),
            Applied::Empty
        );
        assert_eq!(crate::lease_admission(&tx, id).unwrap(), None);
        assert_eq!(
            crate::retired_container_execution(&tx, work).unwrap(),
            Some(id)
        );
    }
}

#[test]
fn an_unobserved_start_can_be_refused_after_a_pending_handoff() {
    for previously_started in [false, true] {
        let (mut tx, object, _, _) = fixture_with_service();
        attest(&mut tx, HOST);
        let _ = remote(
            &mut tx,
            CONTROL,
            RemotePlacement::ResolveImages {
                object,
                generation: 1,
                images: Some(images()),
            },
        );
        assert_eq!(place_replica(&mut tx, object, 0), HOST);
        let work = dispatch(&tx, HOST, None).0.unwrap().work;
        let mut sequence = 0;
        let mut report = |result| {
            sequence += 1;
            RemotePlacement::Report {
                progress: RemoteProgress {
                    work,
                    sequence,
                    result,
                },
                enrolment_key: HOST_KEY.into(),
            }
        };
        assert_eq!(
            remote(&mut tx, CONTROL, report(RemoteResult::Accepted)),
            Applied::Empty
        );
        if previously_started {
            assert!(matches!(
                remote(&mut tx, CONTROL, report(RemoteResult::Started)),
                Applied::Resource(_)
            ));
        }
        let _ = remote(&mut tx, CONTROL, report(RemoteResult::Unknown));
        let execution = |tx: &MemoryTransaction| {
            let View::PermanentExecution(view) = read_as(
                tx,
                Actor::Node(HOST),
                QueryKind::PermanentExecution { object, replica: 0 },
            )
            .unwrap() else {
                panic!("expected execution");
            };
            view
        };
        assert_eq!(execution(&tx).runs[0].hold, Some(PermanentHold::Start));
        let reply = remote(
            &mut tx,
            CONTROL,
            report(RemoteResult::Refused {
                reason: RemoteRefusal::ExecutorRefused,
            }),
        );
        if previously_started {
            assert_eq!(reply, Applied::Rejected(ErrorCode::PermanentReportStale));
            let view = execution(&tx);
            assert_eq!(view.runs[0].hold, Some(PermanentHold::Start));
            assert_eq!(view.runs[0].resolution, None);
            assert_eq!(view.permit, Some(work.permit));
        } else {
            let resource = resource_reply(reply);
            assert!(resource
                .conditions
                .iter()
                .any(|entry| entry.reason == "remote_executor_refused"));
            let view = execution(&tx);
            let run = view.runs.iter().find(|run| run.work == work).unwrap();
            assert_eq!(run.hold, None);
            assert_eq!(run.resolution, Some(PermanentResolution::Absent));
            assert!(run.retiring);
            assert!(!view.runnable);
            let offer = RemotePlacement::Offer {
                object,
                replica: 0,
                generation: work.generation(),
                node: HOST,
            };
            let _ = remote(&mut tx, CONTROL, offer.clone());
            let View::PermanentExecution(cleared) = read_as(
                &tx,
                Actor::Node(CONTROL),
                QueryKind::PermanentExecution { object, replica: 0 },
            )
            .unwrap() else {
                panic!("expected execution");
            };
            assert!(cleared.permit.is_none() && cleared.runs.is_empty());
            assert!(matches!(
                remote(&mut tx, CONTROL, offer),
                Applied::PermanentPermit(_)
            ));
            let fresh = dispatch(&tx, HOST, None).0.unwrap();
            assert_ne!(fresh.work.permit.id, work.permit.id);
            assert!(fresh.progress.is_none());
        }
    }
}

#[test]
fn a_proven_absence_clears_the_hold_and_releases_the_permit() {
    // started: Accepted, Started, Unknown (held), Absent.
    // unstarted: Accepted, Unknown (held), Absent.
    for started in [false, true] {
        let (mut tx, object, _, _) = fixture_with_service();
        attest(&mut tx, HOST);
        let _ = remote(
            &mut tx,
            CONTROL,
            RemotePlacement::ResolveImages {
                object,
                generation: 1,
                images: Some(images()),
            },
        );
        assert_eq!(place_replica(&mut tx, object, 0), HOST);
        let work = dispatch(&tx, HOST, None).0.unwrap().work;
        let report = |sequence, result| RemotePlacement::Report {
            progress: RemoteProgress {
                work,
                sequence,
                result,
            },
            enrolment_key: HOST_KEY.into(),
        };
        let execution = |tx: &MemoryTransaction| {
            let View::PermanentExecution(view) = read_as(
                tx,
                Actor::Node(HOST),
                QueryKind::PermanentExecution { object, replica: 0 },
            )
            .unwrap() else {
                panic!("expected execution");
            };
            view
        };
        // Absence needs an accepted dispatch first.
        assert_eq!(
            remote(&mut tx, CONTROL, report(1, RemoteResult::Absent)),
            Applied::Rejected(ErrorCode::PermanentReportStale)
        );
        let mut sequence = 1;
        assert_eq!(
            remote(&mut tx, CONTROL, report(sequence, RemoteResult::Accepted)),
            Applied::Empty
        );
        if started {
            sequence += 1;
            assert!(matches!(
                remote(&mut tx, CONTROL, report(sequence, RemoteResult::Started)),
                Applied::Resource(_)
            ));
        }
        sequence += 1;
        let _ = remote(&mut tx, CONTROL, report(sequence, RemoteResult::Unknown));
        assert_eq!(execution(&tx).runs[0].hold, Some(PermanentHold::Start));
        // An unproven cleanup reports nothing new and the run stays held.
        assert_eq!(
            remote(&mut tx, CONTROL, report(sequence, RemoteResult::Unknown)),
            Applied::Empty
        );
        assert_eq!(execution(&tx).runs[0].hold, Some(PermanentHold::Start));
        sequence += 1;
        let absent = report(sequence, RemoteResult::Absent);
        let resource = resource_reply(remote(&mut tx, CONTROL, absent.clone()));
        assert!(!resource
            .conditions
            .iter()
            .any(|entry| entry.reason == PermanentHold::Start.reason()));
        if started {
            let replica = resource
                .observed
                .iter()
                .find(|report| report.permit_id == work.permit.id)
                .unwrap();
            assert_eq!(replica.state, ReplicaState::Stopped);
            assert_eq!(replica.stop_evidence, Some(StopEvidence::AbsenceConfirmed));
        }
        let view = execution(&tx);
        let run = view.runs.iter().find(|run| run.work == work).unwrap();
        assert_eq!(run.hold, None);
        assert_eq!(run.resolution, Some(PermanentResolution::Absent));
        assert!(run.retiring);
        assert!(!view.runnable);
        // The exact receipt replays without a new transition.
        assert_eq!(remote(&mut tx, CONTROL, absent), Applied::Empty);
        assert!(
            matches!(tx.get(&RecordKey::RemoteProgress(object, 0)).unwrap(),
            Some(Record::RemoteProgress(progress)) if progress.result == RemoteResult::Absent)
        );
        let offer = RemotePlacement::Offer {
            object,
            replica: 0,
            generation: work.generation(),
            node: HOST,
        };
        let _ = remote(&mut tx, CONTROL, offer.clone());
        let View::PermanentExecution(cleared) = read_as(
            &tx,
            Actor::Node(CONTROL),
            QueryKind::PermanentExecution { object, replica: 0 },
        )
        .unwrap() else {
            panic!("expected execution");
        };
        assert!(cleared.permit.is_none() && cleared.runs.is_empty());
        assert!(matches!(
            remote(&mut tx, CONTROL, offer),
            Applied::PermanentPermit(_)
        ));
        let fresh = dispatch(&tx, HOST, None).0.unwrap();
        assert_ne!(fresh.work.permit.id, work.permit.id);
        assert!(fresh.progress.is_none());
    }
}

#[test]
fn a_proven_absence_is_not_committed_container_work() {
    let (mut tx, object, _, _) = fixture_with_service();
    attest(&mut tx, HOST);
    let _ = remote(
        &mut tx,
        CONTROL,
        RemotePlacement::ResolveImages {
            object,
            generation: 1,
            images: Some(images()),
        },
    );
    assert_eq!(place_replica(&mut tx, object, 0), HOST);
    let offered = dispatch(&tx, HOST, None).0.unwrap();
    let work = offered.work;
    let launch = container_launch_digest(&offered.spec, &offered.images);
    let node = fixture_node(&tx, HOST);
    let Collection::Permanent { project, .. } = object.collection else {
        unreachable!()
    };
    for (sequence, result, committed) in [
        (1, RemoteResult::Accepted, true),
        (2, RemoteResult::Started, true),
        (3, RemoteResult::Absent, false),
    ] {
        let _ = remote(
            &mut tx,
            CONTROL,
            RemotePlacement::Report {
                progress: RemoteProgress {
                    work,
                    sequence,
                    result,
                },
                enrolment_key: HOST_KEY.into(),
            },
        );
        assert_eq!(
            committed_container_work(&tx, &node, project, work, launch).unwrap(),
            committed,
            "{result:?}"
        );
    }
}

#[test]
fn deletion_after_lease_loss_retires_the_exact_permit_and_finishes() {
    let (mut tx, object, owner, _) = fixture_with_service();
    attest(&mut tx, HOST);
    let _ = remote(
        &mut tx,
        CONTROL,
        RemotePlacement::ResolveImages {
            object,
            generation: 1,
            images: Some(images()),
        },
    );
    assert_eq!(place_replica(&mut tx, object, 0), HOST);
    let offered = dispatch(&tx, HOST, None).0.unwrap();
    let work = offered.work;
    let launch = container_launch_digest(&offered.spec, &offered.images);
    let report = |sequence, result| RemotePlacement::Report {
        progress: RemoteProgress {
            work,
            sequence,
            result,
        },
        enrolment_key: HOST_KEY.into(),
    };
    let release = |replica| RemotePlacement::Release { object, replica };
    assert_eq!(
        remote(&mut tx, CONTROL, release(0)),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    assert_eq!(
        remote(&mut tx, CONTROL, report(1, RemoteResult::Accepted)),
        Applied::Empty
    );
    let started = resource_reply(remote(&mut tx, CONTROL, report(2, RemoteResult::Started)));
    let execution_id = id(35);
    let position = LeasePosition {
        term: 1,
        index: 20,
        leader: CONTROL.node_id,
    };
    let admission = LeaseAdmission {
        binding: LeaseBinding::Container { work, launch },
        execution: ProtectedExecution {
            installation_id: id(90),
            workload_id: offered.assignment_id,
            node: HOST,
            generation: work.generation(),
            execution_generation: execution_id,
            epoch: LEASE_EPOCH,
            boot_origin: id(36),
            supervisor_origin: 1,
        },
        permit_id: work.permit.id,
        admission: position,
        required_revocation: 0,
        roster: position,
        voter_keys_digest: [8; 32],
    };
    assert_eq!(
        apply(
            &mut tx,
            Command::V2(CommandV2 {
                actor: Actor::Internal,
                at: 0,
                operation: None,
                if_match: None,
                mutation: Mutation::AdmitProtectedExecution { admission },
            })
        )
        .unwrap(),
        Applied::Empty.into()
    );
    let floor = |tx: &MemoryTransaction, node| {
        read_as(
            tx,
            Actor::Internal,
            QueryKind::ContainerFenceFloor {
                node,
                executions: vec![execution_id],
            },
        )
        .unwrap()
    };
    assert_eq!(floor(&tx, HOST), View::ContainerFenceFloor(Vec::new()));
    let deleting = resource_reply(run(
        &mut tx,
        command(
            owner,
            40,
            Some(started.version),
            Mutation::DeletePermanent { object },
        ),
    ));
    assert_eq!(deleting.state, PermanentState::Deleting);
    assert_eq!(deleting.generation, started.generation);
    assert_eq!(deleting.spec.replica_count(), started.spec.replica_count());
    assert_eq!(
        floor(&tx, HOST),
        View::ContainerFenceFloor(vec![execution_id])
    );
    assert_eq!(floor(&tx, SECOND), View::ContainerFenceFloor(Vec::new()));
    assert_eq!(
        crate::lease::retired_container_execution(&tx, work).unwrap(),
        None
    );
    attest(&mut tx, HOST);
    // The exact permit is still delivered so its host can report the end,
    // and renewal is withdrawn.
    let delivered = dispatch(&tx, HOST, None).0.unwrap();
    assert_eq!(delivered.work, work);
    assert_eq!(delivered.progress.unwrap().sequence, 2);
    let node = fixture_node(&tx, HOST);
    let Collection::Permanent { project, .. } = object.collection else {
        unreachable!()
    };
    assert!(!committed_container_work(&tx, &node, project, work, launch).unwrap());
    // Running reports are acknowledged without a transition.
    assert_eq!(
        remote(&mut tx, CONTROL, report(3, RemoteResult::Started)),
        Applied::Empty
    );
    assert!(matches!(
        tx.get(&RecordKey::RemoteProgress(object, 0)).unwrap(),
        Some(Record::RemoteProgress(progress)) if progress.sequence == 2
    ));
    assert_eq!(
        remote(&mut tx, CONTROL, report(3, RemoteResult::Accepted)),
        Applied::Rejected(ErrorCode::PermanentReportAuthority)
    );
    assert_eq!(
        remote(
            &mut tx,
            CONTROL,
            report(
                3,
                RemoteResult::Refused {
                    reason: RemoteRefusal::ExecutorRefused
                }
            )
        ),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    // A retiring exit bypasses ordinary live-exit handling, so the
    // report boundary itself must reject the first out-of-range ordinal.
    let PermanentConfig::Service(service) = &started.spec.workload else {
        panic!("expected service");
    };
    assert_eq!(
        remote(
            &mut tx,
            CONTROL,
            report(
                3,
                RemoteResult::Exited {
                    container: u16::try_from(service.containers.len()).unwrap(),
                    exit_status: 0,
                },
            ),
        ),
        Applied::Rejected(ErrorCode::InvalidRequest)
    );
    // Lease loss: the host first reports unknown, so the run stays held and
    // the replica cannot be released.
    let _ = remote(&mut tx, CONTROL, report(3, RemoteResult::Unknown));
    let execution = |tx: &MemoryTransaction| {
        let View::PermanentExecution(view) = read_as(
            tx,
            Actor::Node(CONTROL),
            QueryKind::PermanentExecution { object, replica: 0 },
        )
        .unwrap() else {
            panic!("expected execution");
        };
        view
    };
    assert_eq!(execution(&tx).runs[0].hold, Some(PermanentHold::Start));
    assert_eq!(
        remote(&mut tx, CONTROL, release(0)),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
    // Out-of-order absence is stale.
    assert_eq!(
        remote(&mut tx, CONTROL, report(5, RemoteResult::Absent)),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    let resource = resource_reply(remote(&mut tx, CONTROL, report(4, RemoteResult::Absent)));
    assert_eq!(
        crate::lease::retired_container_execution(&tx, work).unwrap(),
        Some(execution_id)
    );
    assert!(!resource
        .conditions
        .iter()
        .any(|entry| entry.reason == PermanentHold::Start.reason()));
    let run = execution(&tx).runs[0];
    assert_eq!(run.hold, None);
    assert_eq!(run.resolution, Some(PermanentResolution::Absent));
    assert!(run.retiring);
    // Proven absence is certain: a retiring run is not uncertain if live.
    let sample = run.sample.unwrap();
    assert_eq!(sample.state, PermanentObservationState::Absent);
    assert!(!sample.uncertain_if_live);
    assert!(dispatch(&tx, HOST, None).0.is_none());
    // The existing cleanup releases the permit, then the replica is
    // unassigned and the last replica confirms removal.
    let offer = RemotePlacement::Offer {
        object,
        replica: 0,
        generation: 1,
        node: HOST,
    };
    let progress_key = RecordKey::RemoteProgress(object, 0);
    let committed_absence = tx.get(&progress_key).unwrap().unwrap();
    // Model an inconsistent store that lost the terminal receipt but kept
    // the run. The missing receipt must not make an observed run unstarted.
    tx.put(progress_key.clone(), Record::Pruned).unwrap();
    assert_eq!(
        remote(&mut tx, CONTROL, offer.clone()),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
    tx.put(progress_key, committed_absence).unwrap();
    let _ = remote(&mut tx, CONTROL, offer);
    let cleaned = execution(&tx);
    assert!(cleaned.permit.is_none() && cleaned.runs.is_empty());
    assert!(cleaned.reservation.is_some());
    assert_eq!(
        remote(&mut tx, CONTROL, release(1)),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );
    assert!(matches!(
        remote(&mut tx, CONTROL, release(0)),
        Applied::Resource(Resource::Node(_))
    ));
    assert!(execution(&tx).reservation.is_none());
    assert_eq!(remote(&mut tx, CONTROL, release(0)), Applied::Empty);
    assert!(!matches!(
        remote(&mut tx, CONTROL, release(1)),
        Applied::Rejected(_)
    ));
    assert!(read_as(
        &tx,
        Actor::Node(CONTROL),
        QueryKind::PermanentExecution { object, replica: 0 },
    )
    .is_err());
}

#[test]
fn deletion_finishes_for_terminal_receipts_before_or_after_delete() {
    let exit = RemoteResult::Exited {
        container: 0,
        exit_status: 0,
    };
    let refusal = RemoteResult::Refused {
        reason: RemoteRefusal::ExecutorRefused,
    };
    for (policy, terminal, before_delete) in [
        (RestartPolicy::Never, exit, true),
        (RestartPolicy::OnFailure, exit, true),
        (RestartPolicy::Always, exit, true),
        (RestartPolicy::Always, exit, false),
        (RestartPolicy::Always, refusal, false),
    ] {
        let (mut tx, object, owner, _) = fixture_with_restart_policy(Some(policy));
        attest(&mut tx, HOST);
        remote(
            &mut tx,
            CONTROL,
            RemotePlacement::ResolveImages {
                object,
                generation: 1,
                images: Some(images()),
            },
        );
        assert_eq!(place_replica(&mut tx, object, 0), HOST);
        let work = dispatch(&tx, HOST, None).0.unwrap().work;
        let report = |sequence, result| RemotePlacement::Report {
            progress: RemoteProgress {
                work,
                sequence,
                result,
            },
            enrolment_key: HOST_KEY.into(),
        };
        assert_eq!(
            remote(&mut tx, CONTROL, report(1, RemoteResult::Accepted)),
            Applied::Empty
        );
        let sequence = if terminal == exit {
            resource_reply(remote(&mut tx, CONTROL, report(2, RemoteResult::Started)));
            3
        } else {
            2
        };
        let terminal_report = report(sequence, terminal);
        if before_delete {
            resource_reply(remote(&mut tx, CONTROL, terminal_report.clone()));
        }
        let version = permanent::row(&tx, object).ok().unwrap().version;
        resource_reply(run(
            &mut tx,
            command(
                owner,
                40,
                Some(version),
                Mutation::DeletePermanent { object },
            ),
        ));
        if !before_delete {
            assert!(
                !matches!(
                    remote(&mut tx, CONTROL, terminal_report),
                    Applied::Rejected(_)
                ),
                "{terminal:?}"
            );
        }
        let offer = RemotePlacement::Offer {
            object,
            replica: 0,
            generation: 1,
            node: HOST,
        };
        if before_delete && policy == RestartPolicy::Never {
            let key = RecordKey::PermanentRuns(object);
            let Some(Record::PermanentRuns(committed)) = tx.get(&key).unwrap() else {
                panic!("expected committed run");
            };
            let mut older = committed.clone();
            older[0].sample.as_mut().unwrap().sequence -= 1;
            // A receipt may promote only the exit sample it committed,
            // even if the remaining sample would accept a newer sequence.
            tx.put(key.clone(), Record::PermanentRuns(older)).unwrap();
            assert_eq!(
                remote(&mut tx, CONTROL, offer.clone()),
                Applied::Rejected(ErrorCode::PermanentReportStale)
            );
            tx.put(key, Record::PermanentRuns(committed)).unwrap();
        }
        for _ in 0..2 {
            assert!(!matches!(
                remote(&mut tx, CONTROL, offer.clone()),
                Applied::Rejected(_)
            ));
            if permanent::report_permit(&tx, object, 0).unwrap().is_none() {
                break;
            }
        }
        assert!(
            permanent::report_permit(&tx, object, 0).unwrap().is_none(),
            "{policy:?}, {terminal:?}, {before_delete}"
        );
        assert!(matches!(
            remote(
                &mut tx,
                CONTROL,
                RemotePlacement::Release { object, replica: 0 }
            ),
            Applied::Resource(Resource::Node(_))
        ));
        assert!(!matches!(
            remote(
                &mut tx,
                CONTROL,
                RemotePlacement::Release { object, replica: 1 }
            ),
            Applied::Rejected(_)
        ));
        assert!(permanent::row(&tx, object).is_err());
    }
}

#[test]
fn remote_natural_exit_reoffers_only_after_policy_backoff() {
    use RestartPolicy::{Always, Never, OnFailure};
    for (policies, container, exit_status, restarts) in [
        ([Never, Never], 0, 0, false),
        ([Never, Never], 1, 17, false),
        ([OnFailure, OnFailure], 0, 0, false),
        ([OnFailure, OnFailure], 1, 17, true),
        ([Always, Always], 0, 0, true),
        ([Always, Always], 1, 17, true),
        ([Never, Always], 0, 0, true),
        ([Always, Never], 1, 0, true),
        ([OnFailure, Never], 1, 17, true),
        ([Never, OnFailure], 0, 17, true),
    ] {
        let (mut tx, object, _, _) = fixture_with_restart_policies(Some(policies));
        attest(&mut tx, HOST);
        remote(
            &mut tx,
            CONTROL,
            RemotePlacement::ResolveImages {
                object,
                generation: 1,
                images: Some(images()),
            },
        );
        assert_eq!(place_replica(&mut tx, object, 0), HOST);
        let work = dispatch(&tx, HOST, None).0.unwrap().work;
        // The exit can follow a lost observation. It is still a positive
        // witness for the earlier execution and must clear its hold.
        for (sequence, result) in [
            (1, RemoteResult::Accepted),
            (2, RemoteResult::Started),
            (3, RemoteResult::Unknown),
            (
                4,
                RemoteResult::Exited {
                    container,
                    exit_status,
                },
            ),
        ] {
            assert!(!matches!(
                remote(
                    &mut tx,
                    CONTROL,
                    RemotePlacement::Report {
                        progress: RemoteProgress {
                            work,
                            sequence,
                            result
                        },
                        enrolment_key: HOST_KEY.into(),
                    }
                ),
                Applied::Rejected(_)
            ));
        }
        assert_eq!(
            tx.get(&RecordKey::RemoteProgress(object, 0)).unwrap(),
            Some(Record::RemoteProgress(RemoteProgress {
                work,
                sequence: 4,
                result: RemoteResult::Exited {
                    container,
                    exit_status
                },
            })),
        );
        let View::PermanentExecution(view) = read_as(
            &tx,
            Actor::Node(CONTROL),
            QueryKind::PermanentExecution { object, replica: 0 },
        )
        .unwrap() else {
            panic!("expected execution");
        };
        assert!(matches!(
            view.runs[0].sample.unwrap().state,
            PermanentObservationState::Exited { failed, .. } if failed == (exit_status != 0)
        ));
        let exited = permanent::row(&tx, object).ok().unwrap();
        assert!(!exited
            .conditions
            .iter()
            .any(|entry| entry.reason == PermanentHold::Start.reason()));
        let offer = RemotePlacement::Offer {
            object,
            replica: 0,
            generation: 1,
            node: HOST,
        };
        let exit_at = maintenance::clock(&tx).unwrap().at;
        let retry_at = issuer_deadline(exit_at, 2).unwrap();
        resource_reply(remote(&mut tx, CONTROL, offer.clone()));
        resource_reply(remote(&mut tx, CONTROL, offer.clone()));
        assert!(permanent::report_permit(&tx, object, 0).unwrap().is_none());
        assert_eq!(
            tx.get(&RecordKey::PermanentRestart(object, 0)).unwrap(),
            Some(Record::PermanentRestart(PermanentRestart {
                generation: 1,
                retry_at: restarts.then_some(retry_at),
            }))
        );
        assert_eq!(
            remote(&mut tx, CONTROL, offer.clone()),
            Applied::Rejected(ErrorCode::PermanentBusy)
        );
        maintenance::advance(&mut tx, retry_at).unwrap();
        attest(&mut tx, HOST);
        let outcome = remote(&mut tx, CONTROL, offer);
        if restarts {
            let Applied::PermanentPermit(permit) = outcome else {
                panic!("expected replacement after backoff, got {outcome:?}");
            };
            assert_ne!(permit.id, work.permit.id);
            assert!(dispatch(&tx, HOST, None).0.unwrap().progress.is_none());
        } else {
            assert_eq!(outcome, Applied::Rejected(ErrorCode::PermanentBusy));
        }
    }
}

#[test]
fn remote_launch_edits_wait_for_old_permit_cleanup_before_replacement() {
    for field in ["command", "args", "image"] {
        let (mut tx, object, owner, mut spec) = fixture_with_service();
        let resolve = |generation, images| RemotePlacement::ResolveImages {
            object,
            generation,
            images: Some(images),
        };
        let offer = |replica, generation| RemotePlacement::Offer {
            object,
            replica,
            generation,
            node: HOST,
        };
        let release = |replica| RemotePlacement::Release { object, replica };
        attest(&mut tx, HOST);
        remote(&mut tx, CONTROL, resolve(1, images()));
        assert_eq!(place_replica(&mut tx, object, 0), HOST);
        assert_eq!(place_replica(&mut tx, object, 1), HOST);
        let work = dispatch(&tx, HOST, None).0.unwrap().work;
        let report = |sequence, result| RemotePlacement::Report {
            progress: RemoteProgress {
                work,
                sequence,
                result,
            },
            enrolment_key: HOST_KEY.into(),
        };
        assert_eq!(
            remote(&mut tx, CONTROL, report(1, RemoteResult::Accepted)),
            Applied::Empty
        );
        let started = resource_reply(remote(&mut tx, CONTROL, report(2, RemoteResult::Started)));
        let PermanentConfig::Service(service) = &mut spec.workload else {
            unreachable!();
        };
        let mut updated_images = images();
        match field {
            "command" => service.containers[0].command = Some(vec!["/bin/hello".into()]),
            "args" => service.containers[0].args = Some(vec!["new".into()]),
            "image" => {
                service.containers[0].image.id = id(999);
                updated_images.insert(id(999), updated_images[&id(990)].clone());
            }
            _ => unreachable!(),
        }
        let edited = resource_reply(run(
            &mut tx,
            command(
                owner,
                40,
                Some(started.version),
                Mutation::EditPermanent {
                    object,
                    manager: PermanentManager::Direct,
                    patch: serde_json::to_value(&spec).unwrap(),
                },
            ),
        ));
        assert_eq!(edited.generation, 2, "{field}");
        assert_eq!(edited.spec, spec);
        attest(&mut tx, HOST);
        // Resolving the new generation can replace the old pin while another
        // replica still needs to finish reporting cleanup.
        resource_reply(remote(&mut tx, CONTROL, resolve(2, updated_images.clone())));
        let old = dispatch(&tx, HOST, None).0.unwrap();
        assert_eq!(old.work, work);
        assert!(old.images.is_empty());
        assert_eq!(old.progress.unwrap().result, RemoteResult::Started);
        let Collection::Permanent { project, .. } = object.collection else {
            unreachable!();
        };
        assert!(!committed_container_work(
            &tx,
            &fixture_node(&tx, HOST),
            project,
            work,
            container_launch_digest(&started.spec, &images())
        )
        .unwrap());
        assert_eq!(
            remote(&mut tx, CONTROL, report(1, RemoteResult::Accepted)),
            Applied::Rejected(ErrorCode::PermanentReportAuthority)
        );
        assert_eq!(
            remote(&mut tx, CONTROL, report(3, RemoteResult::Started)),
            Applied::Empty
        );
        assert_eq!(
            dispatch(&tx, HOST, None)
                .0
                .unwrap()
                .progress
                .unwrap()
                .sequence,
            2
        );
        remote(&mut tx, CONTROL, report(3, RemoteResult::Unknown));
        assert_eq!(remote(&mut tx, CONTROL, offer(0, 1)), Applied::Empty);
        assert_eq!(remote(&mut tx, CONTROL, offer(0, 2)), Applied::Empty);
        assert_eq!(
            remote(&mut tx, CONTROL, release(0)),
            Applied::Rejected(ErrorCode::PermanentBusy)
        );
        assert_eq!(
            remote(&mut tx, CONTROL, report(5, RemoteResult::Absent)),
            Applied::Rejected(ErrorCode::PermanentReportStale)
        );
        resource_reply(remote(&mut tx, CONTROL, report(4, RemoteResult::Absent)));
        resource_reply(remote(&mut tx, CONTROL, offer(0, 1)));
        assert!(permanent::report_permit(&tx, object, 0).unwrap().is_none());
        assert!(matches!(
            remote(&mut tx, CONTROL, release(0)),
            Applied::Resource(Resource::Node(_))
        ));

        // Slot 1 was offered but never accepted, so it can retire without a
        // host absence receipt. Neither old permit can be accepted again.
        resource_reply(remote(&mut tx, CONTROL, offer(1, 1)));
        assert!(permanent::report_permit(&tx, object, 1).unwrap().is_none());
        assert!(matches!(
            remote(&mut tx, CONTROL, release(1)),
            Applied::Resource(Resource::Node(_))
        ));
        let View::ServicePlacement {
            decision:
                PlacementDecision::Place {
                    node,
                    expected_revision,
                    ..
                },
            ..
        } = placement(&tx, object, 0)
        else {
            panic!("expected placement for the edited generation");
        };
        assert_eq!(node, HOST);
        assert!(matches!(
            remote(
                &mut tx,
                CONTROL,
                RemotePlacement::Reserve {
                    object,
                    replica: 0,
                    generation: 2,
                    node,
                    ledger_revision: expected_revision,
                }
            ),
            Applied::Resource(Resource::Node(_))
        ));
        let Applied::PermanentPermit(new) = remote(&mut tx, CONTROL, offer(0, 2)) else {
            panic!("expected replacement after exact cleanup");
        };
        let replacement = dispatch(&tx, HOST, None).0.unwrap();
        assert_ne!(new.id, work.permit.id);
        assert_eq!(replacement.work.permit, new);
        assert_eq!(replacement.spec, spec);
        assert_eq!(replacement.images, updated_images);
        assert!(replacement.progress.is_none());
        assert_eq!(
            remote(&mut tx, CONTROL, release(0)),
            Applied::Rejected(ErrorCode::PermanentReportStale)
        );
    }
}

#[test]
fn remote_scale_down_releases_only_after_cleanup_and_finishes_deletion() {
    for (deleting, started) in [(false, true), (true, true), (true, false)] {
        let (mut tx, object, owner, _) = fixture_with_service();
        attest(&mut tx, HOST);
        resource_reply(remote(
            &mut tx,
            CONTROL,
            RemotePlacement::ResolveImages {
                object,
                generation: 1,
                images: Some(images()),
            },
        ));
        assert_eq!(place_replica(&mut tx, object, 0), HOST);
        assert_eq!(place_replica(&mut tx, object, 1), HOST);
        let (first, next) = dispatch(&tx, HOST, None);
        let first = first.unwrap();
        let second = dispatch(&tx, HOST, next).0.unwrap();
        let launch = |row: &RemoteDispatch| container_launch_digest(&row.spec, &row.images);
        let report = |work, sequence, result| RemotePlacement::Report {
            progress: RemoteProgress {
                work,
                sequence,
                result,
            },
            enrolment_key: HOST_KEY.into(),
        };
        let offer = |replica| RemotePlacement::Offer {
            object,
            replica,
            generation: 1,
            node: HOST,
        };
        let release = |replica| RemotePlacement::Release { object, replica };
        assert_eq!(
            remote(
                &mut tx,
                CONTROL,
                report(first.work, 1, RemoteResult::Accepted)
            ),
            Applied::Empty
        );
        resource_reply(remote(
            &mut tx,
            CONTROL,
            report(first.work, 2, RemoteResult::Started),
        ));
        if started {
            assert_eq!(
                remote(
                    &mut tx,
                    CONTROL,
                    report(second.work, 1, RemoteResult::Accepted)
                ),
                Applied::Empty
            );
            resource_reply(remote(
                &mut tx,
                CONTROL,
                report(second.work, 2, RemoteResult::Started),
            ));
            let position = LeasePosition {
                term: 1,
                index: 20,
                leader: CONTROL.node_id,
            };
            let admission = LeaseAdmission {
                binding: LeaseBinding::Container {
                    work: second.work,
                    launch: launch(&second),
                },
                execution: ProtectedExecution {
                    installation_id: id(90),
                    workload_id: second.assignment_id,
                    node: HOST,
                    generation: second.work.generation(),
                    execution_generation: id(35),
                    epoch: LEASE_EPOCH,
                    boot_origin: id(36),
                    supervisor_origin: 1,
                },
                permit_id: second.work.permit.id,
                admission: position,
                required_revocation: 0,
                roster: position,
                voter_keys_digest: [8; 32],
            };
            assert_eq!(
                apply(
                    &mut tx,
                    Command::V2(CommandV2 {
                        actor: Actor::Internal,
                        at: 0,
                        operation: None,
                        if_match: None,
                        mutation: Mutation::AdmitProtectedExecution { admission },
                    })
                )
                .unwrap(),
                Applied::Empty.into()
            );
        }
        let version = permanent::row(&tx, object).ok().unwrap().version;
        let scaled = resource_reply(run(
            &mut tx,
            command(
                owner,
                32,
                Some(version),
                patch_spec(
                    object,
                    serde_json::json!({"workload":{"config":{"replicas":1}}}),
                ),
            ),
        ));
        assert_eq!(scaled.generation, first.work.generation());
        assert_eq!(
            permanent::retiring_replica(&tx, object, &scaled).unwrap(),
            Some(1)
        );
        let Collection::Permanent { project, .. } = object.collection else {
            unreachable!();
        };
        let scope = EphemeralScope::Project { project };
        let node = fixture_node(&tx, HOST);
        assert!(committed_container_work(&tx, &node, project, first.work, launch(&first)).unwrap());
        assert!(
            !committed_container_work(&tx, &node, project, second.work, launch(&second)).unwrap()
        );
        if deleting {
            resource_reply(run(
                &mut tx,
                command(
                    owner,
                    33,
                    Some(scaled.version),
                    Mutation::DeletePermanent { object },
                ),
            ));
            assert_eq!(
                remote(&mut tx, CONTROL, release(0)),
                Applied::Rejected(ErrorCode::PermanentBusy)
            );
        }
        attest(&mut tx, HOST);
        assert_eq!(
            remote(&mut tx, CONTROL, release(2)),
            Applied::Rejected(ErrorCode::PermanentReportStale)
        );
        assert_eq!(
            remote(&mut tx, CONTROL, release(1)),
            Applied::Rejected(ErrorCode::PermanentBusy)
        );
        if started {
            assert_eq!(
                read_as(
                    &tx,
                    Actor::Internal,
                    QueryKind::ContainerFenceFloor {
                        node: HOST,
                        executions: vec![id(35)],
                    }
                )
                .unwrap(),
                View::ContainerFenceFloor(vec![id(35)])
            );
            let retiring = dispatch(&tx, HOST, next).0.unwrap();
            assert_eq!(retiring.work, second.work);
            assert!(retiring.images.is_empty());
            assert_eq!(retiring.progress.unwrap().result, RemoteResult::Started);
            remote(
                &mut tx,
                CONTROL,
                report(second.work, 3, RemoteResult::Unknown),
            );
            assert_eq!(remote(&mut tx, CONTROL, offer(1)), Applied::Empty);
            assert_eq!(
                remote(&mut tx, CONTROL, release(1)),
                Applied::Rejected(ErrorCode::PermanentBusy)
            );
            resource_reply(remote(
                &mut tx,
                CONTROL,
                report(second.work, 4, RemoteResult::Absent),
            ));
            // Generic Unassign would already accept the positive stop proof.
            // Remote Release waits for Offer to clean the permit and its run.
            assert!(permanent::ensure_permanent_stopped(&tx, second.assignment_id).is_ok());
            assert_eq!(
                remote(&mut tx, CONTROL, release(1)),
                Applied::Rejected(ErrorCode::PermanentBusy)
            );
        } else {
            assert!(dispatch(&tx, HOST, next).0.is_none());
            assert_eq!(
                remote(
                    &mut tx,
                    CONTROL,
                    report(second.work, 1, RemoteResult::Accepted)
                ),
                Applied::Rejected(ErrorCode::PermanentReportAuthority)
            );
        }
        resource_reply(remote(&mut tx, CONTROL, offer(1)));
        assert!(matches!(
            remote(&mut tx, CONTROL, release(1)),
            Applied::Resource(Resource::Node(_))
        ));
        assert_eq!(permanent::usage(&tx, scope).unwrap().count, 2);
        let finished = resource_reply(remote(&mut tx, CONTROL, release(1)));
        assert_eq!(
            permanent::retiring_replica(&tx, object, &finished).unwrap(),
            None
        );
        assert_eq!(permanent::usage(&tx, scope).unwrap().count, 1);
        assert!(finished.observed.iter().all(|sample| sample.replica == 0));
        assert_eq!(
            permanent::report_permit(&tx, object, 0).unwrap(),
            Some(first.work.permit)
        );

        if deleting {
            resource_reply(remote(
                &mut tx,
                CONTROL,
                report(first.work, 3, RemoteResult::Absent),
            ));
            resource_reply(remote(&mut tx, CONTROL, offer(0)));
            assert!(matches!(
                remote(&mut tx, CONTROL, release(0)),
                Applied::Resource(Resource::Node(_))
            ));
            assert!(!matches!(
                remote(&mut tx, CONTROL, release(0)),
                Applied::Rejected(_)
            ));
            assert!(permanent::row(&tx, object).is_err());
            assert_eq!(permanent::usage(&tx, scope).unwrap().count, 0);
        } else {
            assert!(
                committed_container_work(&tx, &node, project, first.work, launch(&first)).unwrap()
            );
        }
    }
}
