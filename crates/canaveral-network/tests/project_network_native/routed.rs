use super::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

const FIRST: &str = "cnv-host-a";
const SECOND: &str = "cnv-host-b";
const LINK: &str = "mesh-fixture";
const TRANSIT: &str = "mesh-transit";

pub(super) fn listen_tcp(address: &str) {
    let listener = TcpListener::bind((address, UDP)).unwrap();
    println!("ready");
    let (mut client, _) = listener.accept().unwrap();
    client.write_all(b"cross-host").unwrap();
}

pub(super) fn try_tcp(address: &str) {
    let destination: Ipv4Addr = address.parse().unwrap();
    let mut stream = match TcpStream::connect_timeout(
        &SocketAddrV4::new(destination, UDP).into(),
        Duration::from_millis(450),
    ) {
        Ok(stream) => stream,
        Err(_) => std::process::exit(1),
    };
    stream.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let mut response = [0; 10];
    stream.read_exact(&mut response).unwrap();
    assert_eq!(&response, b"cross-host");
}

pub(super) fn tcp_dns(gateway: &str, name: &str) {
    let mut stream = TcpStream::connect((gateway, DNS)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let question = dns_query(name);
    let mut frame = (question.len() as u16).to_be_bytes().to_vec();
    frame.extend_from_slice(&question);
    stream.write_all(&frame).unwrap();
    let mut header = [0; 2];
    stream.read_exact(&mut header).unwrap();
    let size = usize::from(u16::from_be_bytes(header));
    assert!(size <= 800);
    let mut response = vec![0; size];
    stream.read_exact(&mut response).unwrap();
    assert_eq!(&response[..2], &question[..2]);
    assert_eq!(&response[6..8], &[0, 32]);
}

/// Runs the mesh worker's own route check in this process's namespace.
pub(super) fn mesh_route_check(underlay: &str) {
    if let Err(error) = canaveral_mesh::linux::check_namespace_routes(underlay, None) {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

/// Every project link in `namespace`, or in the fixture's own namespace
/// (bridges and host ports `cb`/`cv`, workload sides `vp`), has IPv6
/// address generation off and no IPv6 address.
pub(super) fn assert_ipv4_only(namespace: Option<&str>) {
    let within = |args: &[&str]| {
        let mut all = namespace.map_or_else(Vec::new, |namespace| vec!["-n", namespace]);
        all.extend_from_slice(args);
        ip(&all)
    };
    let namespace = namespace.unwrap_or("fixture");
    let links = within(&["-d", "-j", "link", "show"]);
    let links: Vec<serde_json::Value> = serde_json::from_slice(&links.stdout).unwrap();
    let project: Vec<_> = links
        .iter()
        .filter_map(|link| link["ifname"].as_str().map(|name| (name, link)))
        .filter(|(name, _)| ["cb", "cv", "vp"].iter().any(|prefix| name.starts_with(prefix)))
        .collect();
    assert!(!project.is_empty(), "{namespace} has no project links");
    for (name, link) in project {
        assert_eq!(
            link["inet6_addr_gen_mode"], "none",
            "{namespace}/{name} generates IPv6 addresses"
        );
        let addresses = within(&["-6", "-j", "addr", "show", "dev", name]);
        let addresses: Vec<serde_json::Value> =
            serde_json::from_slice(&addresses.stdout).unwrap();
        assert!(
            addresses.iter().all(|entry| entry["addr_info"]
                .as_array()
                .is_none_or(|info| info.is_empty())),
            "{namespace}/{name} has an IPv6 address: {addresses:?}"
        );
    }
}

fn host(name: &'static str) -> Guest {
    let host = Guest::new(name);
    let output = host.command(Path::new("/usr/sbin/sysctl"))
        .args(["-qw", "net.ipv4.ip_forward=1", "net.ipv4.conf.all.rp_filter=0", "net.ipv4.conf.default.rp_filter=0"])
        .output().unwrap();
    assert!(output.status.success());
    host
}

fn connect_transit(host: &Guest, suffix: &str, address: &str) {
    let peer = format!("transit-{suffix}");
    ip(&[
        "link", "add", &peer, "type", "veth", "peer", "name", LINK, "netns", host.0,
    ]);
    ip(&["link", "set", &peer, "master", TRANSIT]);
    ip(&["link", "set", &peer, "up"]);
    ip(&["-n", host.0, "addr", "add", address, "dev", LINK]);
    ip(&["-n", host.0, "link", "set", LINK, "up"]);
}

fn nft(host: &Guest, args: &[&str]) -> Vec<u8> {
    let output = host
        .command(Path::new("/usr/sbin/nft"))
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "nft {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn ingress_counters(host: &Guest, chain: &str) -> Vec<u64> {
    let output = nft(
        host,
        &["-j", "list", "chain", "inet", "fixture_receive", chain],
    );
    serde_json::from_slice::<serde_json::Value>(&output).unwrap()["nftables"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["rule"]["expr"].as_array())
        .flatten()
        .filter_map(|expression| expression["counter"]["packets"].as_u64())
        .collect()
}

/// Packets that reach the receiving host's mesh link from a third sender:
/// one from project Q (an address of its /20 outside this host's Q slice),
/// one from a host address and one from another host's P slice, all towards
/// a P replica. Counters on both sides of the production raw prerouting guard
/// show that only the P packet passes it, so a later forward drop cannot
/// hide a missing ingress check, and the P packet reaches the replica.
fn verify_mesh_ingress(second: &Guest, server: &Guest, destination: Ipv4Addr) {
    let injector = Guest::new("cnv-routed-inject");
    let host_source = Ipv4Addr::new(198, 18, 1, 3);
    let foreign_source = Ipv4Addr::new(10, 128, 16, 67);
    let project_source = Ipv4Addr::new(10, 128, 0, 8);
    connect_transit(&injector, "inject", "198.18.1.3/29");
    for source in [foreign_source, project_source] {
        ip(&[
            "-n",
            injector.0,
            "addr",
            "add",
            &format!("{source}/32"),
            "dev",
            LINK,
        ]);
    }
    ip(&[
        "-n",
        injector.0,
        "route",
        "add",
        &format!("{destination}/32"),
        "via",
        "198.18.1.2",
        "dev",
        LINK,
    ]);

    nft(second, &["add", "table", "inet", "fixture_receive"]);
    for (chain, priority) in [("before", -301), ("after", -299)] {
        nft(
            second,
            &[
                "add",
                "chain",
                "inet",
                "fixture_receive",
                chain,
                &format!("{{ type filter hook prerouting priority {priority}; policy accept; }}"),
            ],
        );
        for source in [foreign_source, host_source, project_source] {
            nft(
                second,
                &[
                    "add",
                    "rule",
                    "inet",
                    "fixture_receive",
                    chain,
                    "iifname",
                    &format!("\"{LINK}\""),
                    "ip",
                    "saddr",
                    &source.to_string(),
                    "ip",
                    "daddr",
                    &destination.to_string(),
                    "udp",
                    "dport",
                    &UDP.to_string(),
                    "counter",
                ],
            );
        }
    }
    let mut receiver = listen(Some(server), destination.into());
    for source in [foreign_source, host_source, project_source] {
        send(&injector, source.into(), destination.into());
    }
    assert_eq!(receiver.wait().unwrap().code(), Some(42));
    // Each packet crosses two veth pairs and a bridge in softirq context:
    // wait, bounded, until the guard has seen all three.
    let deadline = Instant::now() + Duration::from_secs(5);
    while ingress_counters(second, "before") != [1, 1, 1] {
        assert!(Instant::now() < deadline, "mesh ingress packets not seen");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(ingress_counters(second, "after"), [0, 0, 1]);
    nft(second, &["delete", "table", "inet", "fixture_receive"]);
    ip(&["link", "del", "transit-inject"]);
}

/// Counters on both sides of the production forward guard for one TCP flow.
fn forward_counters(host: &Guest, chain: &str) -> u64 {
    let output = nft(
        host,
        &["-j", "list", "chain", "inet", "fixture_forward", chain],
    );
    serde_json::from_slice::<serde_json::Value>(&output).unwrap()["nftables"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["rule"]["expr"].as_array())
        .flatten()
        .filter_map(|expression| expression["counter"]["packets"].as_u64())
        .sum()
}

/// A guest that routes another project's /20 through its gateway, as a
/// compromised one could, reaches the sending host's forward hook. Counters
/// on both sides of the production forward guard show the guard is what
/// refuses the connection, not a missing route.
fn verify_cross_project_forward(
    first: &Guest,
    client: &Guest,
    gateway: Ipv4Addr,
    source: Ipv4Addr,
    destination: Ipv4Addr,
    connect: impl Fn(Ipv4Addr) -> bool,
) {
    let prefix = "10.128.16.0/20";
    let via = gateway.to_string();
    ip(&["-n", client.0, "route", "add", prefix, "via", &via]);
    nft(first, &["add", "table", "inet", "fixture_forward"]);
    for (chain, priority) in [("before", -101), ("after", -99)] {
        nft(
            first,
            &[
                "add",
                "chain",
                "inet",
                "fixture_forward",
                chain,
                &format!("{{ type filter hook forward priority {priority}; policy accept; }}"),
            ],
        );
        nft(
            first,
            &[
                "add", "rule", "inet", "fixture_forward", chain,
                "ip", "saddr", &source.to_string(),
                "ip", "daddr", &destination.to_string(),
                "tcp", "dport", &UDP.to_string(),
                "counter",
            ],
        );
    }
    assert!(!connect(destination), "cross-project connection succeeded");
    // The SYN crosses a veth pair and the bridge in softirq context.
    let deadline = Instant::now() + Duration::from_secs(2);
    while forward_counters(first, "before") == 0 {
        assert!(Instant::now() < deadline, "cross-project SYN never reached the forward hook");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(forward_counters(first, "after"), 0, "forward guard passed a cross-project SYN");
    nft(first, &["delete", "table", "inet", "fixture_forward"]);
    ip(&["-n", client.0, "route", "del", prefix, "via", &via]);
}

/// After detach the guest namespace remains but holds no project route.
fn assert_no_project_routes(guest: &Guest) {
    let routes = ip(&["-n", guest.0, "-4", "-j", "route", "show"]);
    let routes: serde_json::Value = serde_json::from_slice(&routes.stdout).unwrap();
    let left: Vec<_> = routes
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|route| route["dst"].as_str())
        .filter(|dst| dst.starts_with("10.128."))
        .collect();
    assert!(left.is_empty(), "{} keeps project routes after detach: {left:?}", guest.0);
}
fn controller(host: &Guest) -> (tempfile::TempDir, Lab) {
    let engine = Linux::new_routed_fixture(
        LinuxConfig {
            ip: tool("/usr/sbin/ip"),
            nft: tool("/usr/sbin/nft"),
            nsenter: tool("/usr/bin/nsenter"),
            conntrack: tool("/usr/sbin/conntrack"),
            uplink: None,
            denied: vec![],
            upstream: None,
            dns_port: DNS,
        },
        host.ns(),
        LINK.into(),
    ).unwrap();
    let journal = tempfile::tempdir().unwrap();
    std::fs::set_permissions(
        journal.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let floors = AuthorityFloors::new(None, Default::default(), Default::default(), Default::default(), Default::default());
    let driver = ProjectNetworks::open(
        &journal.path().canonicalize().unwrap(),
        Range { base: Ipv4Addr::new(10, 161, 0, 0), prefix: 24, project_prefix: 27 },
        &floors,
        engine,
    ).unwrap();
    (journal, Lab { id: 0, driver, floors })
}

fn attach(
    lab: &mut Lab,
    network: Network,
    guest: &Guest,
    identity: u128,
    address: Ipv4Addr,
) -> AttachmentHandle {
    lab.id += 1;
    let mut spec = attachment(network, identity, "routed", Egress::None);
    let clock = lab.driver.clock().unwrap();
    spec.deadline = Some(Deadline { millis: n(clock.millis.get() + 60_000), ..clock });
    let result = lab.driver.execute(
        n(lab.id),
        Command::AttachRouted(spec, address),
        Some(&guest.ns()),
        &lab.floors,
    ).unwrap();
    let Outcome::Attached(handle, actual) = result else {
        panic!("routed attach: {result:?}");
    };
    assert_eq!(actual, address);
    handle
}

pub(super) fn run() {
    let first = host(FIRST);
    let second = host(SECOND);
    ip(&["link", "add", TRANSIT, "type", "bridge"]);
    ip(&["link", "set", TRANSIT, "up"]);
    connect_transit(&first, "a", "198.18.1.1/29");
    connect_transit(&second, "b", "198.18.1.2/29");

    let (_journal_a, mut a) = controller(&first);
    let (_journal_b, mut b) = controller(&second);
    let project = network(50);
    let other = network(51);
    let a_slice = Subnet { base: Ipv4Addr::new(10, 128, 0, 0), prefix: 26 };
    let b_slice = Subnet { base: Ipv4Addr::new(10, 128, 0, 64), prefix: 26 };
    let other_slice = Subnet { base: Ipv4Addr::new(10, 128, 16, 0), prefix: 26 };
    for (host, destination, via) in [
        (FIRST, "10.128.0.64/26", "198.18.1.2"),
        (FIRST, "10.128.16.0/26", "198.18.1.2"),
        (SECOND, "10.128.0.0/26", "198.18.1.1"),
    ] {
        ip(&["-n", host, "route", "add", destination, "via", via, "dev", LINK, "proto", "99"]);
    }
    assert_eq!(a.run(Command::EnsureRouted(project, a_slice)), Outcome::Ensured(a_slice));
    assert_eq!(b.run(Command::EnsureRouted(project, b_slice)), Outcome::Ensured(b_slice));
    assert_eq!(b.run(Command::EnsureRouted(other, other_slice)), Outcome::Ensured(other_slice));
    let client = Guest::new("cnv-routed-src");
    let server = Guest::new("cnv-routed-dst");
    let foreign = Guest::new("cnv-routed-foreign");
    let a_address = Ipv4Addr::new(10, 128, 0, 2);
    let b_address = Ipv4Addr::new(10, 128, 0, 66);
    let q_address = Ipv4Addr::new(10, 128, 16, 2);
    let a_handle = attach(&mut a, project, &client, 201, a_address);
    let b_handle = attach(&mut b, project, &server, 202, b_address);
    let q_handle = attach(&mut b, other, &foreign, 203, q_address);
    // With Egress::None a routed workload still routes its project's /20
    // through its gateway, or a connection to another host's replica fails
    // in its own namespace before a packet leaves it.
    for (guest, slice, prefix) in [
        (&client, a_slice, "10.128.0.0/20"),
        (&server, b_slice, "10.128.0.0/20"),
        (&foreign, other_slice, "10.128.16.0/20"),
    ] {
        let routes = ip(&["-n", guest.0, "-4", "-j", "route", "show"]);
        let routes: serde_json::Value = serde_json::from_slice(&routes.stdout).unwrap();
        let routes: Vec<_> = routes
            .as_array()
            .unwrap()
            .iter()
            .map(|route| (route["dst"].as_str().unwrap_or_default(), route["gateway"].as_str()))
            .collect();
        let gateway = slice.gateway().to_string();
        assert!(
            routes.contains(&(prefix, Some(gateway.as_str()))),
            "{} lacks {prefix} via {gateway}: {routes:?}",
            guest.0
        );
        assert!(!routes.iter().any(|(dst, _)| *dst == "default"), "{} has a default route", guest.0);
    }
    println!("native packet proof: routed workloads route their project prefix through the gateway");

    let executable = std::env::current_exe().unwrap();
    // Placing a routed workload must not close the mesh gate: the worker's
    // check refuses any unicast route around it, and kernel IPv6 on a
    // project port would add an fe80::/64 route through that port.
    for guest in [FIRST, SECOND, client.0, server.0, foreign.0] {
        assert_ipv4_only(Some(guest));
    }
    for host in [&first, &second] {
        let check = host.command(&executable).args(["--mesh-route-check", LINK]).output().unwrap();
        assert!(
            check.status.success(),
            "{} fails the mesh route check: {}",
            host.0,
            String::from_utf8_lossy(&check.stderr)
        );
    }
    println!("native packet proof: routed attachments keep the mesh route check passing");
    let connect = |address: Ipv4Addr| client.command(&executable)
        .args(["--try-routed-tcp", &address.to_string()]).status().unwrap().success();
    let mut endpoint = listener(Some(&server), "--listen-routed-tcp", b_address.into());
    assert!(connect(b_address));
    assert!(endpoint.wait().unwrap().success());
    let mut other_endpoint = listener(Some(&foreign), "--listen-routed-tcp", q_address.into());
    assert!(!connect(q_address));
    verify_cross_project_forward(&first, &client, a_slice.gateway(), a_address, q_address, connect);
    println!("native packet proof: the forward guard refuses another project's prefix routed through the gateway");
    other_endpoint.kill().unwrap();
    other_endpoint.wait().unwrap();
    assert!(!client.ping(b_slice.gateway()));
    assert!(!client.ping("198.18.1.2"));
    verify_mesh_ingress(&second, &server, b_address);

    let resolver = a.driver.dns_server();
    let name = "routed.cnv";
    let mut query = client.command(&executable)
        .args(["--routed-tcp-dns", &a_slice.gateway().to_string(), name]).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        resolver.poll_project(|_, _, _| Some((vec![a_handle], (66..97)
            .map(|host| Ipv4Addr::new(10, 128, 0, host)).collect()))).unwrap();
        if let Some(status) = query.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        if Instant::now() >= deadline {
            query.kill().unwrap();
            query.wait().unwrap();
            panic!("TCP DNS fixture did not finish");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!a.driver.cleanup_slice(project, a_slice, Some(a_address), &a.floors).unwrap());
    assert!(!a.driver.cleanup_slice(project, a_slice, None, &a.floors).unwrap());
    a.detach(a_handle);
    assert_no_project_routes(&client);
    assert!(a.driver.cleanup_slice(project, a_slice, Some(a_address), &a.floors).unwrap());
    b.detach(b_handle);
    b.detach(q_handle);
    assert_no_project_routes(&server);
    assert_no_project_routes(&foreign);
    println!("native packet proof: detach removes guest project routes while the namespace remains");
    assert!(a.driver.cleanup_slice(project, a_slice, None, &a.floors).unwrap());
    assert!(a.driver.cleanup_slice(project, a_slice, None, &a.floors).unwrap());
    assert!(b.driver.cleanup_slice(project, b_slice, None, &b.floors).unwrap());
    assert!(b.driver.cleanup_slice(other, other_slice, None, &b.floors).unwrap());
    ip(&["link", "del", TRANSIT]);
}
