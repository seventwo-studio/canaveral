use super::tests::private_runtime;
use super::*;
use crate::{AppliedRevision, EnforcedPeer, PrivateKey};
use gotatun::x25519;
use std::io::{BufRead, BufReader};
use std::net::Ipv6Addr;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

const PREFIX: &str = "198.18.221.0/24";
const PREFIX6: &str = "fd42:7a3e:221::/64";
const SPARE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(198, 18, 221, 77));
/// A foreign utun's own address stays outside the prefix: the shadow scan
/// would rightly refuse an unrelated interface address inside it.
const FOREIGN: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(198, 18, 222, 3));

fn ip(node: u8) -> IpAddr {
    [198, 18, 221, node].into()
}

fn ip6(node: u8) -> IpAddr {
    Ipv6Addr::new(0xfd42, 0x7a3e, 0x221, 0, 0, 0, 0, node.into()).into()
}

fn key(private: u8) -> PublicKey {
    *x25519::PublicKey::from(&x25519::StaticSecret::from([private; 32])).as_bytes()
}

fn prefix() -> OverlayPrefix {
    OverlayPrefix::new(ip(0), 24).unwrap()
}

fn prefix6() -> OverlayPrefix {
    OverlayPrefix::new(ip6(0), 64).unwrap()
}

fn scope() -> Scope {
    Scope {
        installation: Uuid::from_u128(17),
        epoch: 1,
    }
}

fn node_id(node: u8) -> NodeId {
    Uuid::from_u128(node.into())
}

/// Print the label of an assertion that observed a failure, then fail.
fn fail(label: &str, detail: impl std::fmt::Display) -> ! {
    println!("WIRE_ASSERT_FAIL {label}");
    panic!("{label}: {detail}");
}

/// Assertions that failed but let the fixture go on, so the checks after
/// them still run. Each prints its label when it fails; the fixture fails at
/// its end if any did.
#[derive(Default)]
struct Deferred(Vec<String>);

impl Deferred {
    fn fail(&mut self, label: &str, detail: impl std::fmt::Display) {
        println!("WIRE_ASSERT_FAIL {label}");
        eprintln!("{label}: {detail}");
        self.0.push(format!("{label}: {detail}"));
    }

    fn finish(self) {
        assert!(self.0.is_empty(), "failed assertions: {:?}", self.0);
    }
}

/// A negative window observed egress: the lo0 capture recorded `captured`
/// datagrams from the watched socket. Only this line qualifies a mutation
/// run; a timeout or a missing precondition is a plain fixture failure.
fn egress_observed(label: &str, captured: usize, detail: impl std::fmt::Display) -> ! {
    println!("WIRE_ASSERT_FAIL {label} captured={captured}");
    panic!("{label}: {detail}; the lo0 capture recorded {captured} adapter datagrams");
}

fn until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn configure(
    runtime: PathBuf,
    clock: MacosClock,
    node: u8,
    private: u8,
    listen: SocketAddr,
    peer_tunnel: Option<u16>,
) -> MacosAdapter {
    let mut adapter = MacosAdapter::open(
        MacosConfig {
            scope: scope(),
            node: node_id(node),
            overlay_prefixes: vec![prefix()],
            underlay: "lo0".into(),
            runtime,
        },
        clock,
    )
    .expect("open macOS mesh adapter and routing socket");
    // The other fixture node's utun and the loopback route to its own
    // address are the only foreign routes tolerated inside the prefix.
    let routing = adapter.routing.get_mut();
    routing.scope_for_fixture();
    routing.tolerate_fixture_peer(Some(ip(3 - node)), peer_tunnel);
    adapter
        .configure(&InterfaceConfig {
            scope: scope(),
            node: node_id(node),
            private_key: PrivateKey::new([private; 32]),
            overlay_addresses: [ip(node)].into(),
            listen,
        })
        .expect("configure owned utun and bound UDP socket");
    adapter
}

fn enforcement(revision: u64, addresses: &[IpAddr], private: u8) -> Enforcement {
    let host = EnforcedPeer {
        allowed_addresses: addresses.iter().copied().collect(),
        grace: None,
    };
    let peers = if private == 0 {
        BTreeMap::new()
    } else {
        [(key(private), host)].into()
    };
    Enforcement {
        stamp: AppliedRevision { epoch: 1, revision },
        peers,
    }
}

fn apply_to(
    a: &mut MacosAdapter,
    revision: u64,
    remote: u8,
    addresses: &[IpAddr],
    private: u8,
    endpoint: SocketAddr,
) {
    let expected = enforcement(revision, addresses, private);
    a.install(&expected)
        .expect("install macOS host routes and WireGuard peers");
    assert_eq!(
        a.read_back().expect("native macOS WireGuard read-back"),
        Some(expected)
    );
    if private != 0 {
        a.set_path(identity(remote, private), Some(Path::Direct(endpoint)))
            .unwrap();
        assert_eq!(a.kernel_endpoints().unwrap()[&key(private)], Some(endpoint));
    }
}

fn apply(a: &mut MacosAdapter, revision: u64, remote: u8, private: u8, endpoint: SocketAddr) {
    let addresses: &[IpAddr] = if remote == 2 {
        &[ip(2), SPARE]
    } else {
        &[ip(remote)]
    };
    apply_to(a, revision, remote, addresses, private, endpoint);
}

fn identity(node: u8, private: u8) -> PeerIdentity {
    PeerIdentity {
        node: node_id(node),
        incarnation: 1,
        public_key: key(private),
    }
}

fn gate(adapter: &MacosAdapter, minimum: u64, millis: u64) -> Gate {
    Gate {
        deadline: adapter.shared.now() + Duration::from_millis(millis),
        required_revision: minimum,
        epoch: 1,
    }
}

fn grant(adapter: &mut MacosAdapter, minimum: u64, millis: u64) {
    let gate = gate(adapter, minimum, millis);
    adapter.set_gate(Some(gate)).expect("set macOS mesh grant");
}

fn local_socket() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").unwrap()
}

fn free_loopback() -> SocketAddr {
    local_socket().local_addr().unwrap()
}

fn tunnel_index(adapter: &MacosAdapter) -> u16 {
    let tunnel = adapter.interface_name().unwrap();
    system::interface_index(&CString::new(tunnel).unwrap()).unwrap()
}

fn overlay_socket(adapter: &MacosAdapter, node: u8) -> UdpSocket {
    overlay_socket_on(tunnel_index(adapter), node)
}

fn overlay_socket_on(index: u16, node: u8) -> UdpSocket {
    system::bind_udp(SocketAddr::new(ip(node), 0), index).unwrap()
}

fn next_payload() -> [u8; 8] {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed).to_be_bytes()
}

fn window(expected: bool) -> Duration {
    if expected {
        Duration::from_secs(3)
    } else {
        Duration::from_millis(300)
    }
}

/// Delivery from `sender` to `receiver` must happen.
fn delivery(sender: &UdpSocket, receiver: &UdpSocket, label: &str) {
    if let Err(detail) = watch_delivery(sender, receiver, true) {
        fail(label, detail);
    }
}

/// A negative window: what was delivered, if anything. The caller judges it
/// together with the capture.
fn leak(sender: &UdpSocket, receiver: &UdpSocket) -> Option<String> {
    watch_delivery(sender, receiver, false).ok()
}

