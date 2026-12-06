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

/// Print the label the mutation runs look for, then fail.
fn fail(label: &str, detail: impl std::fmt::Display) -> ! {
    println!("WIRE_ASSERT_FAIL {label}");
    panic!("{label}: {detail}");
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
    // The other fixture node's kernel-created route to its own address is
    // the only foreign route tolerated inside the prefix.
    adapter.routing.get_mut().scope_for_fixture(&[ip(3 - node)]);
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
        deadline: adapter.clock.now() + Duration::from_millis(millis),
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

fn overlay_socket(adapter: &MacosAdapter, node: u8) -> UdpSocket {
    let tunnel = adapter.interface_name().unwrap();
    let index = system::interface_index(&CString::new(tunnel).unwrap()).unwrap();
    overlay_socket_on(index, node)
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

/// Send repeatedly from `sender` and watch `receiver`. Both adapters move
/// packets on their own driver threads.
fn delivery(sender: &UdpSocket, receiver: &UdpSocket, expected: bool, label: &str) {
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
            if !expected {
                fail(
                    label,
                    format!("unexpected overlay delivery to {destination}"),
                );
            }
            return;
        }
        thread::sleep(Duration::from_millis(1));
    }
    if expected {
        fail(
            label,
            format!("expected overlay delivery to {destination}, last send error {last_error:?}"),
        );
    }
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
    registration.deadline = adapter.clock.now();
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

/// An unscoped host route inside the prefix that bypasses the guard.
struct PlantedRoute(&'static str);

impl PlantedRoute {
    fn add(host: &'static str) -> Self {
        route(&["add", "-host", host, "127.0.0.1"]).expect("plant a route inside the prefix");
        Self(host)
    }
}

impl Drop for PlantedRoute {
    fn drop(&mut self) {
        let _ = route(&["delete", "-host", self.0, "127.0.0.1"]);
    }
}

/// A tcpdump capture on lo0 of every UDP datagram leaving one port. A
/// sentinel datagram marks the end of the window, so the count covers the
/// whole window without a fixed wait.
struct Capture {
    child: Child,
    file: PathBuf,
    _directory: tempfile::TempDir,
    port: u16,
    sentinel: u16,
}

impl Capture {
    fn start(port: u16) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("lo0.pcap");
        let sentinel = free_loopback().port();
        let mut child = Command::new("/usr/sbin/tcpdump")
            .args(["-i", "lo0", "-n", "-U", "-w"])
            .arg(&file)
            .arg(format!("udp and (src port {port} or dst port {sentinel})"))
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
        Self {
            child,
            file,
            _directory: directory,
            port,
            sentinel,
        }
    }

    /// The number of datagrams sent from the port before the sentinel.
    fn finish(mut self) -> usize {
        let marker = local_socket();
        let deadline = Instant::now() + Duration::from_secs(5);
        let counted = loop {
            marker
                .send_to(b"capture window ends", ("127.0.0.1", self.sentinel))
                .unwrap();
            let ports = std::fs::read(&self.file)
                .map(|bytes| captured_ports(&bytes))
                .unwrap_or_default();
            if let Some(end) = ports.iter().position(|&(_, to)| to == self.sentinel) {
                break ports[..end]
                    .iter()
                    .filter(|&&(from, _)| from == self.port)
                    .count();
            }
            assert!(
                Instant::now() < deadline,
                "tcpdump did not record the sentinel"
            );
            thread::sleep(Duration::from_millis(20));
        };
        let _ = self.child.kill();
        let _ = self.child.wait();
        counted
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

/// From an application socket on the adapter's node to the fake peer.
fn egress(app: &UdpSocket, peer: &mut FakePeer, far: SocketAddr, expected: bool, label: &str) {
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
                if !expected {
                    fail(label, format!("the fake peer received plaintext for {far}"));
                }
                return;
            }
        }
        thread::sleep(Duration::from_millis(1));
    }
    if expected {
        fail(
            label,
            format!("no overlay egress reached the fake peer at {far}"),
        );
    }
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

/// A negative egress check backed by a capture of everything the adapter's
/// UDP socket sends, so "the peer saw nothing" cannot hide a send.
fn silent(app: &UdpSocket, peer: &mut FakePeer, far: SocketAddr, port: u16, label: &str) {
    let capture = Capture::start(port);
    egress(app, peer, far, false, label);
    let sent = capture.finish();
    if sent != 0 {
        fail(
            label,
            format!("lo0 capture recorded {sent} adapter datagrams"),
        );
    }
}

struct Process {
    child: Child,
    commands: ChildStdin,
    output: Receiver<String>,
    index: u16,
    name: CString,
}

impl Process {
    fn start(runtime: &std::path::Path, listen: SocketAddr, other: SocketAddr) -> Self {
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
    let clock = MacosClock::open().expect("macOS boot UUID and Mach continuous clock");
    let mut adapter = configure(runtime, clock, 1, 11, listen);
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
        scoped.scope_for_fixture(&[]);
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
    let mut b = configure(runtime.path().into(), clock, 2, 22, second);
    let b_driver = b.packet_driver().unwrap().unwrap();
    let mut a = Process::start(runtime.path(), first, second);
    let source = overlay_socket_on(a.index, 1);
    let destination = overlay_socket(&b, 2);

    println!("ASSERT first-grant and required revision fencing");
    a.command("apply 1 22");
    apply(&mut b, 1, 1, 11, first);
    grant(&mut b, 1, 60_000);
    delivery(&source, &destination, false, "first-grant");
    a.command("gate 2 60000");
    delivery(&source, &destination, false, "required-revision");
    a.command("gate 1 60000");
    delivery(&source, &destination, true, "granted-delivery");
    assert!(b
        .peer_stats(identity(1, 11))
        .unwrap()
        .unwrap()
        .last_handshake
        .is_some());
    delivery(&destination, &source, true, "granted-reply");
    println!("ASSERT macOS local relay UDP release");
    check_relay(&mut b);

    println!("ASSERT removal and zero-overlap rotation");
    a.command("apply 2 0");
    delivery(&source, &destination, false, "removed-peer");
    a.command("apply 3 33");
    a.command("gate 3 60000");
    grant(&mut b, 1, 60_000);
    delivery(
        &destination,
        &source,
        false,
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
    let mut b = configure(runtime.path().into(), clock, 2, 33, second);
    let b_driver = b.packet_driver().unwrap().unwrap();
    apply(&mut b, 2, 1, 11, first);
    grant(&mut b, 2, 60_000);
    let destination = overlay_socket(&b, 2);
    delivery(&source, &destination, true, "rotated-delivery");
    assert!(b
        .peer_stats(identity(1, 11))
        .unwrap()
        .unwrap()
        .last_handshake
        .is_some());

    println!("ASSERT missing native route fails read-back");
    a.command("host-drift");

    println!("ASSERT stopped adapter and deadline after continue");
    a.command("gate 3 4000");
    delivery(&source, &destination, true, "short-grant-delivery");
    a.signal("-STOP");
    delivery(&source, &destination, false, "stopped-adapter");
    let resume = Instant::now() + Duration::from_secs(4);
    until(
        "the stopped node's deadline",
        Duration::from_secs(5),
        || Instant::now() >= resume,
    );
    a.signal("-CONT");
    delivery(&source, &destination, false, "deadline-after-continue");
    a.command("gate 3 60000");
    delivery(&source, &destination, true, "renewed-after-continue");

    println!("ASSERT SIGKILL removes the owned utun and restart starts fenced");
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
    let mut a = Process::start(runtime.path(), first, second);
    let source = overlay_socket_on(a.index, 1);
    delivery(&source, &destination, false, "restart-fenced");
    a.command("apply 4 33");
    delivery(&source, &destination, false, "restart-before-grant");
    a.command("gate 4 60000");
    delivery(&source, &destination, true, "restart-delivery");

    println!("ASSERT a foreign route inside the prefix fails read-back");
    let foreign_host = ip(78);
    routing
        .add(&foreign, foreign_host)
        .expect("macOS runner cannot add an unscoped utun host route");
    routing.verify_host(&foreign, foreign_host).unwrap();
    assert!(routing.verify_guard(foreign_host, prefix()).is_err());
    if b.read_back().is_ok() {
        fail(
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
}

/// An errno that means the runner does not permit IPv6 on a utun.
fn ipv6_refused(error: &io::Error) -> bool {
    let message = error.to_string();
    [libc::EPERM, libc::EACCES, libc::EOPNOTSUPP]
        .iter()
        .any(|errno| message.contains(&format!("errno={errno}:")))
}

/// One adapter in the production route mode (unscoped host routes with a
/// link gateway), talking to a peer simulated in this process.
#[test]
#[ignore = "requires privileged macOS utun and routing socket fixture"]
fn macos_production_route_fixture() {
    privileged_runner();
    let mut guard = RejectRoute::ipv4();
    let guard6 = RejectRoute::ipv6()
        .inspect_err(|error| println!("IPV6_UNAVAILABLE reject route: {error}"))
        .ok();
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
            Err(error) if ipv6_refused(&error) => {
                println!("IPV6_UNAVAILABLE utun address: {error}");
                false
            }
            Err(error) => panic!("configure the dual-stack production adapter: {error}"),
        };
    if !dual {
        a.configure(&interface(&[ip(1)]))
            .expect("configure the production adapter");
    }
    println!("STEP production adapter dual_stack={dual}");
    let name = CString::new(a.interface_name().unwrap()).unwrap();
    let driver = a.packet_driver().unwrap().unwrap();
    let (local, remote): (Vec<_>, Vec<_>) = if dual {
        (vec![ip(1), ip6(1)], vec![ip(2), ip6(2)])
    } else {
        (vec![ip(1)], vec![ip(2)])
    };
    let mut peer = FakePeer::new(listen, &remote, &local);
    let peer_endpoint = peer.udp.local_addr().unwrap();
    // Production applications bind to the overlay address without an
    // interface scope, so the unscoped host route decides the path.
    let app = UdpSocket::bind(SocketAddr::new(ip(1), 0)).expect("bind to the overlay address");
    let far = SocketAddr::new(ip(2), 4242);
    let near = SocketAddr::new(ip(2), 4243);

    println!("ASSERT production default drop, captured on lo0");
    apply_to(&mut a, 1, 2, &remote, 22, peer_endpoint);
    silent(&app, &mut peer, far, listen.port(), "default-drop-egress");

    println!("ASSERT production required revision, captured on lo0");
    grant(&mut a, 2, 60_000);
    silent(
        &app,
        &mut peer,
        far,
        listen.port(),
        "required-revision-egress",
    );

    println!("ASSERT production unscoped routes carry both directions");
    grant(&mut a, 1, 60_000);
    egress(&app, &mut peer, far, true, "production-egress");
    ingress(&mut peer, near, &app, true, "production-ingress");
    if dual {
        println!("ASSERT IPv6 overlay in both directions");
        let app6 = UdpSocket::bind(SocketAddr::new(ip6(1), 0)).expect("bind to the IPv6 overlay");
        egress(
            &app6,
            &mut peer,
            SocketAddr::new(ip6(2), 4242),
            true,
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
        a.clock.now() >= short.deadline
    });
    egress(&app, &mut peer, far, true, "in-place-renewal");
    if peer.initiations != initiations {
        fail("in-place-renewal", "renewal cleared the WireGuard session");
    }

    println!("ASSERT production deadline, captured on lo0");
    let expiring = gate(&a, 1, 800);
    a.set_gate(Some(expiring)).unwrap();
    until("the grant deadline", Duration::from_secs(2), || {
        a.clock.now() >= expiring.deadline
    });
    silent(&app, &mut peer, far, listen.port(), "deadline-egress");

    println!("ASSERT a planted route inside the prefix is refused");
    grant(&mut a, 1, 60_000);
    egress(&app, &mut peer, far, true, "before-planted-route");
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
        silent(&app, &mut peer, far, listen.port(), "planted-route-egress");
    }
    grant(&mut a, 1, 60_000);
    egress(&app, &mut peer, far, true, "after-planted-route");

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
    silent(&app, &mut peer, far, listen.port(), "guard-removed-egress");
    guard.change("add").expect("restore the IPv4 reject route");
    grant(&mut a, 1, 60_000);
    egress(&app, &mut peer, far, true, "after-guard-restored");

    println!("ASSERT a packet driver panic closes admission");
    a.shared.inject_panic.store(true, Ordering::SeqCst);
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
    silent(&app, &mut peer, far, listen.port(), "driver-panic-egress");
    assert!(driver.stop().is_err());
    assert!(a.set_gate(Some(gate(&a, 1, 60_000))).is_err());

    println!("ASSERT production uninstall removes the utun and its host routes");
    a.uninstall().unwrap();
    until("the production utun to go", Duration::from_secs(2), || {
        system::interface_index(&name).is_err()
    });
    let mut routing = RoutingSocket::open().unwrap();
    routing
        .verify_guard(ip(2), prefix())
        .expect("the peer host route is gone and the guard covers it");
    drop(guard6);
}
