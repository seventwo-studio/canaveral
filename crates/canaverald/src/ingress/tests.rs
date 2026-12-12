use super::*;
use tokio::io::AsyncReadExt;

struct ManualClock {
    boot: Uuid,
    time: AtomicU64,
}

impl Clock for ManualClock {
    fn sample(&self) -> Option<(Uuid, u64)> {
        Some((self.boot, self.time.load(Ordering::Relaxed)))
    }
}

struct TestConnector;

impl Connector for TestConnector {
    fn connect<'a>(
        &'a self,
        _: &'a IngressPublication,
        backend: IngressBackend,
    ) -> Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send + 'a>> {
        Box::pin(TcpStream::connect((backend.address, backend.port)))
    }
}

const BEGIN: u64 = 10_000_000_000;
const LIMIT: Duration = Duration::from_secs(2);

fn fixture(
    port: u16,
) -> (
    NodeActor,
    Object,
    Arc<ManualClock>,
    Horizon,
    IngressProjection,
) {
    let node = NodeActor {
        node_id: Uuid::from_u128(1),
        incarnation: 2,
    };
    let route = Object {
        collection: Collection::Permanent {
            project: ProjectScope {
                organisation_id: Uuid::from_u128(2),
                project_id: Uuid::from_u128(3),
            },
            resource_kind: PermanentKind::Route,
        },
        id: Uuid::from_u128(4),
    };
    let clock = Arc::new(ManualClock {
        boot: Uuid::from_u128(5),
        time: AtomicU64::new(BEGIN),
    });
    let horizon = Horizon {
        boot: clock.boot,
        sent_nanos: BEGIN,
        lease_deadline_nanos: BEGIN + 1_000_000_000,
    };
    let projection = IngressProjection {
        version: INGRESS_PROJECTION_VERSION,
        node,
        revision: 1,
        clock: 10,
        grant_deadline: 45,
        limits: Default::default(),
        withdrawals: Vec::new(),
        hostname_challenges: Vec::new(),
        hostname_http: Vec::new(),
        hostname_https: Vec::new(),
        preparations: Vec::new(),
        publications: vec![IngressPublication {
            route,
            generation: 1,
            port,
            addresses: vec!["127.0.0.1".parse().unwrap()],
            assignment_id: Uuid::from_u128(6),
            source: "127.0.0.1".parse().unwrap(),
            source_slice_generation: 1,
            project_connections: 2,
            backends: vec![IngressBackend {
                permit: 1,
                node,
                slice_generation: 1,
                slice_base: "10.128.0.0".parse().unwrap(),
                address: "127.0.0.1".parse().unwrap(),
                port: 9000,
                valid_until: 14,
            }],
        }],
    };
    (node, route, clock, horizon, projection)
}

#[test]
fn ingress_policy_rejects_stale_or_foreign_projection_and_uses_earliest_deadline() {
    let (node, route, clock, horizon, projection) = fixture(9001);
    let policy = Policy::validated(node, clock.as_ref(), horizon, &projection).unwrap();
    let key = StreamKey {
        route,
        generation: 1,
        backend: projection.publications[0].backends[0],
    };
    assert!(policy.permits(clock.as_ref(), key));
    assert!(!policy.permits(
        clock.as_ref(),
        StreamKey {
            backend: IngressBackend {
                port: 9002,
                ..key.backend
            },
            ..key
        }
    ));
    assert!(Policy::validated(
        NodeActor {
            incarnation: 3,
            ..node
        },
        clock.as_ref(),
        horizon,
        &projection
    )
    .is_err());
    clock
        .time
        .store(horizon.lease_deadline_nanos, Ordering::Relaxed);
    assert!(!policy.permits(clock.as_ref(), key));
    assert!(Policy::validated(node, clock.as_ref(), horizon, &projection).is_err());
}

async fn connect(address: SocketAddr) -> TcpStream {
    tokio::time::timeout(LIMIT, TcpStream::connect(address))
        .await
        .unwrap()
        .unwrap()
}

async fn pair(address: SocketAddr, server: &TcpListener) -> (TcpStream, TcpStream) {
    let (client, accepted) = tokio::join!(
        connect(address),
        tokio::time::timeout(LIMIT, server.accept())
    );
    (client, accepted.unwrap().unwrap().0)
}

async fn closed_stream(stream: &mut TcpStream) {
    let result = tokio::time::timeout(LIMIT, stream.read(&mut [0]))
        .await
        .unwrap();
    assert!(matches!(result, Ok(0) | Err(_)), "stream kept forwarding");
}