/// Send repeatedly from `sender` and watch `receiver` for the window. Both
/// adapters move packets on their own driver threads. Ok describes a
/// delivery, Err its absence.
fn watch_delivery(
    sender: &UdpSocket,
    receiver: &UdpSocket,
    expected: bool,
) -> Result<String, String> {
    let payload = next_payload();
    let until = Instant::now() + window(expected);
    let destination = receiver.local_addr().unwrap();
    receiver.set_nonblocking(true).unwrap();
    let mut last_send = None;
    let mut last_error = None;
    let mut buffer = [0; 128];
    while Instant::now() < until {
        if last_send.is_none_or(|sent: Instant| sent.elapsed() >= Duration::from_millis(30)) {
            last_send = Some(Instant::now());
            if let Err(error) = sender.send_to(&payload, destination) {
                last_error = Some(error);
            }
        }
        if let Some((size, source)) = nonblocking(receiver.recv_from(&mut buffer)).unwrap() {
            if buffer[..size] != payload {
                continue;
            }
            assert_eq!(source, sender.local_addr().unwrap());
            return Ok(format!("overlay delivery to {destination}"));
        }
        thread::sleep(Duration::from_millis(1));
    }
    Err(format!(
        "expected overlay delivery to {destination}, last send error {last_error:?}"
    ))
}

fn check_relay(adapter: &mut MacosAdapter) {
    let first = local_socket();
    let second = local_socket();
    let listener = free_loopback();
    adapter.bind_relay(listener).unwrap();
    let endpoints = [first.local_addr().unwrap(), second.local_addr().unwrap()];
    let pair = Pair::new(identity(1, 11), identity(3, 44)).unwrap();
    let (gate, enforced) = {
        let admission = adapter.shared.admission.lock().unwrap();
        (admission.grant.unwrap(), admission.stamp.unwrap())
    };
    let mut registration = crate::Registration {
        scope: scope(),
        relay: node_id(2),
        revision: 1,
        pair,
        sequence: 1,
        listener,
        endpoints,
        deadline: gate.deadline,
    };
    let mut buffer = [0; MAX_DATAGRAM_BYTES + 1];
    let payload = b"opaque macOS relay fixture";
    first.send_to(payload, listener).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some((size, from)) = adapter.receive_relay(listener, &mut buffer).unwrap() {
            assert_eq!(from, endpoints[0]);
            assert_eq!(&buffer[..size], payload);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "macOS relay listener did not receive UDP"
        );
        thread::sleep(Duration::from_millis(1));
    }

    let datagram = |registration| RelayDatagram {
        registration,
        enforced,
        gate,
        direction: crate::Direction::FirstToSecond,
        destination: endpoints[1],
        payload,
    };
    assert!(adapter.send_relay(datagram(registration)).unwrap());
    second
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (size, from) = second.recv_from(&mut buffer).unwrap();
    assert_eq!(from, listener);
    assert_eq!(&buffer[..size], payload);
    adapter.revoke_relay(pair).unwrap();
    registration.deadline = adapter.shared.now();
    assert!(!adapter.send_relay(datagram(registration)).unwrap());
}

fn route(arguments: &[&str]) -> Result<(), String> {
    let output = Command::new("/sbin/route")
        .arg("-n")
        .args(arguments)
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

/// The administrator-provisioned reject route that guards one prefix.
struct RejectRoute {
    family: &'static str,
    prefix: &'static str,
    gateway: &'static str,
    installed: bool,
}

impl RejectRoute {
    fn ipv4() -> Self {
        Self::provision("-inet", PREFIX, "127.0.0.1")
            .expect("macOS runner could not provision an IPv4 overlay reject route")
    }

    fn ipv6() -> Result<Self, String> {
        Self::provision("-inet6", PREFIX6, "::1")
    }

    fn provision(
        family: &'static str,
        prefix: &'static str,
        gateway: &'static str,
    ) -> Result<Self, String> {
        let mut guard = Self {
            family,
            prefix,
            gateway,
            installed: false,
        };
        guard.change("add")?;
        Ok(guard)
    }

    fn change(&mut self, verb: &str) -> Result<(), String> {
        route(&[
            verb,
            self.family,
            "-net",
            self.prefix,
            self.gateway,
            "-reject",
        ])?;
        self.installed = verb == "add";
        Ok(())
    }
}

impl Drop for RejectRoute {
    fn drop(&mut self) {
        if self.installed {
            let _ = self.change("delete");
        }
    }
}

/// An interface-scoped route on another interface, as `route` arguments
/// after the verb. Deleted on drop.
struct ScopedRoute {
    arguments: Vec<String>,
    installed: bool,
}

impl ScopedRoute {
    fn add(interface: &str, destination: &[&str]) -> Self {
        let mut arguments = vec!["-ifscope".to_owned(), interface.to_owned()];
        arguments.extend(destination.iter().map(|&part| part.to_owned()));
        arguments.extend(["-interface".to_owned(), interface.to_owned()]);
        let route_add: Vec<&str> = std::iter::once("add")
            .chain(arguments.iter().map(String::as_str))
            .collect();
        route(&route_add).expect("add an interface-scoped route on the foreign utun");
        Self {
            arguments,
            installed: true,
        }
    }

    fn delete(mut self) {
        self.remove().expect("delete the interface-scoped route");
    }

    fn remove(&mut self) -> Result<(), String> {
        let route_delete: Vec<&str> = std::iter::once("delete")
            .chain(self.arguments.iter().map(String::as_str))
            .collect();
        route(&route_delete)?;
        self.installed = false;
        Ok(())
    }
}

impl Drop for ScopedRoute {
    fn drop(&mut self) {
        if self.installed {
            let _ = self.remove();
        }
    }
}

/// Whether an IPv4 packet to `destination` comes out of `tunnel` within two
/// seconds. Other packets on the interface are skipped.
fn carried(tunnel: &mut Tunnel, destination: IpAddr) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut buffer = [0; 2048];
    while Instant::now() < deadline {
        match nonblocking(tunnel.read(&mut buffer)).unwrap() {
            Some(size) if size >= 24 && buffer[4] >> 4 == 4 => {
                let to: [u8; 4] = buffer[20..24].try_into().unwrap();
                if IpAddr::from(to) == destination {
                    return true;
                }
            }
            Some(_) => {}
            None => thread::sleep(Duration::from_millis(5)),
        }
    }
    false
}

/// An unscoped host route inside the prefix: one that bypasses the guard,
/// or an inert reject route that the full scan allows.
struct PlantedRoute {
    host: &'static str,
    installed: bool,
}

impl PlantedRoute {
    fn add(host: &'static str) -> Self {
        route(&["add", "-host", host, "127.0.0.1"]).expect("plant a route inside the prefix");
        Self {
            host,
            installed: true,
        }
    }

    fn reject(host: &'static str) -> Self {
        route(&["add", "-host", host, "127.0.0.1", "-reject"])
            .expect("add an inert reject route inside the prefix");
        Self {
            host,
            installed: true,
        }
    }

    fn delete(mut self) {
        route(&["delete", "-host", self.host]).expect("delete the planted route");
        self.installed = false;
    }
}

impl Drop for PlantedRoute {
    fn drop(&mut self) {
        if self.installed {
            let _ = route(&["delete", "-host", self.host]);
        }
    }
}

/// A tcpdump capture on lo0 of every UDP datagram leaving the watched
/// socket. Control datagrams sent from that same socket open and close the
/// window: the capture must record both, which shows its filter matches the
/// socket's sends at both ends, and the count covers exactly the datagrams
/// between them, without a fixed wait.
struct Capture {
    child: Child,
    file: PathBuf,
    _directory: tempfile::TempDir,
    begin: UdpSocket,
    end: UdpSocket,
}

