use super::*;

fn at_committed_clock(tx: &mut MemoryTransaction, mut command: CommandV2) -> Applied {
    command.at = maintenance::clock(tx).unwrap().at;
    run(tx, command)
}

fn projected(
    tx: &mut MemoryTransaction,
    node: NodeActor,
    observations: impl Into<IngressObservations>,
) -> IngressProjection {
    let identity_revision = fixture_node(tx, node).cluster.identity.revision;
    let applied = at_committed_clock(
        tx,
        command(
            Actor::Node(node),
            10_801,
            None,
            Mutation::IssueIngressProjection {
                node,
                identity_revision,
                observations: observations.into(),
                challenge_ack: None,
            },
        ),
    );
    let Applied::IngressProjection(projection) = applied else {
        panic!("expected projection: {applied:?}");
    };
    *projection
}

#[test]
fn ingress_projection_pins_named_ready_backends_and_waits_for_share_expiry() {
    let (mut tx, service, owner) = status_fixture(&[HOST, SECOND], 2);
    let project = service.collection.project().unwrap();
    let mut resource = permanent::row(&tx, service).ok().unwrap();
    let PermanentConfig::Service(spec) = &mut resource.spec.workload else {
        panic!("service fixture")
    };
    spec.containers[0].ports = vec![
        ServicePort {
            name: "primary".into(),
            port: 8080,
        },
        ServicePort {
            name: "sibling".into(),
            port: 8081,
        },
    ];
    spec.containers[0].health_check = Some(HealthCheck {
        port: "sibling".into(),
        interval_seconds: 1,
        timeout_seconds: 1,
        success_threshold: 1,
        failure_threshold: 1,
    });
    for index in [
        service,
        obj(
            Collection::PermanentLive {
                project,
                resource_kind: PermanentKind::Service,
            },
            service.id,
        ),
    ] {
        put_resource(
            &mut tx,
            Subject::Object(index),
            Resource::Permanent(Box::new(resource.clone())),
        );
    }
    let mut backends = Vec::new();
    for replica in 0..2 {
        let node = place_replica(&mut tx, service, replica);
        let work = dispatch(&tx, node, None).0.unwrap().work;
        let mut host = fixture_node(&tx, node);
        let key = host.cluster.identity.enrolment_public_key.clone().unwrap();
        host.cluster.roles.host.insert(HostRole::Ingress);
        put_node(&mut tx, host);
        for (sequence, result) in [
            (1, RemoteResult::Accepted),
            (2, RemoteResult::Started),
            (
                3,
                RemoteResult::Probe {
                    sample: ServiceProbeReport {
                        version: 1,
                        container: 0,
                        sequence: 1,
                        passed: true,
                    },
                },
            ),
        ] {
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
        let network = committed_project_network(&tx, project).unwrap().unwrap();
        let slice = network.slices().find(|slice| slice.node == node).unwrap();
        assert_eq!(
            remote(
                &mut tx,
                CONTROL,
                RemotePlacement::ActivateNetwork {
                    project,
                    node,
                    generation: slice.generation,
                    range_base: "10.161.0.0".parse().unwrap(),
                    range_prefix: 24,
                }
            ),
            Applied::Empty
        );
        backends.push(work);
    }
    let route = object(project, PermanentKind::Route, 10_800);
    resource_reply(at_committed_clock(
        &mut tx,
        command(
            owner,
            30,
            None,
            create(
                route,
                PermanentSpec {
                    schema_version: 1,
                    name: "public".into(),
                    workload: PermanentConfig::Route(RouteSpec {
                        listener: RouteListener::Tcp { port: 9000 },
                        backend: RouteBackend::Service {
                            service_id: service.id,
                            port: "sibling".into(),
                        },
                        audience: RouteAudience::Public,
                    }),
                },
                PermanentManager::Direct,
            ),
        ),
    ));
    let address = "192.0.2.11".parse().unwrap();
    let second_address = "192.0.2.12".parse().unwrap();
    for node in [HOST, SECOND] {
        assert!(projected(&mut tx, node, Vec::new()).publications.is_empty());
        tx.put(
            RecordKey::IngressAddresses(node),
            Record::IngressAddresses(vec![address, second_address]),
        )
        .unwrap();
    }
    tx.put(
        RecordKey::IngressDelegation(project),
        Record::IngressDelegation(vec![IngressPortRange {
            first: 9000,
            last: 9000,
        }]),
    )
    .unwrap();
    let members = Collection::ProjectMembers { project };
    let View::Page(members_view) = read_as(
        &tx,
        owner,
        QueryKind::List {
            collection: members,
            after: None,
            limit: 1,
        },
    )
    .unwrap() else {
        panic!("expected project membership");
    };
    let Resource::ProjectMember(member) = &members_view.items[0] else {
        panic!("expected project owner");
    };
    assert_eq!(
        at_committed_clock(
            &mut tx,
            command(
                owner,
                31,
                None,
                Mutation::SetIngressPermission {
                    member: obj(members, member.id),
                    allowed: true,
                }
            )
        ),
        Applied::Empty,
    );
    let result = at_committed_clock(
        &mut tx,
        command(
            owner,
            32,
            None,
            Mutation::PublishIngress {
                route,
                route_generation: 1,
                binds: vec![
                    IngressBind {
                        node_id: SECOND.node_id,
                        addresses: vec![second_address],
                    },
                    IngressBind {
                        node_id: HOST.node_id,
                        addresses: vec![second_address, address],
                    },
                ],
            },
        ),
    );
    let Applied::IngressStatus(status) = result else {
        panic!("expected publication: {result:?}");
    };
    let generation = status.claim_generation.unwrap();
    let Some(Record::IngressClaim(claim)) = tx.get(&RecordKey::IngressClaim(route)).unwrap() else {
        panic!("expected persisted publication");
    };
    assert_eq!(
        claim
            .attachments
            .iter()
            .map(|attachment| (attachment.node, attachment.addresses.as_slice()))
            .collect::<Vec<_>>(),
        [
            (HOST, [address, second_address].as_slice()),
            (SECOND, [second_address].as_slice())
        ]
    );
    assert_eq!(
        at_committed_clock(
            &mut tx,
            command(
                Actor::Node(SECOND),
                34,
                None,
                Mutation::IssueIngressProjection {
                    node: HOST,
                    identity_revision: 0,
                    observations: IngressObservations::default(),
                    challenge_ack: None,
                }
            )
        ),
        Applied::Rejected(ErrorCode::Unauthenticated)
    );

    let value = shown(&tx, owner, service);
    let PermanentConfig::Service(spec) = &value.spec.workload else {
        panic!("service fixture")
    };
    let network = committed_project_network(&tx, project).unwrap().unwrap();
    let now = maintenance::clock(&tx).unwrap().at;
    assert_eq!(spec.containers[0].ports[1].port, 8081);
    for work in &backends {
        assert!(
            matches!(
                permanent::service::ready_replica(&tx, service, work.replica, &value, spec, now),
                Ok(Some(_))
            ),
            "replica {} is not ready: {:?}",
            work.replica,
            value.observed
        );
        assert!(network
            .address(work.node(), permanent_assignment(service, work.replica))
            .is_some());
        assert!(network
            .slices()
            .any(|slice| slice.node == work.node() && slice.routed));
    }
    let initial = projected(&mut tx, HOST, Vec::new());
    let [publication] = initial.publications.as_slice() else {
        panic!("one publication")
    };
    assert_eq!(publication.project_connections, 512);
    assert_eq!(publication.port, 9000);
    assert_eq!(
        publication
            .backends
            .iter()
            .map(|backend| (backend.permit, backend.port))
            .collect::<Vec<_>>(),
        backends
            .iter()
            .map(|work| (work.permit.id, 8081))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        projected(&mut tx, SECOND, Vec::new()).publications[0].project_connections,
        512
    );

    let after_pressure = projected(
        &mut tx,
        HOST,
        vec![IngressObservation {
            listener: IngressRetirement { route, generation },
            state: IngressRuntimeState::ProjectConnectionShareExhausted,
        }],
    );
    assert!(after_pressure.revision > initial.revision);
    assert_eq!(
        shown(&tx, owner, service).ingress_routes[0].reason,
        IngressReason::ProjectConnectionShareExhausted
    );
    projected(
        &mut tx,
        HOST,
        vec![IngressObservation {
            listener: IngressRetirement { route, generation },
            state: IngressRuntimeState::ListenerAddressInUse,
        }],
    );
    assert_eq!(
        shown(&tx, owner, service).ingress_routes[0].reason,
        IngressReason::ListenerAddressInUse,
    );
    let withdrawn = backends[1];
    let key = fixture_node(&tx, withdrawn.node())
        .cluster
        .identity
        .enrolment_public_key
        .unwrap();
    let report = remote(
        &mut tx,
        CONTROL,
        RemotePlacement::Report {
            enrolment_key: key,
            progress: RemoteProgress {
                work: withdrawn,
                sequence: 4,
                result: RemoteResult::Probe {
                    sample: ServiceProbeReport {
                        version: 1,
                        container: 0,
                        sequence: 2,
                        passed: false,
                    },
                },
            },
        },
    );
    assert!(!matches!(report, Applied::Rejected(_)), "{report:?}");
    assert_eq!(
        permanent::report_permit(&tx, service, withdrawn.replica).unwrap(),
        Some(withdrawn.permit)
    );
    let healthy = projected(&mut tx, HOST, Vec::new());
    assert_eq!(healthy.publications[0].backends.len(), 1);
    assert_eq!(
        healthy.publications[0].backends[0].permit,
        backends[0].permit.id
    );

    let mut other = fixture_node(&tx, SECOND);
    other.cluster.roles.host.remove(&HostRole::Ingress);
    put_node(&mut tx, other);
    let continuing = projected(
        &mut tx,
        HOST,
        IngressObservations::Complete(BTreeMap::from([(
            IngressRuntimeState::Listening,
            vec![generation],
        )])),
    );
    assert_eq!(continuing.publications[0].project_connections, 512);
    assert_eq!(
        shown(&tx, owner, service).ingress_routes[0].reason,
        IngressReason::Serving
    );
    let mut clock = maintenance::clock(&tx).unwrap();
    clock.at = healthy.grant_deadline;
    tx.put(RecordKey::Maintenance, Record::Maintenance(clock))
        .unwrap();
    let rebalanced = projected(&mut tx, HOST, Vec::new());
    assert_eq!(rebalanced.publications[0].project_connections, 1024);
    assert!(rebalanced.publications[0].backends.is_empty());
    assert_eq!(
        shown(&tx, owner, service).ingress_routes[0].reason,
        IngressReason::NoReadyReplica
    );
}

fn held_ingress_claim() -> (MemoryTransaction, Object, Actor) {
    let (mut tx, service, owner, _) = fixture_with_hosts(&[HOST, SECOND], 2, None);
    let project = service.collection.project().unwrap();
    let route = object(project, PermanentKind::Route, 10_900);
    resource_reply(at_committed_clock(
        &mut tx,
        command(
            owner,
            10_913,
            None,
            create(
                route,
                PermanentSpec {
                    schema_version: 1,
                    name: "ingress-fixture".into(),
                    workload: PermanentConfig::Route(RouteSpec {
                        listener: RouteListener::Tcp { port: 9000 },
                        backend: RouteBackend::Service {
                            service_id: service.id,
                            port: "http".into(),
                        },
                        audience: RouteAudience::Public,
                    }),
                },
                PermanentManager::Direct,
            ),
        ),
    ));
    let before = maintenance::clock(&tx).unwrap().at;
    let mut attachments = Vec::new();
    for (index, node) in [HOST, SECOND].into_iter().enumerate() {
        let assignment_id = id(10_901 + index as u128);
        let bind = "192.0.2.1".parse().unwrap();
        let mut plan = Plan::new(Applied::Empty);
        let (address, slice_generation) =
            project_network::reserve(&mut plan, &tx, project, node, assignment_id)
                .unwrap_or_else(|_| panic!("reserve ingress fixture source"));
        for (key, value) in plan.writes {
            tx.put(key, value).unwrap();
        }
        tx.put(
            RecordKey::IngressAddresses(node),
            Record::IngressAddresses(vec![bind]),
        )
        .unwrap();
        attachments.push(IngressAttachment {
            node,
            addresses: vec![bind],
            assignment_id,
            address,
            slice_generation,
            grant_deadline: Some(before + 2 + index as u64),
            withdrawal_requested: false,
            withdrawn: false,
        });
    }
    tx.put(
        RecordKey::IngressDelegation(project),
        Record::IngressDelegation(vec![IngressPortRange {
            first: 9000,
            last: 9000,
        }]),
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
            attachments,
        })),
    )
    .unwrap();
    tx.put(RecordKey::IngressSequence, Record::ExecutionRevision(1))
        .unwrap();
    tx.put(
        RecordKey::IngressProject(project),
        Record::IngressRoutes(vec![route]),
    )
    .unwrap();
    tx.put(RecordKey::IngressPort(9000), Record::PermanentObject(route))
        .unwrap();
    for node in [HOST, SECOND] {
        tx.put(
            RecordKey::IngressNode(node),
            Record::IngressRoutes(vec![route]),
        )
        .unwrap();
    }

    (tx, route, owner)
}

