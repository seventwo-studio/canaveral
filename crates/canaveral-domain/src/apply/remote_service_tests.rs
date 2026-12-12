use super::*;
use crate::apply::remote_service::{host_verdict, Gate, HostVerdict};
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

fn confirm_network_cleanup(tx: &mut MemoryTransaction, object: Object, node: NodeActor) {
    let project = object.collection.project().unwrap();
    let slice = committed_project_network(tx, project)
        .unwrap()
        .unwrap()
        .slices()
        .find(|slice| slice.node == node)
        .unwrap();
    assert!(slice.empty);
    assert_eq!(
        remote(
            tx,
            CONTROL,
            RemotePlacement::ReleaseNetwork {
                project,
                node,
                generation: slice.generation,
            }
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
    let generation = permanent::row(tx, object).ok().unwrap().generation;
    assert!(matches!(
        remote(
            tx,
            CONTROL,
            RemotePlacement::Reserve {
                object,
                replica,
                generation,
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
fn controller_can_host_only_with_fresh_admission_and_normal_eligibility() {
    let (mut tx, object, _, _) = fixture_with_hosts(&[CONTROL], 1, None);
    resource_reply(remote(
        &mut tx,
        CONTROL,
        RemotePlacement::ResolveImages {
            object,
            generation: 1,
            images: Some(images()),
        },
    ));
    let blocked = |tx: &MemoryTransaction| {
        assert!(matches!(
            placement(tx, object, 0),
            View::ServicePlacement {
                decision: PlacementDecision::Blocked { .. },
                ..
            }
        ));
    };
    blocked(&tx);
    let original = fixture_node(&tx, CONTROL);
    let mut without_mesh = original.clone();
    without_mesh.cluster.identity.endpoints.clear();
    put_node(&mut tx, without_mesh);
    let expires_at = maintenance::clock(&tx).unwrap().at + 5;
    assert_eq!(
        remote(
            &mut tx,
            CONTROL,
            RemotePlacement::AttestMesh {
                node: CONTROL,
                identity_revision: original.cluster.identity.revision,
                expires_at,
                observed: SAMPLE,
            },
        ),
        Applied::Rejected(ErrorCode::InvalidRequest)
    );
    put_node(&mut tx, original.clone());
    attest(&mut tx, CONTROL);
    for deny in [
        |node: &mut Node| node.cluster.tenancy = NodeTenancy::Shared,
        |node: &mut Node| {
            node.cluster.roles.host.remove(&HostRole::Container);
        },
        |node: &mut Node| node.cluster.budgets.permanent = Resources::default(),
        |node: &mut Node| node.cluster.identity.revision += 1,
    ] {
        let mut node = original.clone();
        deny(&mut node);
        put_node(&mut tx, node);
        blocked(&tx);
    }
    put_node(&mut tx, original.clone());
    assert_eq!(reserve_replica(&mut tx, object, 0), CONTROL);
    let offer = || RemotePlacement::Offer {
        object,
        replica: 0,
        generation: 1,
        node: CONTROL,
    };
    let mut node = original;
    node.cluster.identity.revision += 1;
    put_node(&mut tx, node);
    assert_eq!(
        remote(&mut tx, CONTROL, offer()),
        Applied::Rejected(ErrorCode::PermanentReportAuthority)
    );
    attest(&mut tx, CONTROL);
    assert!(matches!(
        remote(&mut tx, CONTROL, offer()),
        Applied::PermanentPermit(_)
    ));
    let (dispatch, _) = dispatch(&tx, CONTROL, None);
    assert_eq!(dispatch.unwrap().work.node(), CONTROL);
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
    let result = run(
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
    );
    assert!(matches!(result, Applied::Recorded { .. }), "{result:?}");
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
    assert_eq!(chosen(&tx, object, 0), Some(THIRD));
    confirm_network_cleanup(&mut tx, object, SECOND);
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
        .any(|entry| entry.reason == PermanentHold::LAUNCH_UNCONFIRMED));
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
            .any(|entry| PermanentHold::is_start_reason(&entry.reason)));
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
        .any(|entry| PermanentHold::is_start_reason(&entry.reason)));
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
            .any(|entry| PermanentHold::is_start_reason(&entry.reason)));
        let offer = RemotePlacement::Offer {
            object,
            replica: 0,
            generation: 1,
            node: HOST,
        };
        let exit_at = maintenance::clock(&tx).unwrap().at;
        let retry_at = issuer_deadline(exit_at, 2).unwrap();
        if policies == [Never, Never] && exit_status != 0 {
            let report = exited
                .observed
                .iter()
                .find(|row| row.permit_id == work.permit.id)
                .unwrap();
            assert_eq!(report.exits, 1);
            assert_eq!(report.state, ReplicaState::NotReady);
            assert_eq!(report.stop_evidence, None);
        }
        let stopped = resource_reply(remote(&mut tx, CONTROL, offer.clone()));
        let report = stopped
            .observed
            .iter()
            .find(|row| row.permit_id == work.permit.id)
            .unwrap();
        assert_eq!(
            (report.replica, report.generation),
            (work.replica, work.generation())
        );
        assert_eq!(report.exits, 1);
        assert_eq!(report.state, ReplicaState::Stopped);
        assert_eq!(report.stop_evidence, Some(StopEvidence::AbsenceConfirmed));
        let cleaned = resource_reply(remote(&mut tx, CONTROL, offer.clone()));
        assert!(cleaned.observed.contains(report));
        let View::PermanentExecution(cleaned) = read_as(
            &tx,
            Actor::Node(CONTROL),
            QueryKind::PermanentExecution { object, replica: 0 },
        )
        .unwrap() else {
            panic!("expected cleaned execution");
        };
        assert!(cleaned.permit.is_none() && cleaned.runs.is_empty());
        assert!(cleaned.restart_blocked);
        assert_eq!(
            cleaned.reservation,
            Some(PermanentReservation {
                object: work.object,
                replica: work.replica,
                generation: work.generation(),
                node: work.node(),
            })
        );
        assert_eq!(
            cleaned.reservation_revision,
            work.permit.reservation_revision
        );
        assert_eq!(
            tx.get(&RecordKey::PermanentRestart(object, 0)).unwrap(),
            Some(Record::PermanentRestart(PermanentRestart {
                generation: 1,
                attempts: 1,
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

/// A slot whose restart policy declines another execution at its
/// generation releases the host's reservation once the old permit is
/// cleaned up, so its status reads `pending` and the host's budget is
/// free. A slot waiting out a timed back-off keeps its reservation for the
/// restart.
#[test]
fn a_policy_suppressed_slot_releases_its_reservation() {
    use RestartPolicy::{Always, Never, OnFailure};
    for (policy, container, exit_status, suppressed) in [
        (Never, 0, 0, true),
        (Never, 1, 17, true),
        (OnFailure, 0, 0, true),
        (OnFailure, 1, 17, false),
        (Always, 0, 0, false),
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
        for (sequence, result) in [
            (1, RemoteResult::Accepted),
            (2, RemoteResult::Started),
            (
                3,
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
        let release = RemotePlacement::Release { object, replica: 0 };
        let placed = RemotePlacementStep::Placed {
            node_id: HOST.node_id,
        };
        let reservation = RecordKey::PermanentReservation(permanent_assignment(object, 0));
        // The old permit's cleanup comes first: until it retires the
        // permit, nothing records the policy's decision.
        assert!(matches!(
            remote(&mut tx, CONTROL, release.clone()),
            Applied::Rejected(_)
        ));
        assert!(tx.get(&reservation).unwrap().is_some());
        let offer = RemotePlacement::Offer {
            object,
            replica: 0,
            generation: 1,
            node: HOST,
        };
        resource_reply(remote(&mut tx, CONTROL, offer.clone()));
        resource_reply(remote(&mut tx, CONTROL, offer.clone()));
        assert!(permanent::report_permit(&tx, object, 0).unwrap().is_none());
        assert_eq!(steps(&tx, owner, object)[0], placed);
        if suppressed {
            assert!(matches!(
                remote(&mut tx, CONTROL, release.clone()),
                Applied::Resource(Resource::Node(_))
            ));
            assert_eq!(tx.get(&reservation).unwrap(), None);
            assert_eq!(steps(&tx, owner, object)[0], PENDING);
            // Nothing is placed at this generation, however long it waits.
            let later = issuer_deadline(maintenance::clock(&tx).unwrap().at, 64).unwrap();
            maintenance::advance(&mut tx, later).unwrap();
            attest(&mut tx, HOST);
            assert_eq!(
                remote(&mut tx, CONTROL, offer),
                Applied::Rejected(ErrorCode::PermanentBusy)
            );
            assert_eq!(steps(&tx, owner, object)[0], PENDING);
            assert_eq!(
                remote(&mut tx, CONTROL, release),
                Applied::Rejected(ErrorCode::PermanentReportStale)
            );
        } else {
            assert_eq!(
                remote(&mut tx, CONTROL, release),
                Applied::Rejected(ErrorCode::PermanentReportStale)
            );
            assert!(tx.get(&reservation).unwrap().is_some());
            assert_eq!(steps(&tx, owner, object)[0], placed);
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
        confirm_network_cleanup(&mut tx, object, HOST);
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

fn status_fixture(hosts: &[NodeActor], replicas: u16) -> (MemoryTransaction, Object, Actor) {
    let (mut tx, object, owner, _) = fixture_with_hosts(hosts, replicas, None);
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
    (tx, object, owner)
}

fn shown(tx: &MemoryTransaction, owner: Actor, object: Object) -> PermanentResource {
    let View::Resource(Resource::Permanent(value)) =
        read_as(tx, owner, QueryKind::Get(Subject::Object(object))).unwrap()
    else {
        panic!("not a permanent resource");
    };
    *value
}

fn steps(tx: &MemoryTransaction, owner: Actor, object: Object) -> Vec<RemotePlacementStep> {
    let value = shown(tx, owner, object);
    assert!(value
        .replica_steps
        .iter()
        .map(|step| step.replica)
        .eq(0..value.spec.replica_count()));
    value
        .replica_steps
        .iter()
        .map(|step| step.remote_placement)
        .collect()
}

fn blocked_condition(value: &PermanentResource) -> Option<(String, Option<String>)> {
    let mut found = value
        .conditions
        .iter()
        .filter(|condition| condition.kind == PermanentConditionType::PlacementBlocked);
    let first = found
        .next()
        .map(|condition| (condition.reason.clone(), condition.message.clone()));
    assert!(found.next().is_none(), "one placement_blocked condition");
    first
}

fn blocked(reason: PlacementBlockReason) -> RemotePlacementStep {
    RemotePlacementStep::Blocked { reason }
}

const PENDING: RemotePlacementStep = RemotePlacementStep::Pending;

fn placed(node: NodeActor) -> RemotePlacementStep {
    RemotePlacementStep::Placed {
        node_id: node.node_id,
    }
}

#[test]
fn placement_status_names_the_host_and_clears_once_placed() {
    let (mut tx, object, owner) = status_fixture(&[HOST, SECOND], 2);
    assert_eq!(steps(&tx, owner, object), [PENDING, PENDING]);
    assert_eq!(blocked_condition(&shown(&tx, owner, object)), None);
    // With both slots blocked, the one condition names the lowest slot.
    let originals = [HOST, SECOND].map(|host| fixture_node(&tx, host));
    for original in &originals {
        let mut node = original.clone();
        node.cluster.placement.draining = true;
        put_node(&mut tx, node);
    }
    let draining = blocked(PlacementBlockReason::HostDraining);
    assert_eq!(steps(&tx, owner, object), [draining, draining]);
    assert_eq!(
        blocked_condition(&shown(&tx, owner, object)),
        Some(("host_draining".into(), Some("Replica 0".into())))
    );
    for original in originals {
        put_node(&mut tx, original);
    }
    assert_eq!(reserve_replica(&mut tx, object, 0), HOST);
    assert_eq!(steps(&tx, owner, object), [placed(HOST), PENDING]);

    // SECOND has no budget and HOST's budget holds replica 0 exactly.
    let second = fixture_node(&tx, SECOND);
    let mut empty = second.clone();
    empty.cluster.budgets.permanent = Resources::default();
    put_node(&mut tx, empty);
    let mut host = fixture_node(&tx, HOST);
    host.cluster.budgets.permanent = amounts([32, 320, 420, 510]);
    put_node(&mut tx, host);
    let value = shown(&tx, owner, object);
    assert_eq!(
        steps(&tx, owner, object),
        [
            placed(HOST),
            blocked(PlacementBlockReason::InsufficientBudget)
        ]
    );
    assert_eq!(
        blocked_condition(&value),
        Some(("insufficient_budget".into(), Some("Replica 1".into())))
    );
    // The status is derived on read: the stored record carries none of it.
    let stored = permanent::row(&tx, object).ok().unwrap();
    assert!(stored.replica_steps.is_empty());
    assert_eq!(blocked_condition(&stored), None);
    assert_eq!(stored.version, value.version);
    // Publishing never stores the derived status, even if handed it.
    let mut plan = Plan::new(Applied::Empty);
    permanent::publish(&mut plan, object, value.clone())
        .ok()
        .unwrap();
    let Applied::Resource(Resource::Permanent(published)) = plan.outcome else {
        panic!("no published resource");
    };
    assert!(published.replica_steps.is_empty());
    assert_eq!(blocked_condition(&published), None);

    put_node(&mut tx, second);
    assert_eq!(steps(&tx, owner, object), [placed(HOST), PENDING]);
    assert_eq!(blocked_condition(&shown(&tx, owner, object)), None);
    assert_eq!(reserve_replica(&mut tx, object, 1), SECOND);
    assert_eq!(steps(&tx, owner, object), [placed(HOST), placed(SECOND)]);

    // A new generation: reservations of the previous one are being replaced,
    // and a new slot waits for the new generation's image pins.
    let PermanentConfig::Service(mut service) = value.spec.workload.clone() else {
        unreachable!();
    };
    service.containers[0].command = Some(vec!["/bin/true".into()]);
    let edited = resource_reply(run(
        &mut tx,
        command(
            owner,
            3,
            Some(value.version),
            patch_spec(
                object,
                serde_json::json!({"workload":{"config":{
                    "replicas":3,
                    "containers":service.containers,
                }}}),
            ),
        ),
    ));
    assert_eq!(edited.generation, 2);
    assert!(edited.replica_steps.is_empty());
    assert_eq!(steps(&tx, owner, object), [PENDING, PENDING, PENDING]);
}

#[test]
fn image_resolution_pending_and_failure_follow_the_committed_generation() {
    let (mut tx, object, owner, desired) = fixture_with_service();
    assert_eq!(steps(&tx, owner, object), [PENDING, PENDING]);
    assert_eq!(blocked_condition(&shown(&tx, owner, object)), None);

    let failed = resource_reply(remote(
        &mut tx,
        CONTROL,
        RemotePlacement::ResolveImages {
            object,
            generation: 1,
            images: None,
        },
    ));
    assert_eq!(
        steps(&tx, owner, object),
        [blocked(PlacementBlockReason::ImagesUnresolved); 2]
    );

    let PermanentConfig::Service(mut spec) = desired.workload else {
        unreachable!();
    };
    spec.containers[0].command = Some(vec!["/bin/true".into()]);
    let edited = resource_reply(run(
        &mut tx,
        command(
            owner,
            2,
            Some(failed.version),
            patch_spec(
                object,
                serde_json::json!({"workload":{"config":{"containers":spec.containers}}}),
            ),
        ),
    ));
    assert_eq!(edited.generation, 2);
    assert_eq!(steps(&tx, owner, object), [PENDING, PENDING]);
    assert_eq!(blocked_condition(&shown(&tx, owner, object)), None);
    assert_eq!(
        remote(
            &mut tx,
            CONTROL,
            RemotePlacement::ResolveImages {
                object,
                generation: 1,
                images: None
            }
        ),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    assert_eq!(steps(&tx, owner, object), [PENDING, PENDING]);
    resource_reply(remote(
        &mut tx,
        CONTROL,
        RemotePlacement::ResolveImages {
            object,
            generation: 2,
            images: None,
        },
    ));
    assert_eq!(
        steps(&tx, owner, object),
        [blocked(PlacementBlockReason::ImagesUnresolved); 2]
    );
    resource_reply(remote(
        &mut tx,
        CONTROL,
        RemotePlacement::ResolveImages {
            object,
            generation: 2,
            images: Some(images()),
        },
    ));
    attest(&mut tx, HOST);
    assert_eq!(steps(&tx, owner, object), [PENDING, PENDING]);
    assert_eq!(reserve_replica(&mut tx, object, 0), HOST);
    assert_eq!(steps(&tx, owner, object)[0], placed(HOST));
}

#[test]
fn every_placement_block_reason_is_reachable_and_shown() {
    use PlacementBlockReason::*;
    let (mut tx, object, owner) = status_fixture(&[HOST], 1);
    let shows = |tx: &MemoryTransaction, reason: PlacementBlockReason| {
        assert_eq!(steps(tx, owner, object), [blocked(reason)], "{reason:?}");
        assert_eq!(
            blocked_condition(&shown(tx, owner, object)),
            Some((reason.reason().into(), Some("Replica 0".into())))
        );
    };
    let mut reached = BTreeSet::new();
    let host = fixture_node(&tx, HOST);
    assert_eq!(steps(&tx, owner, object), [PENDING]);
    type Variant = (PlacementBlockReason, fn(&mut Node));
    let variants: [Variant; 12] = [
        (NoEligibleHost, |node| {
            node.cluster.tenancy = NodeTenancy::Dedicated {
                organisation_id: id(4_040),
            }
        }),
        (TenancyNotDedicated, |node| {
            node.cluster.tenancy = NodeTenancy::Shared
        }),
        (PlatformUnsupported, |node| {
            node.inventory.platform = HostPlatform::Macos
        }),
        (RoleMissing, |node| {
            node.cluster.roles.host.remove(&HostRole::Container);
        }),
        (HostJoining, |node| node.cluster.state = NodeState::Joining),
        (HostRemoved, |node| node.cluster.state = NodeState::Removed),
        (HostFenced, |node| node.cluster.placement.fenced = true),
        (HostDraining, |node| node.cluster.placement.draining = true),
        (HostNotEnrolled, |node| {
            node.cluster.identity.enrolment_public_key = None
        }),
        (MeshAdmissionMissing, |node| {
            node.cluster.identity.revision += 1
        }),
        (ArchitectureMismatch, |node| {
            node.inventory.architecture = "x86_64".into()
        }),
        (InsufficientBudget, |node| {
            node.cluster.budgets.permanent = Resources::default()
        }),
    ];
    for (reason, variant) in variants {
        let mut node = host.clone();
        variant(&mut node);
        put_node(&mut tx, node);
        shows(&tx, reason);
        reached.insert(reason);
    }
    // A slot that control will not place now stays pending even when no
    // host could take it: a suppressed restart, then failover protection.
    let mut full = host.clone();
    full.cluster.budgets.permanent = Resources::default();
    put_node(&mut tx, full);
    shows(&tx, InsufficientBudget);
    for (key, record) in [
        (
            RecordKey::PermanentRestart(object, 0),
            Record::PermanentRestart(PermanentRestart {
                generation: 1,
                attempts: 1,
                retry_at: None,
            }),
        ),
        (
            RecordKey::PermanentProtection(object),
            Record::PermanentProtection(PermanentProtection::FailoverProtected),
        ),
    ] {
        tx.put(key.clone(), record).unwrap();
        assert_eq!(steps(&tx, owner, object), [PENDING]);
        assert_eq!(blocked_condition(&shown(&tx, owner, object)), None);
        tx.put(key, Record::Pruned).unwrap();
        shows(&tx, InsufficientBudget);
    }
    put_node(&mut tx, host.clone());
    assert_eq!(steps(&tx, owner, object), [PENDING]);

    // An unexpired ephemeral preemption hold keeps the host for its trigger.
    let scope = object.collection.project().unwrap();
    let hold = serde_json::from_value(serde_json::json!({
        "trigger": EphemeralPreemption::HigherPriority {
            project: scope,
            request_id: id(4_041),
            generation: 1,
        },
        "expires_at": maintenance::clock(&tx).unwrap().at + 100,
        "deadline_key": object,
        "victims": [],
    }))
    .unwrap();
    tx.put(
        RecordKey::EphemeralHold(HOST.node_id),
        Record::EphemeralHold(hold),
    )
    .unwrap();
    shows(&tx, CapacityHeld);
    reached.insert(CapacityHeld);
    tx.put(RecordKey::EphemeralHold(HOST.node_id), Record::Pruned)
        .unwrap();
    assert_eq!(steps(&tx, owner, object), [PENDING]);

    tx.put(
        RecordKey::ProjectNetworkSlots,
        Record::ProjectNetworkSlots((0..=u8::MAX).collect()),
    )
    .unwrap();
    shows(&tx, ProjectNetworkPoolExhausted);
    reached.insert(ProjectNetworkPoolExhausted);
    tx.put(RecordKey::ProjectNetworkSlots, Record::Pruned)
        .unwrap();
    tx.put(
        RecordKey::ProjectNetworkHost(HOST.node_id),
        Record::ProjectNetworkHost(
            (0..MAX_HOST_PROJECT_NETWORKS)
                .map(|index| ProjectScope {
                    project_id: id(4500 + index as u128),
                    ..scope
                })
                .collect(),
        ),
    )
    .unwrap();
    shows(&tx, HostProjectNetworkLimit);
    reached.insert(HostProjectNetworkLimit);
    tx.put(RecordKey::ProjectNetworkHost(HOST.node_id), Record::Pruned)
        .unwrap();

    let fill_slice = |tx: &mut MemoryTransaction, node, assignment| {
        let mut plan = Plan::new(Applied::Empty);
        project_network::reserve(&mut plan, tx, scope, node, assignment)
            .ok()
            .unwrap();
        for (key, value) in plan.writes {
            tx.put(key, value).unwrap();
        }
    };
    let mut full_project = tx.clone();
    for index in 0..64 {
        let node = NodeActor {
            node_id: id(10_000 + index),
            incarnation: 1,
        };
        fill_slice(&mut full_project, node, id(20_000 + index));
    }
    shows(&full_project, ProjectHostSlicesExhausted);
    reached.insert(ProjectHostSlicesExhausted);
    let mut full_slice = tx.clone();
    for index in 0..61 {
        fill_slice(&mut full_slice, HOST, id(30_000 + index));
    }
    let network = committed_project_network(&full_slice, scope)
        .unwrap()
        .unwrap();
    assert_eq!(
        network.address(HOST, id(30_060)),
        Some("10.128.0.62".parse().unwrap())
    );
    shows(&full_slice, ProjectHostAddressesExhausted);
    reached.insert(ProjectHostAddressesExhausted);

    let mut network_fixture = tx.clone();
    let assignment = permanent_assignment(object, 0);
    let mut plan = Plan::new(Applied::Empty);
    project_network::reserve(&mut plan, &network_fixture, scope, HOST, assignment)
        .ok()
        .unwrap();
    for (key, value) in plan.writes {
        network_fixture.put(key, value).unwrap();
    }
    network_fixture
        .put(
            RecordKey::PermanentReservation(assignment),
            Record::PermanentReservation(PermanentReservation {
                object,
                node: HOST,
                replica: 0,
                generation: 1,
            }),
        )
        .unwrap();
    network_fixture
        .put(
            RecordKey::AssignmentRevision(assignment),
            Record::ExecutionRevision(2),
        )
        .unwrap();
    let mut plan = Plan::new(Applied::Empty);
    project_network::retire_member(&mut plan, &network_fixture, HOST, assignment).unwrap();
    for (key, value) in plan.writes {
        network_fixture.put(key, value).unwrap();
    }
    network_fixture
        .put(RecordKey::PermanentReservation(assignment), Record::Pruned)
        .unwrap();
    shows(&network_fixture, ProjectNetworkCleanupPending);
    reached.insert(ProjectNetworkCleanupPending);

    // A volume on another host: the only qualified host is the wrong one.
    let value = permanent::row(&tx, object).ok().unwrap();
    let clock = maintenance::clock(&tx).unwrap().at;
    let verdict = |required| {
        host_verdict(
            &tx,
            &host,
            &value,
            permanent_assignment(object, 0),
            required,
            clock,
            Gate::Committed,
        )
        .ok()
        .unwrap()
    };
    assert!(matches!(verdict(None), HostVerdict::Candidate(_)));
    assert_eq!(
        verdict(Some(SECOND)),
        HostVerdict::Refused(VolumeHostMismatch)
    );
    reached.insert(VolumeHostMismatch);

    // A volume that cannot be attached blocks the replica before any host.
    let mut stored = value.clone();
    if let PermanentConfig::Service(service) = &mut stored.spec.workload {
        service.containers[0].volumes = vec![VolumeRef { id: id(4_042) }];
    }
    put_resource(
        &mut tx,
        Subject::Object(object),
        Resource::Permanent(Box::new(stored)),
    );
    shows(&tx, VolumeUnavailable);
    reached.insert(VolumeUnavailable);
    put_resource(
        &mut tx,
        Subject::Object(object),
        Resource::Permanent(Box::new(value)),
    );
    assert_eq!(steps(&tx, owner, object), [PENDING]);

    // Project policy without registry images, then images not yet pinned.
    let policy_scope = EphemeralScope::Project { project: scope };
    let allowed = ephemeral::policy(&tx, policy_scope).ok().unwrap();
    let mut denied = allowed.clone();
    denied.image_sources.remove(&ImageSource::Registry);
    tx.put(
        RecordKey::EphemeralPolicy(policy_scope),
        Record::EphemeralPolicy(denied),
    )
    .unwrap();
    shows(&tx, ImageSourceNotAllowed);
    reached.insert(ImageSourceNotAllowed);
    // Policy is the cause when the pins are missing too.
    let pins = tx
        .get(&RecordKey::PinnedServiceImages(object))
        .unwrap()
        .unwrap();
    tx.put(RecordKey::PinnedServiceImages(object), Record::Pruned)
        .unwrap();
    shows(&tx, ImageSourceNotAllowed);
    tx.put(RecordKey::PinnedServiceImages(object), pins)
        .unwrap();
    tx.put(
        RecordKey::EphemeralPolicy(policy_scope),
        Record::EphemeralPolicy(allowed),
    )
    .unwrap();
    tx.put(RecordKey::PinnedServiceImages(object), Record::Pruned)
        .unwrap();
    assert_eq!(steps(&tx, owner, object), [PENDING]);
    resource_reply(remote(
        &mut tx,
        CONTROL,
        RemotePlacement::ResolveImages {
            object,
            generation: 1,
            images: None,
        },
    ));
    shows(&tx, ImagesUnresolved);
    reached.insert(ImagesUnresolved);

    // Expiry of the committed admission also closes the gate.
    resource_reply(remote(
        &mut tx,
        CONTROL,
        RemotePlacement::ResolveImages {
            object,
            generation: 1,
            images: Some(images()),
        },
    ));
    assert_eq!(steps(&tx, owner, object), [PENDING]);
    let later = maintenance::clock(&tx).unwrap().at + 5;
    maintenance::advance(&mut tx, later).unwrap();
    shows(&tx, MeshAdmissionMissing);

    assert_eq!(reached, PlacementBlockReason::ALL.into_iter().collect());
    for reason in PlacementBlockReason::ALL {
        assert_eq!(
            serde_json::to_value(reason).unwrap(),
            serde_json::json!(reason.reason())
        );
    }
}

#[test]
fn the_shown_reason_is_the_furthest_progress_and_other_tenants_stay_hidden() {
    use PlacementBlockReason::*;
    let (mut tx, object, owner) = status_fixture(&[HOST, SECOND], 1);
    let host = fixture_node(&tx, HOST);
    let second = fixture_node(&tx, SECOND);
    let set = |tx: &mut MemoryTransaction, base: &Node, change: fn(&mut Node)| {
        let mut node = base.clone();
        change(&mut node);
        put_node(tx, node);
    };
    let draining: fn(&mut Node) = |node| node.cluster.placement.draining = true;
    let no_budget: fn(&mut Node) = |node| node.cluster.budgets.permanent = Resources::default();
    let no_role: fn(&mut Node) = |node| {
        node.cluster.roles.host.remove(&HostRole::Container);
    };
    let no_admission: fn(&mut Node) = |node| node.cluster.identity.revision += 1;
    let other_architecture: fn(&mut Node) = |node| node.inventory.architecture = "x86_64".into();
    // A host that could take the replica once its state, admission or use
    // changes is shown over one that never could, in either host order:
    // a budget below the replica even when empty, another architecture or
    // a missing role. Among the rest the furthest reason is shown.
    for (could, never, reason) in [
        (draining, no_budget, HostDraining),
        (no_admission, no_budget, MeshAdmissionMissing),
        (no_admission, other_architecture, MeshAdmissionMissing),
        (draining, no_role, HostDraining),
        (no_role, no_budget, InsufficientBudget),
    ] {
        for (first, other) in [(could, never), (never, could)] {
            set(&mut tx, &host, first);
            set(&mut tx, &second, other);
            assert_eq!(steps(&tx, owner, object), [blocked(reason)], "{reason:?}");
        }
    }
    // A network refusal must not hide an architecture mismatch when
    // ranking that host against one that can run after admission.
    let scope = object.collection.project().unwrap();
    let mut limited = tx.clone();
    set(&mut limited, &host, other_architecture);
    set(&mut limited, &second, no_admission);
    limited
        .put(
            RecordKey::ProjectNetworkHost(HOST.node_id),
            Record::ProjectNetworkHost(
                (0..MAX_HOST_PROJECT_NETWORKS)
                    .map(|index| ProjectScope {
                        project_id: id(4500 + index as u128),
                        ..scope
                    })
                    .collect(),
            ),
        )
        .unwrap();
    assert_eq!(
        steps(&limited, owner, object),
        [blocked(MeshAdmissionMissing)]
    );
    put_node(&mut limited, host.clone());
    assert_eq!(
        steps(&limited, owner, object),
        [blocked(HostProjectNetworkLimit)]
    );
    limited
        .put(
            RecordKey::EphemeralHold(SECOND.node_id),
            Record::EphemeralHold(
                serde_json::from_value(serde_json::json!({
                    "trigger": EphemeralPreemption::HigherPriority {
                        project: scope,
                        request_id: id(4_041),
                        generation: 1,
                    },
                    "expires_at": maintenance::clock(&limited).unwrap().at + 100,
                    "deadline_key": object,
                    "victims": [],
                }))
                .unwrap(),
            ),
        )
        .unwrap();
    put_node(&mut limited, second.clone());
    assert_eq!(steps(&limited, owner, object), [blocked(CapacityHeld)]);

    // One qualified host is enough for the slot to be pending.
    set(&mut tx, &host, draining);
    put_node(&mut tx, second.clone());
    assert_eq!(steps(&tx, owner, object), [PENDING]);

    // A host dedicated to another organisation is invisible whatever its
    // state, budget or role: the status is the one with no such host.
    set(&mut tx, &host, no_budget);
    let foreign: [fn(&mut Node); 4] = [
        |node| {
            node.cluster.tenancy = NodeTenancy::Dedicated {
                organisation_id: id(4_040),
            }
        },
        |node| {
            node.cluster.tenancy = NodeTenancy::Dedicated {
                organisation_id: id(4_040),
            };
            node.cluster.budgets.permanent = Resources::default();
        },
        |node| {
            node.cluster.tenancy = NodeTenancy::Dedicated {
                organisation_id: id(4_040),
            };
            node.cluster.placement.fenced = true;
        },
        |node| {
            node.cluster.tenancy = NodeTenancy::Dedicated {
                organisation_id: id(4_040),
            };
            node.cluster.roles.host.clear();
        },
    ];
    let mut views = Vec::new();
    for change in foreign {
        set(&mut tx, &second, change);
        let mut value = shown(&tx, owner, object);
        value.version = 0;
        views.push(value);
    }
    assert!(views.windows(2).all(|pair| pair[0] == pair[1]));
    assert_eq!(
        views[0].replica_steps[0].remote_placement,
        blocked(InsufficientBudget)
    );
    // With no host of its own, the service sees only that none is eligible.
    set(&mut tx, &host, foreign[0]);
    assert_eq!(steps(&tx, owner, object), [blocked(NoEligibleHost)]);
}

fn status_replay() -> (MemoryTransaction, Object, Actor) {
    let (mut tx, object, owner) = status_fixture(&[HOST, SECOND, THIRD], 3);
    reserve_replica(&mut tx, object, 1);
    let mut third = fixture_node(&tx, THIRD);
    third.cluster.placement.draining = true;
    put_node(&mut tx, third);
    for host in [HOST, SECOND] {
        let mut node = fixture_node(&tx, host);
        node.cluster.budgets.permanent = amounts([32, 320, 420, 510]);
        put_node(&mut tx, node);
    }
    reserve_replica(&mut tx, object, 0);
    (tx, object, owner)
}

#[test]
fn placement_status_is_a_pure_function_of_committed_state() {
    let (mut tx, object, owner) = status_replay();
    let (other, _, _) = status_replay();
    let view = shown(&tx, owner, object);
    assert_eq!(view, shown(&other, owner, object));
    assert_eq!(view, shown(&tx, owner, object));
    assert_eq!(
        view.replica_steps
            .iter()
            .map(|step| step.remote_placement)
            .collect::<Vec<_>>(),
        [
            placed(SECOND),
            placed(HOST),
            blocked(PlacementBlockReason::InsufficientBudget)
        ]
    );
    // Retrying a refused proposal commits nothing and changes nothing.
    let revision = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    for _ in 0..3 {
        assert_eq!(
            remote(
                &mut tx,
                CONTROL,
                RemotePlacement::Reserve {
                    object,
                    replica: 2,
                    generation: 1,
                    node: HOST,
                    ledger_revision: revision,
                }
            ),
            Applied::Rejected(ErrorCode::NoEligibleNode)
        );
        assert_eq!(shown(&tx, owner, object), view);
    }
}

#[test]
fn resolver_pending_is_gone_from_new_and_stored_services() {
    let (mut tx, object, owner) = status_fixture(&[HOST], 1);
    let created = permanent::row(&tx, object).ok().unwrap();
    assert!(!created
        .conditions
        .iter()
        .any(|condition| condition.reason == "resolver_pending"));
    // A record stored before the removal still carries it until rewritten.
    let mut old = created.clone();
    old.conditions.insert(
        0,
        PermanentCondition {
            reason: "resolver_pending".into(),
            ..PermanentConditionType::ReferenceUnresolved.condition()
        },
    );
    for subject in [
        Subject::Object(object),
        Subject::Object(obj(
            Collection::PermanentLive {
                project: created.project,
                resource_kind: PermanentKind::Service,
            },
            object.id,
        )),
    ] {
        put_resource(&mut tx, subject, Resource::Permanent(Box::new(old.clone())));
    }
    let read = shown(&tx, owner, object);
    assert_eq!(read.conditions, created.conditions);
    let View::Page(page) = read_as(
        &tx,
        owner,
        QueryKind::List {
            collection: object.collection,
            after: None,
            limit: 10,
        },
    )
    .unwrap() else {
        panic!("no page");
    };
    let [Resource::Permanent(listed)] = page.items.as_slice() else {
        panic!("one service");
    };
    assert_eq!(listed.conditions, created.conditions);
    assert!(listed.replica_steps.is_empty());
    // Image resolution failure still names its own reason.
    assert_eq!(
        PermanentConditionType::ReferenceUnresolved
            .condition()
            .reason,
        "registry_resolution_unconfirmed"
    );
}

#[test]
fn routed_prefixes_follow_committed_reservations_and_exact_cleanup() {
    let (mut tx, object, _) = status_fixture(&[HOST, SECOND], 2);
    let project = object.collection.project().unwrap();
    let first = reserve_replica(&mut tx, object, 0);
    let second = reserve_replica(&mut tx, object, 1);
    let network = committed_project_network(&tx, project).unwrap().unwrap();
    let first_slice = network.slices().find(|slice| slice.node == first).unwrap();
    let second_slice = network.slices().find(|slice| slice.node == second).unwrap();
    assert_eq!(first_slice.prefix, 26);
    assert_eq!(
        first_slice.base.octets()[..3],
        second_slice.base.octets()[..3]
    );
    assert_ne!(first_slice.base, second_slice.base);
    let first_work = permanent_assignment(object, 0);
    assert_eq!(
        network.address(first, first_work),
        Some("10.128.0.2".parse().unwrap())
    );
    assert_eq!(network.address(second, first_work), None);
    assert_eq!(
        network.address(
            NodeActor {
                incarnation: first.incarnation + 1,
                ..first
            },
            first_work
        ),
        None,
    );

    let cleanup = RemotePlacement::ReleaseNetwork {
        project,
        node: first,
        generation: first_slice.generation,
    };
    assert_eq!(
        remote(&mut tx, CONTROL, cleanup.clone()),
        Applied::Rejected(ErrorCode::PermanentBusy)
    );

    let held = mutation::node_ledger(&tx, first.node_id).unwrap();
    assert!(matches!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                9_301,
                None,
                Mutation::Unassign {
                    node: first,
                    workload_id: first_work,
                    expected_revision: held.revision,
                }
            ),
        ),
        Applied::Recorded { version: 3 }
    ));
    let network = committed_project_network(&tx, project).unwrap().unwrap();
    assert!(
        network
            .slices()
            .find(|slice| slice.node == first)
            .unwrap()
            .empty
    );
    assert_eq!(network.address(first, first_work), None);
    assert_eq!(
        committed_host_networks(&tx, first.node_id).unwrap(),
        [project]
    );

    assert_eq!(
        remote(
            &mut tx,
            CONTROL,
            RemotePlacement::ReleaseNetwork {
                project,
                node: first,
                generation: first_slice.generation + 1,
            }
        ),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    assert_eq!(remote(&mut tx, CONTROL, cleanup.clone()), Applied::Empty);
    assert!(committed_host_networks(&tx, first.node_id)
        .unwrap()
        .is_empty());

    attest(&mut tx, first);
    attest(&mut tx, second);
    assert_eq!(reserve_replica(&mut tx, object, 0), first);
    let network = committed_project_network(&tx, project).unwrap().unwrap();
    let new = network.slices().find(|slice| slice.node == first).unwrap();
    assert_eq!(new.base, first_slice.base);
    assert!(new.generation > first_slice.generation);
    assert_eq!(
        remote(&mut tx, CONTROL, cleanup),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
}

#[test]
fn returning_host_must_fence_or_clean_its_old_networks_before_reenrolment() {
    let (mut tx, object, _) = status_fixture(&[HOST], 1);
    let project = object.collection.project().unwrap();
    assert_eq!(reserve_replica(&mut tx, object, 0), HOST);
    let revision = mutation::node_ledger(&tx, HOST.node_id).unwrap().revision;
    assert!(matches!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                3,
                None,
                Mutation::Unassign {
                    node: HOST,
                    workload_id: permanent_assignment(object, 0),
                    expected_revision: revision,
                }
            )
        ),
        Applied::Recorded { version: 3 }
    ));
    let network = committed_project_network(&tx, project).unwrap().unwrap();
    let slice = network.slices().next().unwrap();
    assert!(slice.empty);
    let additional = ProjectScope {
        project_id: id(99_500),
        ..project
    };
    let mut plan = Plan::new(Applied::Empty);
    assert!(project_network::reserve(&mut plan, &tx, additional, HOST, id(99_504)).is_ok());
    for (key, value) in plan.writes {
        tx.put(key, value).unwrap();
    }
    assert_eq!(committed_host_networks(&tx, HOST.node_id).unwrap().len(), 2);

    let operator = Actor::Session(verifier(1));
    let host = fixture_node(&tx, HOST);
    assert_eq!(
        run(
            &mut tx,
            command(
                operator,
                10,
                Some(host.version),
                Mutation::ConfigureNode {
                    node: HOST,
                    name: None,
                    roles: None,
                    budgets: None,
                    tenancy: Some(NodeTenancy::Shared),
                }
            )
        ),
        Applied::Rejected(ErrorCode::NodeHasReservations)
    );
    assert_eq!(
        run(
            &mut tx,
            command(
                operator,
                4,
                Some(host.version),
                Mutation::RemoveNode {
                    node: HOST,
                    force: false,
                }
            )
        ),
        Applied::Empty
    );
    let token = verifier(95);
    assert!(matches!(
        run(
            &mut tx,
            command(
                operator,
                5,
                None,
                Mutation::CreateJoinToken {
                    id: id(99_501),
                    verifier: token,
                    ttl_seconds: None,
                    name: None,
                    roles: None,
                }
            )
        ),
        Applied::Resource(_)
    ));
    let enrol = Mutation::EnrolNode {
        node_id: HOST.node_id,
        previous_incarnation: Some(HOST.incarnation),
        name: "Returning host".into(),
        inventory: host.inventory,
        mesh_public_key: "replacement-key".into(),
        enrolment_public_key: None,
        endpoints: vec![],
    };
    assert_eq!(
        run(&mut tx, command(Actor::Join(token), 6, None, enrol.clone())),
        Applied::Rejected(ErrorCode::NodeHasReservations)
    );
    let returning = NodeActor {
        incarnation: HOST.incarnation + 1,
        ..HOST
    };
    let release = |node| RemotePlacement::ReleaseNetwork {
        project,
        node,
        generation: slice.generation,
    };
    assert_eq!(
        remote(&mut tx, CONTROL, release(returning)),
        Applied::Rejected(ErrorCode::StaleIncarnation)
    );
    assert!(committed_project_network(&tx, project).unwrap().is_some());
    fence(&mut tx, 7, HOST);
    assert!(committed_host_networks(&tx, HOST.node_id)
        .unwrap()
        .is_empty());
    assert!(committed_project_network(&tx, project).unwrap().is_none());
    assert!(committed_project_network(&tx, additional)
        .unwrap()
        .is_none());
    assert_eq!(
        remote(&mut tx, CONTROL, release(HOST)),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    assert!(matches!(
        run(&mut tx, command(Actor::Join(token), 8, None, enrol)),
        Applied::Resource(Resource::Node(_))
    ));
    assert_eq!(
        remote(&mut tx, CONTROL, release(HOST)),
        Applied::Rejected(ErrorCode::StaleIncarnation)
    );

    // Reuse the freed project block for an unrelated project.
    let other = ProjectScope {
        project_id: id(99_502),
        ..project
    };
    let mut plan = Plan::new(Applied::Empty);
    assert!(project_network::reserve(&mut plan, &tx, other, SECOND, id(99_503)).is_ok());
    for (key, value) in plan.writes {
        tx.put(key, value).unwrap();
    }
    let replacement = committed_project_network(&tx, other).unwrap().unwrap();
    assert_eq!(replacement.slices().next().unwrap().base, slice.base);
}

#[test]
fn project_endpoint_snapshot_reads_ready_remote_replicas_and_withdraws_only_the_fenced_member() {
    let (mut tx, object, owner) = status_fixture(&[HOST, SECOND], 2);
    for replica in 0..2 {
        let node = place_replica(&mut tx, object, replica);
        let work = dispatch(&tx, node, None).0.unwrap().work;
        let key = fixture_node(&tx, node)
            .cluster
            .identity
            .enrolment_public_key
            .unwrap();
        for (sequence, result) in [(1, RemoteResult::Accepted), (2, RemoteResult::Started)] {
            let result = remote(
                &mut tx,
                CONTROL,
                RemotePlacement::Report {
                    enrolment_key: key.clone(),
                    progress: RemoteProgress {
                        work,
                        sequence,
                        result,
                    },
                },
            );
            assert!(!matches!(result, Applied::Rejected(_)), "{result:?}");
        }
    }
    let consumer = dispatch(&tx, HOST, None).0.unwrap().work;
    let project = object.collection.project().unwrap();
    // A host learns its own member's address, never another host's.
    assert!(crate::project_member_address(&tx, HOST, consumer)
        .unwrap()
        .is_some());
    assert_eq!(
        crate::project_member_address(&tx, SECOND, consumer).unwrap(),
        None
    );
    let mut stale = consumer;
    stale.permit.id += 50;
    let query = |consumer| QueryKind::ProjectEndpoints { consumer };
    assert_eq!(
        read_as(&tx, owner, query(consumer)),
        Err(ErrorCode::Unauthenticated)
    );
    assert_eq!(
        read_as(&tx, Actor::Node(SECOND), query(consumer)),
        Err(ErrorCode::PermanentReportAuthority)
    );
    assert_eq!(
        read_as(&tx, Actor::Node(HOST), query(stale)),
        Err(ErrorCode::NotFound)
    );

    let snapshot =
        |tx: &MemoryTransaction| match read_as(tx, Actor::Node(HOST), query(consumer)).unwrap() {
            View::ProjectEndpoints(page) => page,
            _ => panic!("expected project endpoint view"),
        };

    let route = obj(
        Collection::Permanent {
            project,
            resource_kind: PermanentKind::Route,
        },
        id(991),
    );
    let assignment_id = id(992);
    let mut plan = Plan::new(Applied::Empty);
    let (address, slice_generation) =
        project_network::reserve(&mut plan, &tx, project, HOST, assignment_id)
            .unwrap_or_else(|_| panic!("reserve ingress source"));
    for (key, value) in plan.writes {
        tx.put(key, value).unwrap();
    }
    tx.put(
        RecordKey::IngressProject(project),
        Record::IngressRoutes(vec![route]),
    )
    .unwrap();
    tx.put(
        RecordKey::IngressClaim(route),
        Record::IngressClaim(Box::new(IngressClaim {
            route,
            route_generation: 1,
            generation: 1,
            port: 9000,
            withdrawal_reason: None,
            attachments: vec![IngressAttachment {
                node: HOST,
                addresses: vec!["192.0.2.1".parse().unwrap()],
                assignment_id,
                address,
                slice_generation,
                grant_deadline: None,
                withdrawal_requested: false,
                withdrawn: false,
            }],
        })),
    )
    .unwrap();
    let before = snapshot(&tx);
    assert_eq!(before.project, project);
    assert_eq!(before.slices.len(), 2);
    assert_eq!(
        before
            .endpoints
            .iter()
            .map(|row| row.replica)
            .collect::<Vec<_>>(),
        [0, 1]
    );
    assert_ne!(before.endpoints[0].address, before.endpoints[1].address);

    // A remote host that stops being dedicated to the organisation stops
    // serving the project, even while its replica still reports ready.
    // The same holds for a host that has lost its enrolment key.
    let dedicated = fixture_node(&tx, SECOND);
    let mut shared = dedicated.clone();
    shared.cluster.tenancy = NodeTenancy::Shared;
    let mut unenrolled = dedicated.clone();
    unenrolled.cluster.identity.enrolment_public_key = None;
    for changed in [shared, unenrolled] {
        put_node(&mut tx, changed);
        assert_eq!(snapshot(&tx).endpoints, before.endpoints[..1]);
    }
    put_node(&mut tx, dedicated);
    assert_eq!(snapshot(&tx).endpoints, before.endpoints);

    let remote_work = dispatch(&tx, SECOND, None).0.unwrap().work;
    assert_eq!(
        run(
            &mut tx,
            command(
                Actor::Node(CONTROL),
                4,
                None,
                Mutation::FencePermanentExecution {
                    object,
                    replica: remote_work.replica,
                    permit_id: remote_work.permit.id,
                }
            )
        ),
        Applied::Empty
    );
    let after = snapshot(&tx);
    assert_eq!(after.endpoints, before.endpoints[..1]);
}

#[test]
fn routed_prefix_projection_requires_usable_same_project_slices() {
    let (mut tx, object, _) = status_fixture(&[HOST, SECOND], 2);
    let project = object.collection.project().unwrap();
    let first = reserve_replica(&mut tx, object, 0);
    let second = reserve_replica(&mut tx, object, 1);
    let network = committed_project_network(&tx, project).unwrap().unwrap();
    let local = network.slices().find(|slice| slice.node == first).unwrap();
    let remote_slice = network.slices().find(|slice| slice.node == second).unwrap();

    let activation =
        |slice: ProjectNetworkSlice, range_base: &str| RemotePlacement::ActivateNetwork {
            project,
            node: slice.node,
            generation: slice.generation,
            range_base: range_base.parse().unwrap(),
            range_prefix: 24,
        };
    assert_eq!(
        remote(&mut tx, CONTROL, activation(local, "10.128.1.0")),
        Applied::Rejected(ErrorCode::InvalidRequest)
    );
    assert_eq!(
        remote(
            &mut tx,
            CONTROL,
            activation(
                ProjectNetworkSlice {
                    generation: local.generation + 1,
                    ..local
                },
                "10.161.0.0"
            )
        ),
        Applied::Rejected(ErrorCode::PermanentReportStale)
    );
    assert_eq!(
        remote(&mut tx, CONTROL, activation(local, "10.161.0.0")),
        Applied::Empty
    );
    assert!(routed_project_slices(&tx, first).unwrap().is_empty());
    assert!(routed_project_slices(&tx, second).unwrap().is_empty());
    assert_eq!(
        remote(&mut tx, CONTROL, activation(remote_slice, "10.161.0.0")),
        Applied::Empty
    );
    assert_eq!(
        routed_project_slices(&tx, first).unwrap(),
        [ProjectNetworkSlice {
            routed: true,
            ..remote_slice
        }]
    );
    assert_eq!(
        routed_project_slices(&tx, second).unwrap(),
        [ProjectNetworkSlice {
            routed: true,
            ..local
        }]
    );
    fence(&mut tx, 3, second);
    assert!(routed_project_slices(&tx, first).unwrap().is_empty());
}

#[test]
fn project_discovery_reads_a_different_service_on_another_host() {
    let (mut tx, client, owner) = status_fixture(&[HOST, SECOND], 1);
    assert_eq!(place_replica(&mut tx, client, 0), HOST);
    let consumer = dispatch(&tx, HOST, None).0.unwrap().work;
    let allocated = mutation::node_ledger(&tx, HOST.node_id)
        .unwrap()
        .reservations[&permanent_assignment(client, 0)]
        .resources;
    let mut node = fixture_node(&tx, HOST);
    node.cluster.budgets.permanent = allocated;
    put_node(&mut tx, node);

    let server = Object {
        id: id(4033),
        ..client
    };
    let spec = permanent::row(&tx, client).ok().unwrap().spec;
    resource_reply(run(
        &mut tx,
        command(
            owner,
            3,
            None,
            create(server, spec, PermanentManager::Direct),
        ),
    ));
    resource_reply(remote(
        &mut tx,
        CONTROL,
        RemotePlacement::ResolveImages {
            object: server,
            generation: 1,
            images: Some(images()),
        },
    ));
    assert_eq!(place_replica(&mut tx, server, 0), SECOND);
    let work = dispatch(&tx, SECOND, None).0.unwrap().work;
    let key = fixture_node(&tx, SECOND)
        .cluster
        .identity
        .enrolment_public_key
        .unwrap();
    for (sequence, result) in [(1, RemoteResult::Accepted), (2, RemoteResult::Started)] {
        let result = remote(
            &mut tx,
            CONTROL,
            RemotePlacement::Report {
                progress: RemoteProgress {
                    work,
                    sequence,
                    result,
                },
                enrolment_key: key.clone(),
            },
        );
        assert!(!matches!(result, Applied::Rejected(_)), "{result:?}");
    }
    let View::ProjectEndpoints(snapshot) = read_as(
        &tx,
        Actor::Node(HOST),
        QueryKind::ProjectEndpoints { consumer },
    )
    .unwrap() else {
        panic!("no project view");
    };
    let [endpoint] = snapshot.endpoints.as_slice() else {
        panic!("missing server endpoint");
    };
    assert_eq!(endpoint.service_id, server.id);
    assert_eq!(endpoint.permit, work.permit.id);
    assert_eq!(
        endpoint.address,
        "10.128.0.66".parse::<std::net::Ipv4Addr>().unwrap()
    );
}

#[test]
fn a_service_shows_only_the_newest_refusal_and_none_once_a_later_permit_reports() {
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
    let offer = RemotePlacement::Offer {
        object,
        replica: 0,
        generation: 1,
        node: HOST,
    };
    let report = |work, sequence, result| RemotePlacement::Report {
        progress: RemoteProgress {
            work,
            sequence,
            result,
        },
        enrolment_key: HOST_KEY.into(),
    };
    let refusals = |resource: &PermanentResource| -> Vec<String> {
        resource
            .conditions
            .iter()
            .filter(|condition| condition.reason == "remote_executor_refused")
            .map(|condition| condition.message.clone().unwrap())
            .collect()
    };
    let reoffer = |tx: &mut MemoryTransaction| {
        let _ = remote(tx, CONTROL, offer.clone());
        assert!(matches!(
            remote(tx, CONTROL, offer.clone()),
            Applied::PermanentPermit(_)
        ));
    };
    for round in 0..3 {
        if round > 0 {
            reoffer(&mut tx);
        }
        let work = dispatch(&tx, HOST, None).0.unwrap().work;
        assert_eq!(
            remote(&mut tx, CONTROL, report(work, 1, RemoteResult::Accepted)),
            Applied::Empty
        );
        let refused = resource_reply(remote(
            &mut tx,
            CONTROL,
            report(
                work,
                2,
                RemoteResult::Refused {
                    reason: RemoteRefusal::ExecutorRefused,
                },
            ),
        ));
        // Each refusal replaces the one before it for the same replica.
        assert_eq!(
            refusals(&refused),
            [format!("Replica 0, permit {}", work.permit.id)]
        );
    }
    reoffer(&mut tx);
    let work = dispatch(&tx, HOST, None).0.unwrap().work;
    assert_eq!(
        remote(&mut tx, CONTROL, report(work, 1, RemoteResult::Accepted)),
        Applied::Empty
    );
    let started = resource_reply(remote(
        &mut tx,
        CONTROL,
        report(work, 2, RemoteResult::Started),
    ));
    assert!(started
        .observed
        .iter()
        .any(|observed| observed.permit_id == work.permit.id));
    assert!(refusals(&started).is_empty());
}

#[test]
fn a_remote_start_hold_names_its_history_and_replaces_the_generic_reason() {
    let (mut tx, object, _, _) = fixture_with_service();
    attest(&mut tx, HOST);
    attest(&mut tx, SECOND);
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
    assert_eq!(place_replica(&mut tx, object, 1), SECOND);
    let launched = dispatch(&tx, HOST, None).0.unwrap().work;
    let supervised = dispatch(&tx, SECOND, None).0.unwrap().work;
    let report = |work, sequence, result| RemotePlacement::Report {
        progress: RemoteProgress {
            work,
            sequence,
            result,
        },
        enrolment_key: HOST_KEY.into(),
    };
    let shown = |resource: &PermanentResource, work: PermanentWork| -> Vec<String> {
        let message = format!("Replica {}, permit {}", work.replica, work.permit.id);
        resource
            .conditions
            .iter()
            .filter(|condition| condition.message.as_deref() == Some(message.as_str()))
            .map(|condition| {
                assert_eq!(condition.kind, PermanentConditionType::HostUncertain);
                assert_eq!(condition.choices, ["observe_again", "clear_hold"]);
                condition.reason.clone()
            })
            .collect()
    };
    let held = |tx: &MemoryTransaction, replica| {
        let View::PermanentExecution(view) = read_as(
            tx,
            Actor::Node(CONTROL),
            QueryKind::PermanentExecution { object, replica },
        )
        .unwrap() else {
            panic!("expected execution");
        };
        view.runs[0].hold
    };

    // Accepted, then unknown: the host never confirmed a start.
    for (work, sequence, result) in [
        (launched, 1, RemoteResult::Accepted),
        (supervised, 1, RemoteResult::Accepted),
    ] {
        assert_eq!(
            remote(&mut tx, CONTROL, report(work, sequence, result)),
            Applied::Empty
        );
    }
    let unconfirmed = resource_reply(remote(
        &mut tx,
        CONTROL,
        report(launched, 2, RemoteResult::Unknown),
    ));
    assert_eq!(held(&tx, 0), Some(PermanentHold::Start));
    assert_eq!(
        shown(&unconfirmed, launched),
        [PermanentHold::LAUNCH_UNCONFIRMED]
    );

    // A hold stored under the generic start reason is recognised and
    // replaced, not duplicated, on the next run change.
    let mut stored = permanent::row(&tx, object).ok().unwrap();
    for condition in &mut stored.conditions {
        if condition.reason == PermanentHold::LAUNCH_UNCONFIRMED {
            condition.reason = PermanentHold::Start.reason().into();
        }
    }
    put_resource(
        &mut tx,
        Subject::Object(object),
        Resource::Permanent(Box::new(stored)),
    );
    let started = resource_reply(remote(
        &mut tx,
        CONTROL,
        report(supervised, 2, RemoteResult::Started),
    ));
    assert_eq!(
        shown(&started, launched),
        [PermanentHold::LAUNCH_UNCONFIRMED]
    );
    assert!(shown(&started, supervised).is_empty());
    assert_eq!(held(&tx, 0), Some(PermanentHold::Start));

    // Started, then unknown: the host stopped confirming that it still
    // supervises the replica. A probe report can only follow a started one,
    // which already recorded the start, so a probed run is named the same.
    let lost = resource_reply(remote(
        &mut tx,
        CONTROL,
        report(supervised, 3, RemoteResult::Unknown),
    ));
    assert_eq!(held(&tx, 1), Some(PermanentHold::Start));
    assert_eq!(shown(&lost, supervised), [PermanentHold::SUPERVISION_LOST]);
    assert_eq!(shown(&lost, launched), [PermanentHold::LAUNCH_UNCONFIRMED]);
    assert!(!lost
        .conditions
        .iter()
        .any(|condition| condition.reason == PermanentHold::Start.reason()));

    let runbook = include_str!("../../../../docs/core/containers.md");
    for reason in [
        PermanentHold::LAUNCH_UNCONFIRMED,
        PermanentHold::SUPERVISION_LOST,
        PermanentHold::Start.reason(),
    ] {
        assert!(runbook.contains(&format!("`{reason}`")), "{reason}");
    }
}

/// A host reports executing work without a mesh grant, so control's own
/// checks must refuse a fenced or stale-incarnation host for every
/// executing result, before looking at the result itself.
#[test]
fn reports_of_executing_work_need_standing_not_a_mesh_grant() {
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
    assert!(!matches!(
        remote(&mut tx, CONTROL, report(2, RemoteResult::Started)),
        Applied::Rejected(_)
    ));
    let executing = [
        RemoteResult::Started,
        RemoteResult::Probe {
            sample: ServiceProbeReport {
                version: 1,
                container: 0,
                sequence: 1,
                passed: true,
            },
        },
        RemoteResult::Exited {
            container: 0,
            exit_status: 0,
        },
    ];
    let healthy = fixture_node(&tx, HOST);
    let mut fenced = healthy.clone();
    fenced.cluster.placement.fenced = true;
    let mut stale = healthy.clone();
    stale.cluster.incarnation += 1;
    for node in [fenced, stale] {
        put_node(&mut tx, node);
        for result in executing {
            assert!(
                matches!(
                    remote(&mut tx, CONTROL, report(3, result)),
                    Applied::Rejected(
                        ErrorCode::PermanentReportAuthority | ErrorCode::StaleIncarnation
                    )
                ),
                "{result:?}"
            );
        }
    }
    put_node(&mut tx, healthy);
    assert!(!matches!(
        remote(&mut tx, CONTROL, report(3, RemoteResult::Started)),
        Applied::Rejected(_)
    ));
}

#[path = "remote_service_tests/ingress.rs"]
mod ingress_projection;