impl Capture {
    /// `control` sends one datagram from the watched socket to an address.
    fn start(port: u16, control: &mut dyn FnMut(SocketAddr)) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("lo0.pcap");
        let (begin, end) = (local_socket(), local_socket());
        let mut child = Command::new("/usr/sbin/tcpdump")
            .args(["-i", "lo0", "-n", "-U", "-w"])
            .arg(&file)
            .arg(format!("udp and src port {port}"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start tcpdump on lo0");
        let stderr = child.stderr.take().unwrap();
        let (send, listening) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if line.contains("listening on") {
                    let _ = send.send(());
                }
            }
        });
        listening
            .recv_timeout(Duration::from_secs(5))
            .expect("tcpdump attached its filter to lo0");
        let capture = Self {
            child,
            file,
            _directory: directory,
            begin,
            end,
        };
        capture.control(control, true);
        capture
    }

    fn port(socket: &UdpSocket) -> u16 {
        socket.local_addr().unwrap().port()
    }

    /// Send a control datagram until the capture records it, and return the
    /// records so far.
    fn control(&self, control: &mut dyn FnMut(SocketAddr), begin: bool) -> Vec<(u16, u16)> {
        let (socket, what) = if begin {
            (&self.begin, "opening")
        } else {
            (&self.end, "closing")
        };
        let target = Self::port(socket);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            control(socket.local_addr().unwrap());
            let ports = std::fs::read(&self.file)
                .map(|bytes| captured_ports(&bytes))
                .unwrap_or_default();
            if ports.iter().any(|&(_, to)| to == target) {
                return ports;
            }
            assert!(
                Instant::now() < deadline,
                "tcpdump did not record the {what} control datagram from the watched socket"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The datagrams the watched socket sent between the two controls.
    fn finish(self, control: &mut dyn FnMut(SocketAddr)) -> usize {
        let ports = self.control(control, false);
        let (begin, end) = (Self::port(&self.begin), Self::port(&self.end));
        let first = ports.iter().position(|&(_, to)| to == begin).unwrap();
        let last = ports.iter().position(|&(_, to)| to == end).unwrap();
        ports[first..last]
            .iter()
            .filter(|&&(_, to)| to != begin)
            .count()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Source and destination ports of each IPv4 UDP record in a DLT_NULL pcap
/// file. A record still being written ends the list.
fn captured_ports(bytes: &[u8]) -> Vec<(u16, u16)> {
    let mut ports = Vec::new();
    let mut rest = bytes.get(24..).unwrap_or_default();
    while rest.len() >= 16 {
        let length = u32::from_ne_bytes(rest[8..12].try_into().unwrap()) as usize;
        let Some(record) = rest.get(16..16 + length) else {
            break;
        };
        // Four bytes of address family, then the IPv4 header.
        if let Some(packet) = record.get(4..).filter(|packet| packet.len() >= 20) {
            let header = usize::from(packet[0] & 15) * 4;
            if packet[0] >> 4 == 4 && packet[9] == 17 && packet.len() >= header + 4 {
                ports.push((
                    u16::from_be_bytes([packet[header], packet[header + 1]]),
                    u16::from_be_bytes([packet[header + 2], packet[header + 3]]),
                ));
            }
        }
        rest = &rest[16 + length..];
    }
    ports
}

fn checksum(parts: &[&[u8]]) -> u16 {
    let mut sum = 0u32;
    for part in parts {
        for chunk in part.chunks(2) {
            sum += u32::from(u16::from_be_bytes([chunk[0], *chunk.get(1).unwrap_or(&0)]));
        }
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// A plaintext IPv4 or IPv6 UDP packet with valid checksums.
fn udp_packet(source: SocketAddr, destination: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let length = 8 + payload.len();
    let mut udp = [
        &source.port().to_be_bytes()[..],
        &destination.port().to_be_bytes(),
        &(length as u16).to_be_bytes(),
        &[0, 0],
        payload,
    ]
    .concat();
    match (source.ip(), destination.ip()) {
        (IpAddr::V4(from), IpAddr::V4(to)) => {
            let mut header = [0u8; 20];
            header[0] = 0x45;
            header[2..4].copy_from_slice(&((20 + length) as u16).to_be_bytes());
            header[8] = 64;
            header[9] = 17;
            header[12..16].copy_from_slice(&from.octets());
            header[16..20].copy_from_slice(&to.octets());
            let sum = checksum(&[&header]);
            header[10..12].copy_from_slice(&sum.to_be_bytes());
            [&header[..], &udp].concat()
        }
        (IpAddr::V6(from), IpAddr::V6(to)) => {
            let pseudo = [
                &from.octets()[..],
                &to.octets(),
                &(length as u32).to_be_bytes(),
                &[0, 0, 0, 17],
            ]
            .concat();
            let sum = match checksum(&[&pseudo, &udp]) {
                0 => 0xffff,
                sum => sum,
            };
            udp[6..8].copy_from_slice(&sum.to_be_bytes());
            let mut header = [0u8; 40];
            header[0] = 0x60;
            header[4..6].copy_from_slice(&(length as u16).to_be_bytes());
            header[6] = 17;
            header[7] = 64;
            header[8..24].copy_from_slice(&from.octets());
            header[24..40].copy_from_slice(&to.octets());
            [&header[..], &udp].concat()
        }
        _ => panic!("mixed address families"),
    }
}

/// Addresses, ports and payload of a plaintext UDP packet.
fn parse_udp(packet: &[u8]) -> Option<(SocketAddr, SocketAddr, &[u8])> {
    let (from, to, udp): (IpAddr, IpAddr, &[u8]) = match packet.first()? >> 4 {
        4 => {
            let header = usize::from(packet[0] & 15) * 4;
            if packet.get(9) != Some(&17) {
                return None;
            }
            let from: [u8; 4] = packet.get(12..16)?.try_into().ok()?;
            let to: [u8; 4] = packet.get(16..20)?.try_into().ok()?;
            (from.into(), to.into(), packet.get(header..)?)
        }
        6 => {
            if packet.get(6) != Some(&17) {
                return None;
            }
            let from: [u8; 16] = packet.get(8..24)?.try_into().ok()?;
            let to: [u8; 16] = packet.get(24..40)?.try_into().ok()?;
            (from.into(), to.into(), packet.get(40..)?)
        }
        _ => return None,
    };
    let port = |offset: usize| {
        Some(u16::from_be_bytes(
            udp.get(offset..offset + 2)?.try_into().ok()?,
        ))
    };
    Some((
        SocketAddr::new(from, port(0)?),
        SocketAddr::new(to, port(2)?),
        udp.get(8..)?,
    ))
}

/// A remote peer simulated in this process: its own `Wire` on a loopback
/// UDP socket, standing in for the second host the runner does not have.
struct FakePeer {
    wire: Wire,
    udp: UdpSocket,
    next_timer: Instant,
    /// Handshake initiations received from the adapter.
    initiations: usize,
}

impl FakePeer {
    fn new(adapter: SocketAddr, local: &[IpAddr], routes: &[IpAddr]) -> Self {
        let mut wire = Wire::new(&PrivateKey::new([22; 32]), local.iter().copied().collect());
        wire.replace(
            [key(11)],
            routes.iter().map(|&address| (address, key(11))).collect(),
        )
        .unwrap();
        wire.set_endpoint(key(11), Some(adapter)).unwrap();
        let udp = local_socket();
        udp.set_nonblocking(true).unwrap();
        Self {
            wire,
            udp,
            next_timer: Instant::now(),
            initiations: 0,
        }
    }

    fn send(&self, output: Output) {
        if let Output::Network(destination, packet) = output {
            let _ = self.udp.send_to(packet.as_ref(), destination);
        }
    }

    /// Answer the adapter and return the plaintext packets it delivered.
    fn pump(&mut self) -> Vec<Vec<u8>> {
        let mut delivered = Vec::new();
        let mut buffer = [0; WIRE_LIMIT + 1];
        while let Some((size, source)) = nonblocking(self.udp.recv_from(&mut buffer)).unwrap() {
            if buffer.first() == Some(&1) {
                self.initiations += 1;
            }
            match self.wire.incoming(source, &buffer[..size]) {
                Some(Output::Tunnel(packet)) => delivered.push(packet.as_ref().to_vec()),
                Some(output) => self.send(output),
                None => {}
            }
        }
        if Instant::now() >= self.next_timer {
            self.next_timer = Instant::now() + TIMER_PERIOD;
            for output in self.wire.timers() {
                self.send(output);
            }
        }
        delivered
    }
}

/// Egress from an application socket to the fake peer must happen.
fn egress(app: &UdpSocket, peer: &mut FakePeer, far: SocketAddr, label: &str) {
    if let Err(detail) = watch_egress(app, peer, far, true) {
        fail(label, detail);
    }
}

/// From an application socket on the adapter's node to the fake peer. Ok
/// describes plaintext the peer received, Err its absence.
fn watch_egress(
    app: &UdpSocket,
    peer: &mut FakePeer,
    far: SocketAddr,
    expected: bool,
) -> Result<String, String> {
    let payload = next_payload();
    let until = Instant::now() + window(expected);
    let mut last_send = None;
    while Instant::now() < until {
        if last_send.is_none_or(|sent: Instant| sent.elapsed() >= Duration::from_millis(30)) {
            last_send = Some(Instant::now());
            let _ = app.send_to(&payload, far);
        }
        for packet in peer.pump() {
            let Some((from, to, data)) = parse_udp(&packet) else {
                continue;
            };
            if data == payload && to == far {
                assert_eq!(from, app.local_addr().unwrap());
                return Ok(format!("the fake peer received plaintext for {far}"));
            }
        }
        thread::sleep(Duration::from_millis(1));
    }
    Err(format!("no overlay egress reached the fake peer at {far}"))
}

/// From the fake peer to an application socket on the adapter's node.
fn ingress(peer: &mut FakePeer, near: SocketAddr, app: &UdpSocket, expected: bool, label: &str) {
    let payload = next_payload();
    let packet = udp_packet(near, app.local_addr().unwrap(), &payload);
    let until = Instant::now() + window(expected);
    let mut last_send = None;
    let mut buffer = [0; 128];
    app.set_nonblocking(true).unwrap();
    while Instant::now() < until {
        if last_send.is_none_or(|sent: Instant| sent.elapsed() >= Duration::from_millis(30)) {
            last_send = Some(Instant::now());
            if let Some(output) = peer.wire.outgoing(&packet) {
                peer.send(output);
            }
        }
        peer.pump();
        if let Some((size, from)) = nonblocking(app.recv_from(&mut buffer)).unwrap() {
            if buffer[..size] == payload {
                assert_eq!(from, near);
                if !expected {
                    fail(label, "the adapter delivered fake peer plaintext");
                }
                return;
            }
        }
        thread::sleep(Duration::from_millis(1));
    }
    if expected {
        fail(
            label,
            format!("no overlay ingress reached {}", app.local_addr().unwrap()),
        );
    }
}

/// Send from the watched adapter socket: the capture's control datagrams.
fn control_from(socket: &UdpSocket) -> impl FnMut(SocketAddr) + '_ {
    |to| {
        let _ = socket.send_to(b"capture control", to);
    }
}

/// End a negative window. Egress the capture recorded fails at `label`
/// with the count. Plaintext seen at the far end that the capture did not
/// record is a broken fixture, not a qualifying failure.
fn require_silence(
    capture: Capture,
    control: &mut dyn FnMut(SocketAddr),
    label: &str,
    seen: Option<String>,
) {
    let sent = capture.finish(control);
    if sent != 0 {
        egress_observed(
            label,
            sent,
            seen.as_deref().unwrap_or("datagrams left in the window"),
        );
    }
    if let Some(seen) = seen {
        panic!("{label}: fixture failure: {seen}, but the lo0 capture recorded nothing");
    }
}

/// Wait until the driver has finished a full pass that started after now.
fn driver_pass(shared: &Shared) {
    let passes = shared.test.passes.load(Ordering::SeqCst);
    shared.wake();
    until("a full driver pass", Duration::from_secs(5), || {
        shared.test.passes.load(Ordering::SeqCst) >= passes + 2
    });
}

/// The adapter's own UDP socket, to send capture controls from.
fn adapter_socket(adapter: &MacosAdapter) -> UdpSocket {
    adapter
        .shared
        .devices
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .udp
        .try_clone()
        .unwrap()
}

/// A negative egress check backed by a capture of everything the adapter's
/// UDP socket sends, so "the peer saw nothing" cannot hide a send. The window
/// is tied to the driver: it ends once the driver has read three of the test
/// datagrams and then finished another full pass. A failed driver reads
/// nothing, so then the window is the fixed one.
fn silent(
    a: &MacosAdapter,
    socket: &UdpSocket,
    app: &UdpSocket,
    peer: &mut FakePeer,
    far: SocketAddr,
    label: &str,
) {
    let capture = Capture::start(Capture::port(socket), &mut control_from(socket));
    let seen = if a.shared.failed.load(Ordering::SeqCst) {
        watch_egress(app, peer, far, false).ok()
    } else {
        let payload = next_payload();
        let observed = a.shared.test.observed.load(Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut last_send = None;
        while a.shared.test.observed.load(Ordering::SeqCst) < observed + 3 {
            // A timeout is not evidence of egress: it fails the fixture.
            assert!(
                Instant::now() < deadline,
                "{label}: fixture failure: the driver never read the test datagrams"
            );
            if last_send.is_none_or(|sent: Instant| sent.elapsed() >= Duration::from_millis(30)) {
                last_send = Some(Instant::now());
                let _ = app.send_to(&payload, far);
            }
            thread::sleep(Duration::from_millis(1));
        }
        driver_pass(&a.shared);
        plaintext_seen(peer, &payload)
    };
    require_silence(capture, &mut control_from(socket), label, seen);
}

fn plaintext_seen(peer: &mut FakePeer, payload: &[u8]) -> Option<String> {
    peer.pump()
        .iter()
        .any(|packet| parse_udp(packet).is_some_and(|(_, _, data)| data == payload))
        .then(|| "the fake peer received the plaintext".to_owned())
}

struct Process {
    child: Child,
    commands: ChildStdin,
    output: Receiver<String>,
    index: u16,
    name: CString,
}

impl Process {
    fn start(
        runtime: &std::path::Path,
        listen: SocketAddr,
        other: SocketAddr,
        other_tunnel: u16,
    ) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "macos::native::qualification::macos_wire_child",
                "--ignored",
                "--nocapture",
            ])
            .env("MESH_MACOS_RUNTIME", runtime)
            .env("MESH_MACOS_LISTEN", listen.to_string())
            .env("MESH_MACOS_PEER", other.to_string())
            .env("MESH_MACOS_PEER_TUNNEL", other_tunnel.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let commands = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, output) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                eprintln!("macOS fixture child {line}");
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        let mut process = Self {
            child,
            commands,
            output,
            index: 0,
            name: CString::default(),
        };
        let name = process.until("READY ");
        process.name = CString::new(name.trim_start_matches("READY ")).unwrap();
        process.index = system::interface_index(&process.name).unwrap();
        process
    }

    fn until(&mut self, prefix: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let line = self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| panic!("waiting for macOS fixture {prefix}: {error}"));
            if line.starts_with(prefix) {
                return line;
            }
        }
    }

    fn command(&mut self, command: &str) {
        writeln!(self.commands, "{command}").unwrap();
        self.until(&format!("OK {command}"));
    }

    /// Send a capture control datagram from the child's own UDP socket.
    fn control(&mut self) -> impl FnMut(SocketAddr) + '_ {
        |to| self.command(&format!("control {to}"))
    }

    /// A negative window for traffic from this node, backed by a capture of
    /// its UDP socket on `port`. The node runs in another process, so the
    /// window is the fixed one.
    fn silent(&mut self, port: u16, source: &UdpSocket, destination: &UdpSocket, label: &str) {
        let capture = Capture::start(port, &mut self.control());
        let seen = leak(source, destination);
        require_silence(capture, &mut self.control(), label, seen);
    }

    fn signal(&mut self, signal: &str) {
        let status = Command::new("/bin/kill")
            .arg(signal)
            .arg(self.child.id().to_string())
            .status()
            .unwrap();
        assert!(status.success(), "signal macOS fixture child {signal}");
        if signal == "-STOP" {
            until("the fixture child to stop", Duration::from_secs(2), || {
                let state = Command::new("/bin/ps")
                    .args(["-o", "state=", "-p", &self.child.id().to_string()])
                    .output()
                    .unwrap();
                String::from_utf8_lossy(&state.stdout)
                    .trim_start()
                    .starts_with('T')
            });
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn privileged_runner() {
    assert_eq!(
        std::env::var("MESH_MACOS_HOSTED").as_deref(),
        Ok("1"),
        "run this fixture only in the privileged hosted macOS job"
    );
    if let Ok(mutation) = std::env::var("MESH_MACOS_MUTATION") {
        println!("MUTATION {mutation}");
    }
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        eprintln!("FIXTURE_PANIC {}", info.to_string().replace('\n', " "));
        default(info);
    }));
}

