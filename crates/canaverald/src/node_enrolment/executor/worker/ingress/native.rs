use super::*;
use canaverald::ingress::Engine;
use serde_json::Value;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::process::Command as Process;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Controller = network::ProjectNetworks<network::Linux>;
const MESH: &str = "mesh-fixture";
const WAIT: Duration = Duration::from_secs(2);

fn enter<T: Send + 'static>(
    namespace: &network::NetNamespace,
    task: impl FnOnce() -> T + Send + 'static,
) -> T {
    let descriptor = namespace.descriptor().unwrap();
    std::thread::spawn(move || {
        move_into_link_name_space(descriptor.as_fd(), Some(LinkNameSpaceType::Network)).unwrap();
        task()
    })
    .join()
    .unwrap()
}

fn run(program: &str, args: &[&str]) -> Vec<u8> {
    let output = Process::new(program).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn ip(namespace: &network::NetNamespace, args: &[&str]) -> Vec<u8> {
    let args: Vec<_> = args.iter().map(|arg| arg.to_string()).collect();
    enter(namespace, move || {
        run(
            "/usr/sbin/ip",
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        )
    })
}

fn connect_mesh(local: &network::NetNamespace, remote: &network::NetNamespace) {
    use std::os::fd::AsRawFd;
    run(
        "/usr/sbin/ip",
        &[
            "link",
            "add",
            "ingress-fixt-a",
            "type",
            "veth",
            "peer",
            "name",
            "ingress-fixt-b",
        ],
    );
    for (name, host, address, via, destination) in [
        (
            "ingress-fixt-a",
            local,
            "198.18.253.1/30",
            "198.18.253.2",
            "10.128.0.64/26",
        ),
        (
            "ingress-fixt-b",
            remote,
            "198.18.253.2/30",
            "198.18.253.1",
            "10.128.0.0/26",
        ),
    ] {
        let descriptor = host.descriptor().unwrap();
        let path = format!("/proc/{}/fd/{}", std::process::id(), descriptor.as_raw_fd());
        run("/usr/sbin/ip", &["link", "set", name, "netns", &path]);
        enter(host, || {
            run(
                "/usr/sbin/sysctl",
                &[
                    "-qw",
                    "net.ipv4.ip_forward=1",
                    "net.ipv4.conf.all.rp_filter=0",
                    "net.ipv4.conf.default.rp_filter=0",
                ],
            );
        });
        ip(
            host,
            &["link", "set", name, "name", MESH, "addrgenmode", "none"],
        );
        ip(host, &["-4", "addr", "add", address, "dev", MESH]);
        let mtu = canaveral_mesh::MESH_MTU.to_string();
        ip(host, &["link", "set", MESH, "mtu", &mtu, "up"]);
        ip(
            host,
            &[
                "-4",
                "route",
                "add",
                destination,
                "via",
                via,
                "dev",
                MESH,
                "proto",
                "99",
            ],
        );
    }
}

fn tool(path: &str) -> network::Tool {
    let bytes = fs::read(path).unwrap();
    let digest: [u8; 32] = ring::digest::digest(&ring::digest::SHA256, &bytes)
        .as_ref()
        .try_into()
        .unwrap();
    network::Tool::new(Path::new(path).canonicalize().unwrap(), digest).unwrap()
}

fn controller(namespace: &network::NetNamespace, path: &Path) -> Controller {
    let engine = network::Linux::new_routed_fixture(
        network::LinuxConfig {
            ip: tool("/usr/sbin/ip"),
            nft: tool("/usr/sbin/nft"),
            nsenter: tool("/usr/bin/nsenter"),
            conntrack: tool("/usr/sbin/conntrack"),
            uplink: None,
            denied: Vec::new(),
            upstream: None,
            dns_port: 53,
        },
        network::NetNamespace::new(namespace.descriptor().unwrap()).unwrap(),
        MESH.into(),
    )
    .unwrap();
    Controller::open(
        path,
        network::Range {
            base: Ipv4Addr::new(10, 161, 0, 0),
            prefix: 24,
            project_prefix: 27,
        },
        &network_floors(),
        engine,
    )
    .unwrap()
}

fn make_network(id: u128) -> network::Network {
    network::Network {
        project: Uuid::from_u128(id).try_into().unwrap(),
        generation: NonZeroU64::MIN,
    }
}

fn spec(controller: &Controller, network: network::Network, id: u128) -> network::AttachmentSpec {
    let now = controller.clock().unwrap();
    let replica = format!("fixture-replica-{id}").try_into().unwrap();
    let id = Uuid::from_u128(id);
    network::AttachmentSpec {
        network,
        attachment: id.try_into().unwrap(),
        assignment: id.try_into().unwrap(),
        service: "fixture-service".to_owned().try_into().unwrap(),
        replica,
        egress: network::Egress::None,
        deadline: Some(network::Deadline {
            millis: NonZeroU64::new(now.millis.get() + 60_000).unwrap(),
            ..now
        }),
    }
}

fn attach(
    controller: &mut Controller,
    network: network::Network,
    endpoint: Ipv4Addr,
    id: u64,
) -> (network::NetNamespace, network::AttachmentHandle) {
    let guest = network::NetNamespace::ingress().unwrap();
    let attachment = controller
        .execute(
            NonZeroU64::new(id).unwrap(),
            network::Command::AttachRouted(spec(controller, network, id.into()), endpoint),
            Some(&guest),
            &network_floors(),
        )
        .unwrap();
    let network::Outcome::Attached(handle, address) = attachment else {
        panic!("expected attachment: {attachment:?}");
    };
    assert_eq!(address, endpoint);
    assert_eq!(
        controller
            .execute(
                NonZeroU64::new(id + 100).unwrap(),
                network::Command::Ready(handle, true),
                None,
                &network_floors(),
            )
            .unwrap(),
        network::Outcome::Updated,
    );
    (guest, handle)
}

fn subnet(base: [u8; 4]) -> network::Subnet {
    network::Subnet {
        base: base.into(),
        prefix: 26,
    }
}

fn listener(namespace: &network::NetNamespace, address: Ipv4Addr) -> tokio::net::TcpListener {
    let listener = enter(namespace, move || TcpListener::bind((address, 0)).unwrap());
    listener.set_nonblocking(true).unwrap();
    tokio::net::TcpListener::from_std(listener).unwrap()
}

fn target(
    namespace: Arc<network::NetNamespace>,
    source: Ipv4Addr,
    peer: SocketAddr,
    backend: IngressBackend,
) -> Target {
    let SocketAddr::V4(peer) = peer else {
        unreachable!()
    };
    Target {
        namespace,
        source,
        peer,
        backend,
    }
}

fn direct(target: Target) -> tokio::net::TcpStream {
    let socket = std::thread::spawn(move || open_socket(&target))
        .join()
        .unwrap()
        .unwrap();
    tokio::net::TcpStream::from_std(socket).unwrap()
}

fn dump_probe_state(namespace: &network::NetNamespace, backend: Ipv4Addr) {
    enter(namespace, move || {
        let backend = backend.to_string();
        for (program, args) in [
            (
                "/usr/sbin/nft",
                &["list", "table", "inet", "cnv_ingress"][..],
            ),
            ("/usr/sbin/ip", &["-d", "link", "show"][..]),
            ("/usr/sbin/ip", &["-4", "addr", "show"][..]),
            ("/usr/sbin/ip", &["-4", "route", "show"][..]),
            ("/usr/sbin/ip", &["-4", "neigh", "show"][..]),
            ("/usr/sbin/conntrack", &["-L", "-d", backend.as_str()][..]),
        ] {
            match Process::new(program).args(args).output() {
                Ok(output) => eprintln!(
                    "{program} {args:?}: {}\n{}{}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                ),
                Err(error) => eprintln!("{program} {args:?}: {error}"),
            }
        }
    });
}

async fn refused(target: Target) {
    let socket = std::thread::spawn(move || open_socket(&target))
        .join()
        .unwrap();
    let socket = socket.expect("connect probe must create and bind a socket");
    let stream = tokio::net::TcpStream::from_std(socket).unwrap();
    if let Ok(ready) = tokio::time::timeout(Duration::from_millis(350), stream.writable()).await {
        ready.expect("connect probe must poll its socket");
        assert!(
            stream.take_error().unwrap().is_some(),
            "ungranted backend accepted TCP"
        );
    }
}

async fn exchange(
    public: SocketAddr,
    backend: &tokio::net::TcpListener,
) -> (tokio::net::TcpStream, tokio::net::TcpStream) {
    tokio::time::timeout(WAIT, async {
        let mut client = tokio::net::TcpStream::connect(public).await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let (mut upstream, _) = backend.accept().await.unwrap();
        let mut data = [0; 4];
        upstream.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"ping");
        upstream.write_all(b"pong").await.unwrap();
        client.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"pong");
        (client, upstream)
    })
    .await
    .unwrap()
}

