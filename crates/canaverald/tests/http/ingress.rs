use super::*;

pub(super) const ADDRESS: &str = "192.0.2.1";

pub(super) async fn initialise_linux(store: &MemoryStore) -> String {
    let setup = credential(CredentialKind::Setup);
    let at = time();
    proposal(
        store,
        Actor::Internal,
        Mutation::Initialise {
            installation_id: id(1),
            node_id: canaverald::NodeIdentity::TRANSIENT_NODE_ID,
            installation_name: "Canaveral".into(),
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
            operator_setup: grant(1, &setup, at + 1800),
        },
        None,
        at,
    )
    .await;
    setup
}

pub(super) fn actor_route(actor: &str) -> Uuid {
    id(match actor {
        "member" => 996,
        "multi_org_member" => 997,
        _ => 995,
    })
}

pub(super) fn publish_body(node: Uuid) -> Value {
    json!({ "routeGeneration": 1, "binds": [{ "nodeId": node, "addresses": [ADDRESS] }] })
}

fn object(project: ProjectScope, resource_kind: PermanentKind, id: Uuid) -> Object {
    Object {
        collection: Collection::Permanent {
            project,
            resource_kind,
        },
        id,
    }
}

fn member(project: ProjectScope, id: Uuid) -> Object {
    Object {
        collection: Collection::ProjectMembers { project },
        id,
    }
}

pub(super) async fn seed(f: &Fixture, withdraw: bool) {
    seed_routes(f, withdraw, false).await;
}

pub(super) async fn seed_hostnames(f: &Fixture, claim: bool) {
    seed_routes(f, false, true).await;
    proposal(
        &f.s,
        f.operator,
        Mutation::SetSharedWebListeners {
            node_id: f.node,
            listeners: SharedWebListeners {
                addresses: vec![ADDRESS.parse().unwrap()],
                ports: vec![80, 443],
            },
        },
        None,
        time(),
    )
    .await;
    if claim {
        let owner = session_actor(f.auth("project_owner"));
        for number in [995, 996, 997] {
            proposal(
                &f.s,
                owner,
                Mutation::ClaimHostname {
                    route: object(f.project, PermanentKind::Route, id(number)),
                    route_generation: 1,
                    nodes: vec![f.node],
                },
                None,
                time(),
            )
            .await;
        }
    }
}

async fn seed_routes(f: &Fixture, withdraw: bool, https: bool) {
    let owner = session_actor(f.auth("project_owner"));
    let View::Resource(Resource::Node(host)) =
        f.s.read(Query {
            actor: Actor::Internal,
            at: time(),
            kind: QueryKind::LocalNode { node_id: f.node },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("missing local node")
    };
    let node = NodeActor {
        node_id: host.id,
        incarnation: host.cluster.incarnation,
    };
    let mut roles = host.cluster.roles.clone();
    roles.host.insert(HostRole::Ingress);
    proposal(
        &f.s,
        f.operator,
        Mutation::ConfigureNode {
            node,
            roles: Some(roles),
            name: None,
            budgets: None,
            tenancy: None,
        },
        Some(host.version),
        time(),
    )
    .await;
    proposal(
        &f.s,
        Actor::Node(node),
        Mutation::IssueIngressProjection {
            node,
            identity_revision: host.cluster.identity.revision,
            observations: IngressObservations::default(),
            challenge_ack: None,
        },
        None,
        time(),
    )
    .await;
    let address = ADDRESS.parse().unwrap();
    for mutation in [
        Mutation::SetIngressAddresses {
            node_id: f.node,
            addresses: vec![address],
        },
        Mutation::SetIngressDelegation {
            project: f.project,
            ranges: vec![IngressPortRange {
                first: 9000,
                last: 9100,
            }],
        },
    ] {
        proposal(&f.s, f.operator, mutation, None, time()).await;
    }
    for id in [52, 53, 55] {
        proposal(
            &f.s,
            owner,
            Mutation::SetIngressPermission {
                member: member(f.project, super::id(id)),
                allowed: true,
            },
            None,
            time(),
        )
        .await;
    }
    let service = object(f.project, PermanentKind::Service, id(991));
    proposal(
        &f.s,
        owner,
        Mutation::CreatePermanent {
            object: service,
            spec: Box::new(permanent_spec(PermanentKind::Service)),
            manager: PermanentManager::Direct,
        },
        None,
        time(),
    )
    .await;
    for (number, port) in [(995, 9000), (996, 9001), (997, 9002)] {
        let route = object(f.project, PermanentKind::Route, id(number));
        let mut spec = permanent_spec(PermanentKind::Route);
        spec.workload = PermanentConfig::Route(RouteSpec {
            listener: if https {
                RouteListener::Https {
                    hostname: format!("app-{number}.example.com"),
                }
            } else {
                RouteListener::Tcp { port }
            },
            backend: RouteBackend::Service {
                service_id: service.id,
                port: "http".into(),
            },
            audience: RouteAudience::Public,
        });
        proposal(
            &f.s,
            owner,
            Mutation::CreatePermanent {
                object: route,
                spec: Box::new(spec),
                manager: PermanentManager::Direct,
            },
            None,
            time(),
        )
        .await;
    }
    if withdraw {
        proposal(
            &f.s,
            owner,
            Mutation::PublishIngress {
                route: object(f.project, PermanentKind::Route, id(995)),
                route_generation: 1,
                binds: vec![IngressBind {
                    node_id: f.node,
                    addresses: vec![address],
                }],
            },
            None,
            time(),
        )
        .await;
    }
}

#[tokio::test]
async fn publication_rechecks_permission_before_replay() {
    let f = Fixture::build_with_ingress(true).await;
    seed(&f, false).await;
    let server = f.serve().await;
    let owner = f.auth("project_owner");
    let member = f.auth("member");
    let base = format!("/organisations/{}/projects/{}", f.org, f.project.project_id);
    let permission = format!("{base}/members/{}/ingress-permission", id(53));
    let route = format!("{base}/routes/{}/publication", actor_route("member"));
    let request = publish_body(f.node);
    let operation = Uuid::new_v4();
    let accepted = server
        .send_id(
            Method::PUT,
            &route,
            member,
            Some(request.clone()),
            None,
            operation,
        )
        .await;
    accepted.assert_status(200);
    assert_eq!(accepted.json()["reason"], "listener_pending");
    let replayed = server
        .send_id(
            Method::PUT,
            &route,
            member,
            Some(request.clone()),
            None,
            operation,
        )
        .await;
    assert_eq!(replayed.bytes, accepted.bytes);
    assert_eq!(replayed.headers["etag"], accepted.headers["etag"]);

    server
        .send(
            Method::PUT,
            &permission,
            owner,
            Some(json!({"allowed":false})),
            None,
        )
        .await
        .assert_status(204);
    server
        .send_id(Method::PUT, &route, member, Some(request), None, operation)
        .await
        .code(ErrorCode::Forbidden);
    let service = server
        .send(
            Method::GET,
            &format!("{base}/services/{}", id(991)),
            owner,
            None,
            None,
        )
        .await;
    service.assert_status(200);
    assert_eq!(service.json()["ingressRoutes"][0], accepted.json());
    server
        .send(Method::DELETE, &route, owner, None, None)
        .await
        .code(ErrorCode::PreconditionRequired);
    server
        .send(Method::DELETE, &route, owner, None, Some(1))
        .await
        .assert_status(204);
    let held = server.send(Method::GET, &route, member, None, None).await;
    held.assert_status(200);
    assert_eq!(held.json()["reason"], "withdrawal_pending");
    server.stop().await;
}