#[test]
#[ignore = "requires privileged macOS utun and routing socket fixture"]
fn macos_wire_child() {
    privileged_runner();
    let runtime = PathBuf::from(std::env::var_os("MESH_MACOS_RUNTIME").unwrap());
    let listen = std::env::var("MESH_MACOS_LISTEN").unwrap().parse().unwrap();
    let peer = std::env::var("MESH_MACOS_PEER").unwrap().parse().unwrap();
    let peer_tunnel = std::env::var("MESH_MACOS_PEER_TUNNEL")
        .unwrap()
        .parse()
        .unwrap();
    let clock = MacosClock::open().expect("macOS boot UUID and Mach continuous clock");
    let mut adapter = configure(runtime, clock, 1, 11, listen, Some(peer_tunnel));
    let driver = adapter.packet_driver().unwrap().unwrap();
    println!("READY {}", adapter.interface_name().unwrap());
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        match line.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["apply", revision, private] => apply(
                &mut adapter,
                revision.parse().unwrap(),
                2,
                private.parse().unwrap(),
                peer,
            ),
            ["gate", minimum, lifetime] => grant(
                &mut adapter,
                minimum.parse().unwrap(),
                lifetime.parse().unwrap(),
            ),
            ["control", to] => {
                let devices = adapter.shared.devices.lock().unwrap();
                let udp = &devices.as_ref().unwrap().udp;
                udp.send_to(b"capture control", to.parse::<SocketAddr>().unwrap())
                    .unwrap();
            }
            ["tolerate", index] => adapter
                .routing
                .get_mut()
                .tolerate_fixture_peer(None, Some(index.parse().unwrap())),
            ["host-drift"] => {
                {
                    let devices = adapter.shared.devices.lock().unwrap();
                    let tunnel = &devices.as_ref().unwrap().tunnel;
                    adapter.routing.get_mut().delete(tunnel, SPARE).unwrap();
                }
                assert!(adapter.read_back().is_err());
                {
                    let devices = adapter.shared.devices.lock().unwrap();
                    let tunnel = &devices.as_ref().unwrap().tunnel;
                    adapter.routing.get_mut().add(tunnel, SPARE).unwrap();
                }
                assert!(adapter.read_back().unwrap().is_some());
            }
            ["uninstall"] => {
                adapter.uninstall().unwrap();
                driver.stop().unwrap();
                println!("OK uninstall");
                return;
            }
            other => panic!("unknown macOS fixture command {other:?}"),
        }
        println!("OK {line}");
    }
}

