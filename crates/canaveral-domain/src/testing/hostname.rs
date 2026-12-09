use super::*;

pub async fn hostname_conformance(
    store: &impl Store,
    at: Timestamp,
    checkpoint: impl AsyncFn(Object, bool),
) {
    let setup = setup(at, 501);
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
            operator_setup: setup.clone(),
        },
    )
    .await
    else {
        panic!("missing local control node")
    };

    let operator = sign_in(store, at, &setup, 3).await;
    let (project_a, owner_a) = hostname_project_fixture(store, at, operator, 501, 700).await;
    let (project_b, owner_b) = hostname_project_fixture(store, at, operator, 511, 710).await;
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
                tenancy: None
            },
        )
        .await,
        Applied::Resource(Resource::Node(_))
    ));

    let object = |project, resource_kind, n| Object {
        collection: Collection::Permanent {
            project,
            resource_kind,
        },
        id: id(n),
    };
    let route_a = object(project_a, PermanentKind::Route, 702);
    let route_b = object(project_b, PermanentKind::Route, 702);
    let extra = object(project_a, PermanentKind::Route, 703);
    let tcp = object(project_a, PermanentKind::Route, 704);
    let tcp_other = object(project_a, PermanentKind::Route, 705);
    let claim = |route| Mutation::ClaimHostname {
        route,
        route_generation: 1,
        nodes: vec![node.node_id],
    };
    let addr = "192.0.2.1".parse().unwrap();
    let reserve = |ports: Vec<u16>| Mutation::SetSharedWebListeners {
        node_id: node.node_id,
        listeners: SharedWebListeners {
            addresses: if ports.is_empty() { vec![] } else { vec![addr] },
            ports,
        },
    };
    let proposed = |actor, seq, mutation| send(store, at, actor, seq, None, mutation);
    let rejected = Applied::Rejected;
    assert_eq!(
        proposed(owner_a, 720, claim(route_a)).await,
        rejected(ErrorCode::SharedWebListenerRequired)
    );
    assert_eq!(
        proposed(owner_a, 721, reserve(vec![80, 443])).await,
        rejected(ErrorCode::NotFound)
    );
    assert_eq!(
        proposed(operator, 722, reserve(vec![80, 443])).await,
        rejected(ErrorCode::IngressAddressDenied)
    );
    assert_eq!(
        proposed(
            operator,
            723,
            Mutation::SetIngressAddresses {
                node_id: node.node_id,
                addresses: vec![addr]
            }
        )
        .await,
        Applied::Empty
    );
    assert_eq!(
        proposed(
            operator,
            724,
            Mutation::SetIngressDelegation {
                project: project_a,
                ranges: vec![
                    IngressPortRange {
                        first: 443,
                        last: 443
                    },
                    IngressPortRange {
                        first: 9000,
                        last: 9000
                    }
                ],
            }
        )
        .await,
        Applied::Empty
    );
    let publish = |route| Mutation::PublishIngress {
        route,
        route_generation: 1,
        binds: vec![IngressBind {
            node_id: node.node_id,
            addresses: vec![addr],
        }],
    };
    assert!(matches!(
        proposed(
            Actor::Node(node),
            725,
            Mutation::IssueIngressProjection {
                node,
                identity_revision: 0,
                observations: Default::default(),
                challenge_ack: None,
            }
        )
        .await,
        Applied::IngressProjection(_)
    ));
    let Applied::IngressStatus(published) = proposed(owner_a, 726, publish(tcp)).await else {
        panic!("expected TCP claim")
    };
    assert_eq!(
        proposed(operator, 727, reserve(vec![80, 443])).await,
        rejected(ErrorCode::IngressPortTaken)
    );
    let tcp_generation = published.claim_generation.unwrap();
    assert_eq!(
        send(
            store,
            at,
            owner_a,
            728,
            Some(tcp_generation),
            Mutation::WithdrawIngress { route: tcp }
        )
        .await,
        Applied::Empty
    );
    assert_eq!(
        proposed(
            Actor::Node(node),
            729,
            Mutation::ConfirmIngressWithdrawal {
                route: tcp,
                generation: tcp_generation,
                node,
                identity_revision: Some(0),
            }
        )
        .await,
        Applied::Empty
    );
    assert_eq!(
        proposed(operator, 730, reserve(vec![80, 443])).await,
        Applied::Empty
    );
    assert_eq!(
        proposed(owner_a, 731, publish(tcp)).await,
        rejected(ErrorCode::IngressPortTaken)
    );
    let http_projection = |sequence| {
        proposed(
            Actor::Node(node),
            sequence,
            Mutation::IssueIngressProjection {
                node,
                identity_revision: 0,
                observations: Default::default(),
                challenge_ack: None,
            },
        )
    };
    let Applied::IngressProjection(empty_http) = http_projection(790).await else {
        panic!("expected projection with shared listener reservations");
    };
    assert!(empty_http.hostname_http.is_empty());

    let set_limits =
        |project_hostnames,
         hostname_connections_per_node,
         project_orders_per_day,
         installation_orders_per_day| Mutation::SetHostnameLimits {
            limits: HostnameLimits {
                project_hostnames,
                hostname_connections_per_node,
                project_orders_per_day,
                installation_orders_per_day,
            },
        };
    assert_eq!(
        proposed(operator, 732, set_limits(1, 2000, 1, 1)).await,
        rejected(ErrorCode::HostnameConnectionLimit)
    );
    assert_eq!(
        proposed(operator, 733, set_limits(0, 256, 1, 1)).await,
        rejected(ErrorCode::HostnameInvalid)
    );
    assert_eq!(
        proposed(operator, 734, set_limits(1, 256, 1, 1)).await,
        Applied::Empty
    );
    let first = command(at, owner_a, 735, None, claim(route_a));
    let pending = propose(store, first.clone()).await;
    let Applied::HostnameStatus(ref pending_a) = pending else {
        panic!("expected pending claim")
    };
    assert_eq!(pending_a.state, HostnameState::Pending);
    assert_eq!(pending_a.hostname, "app.example.com");
    assert_eq!(propose(store, first.clone()).await, pending);
    assert_eq!(
        proposed(owner_a, 736, claim(route_a)).await,
        rejected(ErrorCode::HostnameAlreadyClaimed)
    );
    assert_eq!(
        proposed(owner_a, 737, claim(extra)).await,
        rejected(ErrorCode::HostnameLimit)
    );
    for route in [route_a, object(project_a, PermanentKind::Route, 999)] {
        assert_eq!(
            read(
                store,
                at,
                owner_b,
                QueryKind::Hostname(HostnameQuery::Status { route })
            )
            .await,
            Err(ErrorCode::NotFound)
        );
    }
    let Applied::HostnameStatus(pending_b) = proposed(owner_b, 738, claim(route_b)).await else {
        panic!("pending names do not reserve exclusivity")
    };
    assert!(pending_a.generation < pending_b.generation);
    assert_ne!(pending_a.txt_value, pending_b.txt_value);
    assert_eq!(
        proposed(operator, 739, reserve(vec![])).await,
        Applied::Empty
    );
    assert_eq!(
        proposed(operator, 768, reserve(vec![80, 443])).await,
        Applied::Empty
    );
    assert_eq!(
        proposed(
            operator,
            740,
            Mutation::SetIngressLimits {
                limits: IngressLimits {
                    project_routes: 1,
                    ..IngressLimits::default()
                }
            }
        )
        .await,
        Applied::Empty
    );
    assert_eq!(
        proposed(owner_a, 741, publish(tcp_other)).await,
        rejected(ErrorCode::IngressRouteLimit)
    );
    assert_eq!(
        proposed(operator, 742, set_limits(16, 256, 1, 1)).await,
        Applied::Empty
    );
    assert_eq!(
        proposed(owner_a, 743, claim(extra)).await,
        rejected(ErrorCode::IngressRouteLimit)
    );

    let matched = |route, generation, observed_at, ownership_epoch| Mutation::VerifyHostname {
        route,
        ownership_epoch,
        verification: Some(HostnameVerification {
            generation,
            observed_at,
            verifier: node,
            result: HostnameProofResult::Matched,
        }),
    };
    let generation = pending_a.generation;
    let proof_at = at + HOSTNAME_PROOF_MAX_AGE + 1;
    tick_to(store, proof_at).await;
    assert_eq!(
        send(
            store,
            at + 31,
            owner_a,
            744,
            Some(generation),
            matched(route_a, generation, at, 0)
        )
        .await,
        rejected(ErrorCode::HostnameProofStale)
    );
    assert_eq!(
        send(
            store,
            at,
            owner_a,
            745,
            Some(generation),
            matched(route_a, generation - 1, proof_at, 0)
        )
        .await,
        rejected(ErrorCode::HostnameProofStale)
    );
    let exact = command(
        at,
        owner_a,
        746,
        Some(generation),
        matched(route_a, generation, proof_at, 0),
    );
    let verified = propose(store, exact.clone()).await;
    assert!(
        matches!(&verified, Applied::HostnameStatus(status) if status.state == HostnameState::Verified)
    );
    assert_eq!(propose(store, exact).await, verified);
    assert_eq!(
        send(
            store,
            at,
            owner_a,
            775,
            Some(generation),
            matched(route_a, generation, proof_at - 1, 0)
        )
        .await,
        rejected(ErrorCode::HostnameProofStale)
    );
    assert_eq!(propose(store, first).await, pending);
    let verify_b = |seq| {
        send(
            store,
            at,
            owner_b,
            seq,
            Some(pending_b.generation),
            matched(route_b, pending_b.generation, proof_at, 0),
        )
    };
    let Applied::HostnameStatus(lost) = verify_b(747).await else {
        panic!("expected committed contention result")
    };
    assert_eq!(lost.state, HostnameState::Pending);
    assert_eq!(
        lost.verification.unwrap().result,
        HostnameProofResult::HostnameUnavailable
    );

    let order = |route, generation, attempt| Mutation::BeginHostnameOrder {
        route,
        generation,
        attempt_id: id(attempt),
    };
    let finish = |route, generation, attempt| Mutation::FinishHostnameOrder {
        route,
        generation,
        attempt_id: id(attempt),
    };
    assert_eq!(
        proposed(operator, 780, reserve(vec![443])).await,
        Applied::Empty
    );
    let Applied::IngressProjection(tls_only) = http_projection(791).await else {
        panic!("expected projection with TLS-only reservation");
    };
    assert!(tls_only.hostname_http.is_empty());
    assert_eq!(
        proposed(Actor::Internal, 781, order(route_a, generation, 1)).await,
        rejected(ErrorCode::SharedWebListenerRequired)
    );
    assert_eq!(
        proposed(operator, 782, reserve(vec![80, 443])).await,
        Applied::Empty
    );
    let Applied::IngressProjection(http) = http_projection(792).await else {
        panic!("expected shared HTTP serving grant");
    };
    assert_eq!(
        http.hostname_http,
        [HostnameHttpGrant {
            listener: IngressRetirement {
                route: route_a,
                generation
            },
            hostname: "app.example.com".into(),
            addresses: vec![addr],
        }]
    );
    assert!(http.hostname_challenges.is_empty());
    assert_eq!(
        proposed(Actor::Internal, 748, order(route_a, generation, 1)).await,
        Applied::Empty
    );
    assert!(read(
        store,
        at,
        owner_a,
        QueryKind::Hostname(HostnameQuery::Order { route: route_a })
    )
    .await
    .is_err());
    let View::HostnameOrder {
        order: current_order,
        ..
    } = read(
        store,
        at,
        Actor::Internal,
        QueryKind::Hostname(HostnameQuery::Order { route: route_a }),
    )
    .await
    .unwrap()
    .value
    else {
        panic!("expected internal order view");
    };
    assert_eq!(current_order.unwrap().state, HostnameOrderState::ProofFresh);
    assert_eq!(
        proposed(Actor::Internal, 749, order(route_a, generation, 2)).await,
        rejected(ErrorCode::HostnameOrderPending)
    );
    assert_eq!(
        proposed(Actor::Internal, 750, finish(route_a, generation, 1)).await,
        Applied::Empty
    );
    assert_eq!(
        proposed(Actor::Internal, 751, order(route_a, generation, 2)).await,
        rejected(ErrorCode::HostnameProofStale)
    );
    assert!(matches!(
        proposed(
            Actor::Internal,
            752,
            Mutation::RefreshHostnameProof {
                route: route_a,
                verification: HostnameVerification {
                    generation,
                    observed_at: proof_at,
                    verifier: node,
                    result: HostnameProofResult::Matched
                },
                ownership_epoch: 0,
            }
        )
        .await,
        Applied::HostnameStatus(_)
    ));
    assert_eq!(
        proposed(Actor::Internal, 753, order(route_a, generation, 2)).await,
        rejected(ErrorCode::HostnameProjectOrderLimit)
    );

    tick_to(store, proof_at + 1).await;
    assert_eq!(
        proposed(
            Actor::Internal,
            754,
            Mutation::AuthorizeHostnameServing {
                route: route_a,
                generation,
                node,
                deadline: proof_at + 10,
            }
        )
        .await,
        Applied::Empty
    );
    let observe = |node, generation, identity_revision, withdrawn| Mutation::ObserveHostnameNode {
        route: route_a,
        node,
        generation,
        identity_revision,
        withdrawn,
    };
    assert_eq!(
        proposed(
            Actor::Node(node),
            755,
            observe(node, generation, Some(0), false)
        )
        .await,
        Applied::Empty
    );
    let status = |actor, route| async move {
        let View::HostnameStatus(status) = read(
            store,
            at,
            actor,
            QueryKind::Hostname(HostnameQuery::Status { route }),
        )
        .await
        .unwrap()
        .value
        else {
            panic!("expected hostname status")
        };
        status
    };
    assert_eq!(status(owner_a, route_a).await.state, HostnameState::Active);
    assert_eq!(
        proposed(operator, 769, reserve(vec![])).await,
        rejected(ErrorCode::SharedWebListenerInUse)
    );
    checkpoint(route_a, false).await;
    assert_eq!(
        send(
            store,
            at,
            owner_a,
            756,
            Some(generation),
            Mutation::WithdrawHostname { route: route_a }
        )
        .await,
        Applied::Empty
    );
    assert_eq!(
        status(owner_a, route_a).await.state,
        HostnameState::Withdrawing
    );
    let Applied::IngressProjection(withdrawal) = http_projection(793).await else {
        panic!("expected shared HTTP withdrawal");
    };
    assert!(withdrawal.hostname_http.is_empty());
    assert!(withdrawal.withdrawals.contains(&IngressRetirement {
        route: route_a,
        generation
    }));
    assert_eq!(
        proposed(Actor::Internal, 757, observe(node, generation, None, true)).await,
        rejected(ErrorCode::IngressWithdrawalPending)
    );
    assert_eq!(
        proposed(
            Actor::Node(node),
            758,
            observe(node, generation - 1, Some(0), true)
        )
        .await,
        rejected(ErrorCode::IngressClaimStale)
    );
    assert_eq!(
        verify_b(759).await,
        rejected(ErrorCode::HostnameVerificationLimited)
    );
    let ack = command(
        at,
        Actor::Node(node),
        760,
        None,
        Mutation::ConfirmIngressWithdrawal {
            route: route_a,
            node,
            generation,
            identity_revision: Some(0),
        },
    );
    assert_eq!(propose(store, ack.clone()).await, Applied::Empty);
    assert_eq!(propose(store, ack).await, Applied::Empty);
    assert_eq!(
        status(owner_a, route_a).await.state,
        HostnameState::Released
    );
    let Applied::IngressProjection(released) = http_projection(794).await else {
        panic!("expected projection after release");
    };
    assert!(released.hostname_http.is_empty());
    assert!(!released.withdrawals.contains(&IngressRetirement {
        route: route_a,
        generation
    }));
    assert_eq!(
        proposed(
            Actor::Internal,
            761,
            order(route_b, pending_b.generation, 1)
        )
        .await,
        rejected(ErrorCode::HostnameProofStale)
    );
    checkpoint(route_a, true).await;
    assert_eq!(verify_b(762).await, rejected(ErrorCode::HostnameProofStale));
    let transferred_at = proof_at + 1 + HOSTNAME_PROOF_MAX_AGE + 1;
    tick_to(store, transferred_at).await;
    let View::HostnameChallenge {
        ownership_epoch, ..
    } = read(
        store,
        at,
        owner_b,
        QueryKind::Hostname(HostnameQuery::Verification {
            route: route_b,
            operation_id: None,
        }),
    )
    .await
    .unwrap()
    .value
    else {
        panic!("expected verification challenge")
    };
    assert_eq!(ownership_epoch, 0);
    assert_eq!(verify_b(774).await, rejected(ErrorCode::HostnameProofStale));
    assert!(
        matches!(send(store, at, owner_b, 767, Some(pending_b.generation),
        matched(route_b, pending_b.generation, transferred_at, 0)).await,
        Applied::HostnameStatus(status) if status.state == HostnameState::Verified)
    );

    assert_eq!(
        proposed(
            Actor::Internal,
            763,
            order(route_b, pending_b.generation, 1)
        )
        .await,
        rejected(ErrorCode::HostnameInstallationOrderLimit)
    );
    assert_eq!(
        proposed(operator, 770, set_limits(16, 256, 1, 2)).await,
        Applied::Empty
    );
    assert_eq!(
        proposed(
            Actor::Internal,
            771,
            order(route_b, pending_b.generation, 1)
        )
        .await,
        Applied::Empty
    );
    assert_eq!(
        send(
            store,
            at,
            owner_b,
            772,
            Some(pending_b.generation),
            Mutation::WithdrawHostname { route: route_b }
        )
        .await,
        Applied::Empty
    );
    assert_eq!(
        status(owner_b, route_b).await.state,
        HostnameState::Withdrawing
    );
    assert_eq!(
        proposed(
            Actor::Internal,
            773,
            finish(route_b, pending_b.generation, 1)
        )
        .await,
        Applied::Empty
    );
    assert_eq!(
        status(owner_b, route_b).await.state,
        HostnameState::Released
    );
}

