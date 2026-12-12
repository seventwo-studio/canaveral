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
    let (mut tx, _, owner, project) = fixture_with_project();
    for host in [HOST, SECOND] {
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
    let desired = spec(PermanentKind::Service, 16);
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
    assert_eq!(place_replica(&mut tx, object, 1), HOST);
    let (first, next) = dispatch(&tx, HOST, None);
    let (second, _) = dispatch(&tx, HOST, next);
    assert_eq!(first.unwrap().images, images());
    assert_eq!(second.unwrap().images, images());
    assert!(dispatch(&tx, SECOND, None).0.is_none());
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