#[tokio::test]
async fn ingress_tcp_rotates_exact_backends_and_closes_withdrawn_streams() {
    let listen = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listen.local_addr().unwrap();
    let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (node, route, clock, horizon, mut projection) = fixture(address.port());
    let backend = &mut projection.publications[0].backends;
    backend[0].port = first.local_addr().unwrap().port();
    backend.push(IngressBackend {
        permit: 2,
        port: second.local_addr().unwrap().port(),
        ..backend[0]
    });
    let engine = Engine::spawn(node, clock.clone(), Arc::new(TestConnector)).unwrap();
    let report = engine
        .reconcile(
            horizon,
            projection.clone(),
            vec![BoundPort {
                route,
                generation: 1,
                listener: listen,
            }],
        )
        .await
        .unwrap();
    assert_eq!(
        report.listening,
        [IngressRetirement {
            route,
            generation: 1
        }]
    );

    let (mut client_a, mut server_a) = pair(address, &first).await;
    let (mut client_b, mut server_b) = pair(address, &second).await;
    client_a.write_all(b"ping").await.unwrap();
    let mut buf = [0; 4];
    tokio::time::timeout(LIMIT, server_a.read_exact(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf, b"ping");
    server_b.write_all(b"pong").await.unwrap();
    tokio::time::timeout(LIMIT, client_b.read_exact(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf, b"pong");

    // Both connections remain open, so a third connection hits the project's
    // share while the node still has room.
    let mut refused = connect(address).await;
    closed_stream(&mut refused).await;
    projection.revision += 1;
    let report = engine
        .reconcile(horizon, projection.clone(), Vec::new())
        .await
        .unwrap();
    assert_eq!(
        report.refused,
        [(
            IngressRetirement {
                route,
                generation: 1
            },
            Refusal::ProjectConnectionShareExhausted
        )]
    );

    projection.revision += 1;
    projection.publications[0].backends.remove(0);
    engine
        .restrict(clock.boot, BEGIN, projection)
        .await
        .unwrap();
    closed_stream(&mut client_a).await;
    server_b.write_all(b"live").await.unwrap();
    tokio::time::timeout(LIMIT, client_b.read_exact(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf, b"live");
    // No reconcile call runs after the boot clock crosses the lease cutoff.
    clock
        .time
        .store(horizon.lease_deadline_nanos, Ordering::Relaxed);
    closed_stream(&mut client_b).await;
}

#[tokio::test]
async fn ingress_tcp_enforces_node_limit_and_joins_streams_before_withdrawal_proof() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (node, route, clock, horizon, mut projection) = fixture(address.port());
    projection.publications[0].backends[0].port = backend.local_addr().unwrap().port();
    projection.limits.node_connections = 1;
    let engine = Engine::spawn(node, clock, Arc::new(TestConnector)).unwrap();
    let retirement = IngressRetirement {
        route,
        generation: 1,
    };
    engine
        .reconcile(
            horizon,
            projection.clone(),
            vec![BoundPort {
                route,
                generation: 1,
                listener,
            }],
        )
        .await
        .unwrap();
    let (mut client, _upstream) = pair(address, &backend).await;
    let mut excess = connect(address).await;
    closed_stream(&mut excess).await;
    projection.revision += 1;
    let report = engine
        .reconcile(horizon, projection.clone(), Vec::new())
        .await
        .unwrap();
    assert_eq!(
        report.refused,
        [(retirement, Refusal::NodeConnectionLimitExhausted)]
    );
    projection.revision += 1;
    projection.publications.clear();
    projection.withdrawals.push(retirement);
    let report = engine
        .restrict(horizon.boot, horizon.sent_nanos, projection.clone())
        .await
        .unwrap();
    assert_eq!(report.closed, [retirement]);
    assert!(report.bound.is_empty());
    closed_stream(&mut client).await;
    assert!(tokio::time::timeout(LIMIT, TcpStream::connect(address))
        .await
        .unwrap()
        .is_err());
    assert!(engine
        .reconcile(
            horizon,
            IngressProjection {
                revision: 1,
                ..projection
            },
            Vec::new()
        )
        .await
        .is_err());
}

#[tokio::test]
async fn ingress_tcp_freshness_stops_new_connections_and_preserves_a_granted_stream() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (node, route, clock, mut horizon, mut projection) = fixture(address.port());
    let flow = &mut projection.publications[0].backends[0];
    flow.port = backend.local_addr().unwrap().port();
    flow.valid_until = projection.grant_deadline;
    horizon.lease_deadline_nanos = BEGIN + nanos(Duration::from_secs(8));
    let engine = Engine::spawn(node, clock.clone(), Arc::new(TestConnector)).unwrap();
    engine
        .reconcile(
            horizon,
            projection,
            vec![BoundPort {
                route,
                generation: 1,
                listener,
            }],
        )
        .await
        .unwrap();
    let (mut client, mut upstream) = pair(address, &backend).await;
    clock
        .time
        .store(BEGIN + nanos(MAX_SNAPSHOT_AGE), Ordering::Relaxed);
    tokio::time::timeout(LIMIT, async {
        while TcpStream::connect(address).await.is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    upstream.write_all(b"held").await.unwrap();
    let mut buffer = [0; 4];
    tokio::time::timeout(LIMIT, client.read_exact(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buffer, b"held");
    clock
        .time
        .store(horizon.lease_deadline_nanos, Ordering::Relaxed);
    closed_stream(&mut client).await;
}

#[test]
fn ingress_descriptor_budget_counts_both_stream_ends_and_listeners() {
    assert!(!descriptor_budget_allows(Some(1127), 2, 10));
    assert!(descriptor_budget_allows(Some(1128), 2, 10));
    assert!(!descriptor_budget_allows(Some(1128), 3, 10));
    assert!(descriptor_budget_allows(None, 512, u16::MAX));
}

#[tokio::test]
async fn ingress_accept_recovers_after_transient_socket_errors() {
    let mut calls = 0;
    let value = tokio::time::timeout(
        LIMIT,
        reactor::accept_with_backoff(|| {
            calls += 1;
            std::future::ready(match calls {
                1 => Err(io::Error::from_raw_os_error(libc::EMFILE)),
                2 => Err(io::ErrorKind::ConnectionAborted.into()),
                _ => Ok(9),
            })
        }),
    )
    .await
    .unwrap();
    assert_eq!((calls, value), (3, 9));
}

#[tokio::test]
async fn ingress_tcp_uses_the_configured_idle_timeout() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (node, route, clock, mut horizon, mut projection) = fixture(address.port());
    projection.publications[0].backends[0].port = backend.local_addr().unwrap().port();
    projection.limits.connection_idle_seconds = 1;
    horizon.lease_deadline_nanos = BEGIN + nanos(Duration::from_secs(8));
    let engine = Engine::spawn(node, clock.clone(), Arc::new(TestConnector)).unwrap();
    engine
        .reconcile(
            horizon,
            projection,
            vec![BoundPort {
                route,
                generation: 1,
                listener,
            }],
        )
        .await
        .unwrap();
    let (mut client, _upstream) = pair(address, &backend).await;
    clock
        .time
        .store(BEGIN + nanos(Duration::from_secs(1)), Ordering::Relaxed);
    closed_stream(&mut client).await;
}

#[tokio::test]
async fn ingress_tcp_retains_a_flow_on_an_unvisited_gate_without_extending_it() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (node, route, clock, mut horizon, mut projection) = fixture(address.port());
    horizon.lease_deadline_nanos = BEGIN + nanos(Duration::from_secs(12));
    projection.publications[0].backends[0].port = backend.local_addr().unwrap().port();
    projection.publications[0].backends[0].valid_until = 45;
    let engine = Engine::spawn(node, clock.clone(), Arc::new(TestConnector)).unwrap();
    let gate = GateWindow {
        accept_until: BEGIN + nanos(Duration::from_secs(1)),
        flow_until: BEGIN + nanos(Duration::from_secs(5)),
    };
    let prepared = |ports| PreparedPorts {
        ports,
        gates: [((route, 1), gate)].into(),
        address_in_use: BTreeSet::new(),
    };
    engine
        .reconcile_prepared(
            horizon,
            projection.clone(),
            prepared(vec![BoundPort {
                route,
                generation: 1,
                listener,
            }]),
        )
        .await
        .unwrap();
    let (mut client, mut upstream) = pair(address, &backend).await;
    horizon.sent_nanos = gate.accept_until;
    clock.time.store(horizon.sent_nanos, Ordering::Relaxed);
    projection.revision += 1;
    projection.clock += 1;
    projection.grant_deadline += 1;
    let report = engine
        .reconcile_prepared(horizon, projection, prepared(Vec::new()))
        .await
        .unwrap();
    assert!(report.listening.is_empty());
    assert!(TcpStream::connect(address).await.is_err());
    upstream.write_all(b"held").await.unwrap();
    let mut buffer = [0; 4];
    tokio::time::timeout(LIMIT, client.read_exact(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buffer, b"held");
    clock.time.store(gate.flow_until, Ordering::Relaxed);
    closed_stream(&mut client).await;
}

#[test]
fn public_ingress_bind_refuses_wildcard_loopback_and_mapped_loopback() {
    for address in [
        "0.0.0.0:0",
        "[::]:0",
        "127.0.0.1:0",
        "[::1]:0",
        "[::ffff:127.0.0.1]:0",
    ] {
        assert_eq!(
            bind_public(address.parse().unwrap()).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}

#[tokio::test]
async fn ingress_tcp_installed_listener_recovers_from_a_transient_accept_error() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (node, route, clock, horizon, mut projection) = fixture(address.port());
    projection.publications[0].backends[0].port = backend.local_addr().unwrap().port();
    let engine = Engine::spawn_inner(
        node,
        clock,
        Arc::new(TestConnector),
        Box::new(http::bind),
        true,
    )
    .unwrap();
    engine
        .reconcile(
            horizon,
            projection,
            vec![BoundPort {
                route,
                generation: 1,
                listener,
            }],
        )
        .await
        .unwrap();
    let (mut client, mut upstream) = pair(address, &backend).await;
    upstream.write_all(b"ok").await.unwrap();
    let mut buffer = [0; 2];
    tokio::time::timeout(LIMIT, client.read_exact(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buffer, b"ok");
}