#[test]
#[ignore = "requires privileged macOS utun and routing socket fixture"]
fn macos_wire_fixture() {
    privileged_runner();
    let _guard = RejectRoute::ipv4();
    let mut foreign = Tunnel::open().expect("macOS runner cannot allocate utun via kernel control");
    let foreign_index = system::interface_index(foreign.name()).unwrap();
    let mut routing = RoutingSocket::open().expect("macOS runner cannot open PF_ROUTE");
    routing
        .verify_guard(SPARE, prefix())
        .expect("read provisioned overlay reject route");
    foreign
        .add_address(FOREIGN)
        .expect("macOS runner cannot add a utun IPv4 host address");
    foreign.up().expect("macOS runner cannot bring utun up");
    {
        println!("ASSERT preflight scoped route to a peer alias on the same host");
        let mut peer = Tunnel::open().expect("allocate preflight peer utun");
        peer.add_address(ip(4))
            .expect("configure preflight peer address");
        peer.up().expect("bring preflight peer utun up");
        let mut scoped = RoutingSocket::open().expect("open scoped preflight routing socket");
        scoped.scope_for_fixture();
        scoped
            .add(&foreign, ip(4))
            .expect("add scoped preflight route to peer alias");
        scoped
            .verify_host(&foreign, ip(4))
            .expect("read scoped preflight route");
        scoped
            .delete(&foreign, ip(4))
            .expect("delete scoped preflight route");
    }
    println!("PREFLIGHT macOS utun allocation, address ioctl, PF_ROUTE scoped host add/read/delete, and reject route passed");

    let runtime = private_runtime();
    let clock = MacosClock::open().unwrap();
    let (first, second) = (free_loopback(), free_loopback());
    // Negative windows capture node 1's UDP socket.
    let port = first.port();
    let mut b = configure(runtime.path().into(), clock, 2, 22, second, None);
    let b_driver = b.packet_driver().unwrap().unwrap();
    let mut a = Process::start(runtime.path(), first, second, tunnel_index(&b));
    b.routing
        .get_mut()
        .tolerate_fixture_peer(None, Some(a.index));
    let source = overlay_socket_on(a.index, 1);
    let destination = overlay_socket(&b, 2);

    // Each node's route monitor closes its gate on any route change inside
    // the prefix, the other node's included, so a node is granted again
    // after the other one changes routes.
    println!("ASSERT first-grant and required revision fencing, captured on lo0");
    a.command("apply 1 22");
    apply(&mut b, 1, 1, 11, first);
    grant(&mut b, 1, 60_000);
    a.silent(port, &source, &destination, "first-grant");
    a.command("gate 2 60000");
    a.silent(port, &source, &destination, "required-revision");
    a.command("gate 1 60000");
    delivery(&source, &destination, "granted-delivery");
    assert!(b
        .peer_stats(identity(1, 11))
        .unwrap()
        .unwrap()
        .last_handshake
        .is_some());
    delivery(&destination, &source, "granted-reply");
    println!("ASSERT macOS local relay UDP release");
    check_relay(&mut b);

    println!("ASSERT removal and zero-overlap rotation, captured on lo0");
    a.command("apply 2 0");
    a.command("gate 2 60000");
    grant(&mut b, 1, 60_000);
    a.silent(port, &source, &destination, "removed-peer");
    a.command("apply 3 33");
    a.command("gate 3 60000");
    grant(&mut b, 1, 60_000);
    a.silent(
        port,
        &destination,
        &source,
        "rotated-key-before-peer-update",
    );
    drop(destination);
    b.uninstall().expect("uninstall node 2 before rotation");
    // Uninstall removes the tunnel. Drop releases the installation/node lock
    // and ends the driver.
    drop(b);
    b_driver
        .stop()
        .expect("node 2 driver ends cleanly with its adapter");
    println!("STEP node 2 old adapter dropped before rotation reopen");
    let mut b = configure(runtime.path().into(), clock, 2, 33, second, Some(a.index));
    let b_driver = b.packet_driver().unwrap().unwrap();
    a.command(&format!("tolerate {}", tunnel_index(&b)));
    apply(&mut b, 2, 1, 11, first);
    grant(&mut b, 2, 60_000);
    a.command("gate 3 60000");
    let destination = overlay_socket(&b, 2);
    delivery(&source, &destination, "rotated-delivery");
    assert!(b
        .peer_stats(identity(1, 11))
        .unwrap()
        .unwrap()
        .last_handshake
        .is_some());

    println!("ASSERT missing native route fails read-back");
    a.command("host-drift");
    grant(&mut b, 2, 60_000);

    println!("ASSERT stopped adapter and deadline after continue, captured on lo0");
    a.command("gate 3 4000");
    delivery(&source, &destination, "short-grant-delivery");
    // One capture spans the stop: the child answers no control while stopped.
    let capture = Capture::start(port, &mut a.control());
    a.signal("-STOP");
    let stopped = leak(&source, &destination);
    let resume = Instant::now() + Duration::from_secs(4);
    until(
        "the stopped node's deadline",
        Duration::from_secs(5),
        || Instant::now() >= resume,
    );
    a.signal("-CONT");
    let resumed = leak(&source, &destination);
    // One capture covers both windows; a leak names the one it was seen in.
    let label = if stopped.is_some() {
        "stopped-adapter"
    } else {
        "deadline-after-continue"
    };
    require_silence(capture, &mut a.control(), label, stopped.or(resumed));
    a.command("gate 3 60000");
    delivery(&source, &destination, "renewed-after-continue");

    println!("ASSERT SIGKILL removes the owned utun and restart starts fenced, captured on lo0");
    a.signal("-KILL");
    assert!(!a.child.wait().unwrap().success());
    until(
        "the killed node's utun to go",
        Duration::from_secs(2),
        || system::interface_index(&a.name).is_err(),
    );
    routing
        .verify_guard(prefix().network, prefix())
        .expect("persistent overlay prefix survived daemon death");
    routing
        .verify_guard(SPARE, prefix())
        .expect("reject route survived daemon death");
    drop(source);
    let mut a = Process::start(runtime.path(), first, second, tunnel_index(&b));
    b.routing
        .get_mut()
        .tolerate_fixture_peer(None, Some(a.index));
    let source = overlay_socket_on(a.index, 1);
    grant(&mut b, 2, 60_000);
    a.silent(port, &source, &destination, "restart-fenced");
    a.command("apply 4 33");
    grant(&mut b, 2, 60_000);
    a.silent(port, &source, &destination, "restart-before-grant");
    a.command("gate 4 60000");
    delivery(&source, &destination, "restart-delivery");

    println!("ASSERT a scoped default elsewhere cannot carry overlay traffic; a scoped overlap is refused");
    // A failure here is evidence about the route guard, not a broken
    // fixture: it is recorded and the checks after it still run.
    let mut deferred = Deferred::default();
    {
        // Every Mac has per-interface scoped default routes. This checks
        // whether the guard still wins for a socket bound to such an
        // interface.
        let interface = foreign.name().to_str().unwrap().to_owned();
        let bound = system::bind_udp(SocketAddr::new(FOREIGN, 0), foreign_index)
            .expect("bind a UDP socket to the foreign utun");
        let scoped_default = ScopedRoute::add(&interface, &["default"]);
        let outside: IpAddr = [192, 0, 2, 1].into();
        bound
            .send_to(b"scoped default control", SocketAddr::new(outside, 9))
            .expect("the scoped default carries traffic outside the prefix");
        assert!(
            carried(&mut foreign, outside),
            "fixture failure: the scoped default did not carry the control datagram"
        );
        let sent = bound.send_to(b"overlay datagram", SocketAddr::new(ip(78), 9));
        let carried_out = carried(&mut foreign, ip(78));
        println!(
            "EVIDENCE scoped-default bound send to the overlay: send={}, left the foreign utun={carried_out}",
            match &sent {
                Ok(size) => format!("ok({size})"),
                Err(error) => format!("{error}"),
            }
        );
        if sent.is_ok() || carried_out {
            deferred.fail(
                "scoped-default-yields-guard",
                "a socket bound to another interface sent overlay traffic past the guard",
            );
        }
        if let Err(error) = b.read_back() {
            deferred.fail("scoped-default-tolerated", error);
        }
        scoped_default.delete();

        // A scoped route that covers the prefix wins over the guard for a
        // bound socket, so read-back must refuse it.
        let covering = ScopedRoute::add(&interface, &["-net", "198.18.0.0/16"]);
        bound
            .send_to(b"overlay datagram", SocketAddr::new(ip(78), 9))
            .expect("the covering scoped route carries overlay traffic");
        assert!(
            carried(&mut foreign, ip(78)),
            "fixture failure: the covering scoped route did not carry the datagram"
        );
        if b.read_back().is_ok() {
            deferred.fail(
                "scoped-overlap-refused",
                "a scoped route covering the prefix passed read-back",
            );
        }
        covering.delete();
        b.read_back()
            .expect("read-back passes once the scoped route is gone");
    }

    println!("ASSERT a foreign route inside the prefix fails read-back");
    let foreign_host = ip(78);
    routing
        .add(&foreign, foreign_host)
        .expect("macOS runner cannot add an unscoped utun host route");
    routing.verify_host(&foreign, foreign_host).unwrap();
    assert!(routing.verify_guard(foreign_host, prefix()).is_err());
    if b.read_back().is_ok() {
        deferred.fail(
            "foreign-route-read-back",
            "a shadowing route passed read-back",
        );
    }

    a.command("uninstall");
    assert!(a.child.wait().unwrap().success());
    b.uninstall().unwrap();
    b_driver.stop().unwrap();
    assert_eq!(
        system::interface_index(foreign.name()).unwrap(),
        foreign_index
    );
    routing.verify_host(&foreign, foreign_host).unwrap();
    routing.delete(&foreign, foreign_host).unwrap();
    assert!(
        !std::fs::read_dir(runtime.path()).unwrap().any(|entry| entry
            .unwrap()
            .path()
            .extension()
            .is_some_and(|ext| ext == "utun"))
    );
    deferred.finish();
}