#[test]
fn committed_clock_releases_fenced_ingress_claims_only_after_each_grant() {
    let (mut tx, route, _) = held_ingress_claim();
    let project = route.collection.project().unwrap();
    let fence_at_clock = |tx: &mut MemoryTransaction, node, sequence| {
        let expected_revision = fixture_node(tx, node).cluster.ledger_revision;
        assert!(matches!(
            at_committed_clock(
                tx,
                command(
                    Actor::Node(CONTROL),
                    sequence,
                    None,
                    Mutation::SetPlacementHold {
                        node,
                        expected_revision,
                        hold: PlacementHold {
                            fenced: true,
                            draining: false
                        },
                    },
                )
            ),
            Applied::Recorded { version: _ }
        ));
    };
    let tick = |tx: &mut MemoryTransaction| {
        let expected_at = maintenance::clock(tx).unwrap().at;
        assert_eq!(
            apply(
                tx,
                Command::V2(CommandV2 {
                    actor: Actor::Internal,
                    at: 0,
                    operation: None,
                    if_match: None,
                    mutation: Mutation::AdvanceClock {
                        expected_at,
                        elapsed_seconds: 1
                    },
                })
            )
            .unwrap(),
            Outcome::V1(Applied::Empty)
        );
    };
    let source_assignment = id(10_901);
    let before = committed_project_network(&tx, project)
        .unwrap()
        .unwrap()
        .address(HOST, source_assignment);
    assert!(before.is_some());
    fence_at_clock(&mut tx, HOST, 10_910);
    let unfence = |tx: &mut MemoryTransaction, sequence| {
        let expected_revision = fixture_node(tx, HOST).cluster.ledger_revision;
        at_committed_clock(
            tx,
            command(
                Actor::Node(CONTROL),
                sequence,
                None,
                Mutation::SetPlacementHold {
                    node: HOST,
                    expected_revision,
                    hold: PlacementHold {
                        fenced: false,
                        draining: false,
                    },
                },
            ),
        )
    };
    assert_eq!(
        unfence(&mut tx, 10_914),
        Applied::Rejected(ErrorCode::IngressWithdrawalPending)
    );
    let held = committed_project_network(&tx, project).unwrap().unwrap();
    assert_eq!(held.address(HOST, source_assignment), before);
    assert!(
        !held
            .slices()
            .find(|slice| slice.node == HOST)
            .unwrap()
            .routed
    );
    tick(&mut tx);
    assert_eq!(
        tx.get(&RecordKey::IngressNode(HOST)).unwrap(),
        Some(Record::IngressRoutes(vec![route]))
    );
    tick(&mut tx);
    assert_eq!(tx.get(&RecordKey::IngressNode(HOST)).unwrap(), None);
    assert!(matches!(
        unfence(&mut tx, 10_915),
        Applied::Resource(Resource::Node(_))
    ));
    assert!(committed_project_network(&tx, project)
        .unwrap()
        .unwrap()
        .address(HOST, source_assignment)
        .is_none());
    assert_eq!(
        tx.get(&RecordKey::IngressPort(9000)).unwrap(),
        Some(Record::PermanentObject(route))
    );
    tick(&mut tx);
    assert_eq!(
        tx.get(&RecordKey::IngressNode(SECOND)).unwrap(),
        Some(Record::IngressRoutes(vec![route]))
    );
    fence_at_clock(&mut tx, SECOND, 10_911);
    tick(&mut tx);
    assert_eq!(tx.get(&RecordKey::IngressNode(SECOND)).unwrap(), None);
    assert_eq!(tx.get(&RecordKey::IngressClaim(route)).unwrap(), None);
    assert_eq!(tx.get(&RecordKey::IngressProject(project)).unwrap(), None);
    assert_eq!(tx.get(&RecordKey::IngressPort(9000)).unwrap(), None);
}

