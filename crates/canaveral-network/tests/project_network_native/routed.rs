use super::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

const FIRST: &str = "cnv-host-a";
const SECOND: &str = "cnv-host-b";
const LINK: &str = "mesh-fixture";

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

fn host(name: &'static str) -> Guest {
    let host = Guest::new(name);
    let output = host.command(Path::new("/usr/sbin/sysctl"))
        .args(["-qw", "net.ipv4.ip_forward=1", "net.ipv4.conf.all.rp_filter=0", "net.ipv4.conf.default.rp_filter=0"])
        .output().unwrap();
    assert!(output.status.success());
    host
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
    ip(&["link", "add", "transit-a", "type", "veth", "peer", "name", "transit-b"]);
    for (host, name, transit) in [(FIRST, "transit-a", "198.18.1.1/30"), (SECOND, "transit-b", "198.18.1.2/30")] {
        ip(&["link", "set", name, "netns", host]);
        ip(&["-n", host, "link", "set", name, "name", LINK]);
        ip(&["-n", host, "addr", "add", transit, "dev", LINK]);
        ip(&["-n", host, "link", "set", LINK, "up"]);
    }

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

    let executable = std::env::current_exe().unwrap();
    let connect = |address: Ipv4Addr| client.command(&executable)
        .args(["--try-routed-tcp", &address.to_string()]).status().unwrap().success();
    let mut endpoint = listener(Some(&server), "--listen-routed-tcp", b_address.into());
    assert!(connect(b_address));
    assert!(endpoint.wait().unwrap().success());
    let mut other_endpoint = listener(Some(&foreign), "--listen-routed-tcp", q_address.into());
    assert!(!connect(q_address));
    other_endpoint.kill().unwrap();
    other_endpoint.wait().unwrap();
    assert!(!client.ping(b_slice.gateway()));
    assert!(!client.ping("198.18.1.2"));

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
    assert!(!a.driver.cleanup_routed(project, a_slice, Some(a_address), &a.floors).unwrap());
    assert!(!a.driver.cleanup_routed(project, a_slice, None, &a.floors).unwrap());
    a.detach(a_handle);
    assert!(a.driver.cleanup_routed(project, a_slice, Some(a_address), &a.floors).unwrap());
    b.detach(b_handle);
    b.detach(q_handle);
    assert!(a.driver.cleanup_routed(project, a_slice, None, &a.floors).unwrap());
    assert!(a.driver.cleanup_routed(project, a_slice, None, &a.floors).unwrap());
    assert!(b.driver.cleanup_routed(project, b_slice, None, &b.floors).unwrap());
    assert!(b.driver.cleanup_routed(other, other_slice, None, &b.floors).unwrap());
}
