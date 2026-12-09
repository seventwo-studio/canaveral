use super::*;

/// Run the publication command contract against a fresh memory or SQLite store.
pub async fn ingress_conformance(store: &impl Store, at: Timestamp) {
    ingress_conformance_at_checkpoint(store, at, |_| async {}).await;
}

pub async fn ingress_conformance_at_checkpoint<F, Fut>(
    store: &impl Store,
    at: Timestamp,
    checkpoint: F,
) where
    F: FnOnce(Object) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let bootstrap = setup(at, 501);
    let node = NodeActor {
        node_id: id(1),
        incarnation: 1,
    };
    let Applied::Resource(Resource::Node(host)) = send(
        store,
        at,
        Actor::Internal,
        1,
        None,
        Mutation::Initialise {
            installation_id: id(1),
            node_id: node.node_id,
            installation_name: "Test installation".into(),
            node_name: "Ingress node".into(),
            inventory: NodeInventory {
                platform: HostPlatform::Linux,
                architecture: "aarch64".into(),
                logical_cpus: 1,
                memory_bytes: 4096,
                disk: None,
                gpu_memory_bytes: None,
                os_name: None,
                os_version: None,
                virtualisation: None,
                health: None,
                reported_at: at,
            },
            operator_setup: bootstrap.clone(),
        },
    )
    .await
    else {
        panic!("initialisation did not return a node")
    };
    let operator = sign_in(store, at, &bootstrap, 3).await;
    let (org, owner) = create_org(store, at, operator, 501).await;
    let project = super::project(org);
    let mut roles = host.cluster.roles.clone();
    roles.host.insert(HostRole::Ingress);
    assert!(matches!(
        send(
            store,
            at,
            operator,
            601,
            Some(host.version),
            Mutation::ConfigureNode {
                node,
                name: None,
                roles: Some(roles),
                budgets: None,
                tenancy: None,
            }
        )
        .await,
        Applied::Resource(Resource::Node(_))
    ));
    assert!(matches!(
        send(
            store,
            at,
            owner,
            602,
            None,
            Mutation::CreateProject {
                project,
                name: "Published services".into(),
                first_owner_id: id(1),
            }
        )
        .await,
        Applied::Resource(Resource::Project(_))
    ));
    let other_project = ProjectScope {
        project_id: id(51),
        ..project
    };
    assert!(matches!(
        send(
            store,
            at,
            owner,
            650,
            None,
            Mutation::CreateProject {
                project: other_project,
                name: "Other project".into(),
                first_owner_id: id(1),
            }
        )
        .await,
        Applied::Resource(Resource::Project(_))
    ));
    let object = |project, resource_kind, n| Object {
        collection: Collection::Permanent {
            project,
            resource_kind,
        },
        id: id(n),
    };
    let service = object(project, PermanentKind::Service, 701);
    let route = object(project, PermanentKind::Route, 702);
    let contender = object(project, PermanentKind::Route, 703);
    let extra = object(project, PermanentKind::Route, 704);
    let other_service = object(other_project, PermanentKind::Service, 701);
    let other_route = object(other_project, PermanentKind::Route, 702);
    let service_spec = PermanentConfig::Service(ServiceSpec {
        architecture: "aarch64".into(),
        replicas: 1,
        containers: vec![ServiceContainer {
            name: "web".into(),
            image: ImageRef { id: id(1) },
            resources: Resources {
                cpu_millicores: 100,
                ..Default::default()
            },
            ports: vec![ServicePort {
                name: "web".into(),
                port: 8080,
            }],
            health_check: None,
            restart_policy: RestartPolicy::Never,
            volumes: vec![],
            secrets: vec![],
            command: None,
            args: None,
        }],
    });
    let route_spec = |port| {
        PermanentConfig::Route(RouteSpec {
            listener: RouteListener::Tcp { port },
            backend: RouteBackend::Service {
                service_id: service.id,
                port: "web".into(),
            },
            audience: RouteAudience::Public,
        })
    };
    for (object, workload, seq) in [
        (service, service_spec.clone(), 603),
        (other_service, service_spec, 651),
        (other_route, route_spec(9000), 652),
        (route, route_spec(9000), 604),
        (contender, route_spec(9000), 605),
        (extra, route_spec(9001), 606),
    ] {
        assert!(matches!(
            send(
                store,
                at,
                owner,
                seq,
                None,
                Mutation::CreatePermanent {
                    object,
                    spec: Box::new(PermanentSpec {
                        schema_version: 1,
                        name: "test".into(),
                        workload
                    }),
                    manager: PermanentManager::Direct,
                }
            )
            .await,
            Applied::Resource(Resource::Permanent(_))
        ));
    }
    let status = |route| async move {
        let reply = read(
            store,
            at,
            owner,
            QueryKind::Ingress(IngressQuery::Publication { route }),
        )
        .await
        .unwrap()
        .value;
        let View::IngressStatus(value) = reply else {
            panic!("expected publication status")
        };
        value
    };
    assert_eq!(status(route).await.state, IngressState::Inert);
    let addr = "192.0.2.1".parse().unwrap();
    let publish = |route| Mutation::PublishIngress {
        route,
        route_generation: 1,
        binds: vec![IngressBind {
            node_id: node.node_id,
            addresses: vec![addr],
        }],
    };
    assert_eq!(
        send(store, at, owner, 607, None, publish(route)).await,
        Applied::Rejected(ErrorCode::Forbidden)
    );

    // The automatic project owner membership uses the owner's organisation membership ID.
    let View::Page(members) = read(
        store,
        at,
        owner,
        QueryKind::List {
            collection: Collection::ProjectMembers { project },
            after: None,
            limit: 1,
        },
    )
    .await
    .unwrap()
    .value
    else {
        panic!("expected membership list")
    };
    let Resource::ProjectMember(member) = &members.items[0] else {
        panic!("expected member")
    };
    let member = Object {
        collection: Collection::ProjectMembers { project },
        id: member.id,
    };
    let permission = |allowed| Mutation::SetIngressPermission { member, allowed };
    assert_eq!(
        send(store, at, owner, 608, None, permission(true)).await,
        Applied::Empty
    );
    assert_eq!(
        send(store, at, owner, 609, None, publish(route)).await,
        Applied::Rejected(ErrorCode::IngressPortNotDelegated)
    );
    let delegate = |ranges| Mutation::SetIngressDelegation { project, ranges };
    assert_eq!(
        send(
            store,
            at,
            operator,
            610,
            None,
            delegate(vec![IngressPortRange {
                first: 9000,
                last: 9001
            }])
        )
        .await,
        Applied::Empty
    );

    let allow = |addresses| Mutation::SetIngressAddresses {
        node_id: node.node_id,
        addresses,
    };
    for (seq, addr, error) in [
        (611, "0.0.0.0", ErrorCode::IngressWildcardAddress),
        (612, "127.0.0.1", ErrorCode::IngressLoopbackAddress),
        (613, "10.143.0.1", ErrorCode::IngressProjectAddress),
    ] {
        assert_eq!(
            send(
                store,
                at,
                operator,
                seq,
                None,
                allow(vec![addr.parse().unwrap()])
            )
            .await,
            Applied::Rejected(error)
        );
    }
    let mut mesh = [0; 16];
    mesh[0] = 0xfd;
    mesh[1..6].copy_from_slice(&Fingerprint::of(id(1).as_bytes()).bytes()[..5]);
    assert_eq!(
        send(
            store,
            at,
            operator,
            614,
            None,
            allow(vec![std::net::Ipv6Addr::from(mesh).into()])
        )
        .await,
        Applied::Rejected(ErrorCode::IngressMeshAddress)
    );
    assert_eq!(
        send(store, at, owner, 615, None, publish(route)).await,
        Applied::Rejected(ErrorCode::IngressAddressDenied)
    );
    assert_eq!(
        send(store, at, operator, 616, None, allow(vec![addr])).await,
        Applied::Empty
    );

    let unavailable = Mutation::PublishIngress {
        route,
        route_generation: 1,
        binds: vec![IngressBind {
            node_id: id(99),
            addresses: vec![addr],
        }],
    };
    assert_eq!(
        send(store, at, owner, 655, None, unavailable).await,
        Applied::Rejected(ErrorCode::IngressNodeUnavailable)
    );

    let before_platform = command(at, owner, 681, None, publish(route));
    assert_eq!(
        propose(store, before_platform.clone()).await,
        Applied::Rejected(ErrorCode::IngressPlatformUnavailable)
    );
    assert!(matches!(
        send(
            store,
            at,
            Actor::Node(node),
            682,
            None,
            Mutation::IssueIngressProjection {
                node,
                identity_revision: 0,
                observations: IngressObservations::default(),
                challenge_ack: None,
            }
        )
        .await,
        Applied::IngressProjection(_)
    ));
    assert_eq!(
        propose(store, before_platform).await,
        Applied::Rejected(ErrorCode::IngressPlatformUnavailable)
    );
    let addr_two = "192.0.2.2".parse().unwrap();
    assert_eq!(
        send(store, at, operator, 667, None, allow(vec![addr, addr_two])).await,
        Applied::Empty
    );
    let publish_operation = command(
        at,
        owner,
        617,
        None,
        Mutation::PublishIngress {
            route,
            route_generation: 1,
            binds: vec![IngressBind {
                node_id: node.node_id,
                addresses: vec![addr_two, addr],
            }],
        },
    );
    let result = propose(store, publish_operation.clone()).await;
    let Applied::IngressStatus(ref publication) = result else {
        panic!("expected accepted publication: {result:?}")
    };
    let generation = publication.claim_generation.unwrap();
    assert_eq!(publication.reason, IngressReason::ListenerPending);
    assert_eq!(propose(store, publish_operation.clone()).await, result);
    checkpoint(route).await;
    assert_eq!(
        send(
            store,
            at,
            Actor::Node(node),
            662,
            None,
            Mutation::ConfirmIngressWithdrawal {
                route,
                node,
                generation,
                identity_revision: Some(0)
            }
        )
        .await,
        Applied::Rejected(ErrorCode::IngressWithdrawalPending)
    );
    for (seq, mutation) in [
        (
            663,
            Mutation::EditPermanent {
                object: route,
                patch: serde_json::json!({"name":"changed"}),
                manager: PermanentManager::Direct,
            },
        ),
        (664, Mutation::DeletePermanent { object: route }),
    ] {
        assert_eq!(
            send(store, at, owner, seq, Some(1), mutation).await,
            Applied::Rejected(ErrorCode::IngressWithdrawalPending)
        );
    }
    assert_eq!(
        send(store, at, owner, 665, None, publish(route)).await,
        Applied::Rejected(ErrorCode::IngressAlreadyPublished)
    );
    assert_eq!(
        send(store, at, owner, 618, None, publish(contender)).await,
        Applied::Rejected(ErrorCode::IngressPortTaken)
    );
    let invitation = setup(at, 670);
    assert!(matches!(
        send(
            store,
            at,
            owner,
            670,
            None,
            Mutation::CreateOrganisationMember {
                organisation_id: org,
                member_id: id(2),
                role: OrganisationRole::Member,
                setup: invitation.clone(),
            }
        )
        .await,
        Applied::Resource(Resource::OrganisationMember(_))
    ));
    let publisher = sign_in(store, at, &invitation, 671).await;
    let project_member = Object {
        collection: Collection::ProjectMembers { project },
        id: id(2),
    };
    assert!(matches!(
        send(
            store,
            at,
            owner,
            673,
            None,
            Mutation::CreateProjectMember {
                project,
                member_id: project_member.id,
                organisation_member_id: id(2),
                role: ProjectRole::Member,
            }
        )
        .await,
        Applied::Resource(Resource::ProjectMember(_))
    ));
    assert_eq!(
        send(
            store,
            at,
            owner,
            674,
            None,
            Mutation::SetIngressPermission {
                member: project_member,
                allowed: true,
            }
        )
        .await,
        Applied::Empty
    );
    assert_eq!(
        send(store, at, publisher, 675, None, publish(contender)).await,
        Applied::Rejected(ErrorCode::IngressPortTaken)
    );
    for (seq, version, role) in [(676, 1, ProjectRole::Viewer), (677, 2, ProjectRole::Member)] {
        assert!(matches!(
            send(
                store,
                at,
                owner,
                seq,
                Some(version),
                Mutation::EditProjectMember {
                    project,
                    member_id: project_member.id,
                    role
                }
            )
            .await,
            Applied::Resource(Resource::ProjectMember(_))
        ));
    }
    assert_eq!(
        send(store, at, publisher, 678, None, publish(contender)).await,
        Applied::Rejected(ErrorCode::Forbidden)
    );

    let View::Page(members) = read(
        store,
        at,
        owner,
        QueryKind::List {
            collection: Collection::ProjectMembers {
                project: other_project,
            },
            after: None,
            limit: 1,
        },
    )
    .await
    .unwrap()
    .value
    else {
        panic!("expected membership list")
    };
    let Resource::ProjectMember(other_member) = &members.items[0] else {
        panic!("expected member")
    };
    let other_member = Object {
        collection: Collection::ProjectMembers {
            project: other_project,
        },
        id: other_member.id,
    };
    assert_eq!(
        send(
            store,
            at,
            owner,
            653,
            None,
            Mutation::SetIngressPermission {
                member: other_member,
                allowed: true
            }
        )
        .await,
        Applied::Empty
    );
    assert_eq!(
        send(
            store,
            at,
            operator,
            654,
            None,
            Mutation::SetIngressDelegation {
                project: other_project,
                ranges: vec![IngressPortRange {
                    first: 9000,
                    last: 9000
                }],
            }
        )
        .await,
        Applied::Empty
    );
    assert_eq!(
        send(store, at, owner, 656, None, publish(other_route)).await,
        Applied::Rejected(ErrorCode::IngressPortTaken)
    );
    assert_eq!(
        send(
            store,
            at,
            operator,
            666,
            None,
            Mutation::SetIngressLimits {
                limits: IngressLimits {
                    node_refreshes_per_five_seconds: MIN_INGRESS_REFRESHES_PER_FIVE_SECONDS - 1,
                    ..IngressLimits::default()
                },
            }
        )
        .await,
        Applied::Rejected(ErrorCode::IngressRefreshRateTooLow)
    );
    assert_eq!(
        send(
            store,
            at,
            operator,
            684,
            None,
            Mutation::SetIngressLimits {
                limits: IngressLimits {
                    node_listeners: MAX_INGRESS_LISTENERS_PER_NODE,
                    node_refreshes_per_five_seconds: MIN_INGRESS_REFRESHES_PER_FIVE_SECONDS,
                    ..IngressLimits::default()
                }
            },
        )
        .await,
        Applied::Empty
    );
    for (seq, idle) in [(679, 0), (680, MAX_INGRESS_IDLE_SECONDS + 1)] {
        assert_eq!(
            send(
                store,
                at,
                operator,
                seq,
                None,
                Mutation::SetIngressLimits {
                    limits: IngressLimits {
                        connection_idle_seconds: idle,
                        ..IngressLimits::default()
                    },
                }
            )
            .await,
            Applied::Rejected(ErrorCode::IngressInvalid)
        );
    }
    let caps = |project_routes, node_listeners| Mutation::SetIngressLimits {
        limits: IngressLimits {
            project_routes,
            node_listeners,
            ..IngressLimits::default()
        },
    };
    assert_eq!(
        send(store, at, operator, 619, None, caps(1, 64)).await,
        Applied::Empty
    );
    assert_eq!(
        send(store, at, owner, 620, None, publish(extra)).await,
        Applied::Rejected(ErrorCode::IngressRouteLimit)
    );
    assert_eq!(
        send(store, at, operator, 621, None, caps(16, 1)).await,
        Applied::Empty
    );
    assert_eq!(
        send(store, at, owner, 622, None, publish(extra)).await,
        Applied::Rejected(ErrorCode::IngressListenerLimit)
    );

    assert_eq!(
        send(store, at, operator, 657, None, caps(0, 1)).await,
        Applied::Rejected(ErrorCode::IngressInvalid)
    );

    let View::Resource(Resource::Permanent(shown)) =
        read(store, at, owner, QueryKind::Get(Subject::Object(service)))
            .await
            .unwrap()
            .value
    else {
        panic!("expected service")
    };
    assert_eq!(shown.ingress_routes, vec![publication.clone()]);
    assert_eq!(
        send(store, at, owner, 623, None, permission(false)).await,
        Applied::Empty
    );
    assert_eq!(
        propose(store, publish_operation).await,
        Applied::Rejected(ErrorCode::Forbidden)
    );

    assert_eq!(
        send(
            store,
            at,
            owner,
            624,
            Some(generation + 1),
            Mutation::WithdrawIngress { route }
        )
        .await,
        Applied::Rejected(ErrorCode::VersionConflict)
    );
    assert_eq!(
        send(
            store,
            at,
            owner,
            625,
            Some(generation),
            Mutation::WithdrawIngress { route }
        )
        .await,
        Applied::Empty
    );
    assert_eq!(status(route).await.state, IngressState::Withdrawing);
    let confirm = |node, generation| Mutation::ConfirmIngressWithdrawal {
        route,
        node,
        identity_revision: Some(0),
        generation,
    };
    assert_eq!(
        send(
            store,
            at,
            Actor::Internal,
            626,
            None,
            Mutation::ConfirmIngressWithdrawal {
                route,
                node,
                identity_revision: None,
                generation
            }
        )
        .await,
        Applied::Rejected(ErrorCode::IngressWithdrawalPending)
    );
    assert_eq!(
        send(
            store,
            at,
            Actor::Node(node),
            627,
            None,
            confirm(node, generation + 1)
        )
        .await,
        Applied::Rejected(ErrorCode::IngressClaimStale)
    );
    assert_eq!(
        send(
            store,
            at,
            Actor::Node(NodeActor {
                incarnation: 2,
                ..node
            }),
            628,
            None,
            confirm(node, generation)
        )
        .await,
        Applied::Rejected(ErrorCode::Forbidden)
    );
    assert_eq!(
        send(store, at, owner, 629, None, permission(true)).await,
        Applied::Empty
    );
    assert_eq!(
        send(store, at, owner, 683, None, publish(route)).await,
        Applied::Rejected(ErrorCode::IngressWithdrawalPending)
    );
    assert_eq!(
        send(store, at, owner, 630, None, publish(contender)).await,
        Applied::Rejected(ErrorCode::IngressPortTaken)
    );
    let ack = command(at, Actor::Node(node), 631, None, confirm(node, generation));
    assert_eq!(propose(store, ack.clone()).await, Applied::Empty);
    assert_eq!(propose(store, ack).await, Applied::Empty);
    assert_eq!(status(route).await.state, IngressState::Inert);
    // The port is freed across the installation, independently of local slice cleanup.
    assert!(matches!(
        send(store, at, owner, 658, None, publish(other_route)).await,
        Applied::IngressStatus(_)
    ));
    assert_eq!(
        send(store, at, operator, 659, None, allow(Vec::new())).await,
        Applied::Empty
    );
    assert_eq!(
        status(other_route).await.reason,
        IngressReason::BindAddressRevoked
    );
    assert_eq!(
        send(store, at, operator, 660, None, allow(vec![addr])).await,
        Applied::Empty
    );
    assert_eq!(status(other_route).await.state, IngressState::Withdrawing);
    assert_eq!(
        send(
            store,
            at,
            Actor::Node(node),
            661,
            None,
            Mutation::ConfirmIngressWithdrawal {
                route: other_route,
                node,
                identity_revision: Some(0),
                generation: status(other_route).await.claim_generation.unwrap(),
            }
        )
        .await,
        Applied::Empty
    );

    // Empty project slices still hold their addresses until network cleanup.
    assert_eq!(
        send(store, at, owner, 632, None, publish(contender)).await,
        Applied::Rejected(ErrorCode::ProjectNetworkCleanupPending)
    );
}