#[test]
fn authenticated_ineligible_ingress_node_receives_and_acknowledges_withdrawal() {
    let (mut tx, route, owner) = held_ingress_claim();
    let mut node = fixture_node(&tx, HOST);
    node.cluster.placement.draining = true;
    put_node(&mut tx, node);

    let withdrawal = IngressRetirement {
        route,
        generation: 1,
    };
    let projection = projected(&mut tx, HOST, Vec::new());
    assert!(projection.publications.is_empty());
    assert_eq!(projection.withdrawals, [withdrawal]);

    let mut node = fixture_node(&tx, HOST);
    node.cluster.placement.draining = false;
    let identity_revision = node.cluster.identity.revision;
    put_node(&mut tx, node);
    let restored = projected(&mut tx, HOST, Vec::new());
    assert!(restored.publications.is_empty());
    assert_eq!(restored.withdrawals, [withdrawal]);
    let View::IngressStatus(status) = read_as(
        &tx,
        owner,
        QueryKind::Ingress(IngressQuery::Publication { route }),
    )
    .unwrap() else {
        panic!("expected publication status");
    };
    assert_eq!(status.reason, IngressReason::NodeBindingWithdrawn);
    assert_eq!(
        at_committed_clock(
            &mut tx,
            command(
                Actor::Node(HOST),
                10_912,
                None,
                Mutation::ConfirmIngressWithdrawal {
                    route,
                    node: HOST,
                    generation: 1,
                    identity_revision: Some(identity_revision),
                }
            )
        ),
        Applied::Empty
    );
    assert_eq!(tx.get(&RecordKey::IngressNode(HOST)).unwrap(), None);
    assert_eq!(
        tx.get(&RecordKey::IngressNode(SECOND)).unwrap(),
        Some(Record::IngressRoutes(vec![route]))
    );
}

