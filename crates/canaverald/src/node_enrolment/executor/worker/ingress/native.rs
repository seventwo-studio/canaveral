use super::*;
use canaverald::ingress::Engine;
use serde_json::Value;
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
        ip(host, &["link", "set", MESH, "up"]);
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
    let id = Uuid::from_u128(id);
    network::AttachmentSpec {
        network,
        attachment: id.try_into().unwrap(),
        assignment: id.try_into().unwrap(),
        service: "fixture-service".to_owned().try_into().unwrap(),
        replica: "fixture-replica".to_owned().try_into().unwrap(),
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
    subnet: network::Subnet,
    endpoint: Ipv4Addr,
    id: u64,
) -> network::NetNamespace {
    let guest = network::NetNamespace::ingress().unwrap();
    let attachment = controller
        .execute(
            NonZeroU64::new(id).unwrap(),
            network::Command::AttachRouted(spec(controller, network, id.into()), endpoint),
            Some(&guest),
            &network_floors(),
        )
        .unwrap();
    assert!(matches!(attachment, network::Outcome::Attached(_, address) if address == endpoint));
    let data = ip(&guest, &["-j", "link", "show", "type", "veth"]);
    let links: Vec<Value> = serde_json::from_slice(&data).unwrap();
    let peer = links[0]["ifname"].as_str().unwrap();
    let block = Ipv4Addr::from(u32::from(endpoint) & !4095);
    ip(
        &guest,
        &[
            "-4",
            "route",
            "replace",
            &format!("{block}/20"),
            "via",
            &subnet.gateway().to_string(),
            "dev",
            peer,
        ],
    );
    guest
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

async fn refused(target: Target) {
    let socket = std::thread::spawn(move || open_socket(&target))
        .join()
        .unwrap();
    let socket = socket.expect("connect probe must create and bind a socket");
    let stream = tokio::net::TcpStream::from_std(socket).unwrap();
    if let Ok(Ok(())) = tokio::time::timeout(Duration::from_millis(350), stream.writable()).await {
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

#[tokio::test]
#[ignore = "requires isolated Linux network namespaces, nftables and conntrack"]
async fn routed_ingress_admits_exact_ports_and_withdraws_before_address_reuse() {
    assert_eq!(std::env::var("CNV_INGRESS_FIXTURE").as_deref(), Ok("1"));
    let first = network::NetNamespace::ingress().unwrap();
    let second = network::NetNamespace::ingress().unwrap();
    connect_mesh(&first, &second);
    let local_state = tempfile::tempdir().unwrap();
    let remote_state = tempfile::tempdir().unwrap();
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

    let ingress = Arc::new(network::NetNamespace::ingress().unwrap());
    let source = Ipv4Addr::new(10, 128, 0, 2);
    let ingress_spec = spec(&local, project, 10);
    local
        .attach_ingress(ingress_spec.clone(), source, &ingress, &floors)
        .unwrap();
    let data = ip(&first, &["-j", "-6", "route", "show", "scope", "link"]);
    let routes: Vec<Value> = serde_json::from_slice(&data).unwrap();
    assert!(
        routes.is_empty(),
        "unexpected link-local route in the mesh namespace: {routes:?}"
    );
    // The mesh worker's own route check, which closes the gate on any
    // unicast route around the tunnel, passes with the ingress port.
    enter(&first, || {
        canaveral_mesh::linux::check_namespace_routes(MESH, None)
    })
    .unwrap();
    // The private attachment side is IPv4-only as well; only loopback
    // keeps ::1.
    let data = ip(&ingress, &["-j", "-6", "addr", "show"]);
    let addresses: Vec<Value> = serde_json::from_slice(&data).unwrap();
    assert!(
        addresses
            .iter()
            .filter(|link| link["ifname"] != "lo")
            .all(|link| link["addr_info"].as_array().is_none_or(Vec::is_empty)),
        "IPv6 address in the ingress namespace: {addresses:?}"
    );

    let local_address = Ipv4Addr::new(10, 128, 0, 3);
    let sibling_address = Ipv4Addr::new(10, 128, 0, 4);
    let remote_address = Ipv4Addr::new(10, 128, 0, 66);
    let foreign_address = Ipv4Addr::new(10, 128, 16, 2);
    let local_guest = attach(&mut local, project, first_slice, local_address, 11);
    let sibling = attach(&mut local, project, first_slice, sibling_address, 12);
    let remote_guest = attach(&mut remote, project, second_slice, remote_address, 13);
    let foreign_guest = attach(&mut local, foreign, foreign_slice, foreign_address, 14);
    let gateway = first_slice.gateway();
    let data = ip(&ingress, &["-j", "link", "show", "type", "veth"]);
    let links: Vec<Value> = serde_json::from_slice(&data).unwrap();
    let peer = links[0]["ifname"].as_str().unwrap();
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
            peer,
        ],
    );

    let local_listen = listener(&local_guest, local_address);
    let remote_listen = listener(&remote_guest, remote_address);
    let protected = [
        listener(&local_guest, local_address),
        listener(&sibling, sibling_address),
        listener(&foreign_guest, foreign_address),
        listener(&first, gateway),
    ];
    let public = TcpListener::bind("127.0.0.1:0").unwrap();
    let public_address = public.local_addr().unwrap();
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
    let endpoint = local
        .ingress_endpoint(project, ingress_spec.assignment, &floors)
        .unwrap()
        .unwrap();
    let deadlines = endpoint.spec.deadline.unwrap();
    local
        .gate_ingress(
            &endpoint,
            &ingress,
            &backends
                .iter()
                .map(|backend| SocketAddrV4::new(backend.address, backend.port))
                .collect(),
            deadlines,
            deadlines,
            &floors,
        )
        .unwrap();

    // These probes bypass the userspace target check to exercise the kernel
    // policy in the private attachment itself. Each target has a live listener.
    tokio::join!(
        refused(target(
            ingress.clone(),
            source,
            protected[0].local_addr().unwrap(),
            backends[0]
        )),
        refused(target(
            ingress.clone(),
            source,
            protected[1].local_addr().unwrap(),
            backends[0]
        )),
        refused(target(
            ingress.clone(),
            source,
            protected[2].local_addr().unwrap(),
            backends[0]
        )),
        refused(target(
            ingress.clone(),
            source,
            protected[3].local_addr().unwrap(),
            backends[0]
        )),
    );
    let clock = Arc::new(BootClock::open().unwrap());
    let (boot, sent) = clock.sample_non_decreasing().unwrap();
    let horizon = Horizon {
        boot,
        sent_nanos: sent.0,
        lease_deadline_nanos: sent.0 + 15_000_000_000,
    };
    let dialer = Arc::new(Dialer::open().unwrap());
    let retirement = IngressRetirement {
        route,
        generation: 1,
    };
    for backend in &backends {
        dialer.targets.lock().unwrap().insert(
            (key(retirement), backend.permit),
            target(
                ingress.clone(),
                source,
                SocketAddr::new(backend.address.into(), backend.port),
                *backend,
            ),
        );
    }
    let local_backend = backends[0];
    let engine = Engine::spawn(node, clock, dialer).unwrap();
    let mut projection = IngressProjection {
        version: INGRESS_PROJECTION_VERSION,
        node,
        revision: 1,
        clock: 10,
        grant_deadline: 45,
        limits: IngressLimits::default(),
        preparations: Vec::new(),
        withdrawals: Vec::new(),
        publications: vec![IngressPublication {
            route,
            generation: 1,
            port: public_address.port(),
            addresses: vec![public_address.ip()],
            assignment_id: Uuid::from(ingress_spec.assignment),
            source,
            source_slice_generation: 1,
            project_connections: 2,
            backends,
        }],
    };
    engine
        .reconcile(
            horizon,
            projection.clone(),
            vec![BoundPort {
                route,
                generation: 1,
                listener: public,
            }],
        )
        .await
        .unwrap();
    let (mut local_stream, _local_backend) = exchange(public_address, &local_listen).await;
    let (mut remote_stream, _remote_backend) = exchange(public_address, &remote_listen).await;

    let replacement = network::NetNamespace::ingress().unwrap();
    let next = spec(&local, project, 16);
    assert!(local
        .attach_ingress(next.clone(), source, &replacement, &floors)
        .is_err());
    assert!(!local
        .cleanup_slice(project, first_slice, Some(source), &floors)
        .unwrap());
    projection.revision += 1;
    projection.publications.clear();
    projection.withdrawals.push(retirement);
    let closed = engine.restrict(boot, sent.0, projection).await.unwrap();
    assert_eq!(closed.closed, [retirement]);
    for stream in [&mut local_stream, &mut remote_stream] {
        let read = tokio::time::timeout(WAIT, stream.read(&mut [0]))
            .await
            .unwrap();
        assert!(matches!(read, Ok(0) | Err(_)));
    }
    local
        .gate_ingress(
            &endpoint,
            &ingress,
            &BTreeSet::new(),
            deadlines,
            deadlines,
            &floors,
        )
        .unwrap();
    refused(target(
        ingress.clone(),
        source,
        local_listen.local_addr().unwrap(),
        local_backend,
    ))
    .await;
    assert!(local
        .detach_ingress(
            project,
            first_slice,
            ingress_spec.assignment,
            source,
            &floors
        )
        .unwrap());
    local
        .attach_ingress(next, source, &replacement, &floors)
        .unwrap();
}