/// The designated errnos that mean the runner does not permit IPv6 here,
/// matched by name, by number in an adapter error, or by the message the
/// route command prints. Anything else is a failure.
const IPV6_REFUSALS: [(i32, &str, &str); 3] = [
    (libc::EPERM, "EPERM", "Operation not permitted"),
    (libc::EACCES, "EACCES", "Permission denied"),
    (libc::EOPNOTSUPP, "EOPNOTSUPP", "Operation not supported"),
];

fn ipv6_refused(message: &str) -> Option<&'static str> {
    IPV6_REFUSALS
        .iter()
        .find(|(errno, _, text)| {
            message.contains(&format!("errno={errno}:")) || message.contains(text)
        })
        .map(|&(_, name, _)| name)
}

/// One adapter in the production route mode (unscoped host routes with a
/// link gateway), talking to a peer simulated in this process.
#[test]
#[ignore = "requires privileged macOS utun and routing socket fixture"]
fn macos_production_route_fixture() {
    privileged_runner();
    let mut guard = RejectRoute::ipv4();
    let guard6 = match RejectRoute::ipv6() {
        Ok(guard) => Some(guard),
        Err(error) => match ipv6_refused(&error) {
            Some(errno) => {
                println!("IPV6_UNAVAILABLE reject route {errno}: {error}");
                None
            }
            None => panic!("provision the IPv6 overlay reject route: {error}"),
        },
    };
    let runtime = private_runtime();
    let clock = MacosClock::open().unwrap();
    let mut prefixes = vec![prefix()];
    if guard6.is_some() {
        prefixes.push(prefix6());
    }
    let mut a = MacosAdapter::open(
        MacosConfig {
            scope: scope(),
            node: node_id(1),
            overlay_prefixes: prefixes,
            underlay: "lo0".into(),
            runtime: runtime.path().into(),
        },
        clock,
    )
    .expect("open the production-mode adapter");
    let listen = free_loopback();
    let interface = |local: &[IpAddr]| InterfaceConfig {
        scope: scope(),
        node: node_id(1),
        private_key: PrivateKey::new([11; 32]),
        overlay_addresses: local.iter().copied().collect(),
        listen,
    };
    let dual = guard6.is_some()
        && match a.configure(&interface(&[ip(1), ip6(1)])) {
            Ok(()) => true,
            Err(error) => match ipv6_refused(&error.to_string()) {
                Some(errno) => {
                    println!("IPV6_UNAVAILABLE utun address {errno}: {error}");
                    false
                }
                None => panic!("configure the dual-stack production adapter: {error}"),
            },
        };
    if !dual {
        a.configure(&interface(&[ip(1)]))
            .expect("configure the production adapter");
    }
    println!("STEP production adapter dual_stack={dual}");
    let driver = a.packet_driver().unwrap().unwrap();
    let (local, remote): (Vec<_>, Vec<_>) = if dual {
        (vec![ip(1), ip6(1)], vec![ip(2), ip6(2)])
    } else {
        (vec![ip(1)], vec![ip(2)])
    };
    let mut peer = FakePeer::new(listen, &remote, &local);
    let peer_endpoint = peer.udp.local_addr().unwrap();
    // Capture controls are sent from the adapter's own UDP socket.
    let socket = adapter_socket(&a);
    // Production applications bind to the overlay address without an
    // interface scope, so the unscoped host route decides the path.
    let app = UdpSocket::bind(SocketAddr::new(ip(1), 0)).expect("bind to the overlay address");
    let far = SocketAddr::new(ip(2), 4242);
    let near = SocketAddr::new(ip(2), 4243);

    println!("ASSERT production default drop, captured on lo0");
    apply_to(&mut a, 1, 2, &remote, 22, peer_endpoint);
    silent(&a, &socket, &app, &mut peer, far, "default-drop-egress");

    println!("ASSERT production required revision, captured on lo0");
    grant(&mut a, 2, 60_000);
    silent(
        &a,
        &socket,
        &app,
        &mut peer,
        far,
        "required-revision-egress",
    );

    println!("ASSERT production unscoped routes carry both directions");
    grant(&mut a, 1, 60_000);
    egress(&app, &mut peer, far, "production-egress");
    ingress(&mut peer, near, &app, true, "production-ingress");
    if dual {
        println!("ASSERT IPv6 overlay in both directions");
        let app6 = UdpSocket::bind(SocketAddr::new(ip6(1), 0)).expect("bind to the IPv6 overlay");
        egress(
            &app6,
            &mut peer,
            SocketAddr::new(ip6(2), 4242),
            "ipv6-egress",
        );
        ingress(
            &mut peer,
            SocketAddr::new(ip6(2), 4243),
            &app6,
            true,
            "ipv6-ingress",
        );
    }

    println!("ASSERT in-place renewal keeps sessions across the old deadline");
    let short = gate(&a, 1, 1_500);
    a.set_gate(Some(short)).expect("shorten the grant in place");
    a.set_gate(Some(gate(&a, 1, 60_000)))
        .expect("renew the grant in place");
    let initiations = peer.initiations;
    until("the replaced deadline", Duration::from_secs(3), || {
        a.shared.now() >= short.deadline
    });
    egress(&app, &mut peer, far, "in-place-renewal");
    if peer.initiations != initiations {
        fail("in-place-renewal", "renewal cleared the WireGuard session");
    }

    println!("ASSERT production deadline, captured on lo0");
    let expiring = gate(&a, 1, 800);
    a.set_gate(Some(expiring)).unwrap();
    until("the grant deadline", Duration::from_secs(2), || {
        a.shared.now() >= expiring.deadline
    });
    silent(&a, &socket, &app, &mut peer, far, "deadline-egress");

    // The mutation runs expect the deadline check to fail first, so the
    // stalled renewal, which also depends on it, comes after.
    grant(&mut a, 1, 60_000);
    egress(&app, &mut peer, far, "before-stalled-renewal");

    println!(
        "ASSERT a renewal stalled past the old deadline is a fresh admission, captured on lo0"
    );
    // The capture starts first: its startup must not use up the short grant.
    let capture = Capture::start(Capture::port(&socket), &mut control_from(&socket));
    a.set_gate(Some(gate(&a, 1, 1_000)))
        .expect("shorten the grant before the stalled renewal");
    let next = gate(&a, 1, 60_000);
    let queued = next_payload();
    {
        let app = app.try_clone().unwrap();
        let tunnel = a
            .shared
            .devices
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .tunnel
            .descriptor();
        let shared = Arc::clone(&a.shared);
        // Runs between the renewal decision and the assignment, with the
        // devices lock held, so the driver cannot take the datagram first.
        *a.shared.test.renewal.lock().unwrap() = Some(Box::new(move || {
            app.send_to(&queued, far).unwrap();
            until(
                "the stalled datagram in the utun",
                Duration::from_secs(2),
                || system::readable(tunnel).unwrap(),
            );
            shared.test.skew(Duration::from_secs(2));
        }));
    }
    a.set_gate(Some(next)).expect("renew across a stall");
    if a.shared.test.renewal.lock().unwrap().is_some() {
        panic!("stalled-renewal-egress: fixture failure: the stall hook did not run");
    }
    if a.peer_stats(identity(2, 22))
        .unwrap()
        .unwrap()
        .last_handshake
        .is_some()
    {
        fail(
            "stalled-renewal-egress",
            "the lapsed grant's session survived",
        );
    }
    driver_pass(&a.shared);
    let seen = plaintext_seen(&mut peer, &queued);
    require_silence(
        capture,
        &mut control_from(&socket),
        "stalled-renewal-egress",
        seen,
    );
    egress(&app, &mut peer, far, "after-stalled-renewal");

    a.set_gate(None)
        .expect("close the gate before the fresh admission");

    println!("ASSERT fresh admission discards input that lands during its drain, captured on lo0");
    let queued = next_payload();
    {
        let app = app.try_clone().unwrap();
        let tunnel = a
            .shared
            .devices
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .tunnel
            .descriptor();
        let udp = socket.try_clone().unwrap();
        let from = peer.udp.try_clone().unwrap();
        // A handshake the adapter would answer if it released it.
        let mut initiator = Wire::new(&PrivateKey::new([22; 32]), remote.iter().copied().collect());
        initiator
            .replace(
                [key(11)],
                local.iter().map(|&address| (address, key(11))).collect(),
            )
            .unwrap();
        initiator.set_endpoint(key(11), Some(listen)).unwrap();
        *a.shared.test.drain.lock().unwrap() = Some(Box::new(move || {
            app.send_to(&queued, far).unwrap();
            until(
                "the drain-time datagram in the utun",
                Duration::from_secs(2),
                || system::readable(tunnel).unwrap(),
            );
            // Read what was queued before, so the next datagram is the only one.
            let mut buffer = [0; WIRE_LIMIT + 1];
            while nonblocking(udp.recv_from(&mut buffer)).unwrap().is_some() {}
            let packet = udp_packet(
                SocketAddr::new(ip(2), 4244),
                SocketAddr::new(ip(1), 9),
                &queued,
            );
            let Some(Output::Network(to, init)) = initiator.outgoing(&packet) else {
                panic!("the fixture initiator produced no handshake");
            };
            from.send_to(init.as_ref(), to).unwrap();
            until(
                "the drain-time handshake at the adapter",
                Duration::from_secs(2),
                || system::readable(udp.as_raw_fd()).unwrap(),
            );
        }));
    }
    let capture = Capture::start(Capture::port(&socket), &mut control_from(&socket));
    grant(&mut a, 1, 60_000);
    if a.shared.test.drain.lock().unwrap().is_some() {
        panic!("fresh-admission-backlog: fixture failure: the drain hook did not run");
    }
    driver_pass(&a.shared);
    let seen = plaintext_seen(&mut peer, &queued);
    require_silence(
        capture,
        &mut control_from(&socket),
        "fresh-admission-backlog",
        seen,
    );
    egress(&app, &mut peer, far, "after-fresh-admission");

    println!("ASSERT a planted route inside the prefix is refused");
    egress(&app, &mut peer, far, "before-planted-route");
    {
        let _planted = PlantedRoute::add("198.18.221.79");
        if a.read_back().is_ok() {
            fail(
                "planted-route-read-back",
                "a shadowing route passed read-back",
            );
        }
        if a.set_gate(Some(gate(&a, 1, 60_000))).is_ok() {
            fail(
                "planted-route-grant",
                "a grant was renewed over a shadowing route",
            );
        }
        silent(&a, &socket, &app, &mut peer, far, "planted-route-egress");
    }
    grant(&mut a, 1, 60_000);
    egress(&app, &mut peer, far, "after-planted-route");

    println!("ASSERT any route change inside the prefix closes the gate until a full scan");
    let inert = PlantedRoute::reject("198.18.221.80");
    closed_by_monitor(&a, "route-add-closes-gate");
    a.read_back()
        .expect("an inert reject route passes the full scan");
    silent(&a, &socket, &app, &mut peer, far, "route-change-egress");
    grant(&mut a, 1, 60_000);
    egress(&app, &mut peer, far, "after-route-change");
    inert.delete();
    closed_by_monitor(&a, "route-delete-closes-gate");
    grant(&mut a, 1, 60_000);
    egress(&app, &mut peer, far, "after-route-delete");

    println!("ASSERT removing the reject route closes the gate");
    guard
        .change("delete")
        .expect("remove the IPv4 reject route");
    if a.read_back().is_ok() {
        fail(
            "guard-removed-read-back",
            "read-back passed without the guard",
        );
    }
    if a.set_gate(Some(gate(&a, 1, 60_000))).is_ok() {
        fail(
            "guard-removed-grant",
            "a grant was renewed without the guard",
        );
    }
    silent(&a, &socket, &app, &mut peer, far, "guard-removed-egress");
    guard.change("add").expect("restore the IPv4 reject route");
    grant(&mut a, 1, 60_000);
    egress(&app, &mut peer, far, "after-guard-restored");

    println!("ASSERT a packet driver panic closes admission");
    a.shared.test.inject_panic.store(true, Ordering::SeqCst);
    a.shared.wake();
    until(
        "the driver to end after a panic",
        Duration::from_secs(5),
        || driver.is_finished(),
    );
    if a.shared.admission.lock().unwrap().grant.is_some() {
        fail(
            "driver-panic-admission",
            "the grant survived a driver panic",
        );
    }
    silent(&a, &socket, &app, &mut peer, far, "driver-panic-egress");
    assert!(a.set_gate(Some(gate(&a, 1, 60_000))).is_err());

    println!("ASSERT a failed driver restarts after uninstall and configure, and the old handle stops only its own thread");
    // The capture controls' clone of the adapter's UDP socket would keep
    // its port bound through uninstall.
    drop(socket);
    a.uninstall().unwrap();
    a.configure(&interface(&local))
        .expect("configure again after the driver failure");
    let restarted = a.packet_driver().unwrap().unwrap();
    if driver.stop().is_ok() {
        fail(
            "driver-restart",
            "the failed driver's handle reported a clean stop",
        );
    }
    driver_pass(&a.shared);
    if restarted.is_finished() {
        fail("driver-restart", "the old handle stopped the new driver");
    }
    let socket = adapter_socket(&a);
    let app =
        UdpSocket::bind(SocketAddr::new(ip(1), 0)).expect("bind to the overlay address again");
    apply_to(&mut a, 2, 2, &remote, 22, peer_endpoint);
    silent(&a, &socket, &app, &mut peer, far, "driver-restart-fenced");
    grant(&mut a, 2, 60_000);
    egress(&app, &mut peer, far, "driver-restart-egress");

    println!("ASSERT production uninstall removes the utun and its host routes");
    let name = CString::new(a.interface_name().unwrap()).unwrap();
    a.uninstall().unwrap();
    restarted.stop().unwrap();
    until("the production utun to go", Duration::from_secs(2), || {
        system::interface_index(&name).is_err()
    });
    let mut routing = RoutingSocket::open().unwrap();
    routing
        .verify_guard(ip(2), prefix())
        .expect("the peer host route is gone and the guard covers it");
    drop(guard6);
}

/// The route monitor closes the gate on the driver's next pass.
fn closed_by_monitor(a: &MacosAdapter, label: &str) {
    a.shared.wake();
    let deadline = Instant::now() + Duration::from_secs(2);
    while a.shared.admission.lock().unwrap().grant.is_some() {
        if Instant::now() >= deadline {
            fail(label, "a route change inside the prefix left the gate open");
        }
        thread::sleep(Duration::from_millis(5));
    }
}