#[test]
fn ingress_only_node_prepares_before_receiving_a_routed_publication() {
    let (mut tx, route, _) = held_ingress_claim();
    let project = route.collection.project().unwrap();
    let mut host = fixture_node(&tx, HOST);
    host.cluster.roles.host = [HostRole::Ingress].into();
    put_node(&mut tx, host);
    let network = committed_project_network(&tx, project).unwrap().unwrap();
    let slice = network.slices().find(|slice| slice.node == HOST).unwrap();
    assert!(!slice.routed);
    let activate = |generation| RemotePlacement::ActivateNetwork {
        project,
        node: HOST,
        generation,
        range_base: "10.161.0.0".parse().unwrap(),
        range_prefix: 24,
    };
    assert_eq!(
        remote(&mut tx, CONTROL, activate(slice.generation + 1)),
        Applied::Rejected(ErrorCode::PermanentReportAuthority)
    );
    let preparing = projected(&mut tx, HOST, Vec::new());
    assert!(preparing.publications.is_empty());
    assert_eq!(preparing.preparations.len(), 1);
    let preparation = preparing.preparations[0];
    assert_eq!(
        preparation.listener,
        IngressRetirement {
            route,
            generation: 1
        }
    );
    assert_eq!(preparation.source_slice_generation, slice.generation);
    assert_eq!(
        remote(&mut tx, CONTROL, activate(slice.generation)),
        Applied::Empty
    );
    let routed = projected(&mut tx, HOST, Vec::new());
    assert!(routed.preparations.is_empty());
    assert_eq!(routed.publications[0].source, preparation.source);
}