#[doc(hidden)]
pub async fn hostname_project_fixture(
    store: &impl Store,
    at: Timestamp,
    operator: Actor,
    organisation_sequence: u128,
    next: u128,
) -> (ProjectScope, Actor) {
    let (org, owner) = create_org(store, at, operator, organisation_sequence).await;
    let project = project(org);
    let object = |project, resource_kind, n| Object {
        collection: Collection::Permanent {
            project,
            resource_kind,
        },
        id: id(n),
    };
    assert!(matches!(
        send(
            store,
            at,
            owner,
            next,
            None,
            Mutation::CreateProject {
                project,
                name: "Published services".into(),
                first_owner_id: id(1)
            },
        )
        .await,
        Applied::Resource(Resource::Project(_))
    ));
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
        panic!("missing project owner membership")
    };
    let Resource::ProjectMember(member) = &members.items[0] else {
        panic!("expected project owner")
    };
    assert_eq!(
        send(
            store,
            at,
            owner,
            next + 1,
            None,
            Mutation::SetIngressPermission {
                member: Object {
                    collection: Collection::ProjectMembers { project },
                    id: member.id
                },
                allowed: true,
            },
        )
        .await,
        Applied::Empty
    );
    let service = object(project, PermanentKind::Service, 701);
    let backend = RouteBackend::Service {
        service_id: service.id,
        port: "http".into(),
    };
    for (i, (object, workload)) in [
        (
            service,
            PermanentConfig::Service(ServiceSpec {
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
                        name: "http".into(),
                        port: 8080,
                    }],
                    health_check: None,
                    restart_policy: RestartPolicy::Never,
                    volumes: vec![],
                    secrets: vec![],
                    command: None,
                    args: None,
                }],
            }),
        ),
        (
            object(project, PermanentKind::Route, 702),
            PermanentConfig::Route(RouteSpec {
                listener: RouteListener::Https {
                    hostname: "App.Example.COM.".into(),
                },
                backend: backend.clone(),
                audience: RouteAudience::Public,
            }),
        ),
        (
            object(project, PermanentKind::Route, 703),
            PermanentConfig::Route(RouteSpec {
                listener: RouteListener::Https {
                    hostname: "extra.example.com".into(),
                },
                backend: backend.clone(),
                audience: RouteAudience::Public,
            }),
        ),
        (
            object(project, PermanentKind::Route, 704),
            PermanentConfig::Route(RouteSpec {
                listener: RouteListener::Tcp { port: 443 },
                backend: backend.clone(),
                audience: RouteAudience::Public,
            }),
        ),
        (
            object(project, PermanentKind::Route, 705),
            PermanentConfig::Route(RouteSpec {
                listener: RouteListener::Tcp { port: 9000 },
                backend,
                audience: RouteAudience::Public,
            }),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(matches!(
            send(
                store,
                at,
                owner,
                next + 2 + i as u128,
                None,
                Mutation::CreatePermanent {
                    object,
                    spec: Box::new(PermanentSpec {
                        schema_version: 1,
                        name: "test".into(),
                        workload
                    }),
                    manager: PermanentManager::Direct,
                },
            )
            .await,
            Applied::Resource(Resource::Permanent(_))
        ));
    }
    (project, owner)
}