async fn wait_for_listener(
    platform: &LinuxPlatform,
    projection: &IngressProjection,
    mut snapshot: impl FnMut() -> Horizon,
    route: Object,
    permit: Version,
) -> (Horizon, PreparedPorts) {
    let lease = snapshot().lease_deadline_nanos;
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let horizon = Horizon {
                lease_deadline_nanos: lease,
                ..snapshot()
            };
            let prepared = platform.prepare(projection, horizon, &[]).await.unwrap();
            assert!(
                prepared.address_in_use.is_empty(),
                "expected the listener address to be free"
            );
            // A successful batch can omit a deferred publication. A returned
            // listener and its exact backend gate confirm admission together.
            if !prepared.ports.is_empty() && prepared.gates.contains_key(&(route, permit)) {
                return (horizon, prepared);
            }
            tokio::time::sleep(Duration::from_millis(
                projection.limits.refresh_interval_millis(),
            ))
            .await;
        }
    })
    .await
    .expect("ingress listener never obtained its local backend gate")
}

#[tokio::test]
#[ignore = "requires isolated Linux network namespaces, nftables and conntrack"]
async fn routed_ingress_admits_exact_ports_and_withdraws_before_address_reuse() {
    assert_eq!(std::env::var("CNV_INGRESS_FIXTURE").as_deref(), Ok("1"));
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_test_writer()
        .try_init();
    let first = network::NetNamespace::ingress().unwrap();
    let second = network::NetNamespace::ingress().unwrap();
    connect_mesh(&first, &second);
    let mut journal = tempfile::Builder::new();
    journal.permissions(fs::Permissions::from_mode(0o700));
    let local_state = journal.tempdir().unwrap();
    let remote_state = journal.tempdir().unwrap();
    let mut local = controller(&first, &local_state.path().canonicalize().unwrap());
    let mut remote = controller(&second, &remote_state.path().canonicalize().unwrap());
    let floors = network_floors();
    let project = make_network(1);
    let foreign = make_network(2);
    let first_slice = subnet([10, 128, 0, 0]);
    let second_slice = subnet([10, 128, 0, 64]);
    let foreign_slice = subnet([10, 128, 16, 0]);
    local.ensure_ingress(project, first_slice, &floors).unwrap();
    remote
        .ensure_ingress(project, second_slice, &floors)
        .unwrap();
    local
        .ensure_ingress(foreign, foreign_slice, &floors)
        .unwrap();

    let source = Ipv4Addr::new(10, 128, 0, 2);
    let local_address = Ipv4Addr::new(10, 128, 0, 3);
    let sibling_address = Ipv4Addr::new(10, 128, 0, 4);
    let remote_address = Ipv4Addr::new(10, 128, 0, 66);
    let foreign_address = Ipv4Addr::new(10, 128, 16, 2);
    let (local_guest, local_handle) = attach(&mut local, project, local_address, 11);
    let (sibling, _) = attach(&mut local, project, sibling_address, 12);
    let (remote_guest, _) = attach(&mut remote, project, remote_address, 13);
    let (foreign_guest, _) = attach(&mut local, foreign, foreign_address, 14);
    let gateway = first_slice.gateway();
    let local_listen = listener(&local_guest, local_address);
    let remote_listen = listener(&remote_guest, remote_address);
    let protected = [
        listener(&local_guest, local_address),
        listener(&sibling, sibling_address),
        listener(&foreign_guest, foreign_address),
        listener(&first, gateway),
    ];
    run(
        "/usr/sbin/ip",
        &["addr", "add", "192.0.2.27/32", "dev", "lo"],
    );
    let occupied = bind_public("192.0.2.27:0".parse().unwrap()).unwrap();
    let public_address = occupied.local_addr().unwrap();
    let node = NodeActor {
        node_id: Uuid::from_u128(1),
        incarnation: 1,
    };
    let other_node = NodeActor {
        node_id: Uuid::from_u128(2),
        incarnation: 1,
    };
    let route = Object {
        collection: Collection::Permanent {
            project: ProjectScope {
                organisation_id: Uuid::from_u128(1),
                project_id: Uuid::from(project.project),
            },
            resource_kind: PermanentKind::Route,
        },
        id: Uuid::from_u128(15),
    };
    let backends: Vec<_> = [
        (&local_listen, node, first_slice),
        (&remote_listen, other_node, second_slice),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (listen, node, slice))| {
        let SocketAddr::V4(address) = listen.local_addr().unwrap() else {
            unreachable!()
        };
        IngressBackend {
            permit: index as u64 + 1,
            node,
            slice_generation: 1,
            slice_base: slice.base,
            address: *address.ip(),
            port: address.port(),
            valid_until: 45,
        }
    })
    .collect();
    let clock = Arc::new(BootClock::open().unwrap());
    let horizon = || {
        let (boot, sent) = clock.sample_non_decreasing().unwrap();
        Horizon {
            boot,
            sent_nanos: sent.0,
            lease_deadline_nanos: sent.0
                + (INGRESS_GRANT_SECONDS - INGRESS_ACTIVATION_MARGIN_SECONDS) * 1_000_000_000,
        }
    };
    let subject = SubjectId {
        installation_id: Uuid::from_u128(1),
        node_id: node.node_id,
        incarnation: node.incarnation,
    };
    let state = tempfile::tempdir().unwrap();
    let host = Arc::new(FixtureHost {
        queue: Queue::test_queue(state.path().join("queue"), subject),
        networks: Mutex::new(Networks {
            controller: local,
            floors: floors.clone(),
        }),
        remote: Arc::new(threads::Fresh::new(threads::MESH_PREFIX_FRESHNESS)),
        local: BTreeMap::from([((project, backends[0].permit), local_handle)]),
    });
    let platform = LinuxPlatform::open(host.clone()).unwrap();
    let retirement = IngressRetirement {
        route,
        generation: 1,
    };
    let assignment_id = Uuid::from_u128(10);
    let local_backend = backends[0];
    let remote_backend = backends[1];
    let engine = Engine::spawn(node, clock.clone(), platform.connector()).unwrap();
    let mut projection = IngressProjection {
        version: INGRESS_PROJECTION_VERSION,
        node,
        revision: 1,
        clock: 10,
        grant_deadline: 10 + INGRESS_GRANT_SECONDS,
        limits: IngressLimits::default(),
        preparations: Vec::new(),
        withdrawals: Vec::new(),
        hostname_challenges: Vec::new(),
        hostname_http: Vec::new(),
        hostname_https: Vec::new(),
        publications: vec![IngressPublication {
            route,
            generation: 1,
            port: public_address.port(),
            addresses: vec![public_address.ip()],
            assignment_id,
            source,
            source_slice_generation: 1,
            project_connections: 2,
            backends,
        }],
    };
    let before = platform
        .prepare_blocking(&projection, horizon(), &[])
        .unwrap();
    assert!(before.ports.is_empty());
    assert!(before.address_in_use.contains(&key(retirement)));
    assert!(before.gates.contains_key(&(route, local_backend.permit)));
    assert!(!before.gates.contains_key(&(route, remote_backend.permit)));

    let ingress = platform.state.lock().unwrap().live[&key(retirement)]
        .namespace
        .clone();
    let links = veths(&ingress);
    assert_eq!(links.len(), 1);
    let ingress_port = &links[0];
    assert!(!ingress_port.1.is_empty());
    let mesh_port = veths(&first)
        .into_iter()
        .find(|port| port.1 == ingress_port.1)
        .expect("matching ingress port in mesh namespace");
    assert_ipv4_only(&ingress, &ingress_port.0);
    assert_ipv4_only(&first, &mesh_port.0);
    enter(&first, || {
        canaveral_mesh::linux::check_namespace_routes(MESH, None)
    })
    .unwrap();

    ip(
        &ingress,
        &[
            "-4",
            "route",
            "add",
            &format!("{foreign_address}/32"),
            "via",
            &gateway.to_string(),
            "dev",
            &ingress_port.0,
        ],
    );
    let prefix = canaveral_mesh::ProjectPrefix::try_from(second_slice.base).unwrap();
    let prefixes = BTreeSet::from([(other_node, prefix)]);
    let _prefix_updates =
        threads::refreshing(&threads::MESH_PREFIXES, host.remote.clone(), move || {
            prefixes.clone()
        })
        .unwrap();
    tokio::time::timeout(WAIT, async {
        while host.remote_prefixes().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    drop(occupied);
    let current = horizon();
    let prepared = platform.prepare(&projection, current, &[]).await.unwrap();
    assert_eq!(prepared.ports.len(), 1);
    assert!(prepared.address_in_use.is_empty());
    let gate = prepared.gates[&(route, remote_backend.permit)];
    let requested_accept = current.sent_nanos + 3_000_000_000;
    assert!(gate.accept_until <= requested_accept);
    assert!(requested_accept - gate.accept_until < 1_010_000_000);
    assert!(gate.flow_until <= current.lease_deadline_nanos);
    assert!(current.lease_deadline_nanos - gate.flow_until < 1_010_000_000);
    engine
        .reconcile_prepared(current, projection.clone(), prepared)
        .await
        .unwrap();
    let (mut local_stream, _local_backend_stream) = exchange(public_address, &local_listen).await;
    let (mut remote_stream, mut remote_peer) = exchange(public_address, &remote_listen).await;
    assert!(
        socket2::SockRef::from(&remote_peer).tcp_mss().unwrap()
            <= u32::from(canaveral_mesh::MESH_MTU) - 40
    );
    copy_response(&mut remote_stream, &mut remote_peer).await;

    let inbound = listener(&ingress, source);
    let local_guest = Arc::new(local_guest);
    // Each denied destination has a live listener. These probes bypass the
    // dialer's target check and exercise the packet gate in both directions.
    let probes = protected
        .iter()
        .map(|listener| {
            target(
                ingress.clone(),
                source,
                listener.local_addr().unwrap(),
                local_backend,
            )
        })
        .chain([target(
            local_guest.clone(),
            local_address,
            inbound.local_addr().unwrap(),
            local_backend,
        )]);
    let mut checks = tokio::task::JoinSet::new();
    for probe in probes {
        checks.spawn(refused(probe));
    }
    while let Some(result) = checks.join_next().await {
        result.unwrap();
    }
    drop(inbound);

    let mut kernel_client = direct(target(
        ingress.clone(),
        source,
        local_listen.local_addr().unwrap(),
        local_backend,
    ));
    let (mut kernel_backend, _) = tokio::time::timeout(WAIT, local_listen.accept())
        .await
        .unwrap()
        .unwrap();
    copy_response(&mut kernel_client, &mut kernel_backend).await;

    let replacement = network::NetNamespace::ingress().unwrap();
    let next = {
        let mut networks = host.networks().unwrap();
        let Networks { controller, floors } = &mut *networks;
        let next = spec(controller, project, 16);
        assert!(controller
            .attach_ingress(next.clone(), source, &replacement, floors)
            .is_err());
        assert!(!controller
            .cleanup_slice(project, first_slice, Some(source), floors)
            .unwrap());
        next
    };

    sleep_until(&clock, gate.accept_until).await;
    refused(target(
        ingress.clone(),
        source,
        local_listen.local_addr().unwrap(),
        local_backend,
    ))
    .await;
    copy_response(&mut remote_stream, &mut remote_peer).await;

    copy_response(&mut kernel_client, &mut kernel_backend).await;

    sleep_until(&clock, gate.flow_until).await;
    let _ = kernel_backend.write_all(b"past cutoff").await;
    assert!(
        !matches!(
            tokio::time::timeout(Duration::from_millis(350), kernel_client.read(&mut [0])).await,
            Ok(Ok(bytes)) if bytes > 0
        ),
        "kernel forwarded payload after the flow cutoff"
    );
    drop(kernel_backend);
    drop(kernel_client);
    for stream in [&mut local_stream, &mut remote_stream] {
        assert!(matches!(
            tokio::time::timeout(WAIT, stream.read(&mut [0]))
                .await
                .unwrap(),
            Ok(0) | Err(_)
        ));
    }

    // The packet cutoff may round down before the attachment lease expires.
    sleep_until(&clock, current.lease_deadline_nanos).await;
    let (current, prepared) =
        wait_for_listener(&platform, &projection, horizon, route, local_backend.permit).await;
    let reopened_gate = prepared.gates[&(route, local_backend.permit)];
    drop(prepared);
    assert!(
        veths(&ingress).is_empty(),
        "expired namespace kept a routed port"
    );
    let ingress = platform.state.lock().unwrap().live[&key(retirement)]
        .namespace
        .clone();
    let exact = || {
        target(
            ingress.clone(),
            source,
            local_listen.local_addr().unwrap(),
            local_backend,
        )
    };
    let probe = direct(exact());
    let (accepted, _) = match tokio::time::timeout(WAIT, local_listen.accept()).await {
        Ok(result) => result.unwrap(),
        Err(error) => {
            eprintln!(
                "probe {:?} to {:?}, socket error {:?}",
                probe.local_addr(),
                probe.peer_addr(),
                probe.take_error()
            );
            eprintln!(
                "reopened gate {reopened_gate:?}, boot-clock sample {:?}",
                clock.sample_non_decreasing()
            );
            eprintln!("ingress namespace:");
            dump_probe_state(&ingress, local_address);
            eprintln!("mesh namespace:");
            dump_probe_state(&first, local_address);
            panic!("local backend did not accept the post-cutoff probe: {error}");
        }
    };
    drop((probe, accepted));
    let mut empty = projection.clone();
    empty.publications[0].project_connections = 0;
    let refused_ports = platform.prepare(&empty, current, &[]).await.unwrap();
    assert!(refused_ports.gates.is_empty());
    refused(exact()).await;

    projection.clock += 10;
    projection.grant_deadline += 10;
    for backend in &mut projection.publications[0].backends {
        backend.valid_until += 10;
    }

    // Restore authority briefly so an explicit withdrawal must close a live stream.
    projection.revision += 1;
    let (current, prepared) =
        wait_for_listener(&platform, &projection, horizon, route, local_backend.permit).await;
    engine
        .reconcile_prepared(current, projection.clone(), prepared)
        .await
        .unwrap();
    let (mut active, _active_peer) = exchange(public_address, &local_listen).await;
    projection.revision += 1;
    projection.publications.clear();
    projection.withdrawals.push(retirement);
    let (_, sent) = clock.sample_non_decreasing().unwrap();
    let closed = engine
        .restrict(current.boot, sent.0, projection.clone())
        .await
        .unwrap();
    assert_eq!(closed.closed, [retirement]);
    assert!(matches!(
        tokio::time::timeout(WAIT, active.read(&mut [0]))
            .await
            .unwrap(),
        Ok(0) | Err(_)
    ));

    // Holding the old namespace open leaves kernel state for the restarted worker to clear.
    drop(platform);
    let restarted = LinuxPlatform::open(host.clone()).unwrap();
    assert_eq!(restarted.state.lock().unwrap().journal.rows.len(), 1);
    restarted
        .prepare_blocking(&projection, horizon(), &[])
        .unwrap();
    assert!(restarted.state.lock().unwrap().journal.rows.is_empty());
    assert!(veths(&ingress).is_empty());

    // Keep a second attachment in the journal and fence it before replaying
    // cleanup. This uses the controller's actual network fence path.
    let mut fenced = projection;
    fenced.revision += 1;
    fenced.withdrawals.clear();
    let mut publication = empty.publications.pop().unwrap();
    publication.generation += 1;
    publication.assignment_id = Uuid::from_u128(17);
    publication.project_connections = 2;
    for backend in &mut publication.backends {
        backend.valid_until += 10;
    }
    let fenced_row = Row::from(&publication).unwrap();

    // A cold attachment can take longer than the packet gate's three-second
    // snapshot window. Prepare it under the lease, then use a fresh snapshot
    // for admission without extending that lease.
    fenced.preparations.push(IngressPreparation {
        listener: fenced_row.retirement,
        assignment_id: publication.assignment_id,
        source: publication.source,
        source_slice_generation: publication.source_slice_generation,
    });
    let preparation = horizon();
    let prepared = restarted.prepare(&fenced, preparation, &[]).await.unwrap();
    assert!(prepared.ports.is_empty());
    assert!(
        restarted
            .state
            .lock()
            .unwrap()
            .live
            .get(&key(fenced_row.retirement))
            .is_some_and(|live| live.activated),
        "restarted worker could not prepare the new attachment"
    );

    fenced.revision += 1;
    fenced.preparations.clear();
    fenced.publications.push(publication);
    let admission = Horizon {
        lease_deadline_nanos: preparation.lease_deadline_nanos,
        ..horizon()
    };
    let prepared = restarted.prepare(&fenced, admission, &[]).await.unwrap();
    assert!(
        prepared.address_in_use.is_empty(),
        "withdrawn listener still occupies its public address"
    );
    assert!(
        prepared.gates.contains_key(&(route, local_backend.permit)),
        "restarted worker did not install the local backend gate"
    );
    assert_eq!(prepared.ports.len(), 1);
    assert_eq!(
        prepared.ports[0].listener.local_addr().unwrap(),
        public_address
    );
    drop(prepared);
    {
        let mut networks = host.networks().unwrap();
        let Networks { controller, floors } = &mut *networks;
        assert_eq!(
            controller
                .execute(
                    NonZeroU64::new(200).unwrap(),
                    network::Command::Fence(project, fenced_row.assignment),
                    None,
                    floors,
                )
                .unwrap(),
            network::Outcome::Fenced,
        );
        assert!(!controller
            .cleanup_slice(project, first_slice, Some(source), floors)
            .unwrap());
    }
    restarted.retire_blocking(fenced_row.retirement).unwrap();
    assert!(restarted.state.lock().unwrap().journal.rows.is_empty());

    let mut networks = host.networks().unwrap();
    let Networks { controller, floors } = &mut *networks;
    controller
        .attach_ingress(next, source, &replacement, floors)
        .unwrap();
}

struct FixtureHost {
    queue: Queue,
    networks: Mutex<Networks>,
    remote: routed::Installed,
    local: LocalBackends,
}

impl IngressHost for FixtureHost {
    fn queue(&self) -> &Queue {
        &self.queue
    }

    fn networks(&self) -> io::Result<std::sync::MutexGuard<'_, Networks>> {
        self.networks.lock().map_err(|_| unavailable())
    }

    fn installed_prefixes(&self) -> &routed::Installed {
        &self.remote
    }

    fn local_backends(&self, _: Instant) -> io::Result<LocalBackends> {
        Ok(self.local.clone())
    }

    fn activate_ingress(&self, row: Row) -> io::Result<()> {
        self.networks()?
            .controller
            .routed_boundary(row.subnet)
            .map_err(network_error)?;
        Ok(())
    }
}

fn veths(namespace: &network::NetNamespace) -> Vec<(String, String)> {
    let data = ip(namespace, &["-j", "link", "show", "type", "veth"]);
    serde_json::from_slice::<Vec<Value>>(&data)
        .unwrap()
        .into_iter()
        .map(|link| {
            (
                link["ifname"].as_str().unwrap().to_owned(),
                link["ifalias"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

fn assert_ipv4_only(namespace: &network::NetNamespace, port: &str) {
    let links: Vec<Value> =
        serde_json::from_slice(&ip(namespace, &["-j", "link", "show", "dev", port])).unwrap();
    assert!(
        matches!(links.as_slice(), [link] if link["ifname"] == port),
        "{port}: {links:?}"
    );
    let addresses: Vec<Value> =
        serde_json::from_slice(&ip(namespace, &["-j", "-6", "addr", "show", "dev", port])).unwrap();
    assert!(
        addresses
            .iter()
            .all(|entry| entry["addr_info"].as_array().is_none_or(Vec::is_empty)),
        "{port} has an IPv6 address: {addresses:?}"
    );
    let routes: Vec<Value> =
        serde_json::from_slice(&ip(namespace, &["-j", "-6", "route", "show", "dev", port]))
            .unwrap();
    assert!(routes.is_empty(), "{routes:?}");
}

async fn sleep_until(clock: &BootClock, nanos: u64) {
    let (_, now) = clock.sample_non_decreasing().unwrap();
    tokio::time::sleep(
        Duration::from_nanos(nanos.saturating_sub(now.0)) + Duration::from_millis(30),
    )
    .await;
}

async fn copy_response(client: &mut tokio::net::TcpStream, backend: &mut tokio::net::TcpStream) {
    let payload: Vec<_> = (0..=u8::MAX).cycle().take(16384).collect();
    let mut received = vec![0; payload.len()];
    tokio::time::timeout(WAIT, async {
        tokio::try_join!(
            backend.write_all(&payload),
            client.read_exact(&mut received)
        )
        .unwrap();
    })
    .await
    .unwrap();
    assert_eq!(received, payload);
}
