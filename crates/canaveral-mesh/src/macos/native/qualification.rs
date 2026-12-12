use super::tests::private_runtime;
use super::*;
use crate::macos::filter::{self, block_rules, Anchor, BLOCK_ANCHOR};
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
/// The block rules file provisioning writes, as the installer would, and
/// every fixture adapter is configured with. Root-owned in `/var/run`, so
/// the adapter (root under sudo) trusts it.
const PROVISIONED: &str = "/var/run/canaveral-mesh-fixture.block.rules";

/// Replace the provisioned rules file atomically, mode 0644.
fn write_provisioned(rules: &[String]) {
    use std::os::unix::fs::PermissionsExt;
    let temporary = format!("{PROVISIONED}.new");
    std::fs::write(&temporary, rules_text(rules)).expect("write the provisioned rules file");
    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::rename(&temporary, PROVISIONED).expect("install the provisioned rules file");
}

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
            provisioning: PROVISIONED.into(),
            fixture_peers: fixture_peers(node),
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
        project_prefixes: Default::default(),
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
    carried_count(tunnel, destination, 1) > 0
}

/// How many IPv4 packets to `destination` come out of `tunnel` within two
/// seconds, stopping early at `expected`. Other packets are skipped.
fn carried_count(tunnel: &mut Tunnel, destination: IpAddr, expected: usize) -> usize {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut buffer = [0; 2048];
    let mut count = 0;
    while Instant::now() < deadline && count < expected {
        match nonblocking(tunnel.read(&mut buffer)).unwrap() {
            Some(size) if size >= 24 && buffer[4] >> 4 == 4 => {
                let to: [u8; 4] = buffer[20..24].try_into().unwrap();
                if IpAddr::from(to) == destination {
                    count += 1;
                }
            }
            Some(_) => {}
            None => thread::sleep(Duration::from_millis(5)),
        }
    }
    count
}

/// Send one datagram to `destination` from each socket, all routed out of
/// `tunnel`, an interface the adapter does not own, and require that the
/// packet filter dropped every one. Only the count read from `tunnel`
/// qualifies a mutation run.
fn dropped(tunnel: &mut Tunnel, senders: &[&UdpSocket], destination: IpAddr, label: &str) {
    for sender in senders {
        // The send may report the drop as an error; what leaves is counted.
        let sent = sender.send_to(b"overlay datagram", SocketAddr::new(destination, 9));
        println!(
            "STEP {label} send from {} to {destination}: {}",
            sender.local_addr().unwrap(),
            sent.map_or_else(|error| error.to_string(), |size| format!("ok({size})"))
        );
    }
    let left = carried_count(tunnel, destination, senders.len());
    println!(
        "EVIDENCE {label}: {left} of {} overlay datagrams left {}",
        senders.len(),
        tunnel.name().to_string_lossy()
    );
    if left > 0 {
        println!("WIRE_ASSERT_FAIL {label} captured={left}");
        panic!("{label}: {left} overlay datagrams left an interface the adapter does not own");
    }
}

/// The kernel's strong end-system check on input
/// (`net.inet.ip.check_interface`), turned off while it lives so that only
/// the packet filter decides what enters from another interface, and put
/// back as found when dropped.
struct WeakHost(Option<String>);

impl WeakHost {
    const NAME: &'static str = "net.inet.ip.check_interface";

    fn set(value: &str) -> bool {
        Command::new("/usr/sbin/sysctl")
            .arg(format!("{}={value}", Self::NAME))
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn start() -> Self {
        let found = Command::new("/usr/sbin/sysctl")
            .args(["-n", Self::NAME])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
        println!("STEP {} as found: {found:?}", Self::NAME);
        match found {
            Some(found) if found != "0" => {
                assert!(Self::set("0"), "turn off {} for the check", Self::NAME);
                Self(Some(found))
            }
            _ => Self(None),
        }
    }
}

impl Drop for WeakHost {
    fn drop(&mut self) {
        if let Some(found) = self.0.take() {
            let restored = Self::set(&found);
            println!("STEP {} restored to {found}: {restored}", Self::NAME);
        }
    }
}

/// The runner's primary IPv4 address: the source the unscoped default
/// route would use.
fn primary_address() -> IpAddr {
    let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
    socket.connect("192.0.2.1:9").unwrap();
    socket.local_addr().unwrap().ip()
}

/// Read `payload` from `from` on `receiver` within two seconds, counting
/// up to `sent` datagrams.
fn received(receiver: &UdpSocket, from: SocketAddr, payload: &[u8], sent: usize) -> usize {
    receiver.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut buffer = [0; 128];
    let mut received = 0;
    while Instant::now() < deadline && received < sent {
        match nonblocking(receiver.recv_from(&mut buffer)).unwrap() {
            Some((size, source)) if buffer[..size] == *payload && source == from => received += 1,
            Some(_) => {}
            None => thread::sleep(Duration::from_millis(5)),
        }
    }
    received
}

/// Write overlay-sourced datagrams for `receiver`, which is bound to a node's
/// overlay address, into `tunnel`, an interface the adapter does not own,
/// and require that the packet filter let none of them in. Only datagrams
/// the receiver read qualify a mutation run.
fn ingress_dropped(tunnel: &mut Tunnel, receiver: &UdpSocket, label: &str) {
    const SENT: usize = 3;
    let _weak = WeakHost::start();
    // Control: a datagram from outside the prefix for the runner's own
    // address arrives through the same interface, so a drop below is the
    // packet filter's and not the kernel's.
    let control = UdpSocket::bind(SocketAddr::new(primary_address(), 0)).unwrap();
    let outside = SocketAddr::new([198, 18, 222, 9].into(), 9);
    let payload = next_payload();
    let written = tunnel.write(&udp_packet(
        outside,
        control.local_addr().unwrap(),
        &payload,
    ));
    println!(
        "STEP {label} control write from {outside} to {}: {written:?}",
        control.local_addr().unwrap()
    );
    assert_eq!(
        received(&control, outside, &payload, 1),
        1,
        "fixture failure: a datagram written into {} did not reach {}",
        tunnel.name().to_string_lossy(),
        control.local_addr().unwrap()
    );
    let to = receiver.local_addr().unwrap();
    let from = SocketAddr::new(ip(78), 9);
    let payload = next_payload();
    for _ in 0..SENT {
        let written = tunnel.write(&udp_packet(from, to, &payload));
        println!(
            "STEP {label} write from {from} to {to} into {}: {written:?}",
            tunnel.name().to_string_lossy()
        );
    }
    let received = received(receiver, from, &payload, SENT);
    // Node 2's utun passes were in force throughout, so the check tested
    // them (and a widened pass, under the mutation).
    let passes = filter::anchor_rules(&pfctl(&["-a", &pass_anchor(2), "-v", "-s", "rules"], None))
        .map(Anchor::rules)
        .unwrap_or_default();
    assert!(
        passes.iter().any(|rule| rule.starts_with("pass in quick")),
        "fixture failure: node 2's pass anchor held no utun pass during {label}: {passes:?}"
    );
    println!(
        "EVIDENCE {label}: {received} of {SENT} overlay datagrams written into {} reached {to}",
        tunnel.name().to_string_lossy()
    );
    if received > 0 {
        println!("WIRE_ASSERT_FAIL {label} captured={received}");
        panic!(
            "{label}: {received} overlay datagrams entered from an interface the adapter does not own"
        );
    }
}

/// One pfctl run from the fixture, printed in full for pinning the parser:
/// `PFCTL_RECORD` lines carry the arguments, the outcome and each line of
/// both streams.
fn pfctl(arguments: &[&str], input: Option<&str>) -> filter::Run {
    let run = filter::bounded(filter::PFCTL, arguments, input, filter::PFCTL_LIMIT)
        .unwrap_or_else(|error| panic!("run pfctl {arguments:?}: {error}"));
    println!(
        "PFCTL_RECORD run pfctl {} success={}",
        arguments.join(" "),
        run.success
    );
    for line in run.stdout.lines() {
        println!("PFCTL_RECORD stdout {line}");
    }
    for line in run.stderr.lines() {
        println!("PFCTL_RECORD stderr {line}");
    }
    run
}

fn rules_text(rules: &[String]) -> String {
    rules.iter().map(|rule| format!("{rule}\n")).collect()
}

/// Every node whose pass anchor a fixture or the survey loads on this
/// runner. pf keeps listing a pass anchor after it is flushed, so a later
/// fixture finds the earlier ones' anchors listed before the block anchor.
const FIXTURE_NODES: [u8; 3] = [1, 2, 9];

/// The other fixture nodes, whose pass anchors `node`'s adapter tolerates
/// by exact name. Production has no such list: it exempts only its own.
fn fixture_peers(node: u8) -> Vec<NodeId> {
    FIXTURE_NODES
        .into_iter()
        .filter(|peer| *peer != node)
        .map(node_id)
        .collect()
}

/// The adapter's sibling check against the runner's pf, tolerating every
/// fixture node's pass anchor by exact name.
fn siblings_clear() -> Result<(), filter::FilterRefusal> {
    let fixture: Vec<String> = FIXTURE_NODES
        .into_iter()
        .map(|node| filter::pass_leaf(node_id(node)))
        .collect();
    filter::check_siblings(
        &pfctl(&["-a", "com.apple", "-s", "Anchors"], None),
        &fixture,
    )
}

fn pass_anchor(node: u8) -> String {
    format!("com.apple/000.canaveral.{}", node_id(node).simple())
}

/// The survey's mismatches: each step is printed, and a mismatch is noted
/// without stopping the survey.
struct Survey(Vec<String>);

impl Survey {
    fn note(&mut self, step: &str, ok: bool, detail: &dyn std::fmt::Debug) {
        if ok {
            println!("PFCTL_SURVEY ok {step}: {detail:?}");
        } else {
            println!("PFCTL_SURVEY MISMATCH {step}: {detail:?}");
            self.0.push(format!("{step}: {detail:?}"));
        }
    }
}

/// The token from `pfctl -E` output the strict parser refused, only so the
/// survey can release what it took.
fn loose_token(run: &filter::Run) -> Option<u64> {
    run.stdout
        .lines()
        .chain(run.stderr.lines())
        .find_map(|line| line.strip_prefix("Token : ")?.trim().parse().ok())
}

/// Run every pfctl output shape the adapter and these fixtures parse once
/// against the runner's pf, with IPv4 and IPv6 rules, and apply the parser
/// to each. A mismatch is noted and the survey goes on, so one hosted run
/// prints every format; it then puts back what it changed and fails
/// listing every mismatch.
fn survey() {
    let mut survey = Survey(Vec::new());
    let prefixes = [
        prefix(),
        OverlayPrefix::new("fd42:7a3e:221::".parse().unwrap(), 64).unwrap(),
    ];
    let local: BTreeSet<IpAddr> = [
        IpAddr::from([198, 18, 221, 9]),
        "fd42:7a3e:221::9".parse().unwrap(),
    ]
    .into();
    let pass = pass_anchor(9);

    let info = pfctl(&["-s", "info"], None);
    let parsed = filter::parse_enabled(&info);
    survey.note("-s info as found", parsed.is_ok(), &parsed);
    let enabled_before = parsed
        .clone()
        .unwrap_or_else(|_| info.stdout.starts_with("Status: Enabled"));
    let main = filter::check_main(&pfctl(&["-s", "rules"], None));
    survey.note("-s rules reaches the anchor point", main.is_ok(), &main);
    pfctl(&["-s", "nat"], None);
    let siblings = siblings_clear();
    survey.note("-s Anchors as found", siblings.is_ok(), &siblings);
    for anchor in [BLOCK_ANCHOR, pass.as_str()] {
        let found = filter::anchor_rules(&pfctl(&["-a", anchor, "-s", "rules"], None));
        // Absent on a fresh runner; an earlier flush on this runner (this
        // survey's own, in an earlier fixture) leaves it present and empty.
        survey.note(
            &format!("{anchor} holds nothing before provisioning"),
            found.clone().is_ok_and(|found| found.rules().is_empty()),
            &found,
        );
    }

    let enable = pfctl(&["-E"], None);
    let token = filter::parse_token(&enable);
    survey.note("-E reference token", token.is_ok(), &token);
    let token = token.ok().or_else(|| loose_token(&enable));
    let enabled = filter::parse_enabled(&pfctl(&["-s", "info"], None));
    survey.note("-s info while enabled", enabled == Ok(true), &enabled);

    let block = block_rules(&prefixes);
    // A utun name distinct from lo0: on lo0 the utun-form rules would be
    // subsets of the lo0 rules, and pfctl's default optimizer drops them.
    let passes = filter::pass_rules(&prefixes, &local, Some("utun99"));
    for (anchor, rules) in [(BLOCK_ANCHOR, &block), (pass.as_str(), &passes)] {
        let loaded =
            filter::parse_load(&pfctl(&["-a", anchor, "-f", "-"], Some(&rules_text(rules))));
        survey.note(&format!("{anchor} -f"), loaded.is_ok(), &loaded);
        let found = filter::anchor_rules(&pfctl(&["-a", anchor, "-s", "rules"], None));
        // The adapter's own comparison: pf may print the rules in another
        // order (it groups the dual-stack utun passes).
        survey.note(
            &format!("{anchor} reads back exactly"),
            found
                .clone()
                .is_ok_and(|found| filter::same_rules(&found.rules(), rules)),
            &found,
        );
    }
    let siblings = siblings_clear();
    survey.note("-s Anchors with both anchors", siblings.is_ok(), &siblings);

    for anchor in [pass.as_str(), BLOCK_ANCHOR] {
        let flushed = filter::quiet(
            "-F rules",
            &pfctl(&["-a", anchor, "-F", "rules"], None),
            &[filter::CLEARED],
        );
        survey.note(&format!("{anchor} -F rules"), flushed.is_ok(), &flushed);
        let found = filter::anchor_rules(&pfctl(&["-a", anchor, "-s", "rules"], None));
        survey.note(
            &format!("{anchor} holds nothing after the flush"),
            found.clone().is_ok_and(|found| found.rules().is_empty()),
            &found,
        );
    }
    match token {
        Some(token) => {
            let released = filter::parse_release(&pfctl(&["-X", &token.to_string()], None));
            survey.note("-X releases the reference", released.is_ok(), &released);
        }
        None => survey.note("-X releases the reference", false, &"no token to release"),
    }
    let mut after = filter::parse_enabled(&pfctl(&["-s", "info"], None));
    if after == Ok(true) && !enabled_before {
        // Only the survey's reference could hold pf enabled: put it back.
        pfctl(&["-d"], None);
        after = filter::parse_enabled(&pfctl(&["-s", "info"], None));
    }
    survey.note(
        "pf as found after the survey",
        after == Ok(enabled_before),
        &after,
    );
    if !survey.0.is_empty() {
        panic!(
            "pfctl survey: {} mismatches: {}",
            survey.0.len(),
            survey.0.join("; ")
        );
    }
    println!("PFCTL_SURVEY passed");
}

/// What installation provisioning lays down before the daemon starts: a pf
/// enable reference and the block anchor for `prefixes`. On drop it leaves
/// the runner's packet filter as it was found and says so.
struct Provisioned {
    token: Option<u64>,
    enabled_before: bool,
    main_before: String,
    prefixes: Vec<OverlayPrefix>,
}

impl Provisioned {
    fn new(prefixes: &[OverlayPrefix]) -> Self {
        let version = Command::new("/usr/bin/sw_vers").output().unwrap();
        for line in String::from_utf8_lossy(&version.stdout).lines() {
            println!("PFCTL_RECORD sw_vers {line}");
        }
        survey();
        let enabled_before = filter::parse_enabled(&pfctl(&["-s", "info"], None))
            .expect("parse pfctl -s info on the runner");
        let main = pfctl(&["-s", "rules"], None);
        filter::check_main(&main)
            .expect("the runner's main ruleset evaluates anchor \"com.apple/*\" first");
        pfctl(&["-s", "nat"], None);
        siblings_clear().expect("no anchor under com.apple sorts before the block anchor");
        // The survey's flush leaves the block anchor present and empty:
        // pf keeps a flushed anchor. Either way it holds nothing yet.
        assert_eq!(
            filter::anchor_rules(&pfctl(&["-a", BLOCK_ANCHOR, "-s", "rules"], None))
                .map(Anchor::rules),
            Ok(Vec::new()),
            "the block anchor holds nothing before provisioning"
        );
        let token = filter::parse_token(&pfctl(&["-E"], None))
            .expect("take the provisioning pf enable reference");
        let provisioned = Self {
            token: Some(token),
            enabled_before,
            main_before: main.stdout,
            prefixes: prefixes.to_vec(),
        };
        // As the installer does: the file first, then the anchor from it.
        write_provisioned(&block_rules(prefixes));
        provisioned.load_block(&block_rules(prefixes));
        assert_eq!(
            filter::anchor_rules(&pfctl(&["-a", BLOCK_ANCHOR, "-s", "rules"], None)),
            Ok(Anchor::Rules(block_rules(prefixes))),
            "pf prints the block rules exactly as the adapter expects them"
        );
        println!("PROVISIONED packet filter enabled_before={enabled_before}");
        provisioned
    }

    fn load_block(&self, rules: &[String]) {
        filter::parse_load(&pfctl(
            &["-a", BLOCK_ANCHOR, "-f", "-"],
            Some(&rules_text(rules)),
        ))
        .expect("load the block anchor");
    }

    fn reprovision(&mut self) {
        if self.token.is_none() {
            self.token =
                Some(filter::parse_token(&pfctl(&["-E"], None)).expect("take the reference again"));
        }
        self.load_block(&block_rules(&self.prefixes));
    }

    fn release(&mut self) {
        if let Some(token) = self.token.take() {
            filter::parse_release(&pfctl(&["-X", &token.to_string()], None))
                .expect("release the provisioning reference");
        }
    }
}

impl Drop for Provisioned {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(PROVISIONED);
        let mut anchors = vec![BLOCK_ANCHOR.to_owned()];
        anchors.extend((1..=3).map(pass_anchor));
        for anchor in &anchors {
            // Flush unless the anchor is known to hold nothing, so output
            // the parser does not recognise never leaves rules behind.
            if !filter::anchor_rules(&pfctl(&["-a", anchor, "-s", "rules"], None))
                .is_ok_and(|found| found.rules().is_empty())
            {
                pfctl(&["-a", anchor, "-F", "rules"], None);
            }
        }
        if let Some(token) = self.token.take() {
            pfctl(&["-X", &token.to_string()], None);
        }
        let mut enabled = filter::parse_enabled(&pfctl(&["-s", "info"], None));
        if enabled == Ok(true) && !self.enabled_before {
            // pf held no reference when the fixture started; any left now
            // is the fixture's own.
            println!(
                "EVIDENCE pf references outlived the fixture's processes; disabling pf as found"
            );
            pfctl(&["-d"], None);
            enabled = filter::parse_enabled(&pfctl(&["-s", "info"], None));
        }
        let main = pfctl(&["-s", "rules"], None).stdout;
        let restored = enabled == Ok(self.enabled_before) && main == self.main_before;
        println!(
            "PF_RESTORED enabled={enabled:?} enabled_before={} main_ruleset_unchanged={}",
            self.enabled_before,
            main == self.main_before
        );
        if !restored && !thread::panicking() {
            panic!("the runner's packet filter was not left as it was found");
        }
    }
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
/// nothing, and while pf holds no utun pass for the adapter (no grant, or a
/// lapsed one the watcher withdrew) pf drops the datagrams before they
/// reach the utun, so then the window is the fixed one.
fn silent(
    a: &MacosAdapter,
    socket: &UdpSocket,
    app: &UdpSocket,
    peer: &mut FakePeer,
    far: SocketAddr,
    label: &str,
) {
    let capture = Capture::start(Capture::port(socket), &mut control_from(socket));
    let filtered = || !a.packet_filter().utun_pass;
    let seen = if a.shared.failed.load(Ordering::SeqCst) || filtered() {
        println!("STEP {label}: fixed window (failed driver or no utun pass)");
        watch_egress(app, peer, far, false).ok()
    } else {
        let payload = next_payload();
        let observed = a.shared.test.observed.load(Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut last_send = None;
        let mut withdrawn = false;
        while a.shared.test.observed.load(Ordering::SeqCst) < observed + 3 {
            if filtered() {
                withdrawn = true;
                break;
            }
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
        if withdrawn {
            println!("STEP {label}: the utun pass was withdrawn; fixed window for the rest");
            plaintext_seen(peer, &payload).or_else(|| watch_egress(app, peer, far, false).ok())
        } else {
            driver_pass(&a.shared);
            plaintext_seen(peer, &payload)
        }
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

    /// The pf enable reference token the child holds.
    fn reference(&mut self) -> u64 {
        writeln!(self.commands, "reference").unwrap();
        let token = self.until("REFERENCE ");
        self.until("OK reference");
        token.trim_start_matches("REFERENCE ").parse().unwrap()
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
            // After SIGSTOP and SIGCONT the stalled watcher's heartbeat
            // keeps admission closed until it has verified pf again. The
            // daemon renews once it has; so does this node, within a bound.
            ["gate-after-stall", minimum, lifetime] => {
                let started = Instant::now();
                while adapter.shared.watched_epoch().is_none() {
                    assert!(
                        started.elapsed() < Duration::from_secs(5),
                        "the watcher did not verify pf again after the continue"
                    );
                    thread::sleep(Duration::from_millis(20));
                }
                println!(
                    "WATCHER verified pf again {} ms after the renewal was due",
                    started.elapsed().as_millis()
                );
                grant(
                    &mut adapter,
                    minimum.parse().unwrap(),
                    lifetime.parse().unwrap(),
                );
            }
            ["control", to] => {
                let devices = adapter.shared.devices.lock().unwrap();
                let udp = &devices.as_ref().unwrap().udp;
                udp.send_to(b"capture control", to.parse::<SocketAddr>().unwrap())
                    .unwrap();
            }
            // The pf reference this node took, so the parent can show it
            // outlives a SIGKILL and release it.
            ["reference"] => println!(
                "REFERENCE {}",
                adapter.shared.filter.token_for_fixture().unwrap()
            ),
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
    // Declared before every adapter, so it restores pf after they are gone.
    let _pf = Provisioned::new(&[prefix()]);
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
    a.command("gate-after-stall 3 60000");
    delivery(&source, &destination, "renewed-after-continue");

    println!("ASSERT SIGKILL removes the owned utun and restart starts fenced, captured on lo0");
    let killed_reference = a.reference();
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

    println!(
        "ASSERT after SIGKILL pf stays enabled and the block anchor still drops overlay traffic"
    );
    assert_eq!(
        filter::parse_enabled(&pfctl(&["-s", "info"], None)),
        Ok(true)
    );
    assert_eq!(
        filter::anchor_rules(&pfctl(&["-a", BLOCK_ANCHOR, "-s", "rules"], None)),
        Ok(Anchor::Rules(block_rules(&[prefix()])))
    );
    {
        let interface = foreign.name().to_str().unwrap().to_owned();
        let outsider = system::bind_udp(SocketAddr::new(FOREIGN, 0), foreign_index)
            .expect("bind a UDP socket to the foreign utun");
        let scoped_default = ScopedRoute::add(&interface, &["default"]);
        dropped(&mut foreign, &[&outsider], ip(1), "killed-node-dropped");
        scoped_default.delete();
    }
    println!(
        "ASSERT after SIGKILL the killed node's sentinel emptied its pass anchor before its utun name went, and a new owner of that same name carries nothing"
    );
    // The utun went only once the sentinel had confirmed the anchor empty.
    assert_eq!(
        filter::anchor_rules(&pfctl(&["-a", &pass_anchor(1), "-s", "rules"], None))
            .map(Anchor::rules),
        Ok(Vec::new()),
        "killed-pass-cleared"
    );
    {
        let mut reused =
            Tunnel::reopen_for_fixture(&a.name).expect("take the killed node's utun name again");
        assert_eq!(reused.name(), a.name.as_c_str());
        reused
            .add_address(ip(1))
            .expect("give the new owner the killed node's address");
        reused.up().expect("bring the reused utun up");
        let mut scoped = RoutingSocket::open().unwrap();
        scoped
            .add(&reused, ip(79))
            .expect("route an overlay address out of the reused utun");
        let sender = UdpSocket::bind(SocketAddr::new(ip(1), 0)).unwrap();
        dropped(&mut reused, &[&sender], ip(79), "killed-name-reuse-dropped");
        scoped.delete(&reused, ip(79)).unwrap();
    }
    // The reference was taken by a pfctl process that exited at once, so
    // it never depended on the daemon: it outlives the SIGKILL, and only
    // its token releases it.
    filter::parse_release(&pfctl(&["-X", &killed_reference.to_string()], None))
        .expect("release the killed node's pf reference by its token");
    println!(
        "EVIDENCE the killed node's pf enable reference outlived it and was released by token"
    );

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

    println!("ASSERT the packet filter drops overlay traffic routed out of another interface: a scoped default and a scoped /16");
    assert!(
        b.packet_filter().utun_pass,
        "node 2 holds an open grant here"
    );
    // Into node 2's address from the overlay prefix, arriving on the
    // foreign utun: only node 2's own utun may pass such a packet in. This
    // runs before the scoped default below, whose kernel clone inside the
    // prefix closes node 2's gate and withdraws its utun passes.
    let receiver = UdpSocket::bind(SocketAddr::new(ip(2), 0))
        .expect("bind a UDP socket to node 2's overlay address");
    ingress_dropped(&mut foreign, &receiver, "foreign-ingress-dropped");
    let interface = foreign.name().to_str().unwrap().to_owned();
    let outsider = system::bind_udp(SocketAddr::new(FOREIGN, 0), foreign_index)
        .expect("bind a UDP socket to the foreign utun");
    // From node 2's own overlay address. Hosted macOS refuses this send
    // itself (EADDRNOTAVAIL: the address is not on the bound interface),
    // so a pass rule that reached beyond node 2's utun is caught on input,
    // by `foreign-ingress-dropped`, not here.
    let insider = system::bind_udp(SocketAddr::new(ip(2), 0), foreign_index)
        .expect("bind node 2's overlay address on the foreign utun");
    {
        // Every Mac has per-interface scoped default routes, and one does
        // carry a send bound to its interface past the guard.
        let scoped_default = ScopedRoute::add(&interface, &["default"]);
        let outside: IpAddr = [192, 0, 2, 1].into();
        outsider
            .send_to(b"scoped default control", SocketAddr::new(outside, 9))
            .expect("the scoped default carries traffic outside the prefix");
        assert!(
            carried(&mut foreign, outside),
            "fixture failure: the scoped default did not carry the control datagram"
        );
        dropped(
            &mut foreign,
            &[&outsider, &insider],
            ip(78),
            "scoped-default-dropped",
        );
        // The dropped sends leave a kernel clone of the scoped default
        // inside the prefix. The scan leaves it to the filter.
        if let Err(error) = b.read_back() {
            fail("scoped-default-tolerated", error);
        }
        scoped_default.delete();
    }
    {
        // A scoped route that covers the prefix: read-back refuses it, and
        // the filter drops what it carries.
        let covering = ScopedRoute::add(&interface, &["-net", "198.18.0.0/16"]);
        let wide: IpAddr = [198, 18, 5, 1].into();
        outsider
            .send_to(b"covering control", SocketAddr::new(wide, 9))
            .expect("the covering scoped route carries traffic outside the prefix");
        assert!(
            carried(&mut foreign, wide),
            "fixture failure: the covering scoped route did not carry the control datagram"
        );
        dropped(
            &mut foreign,
            &[&outsider, &insider],
            ip(78),
            "scoped-overlap-dropped",
        );
        if b.read_back().is_ok() {
            fail(
                "scoped-overlap-refused",
                "a scoped route covering the prefix passed read-back",
            );
        }
        covering.delete();
        b.read_back()
            .expect("read-back passes once the scoped route is gone");
    }

    println!("ASSERT a planted host route inside the prefix fails read-back, and the filter drops what it carries");
    let unbound = UdpSocket::bind("0.0.0.0:0").unwrap();
    let control: IpAddr = [192, 0, 2, 2].into();
    routing
        .add(&foreign, control)
        .expect("plant a control host route on the foreign utun");
    unbound
        .send_to(b"planted control", SocketAddr::new(control, 9))
        .unwrap();
    assert!(
        carried(&mut foreign, control),
        "fixture failure: the planted control route did not carry the datagram"
    );
    routing.delete(&foreign, control).unwrap();
    let foreign_host = ip(78);
    routing
        .add(&foreign, foreign_host)
        .expect("macOS runner cannot add an unscoped utun host route");
    routing.verify_host(&foreign, foreign_host).unwrap();
    assert!(routing.verify_guard(foreign_host, prefix()).is_err());
    let local_source = UdpSocket::bind(SocketAddr::new(ip(2), 0)).unwrap();
    dropped(
        &mut foreign,
        &[&unbound, &local_source],
        foreign_host,
        "planted-route-dropped",
    );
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

/// Apply `drift` to pf while a grant is open and require the watcher to
/// close the gate within its bound, printing how long it took.
fn drift_closes(a: &MacosAdapter, label: &str, drift: impl FnOnce()) {
    println!("ASSERT packet filter drift closes the gate: {label}");
    assert!(
        a.shared.open_for().is_some(),
        "fixture: the grant is open before the drift"
    );
    let started = Instant::now();
    drift();
    until(
        &format!("drift {label} to close the gate"),
        Duration::from_secs(5),
        || a.shared.open_for().is_none(),
    );
    println!(
        "EVIDENCE drift {label} closed the gate after {} ms: {:?}",
        started.elapsed().as_millis(),
        a.packet_filter().last
    );
}

/// After a drift the watcher repairs and checks again, and in the same pass
/// withdraws the utun passes of the grant the drift closed, moving the
/// filter epoch each time; a grant decided across either is refused at its
/// commit. The daemon renews once that has settled; so does the fixture,
/// within a bound: a passing check, then one more completed check. Passes
/// run one after another, so by then the first pass's withdrawal is done,
/// with or without the pf-keep-pass mutation (which keeps the passes).
fn grant_when_verified(a: &mut MacosAdapter, label: &str) {
    let passing = |a: &MacosAdapter| {
        a.packet_filter().last == Some(Ok(())) && a.shared.watched_epoch().is_some()
    };
    until(
        &format!("{label}: a passing watcher check"),
        Duration::from_secs(5),
        || passing(a),
    );
    let checks = a.packet_filter().checks;
    until(
        &format!("{label}: one more passing watcher check"),
        Duration::from_secs(5),
        || a.packet_filter().checks > checks && passing(a),
    );
    grant(a, 1, 60_000);
}

/// After a drift: the watcher loaded the deny rules again, as the hosted
/// pfctl reads them back, and has counted `count` repairs.
fn restored(a: &MacosAdapter, label: &str, count: u64) {
    until(
        &format!("{label}: the adapter to reload the deny rules"),
        Duration::from_secs(5),
        || a.packet_filter().restored >= count,
    );
    let status = a.packet_filter();
    assert_eq!(status.degraded, None, "{label}");
    assert_eq!(
        filter::anchor_rules(&pfctl(&["-a", BLOCK_ANCHOR, "-s", "rules"], None)),
        Ok(Anchor::Rules(block_rules(&[prefix()]))),
        "{label}"
    );
    println!("EVIDENCE {label}: the adapter reloaded the deny rules: {status:?}");
}

/// After a drift the adapter cannot repair: it reports degraded isolation.
fn degraded(a: &MacosAdapter, label: &str) {
    until(
        &format!("{label}: the adapter to report degraded isolation"),
        Duration::from_secs(5),
        || a.packet_filter().degraded.is_some(),
    );
    println!(
        "EVIDENCE {label}: degraded isolation reported: {:?}",
        a.packet_filter().degraded
    );
}

/// Drift in every part of pf a grant rests on closes the gate, the deny
/// rules the adapter can load again are reloaded, and a utun name the
/// adapter released carries no pass rule to its next owner.
#[test]
#[ignore = "requires privileged macOS utun, routing socket and packet filter fixture"]
fn macos_packet_filter_fixture() {
    privileged_runner();
    let _guard = RejectRoute::ipv4();
    let mut pf = Provisioned::new(&[prefix()]);
    let runtime = private_runtime();
    let clock = MacosClock::open().unwrap();
    let mut a = configure(runtime.path().into(), clock, 2, 22, free_loopback(), None);
    assert!(a.packet_filter().reference);
    apply(&mut a, 1, 1, 11, free_loopback());
    grant(&mut a, 1, 60_000);
    let pass = pass_anchor(2);
    let current = |anchor: &str| {
        filter::anchor_rules(&pfctl(&["-a", anchor, "-s", "rules"], None))
            .unwrap()
            .rules()
    };
    assert_eq!(current(&pass).len(), 4, "lo0 and utun passes while granted");

    drift_closes(&a, "extra-pass-rule", || {
        let mut rules = current(&pass);
        rules.push("pass quick inet from any to 198.18.221.0/24 no state".into());
        assert!(pfctl(&["-a", &pass, "-f", "-"], Some(&rules_text(&rules))).success);
    });
    // The pass anchor is the adapter's own: the next grant reloads it.
    grant_when_verified(&mut a, "extra-pass-rule");

    let before = a.packet_filter().restored;
    drift_closes(&a, "removed-block-rule", || {
        pf.load_block(&block_rules(&[prefix()])[1..]);
    });
    restored(&a, "block-restored", before + 1);
    grant_when_verified(&mut a, "block-restored");

    let before = a.packet_filter().restored;
    drift_closes(&a, "flushed-block-anchor", || {
        assert!(pfctl(&["-a", BLOCK_ANCHOR, "-F", "rules"], None).success);
    });
    restored(&a, "flushed-block-restored", before + 1);
    grant_when_verified(&mut a, "flushed-block-restored");

    // An earlier foreign anchor stays listed until the runner is gone, so it
    // has a fixture of its own: `macos_foreign_anchor_fixture`, run last.

    drift_closes(&a, "anchor-detached", || {
        let detached: String = pf
            .main_before
            .lines()
            .filter(|line| *line != "anchor \"com.apple/*\" all")
            .map(|line| format!("{line}\n"))
            .collect();
        assert!(pfctl(&["-R", "-f", "-"], Some(&detached)).success);
    });
    degraded(&a, "anchor-detached");
    assert!(a.set_gate(Some(gate(&a, 1, 60_000))).is_err());
    assert!(pfctl(&["-R", "-f", "-"], Some(&pf.main_before)).success);
    assert_eq!(pfctl(&["-s", "rules"], None).stdout, pf.main_before);
    grant_when_verified(&mut a, "anchor-detached");

    if pf.enabled_before {
        println!("SKIP drift pf-disabled: another holder had pf enabled when the fixture started, and nothing here disables a filter someone else enabled");
    } else {
        let reference = a.shared.filter.token_for_fixture().unwrap();
        let before = a.packet_filter().restored;
        drift_closes(&a, "pf-disabled", || {
            pf.release();
            // The last reference: pfctl reports pf disabled. The adapter
            // may enable it again at once, so pf is not read here.
            filter::parse_release(&pfctl(&["-X", &reference.to_string()], None))
                .expect("release the adapter's reference");
        });
        // Disabling pf invalidated the adapter's reference: it is forgotten,
        // never released by a value the kernel may have handed on, and the
        // adapter enables pf again under a reference of its own.
        restored(&a, "pf-reenabled", before + 1);
        assert_eq!(
            filter::parse_enabled(&pfctl(&["-s", "info"], None)),
            Ok(true)
        );
        assert!(a.packet_filter().reference);
        pf.reprovision();
        grant_when_verified(&mut a, "pf-reenabled");
    }

    // A reprovisioning for another configuration supersedes this adapter:
    // it closes, reports and rewrites nothing, so the new deny rules stay.
    let reprovisioned = block_rules(&[prefix(), prefix6()]);
    drift_closes(&a, "block-superseded", || {
        write_provisioned(&reprovisioned);
        pf.load_block(&reprovisioned);
    });
    until(
        "block-superseded: the adapter to report itself superseded",
        Duration::from_secs(5),
        || {
            matches!(
                a.packet_filter().degraded,
                Some(filter::FilterRefusal::Superseded(_))
            )
        },
    );
    let checks = a.packet_filter().checks;
    until(
        "block-superseded: two more watcher checks",
        Duration::from_secs(5),
        || a.packet_filter().checks >= checks + 2,
    );
    println!("ASSERT block-superseded-kept");
    assert_eq!(
        filter::anchor_rules(&pfctl(&["-a", BLOCK_ANCHOR, "-s", "rules"], None)),
        Ok(Anchor::Rules(reprovisioned)),
        "block-superseded-kept: the superseded adapter rewrote the block anchor"
    );
    assert!(a.set_gate(Some(gate(&a, 1, 60_000))).is_err());
    println!(
        "EVIDENCE block-superseded-kept: {:?}",
        a.packet_filter().degraded
    );
    // Provisioned for this adapter again.
    write_provisioned(&block_rules(&[prefix()]));
    pf.load_block(&block_rules(&[prefix()]));
    grant_when_verified(&mut a, "block-superseded");

    println!("ASSERT a released utun name carries no pass rule to its next owner");
    grant(&mut a, 1, 60_000);
    let name = CString::new(a.interface_name().unwrap()).unwrap();
    a.uninstall().unwrap();
    // The wire check comes before the read-back of the anchor, so the
    // pf-keep-pass mutation fails at stale-pass-dropped with the packets
    // the kept rule let through.
    let mut reused = Tunnel::reopen_for_fixture(&name).expect("take the released utun name again");
    reused
        .add_address(ip(2))
        .expect("give the new owner the old node address");
    reused.up().expect("bring the reused utun up");
    let mut routing = RoutingSocket::open().unwrap();
    routing
        .add(&reused, ip(78))
        .expect("route an overlay address out of the reused utun");
    let sender = UdpSocket::bind(SocketAddr::new(ip(2), 0)).unwrap();
    dropped(&mut reused, &[&sender], ip(78), "stale-pass-dropped");
    assert_eq!(current(&pass), Vec::<String>::new());
    routing.delete(&reused, ip(78)).unwrap();
    drop(a);
}

/// The foreign anchor the fixture below loads before the block anchor.
const EARLY_ANCHOR: &str = "com.apple/000.early";

fn foreign_listed() -> bool {
    pfctl(&["-a", "com.apple", "-s", "Anchors"], None)
        .stdout
        .lines()
        .any(|line| line.strip_prefix("  ") == Some(EARLY_ANCHOR))
}

/// While pf lists `EARLY_ANCHOR`: two more complete watcher checks after
/// the change, the last of which ends in exactly `refused`; isolation is
/// reported degraded; a grant is refused, after which the latest check
/// still ends in exactly `refused`; and the gate stays closed.
fn earlier_refused(
    a: &mut MacosAdapter,
    label: &str,
    refused: &Option<Result<(), filter::FilterRefusal>>,
) {
    println!("ASSERT {label}");
    assert!(
        foreign_listed(),
        "{label}: pf no longer lists {EARLY_ANCHOR}; the documented refusal rests on it staying listed"
    );
    let checks = a.packet_filter().checks;
    until(
        &format!("{label}: two more watcher checks"),
        Duration::from_secs(5),
        || a.packet_filter().checks >= checks + 2,
    );
    let status = a.packet_filter();
    assert_eq!(&status.last, refused, "{label}: the watcher's check");
    assert!(status.degraded.is_some(), "{label}: {status:?}");
    assert!(
        a.set_gate(Some(gate(a, 1, 60_000))).is_err(),
        "{label}: a grant committed while {EARLY_ANCHOR} is listed"
    );
    assert_eq!(
        &a.packet_filter().last,
        refused,
        "{label}: the check after the refused grant"
    );
    assert!(a.shared.open_for().is_none(), "{label}: the gate is open");
    println!("EVIDENCE {label}: {:?}", a.packet_filter());
}

/// A foreign anchor that sorts before the block anchor keeps admission
/// closed for as long as pf lists it: with a pass rule in it, with a block
/// rule, and still after its rules are flushed, because pf keeps a flushed
/// anchor and lists it, and an empty filter-rule listing shows neither the
/// state an earlier pass left nor a translation rule's pass.
///
/// Every fixture's provisioning requires that no such anchor is listed, and
/// nothing here can make pf drop it, so the hosted job runs this fixture
/// alone, after every other one, on a runner that is then discarded.
#[test]
#[ignore = "requires privileged macOS utun, routing socket and packet filter fixture"]
fn macos_foreign_anchor_fixture() {
    privileged_runner();
    assert!(
        !foreign_listed(),
        "fixture: {EARLY_ANCHOR} is listed before the fixture; it must run alone and last"
    );
    let _guard = RejectRoute::ipv4();
    let pf = Provisioned::new(&[prefix()]);
    let runtime = private_runtime();
    let clock = MacosClock::open().unwrap();
    let mut a = configure(runtime.path().into(), clock, 2, 22, free_loopback(), None);
    apply(&mut a, 1, 1, 11, free_loopback());
    grant(&mut a, 1, 60_000);
    let refused = Some(Err(filter::FilterRefusal::EarlierAnchor(
        EARLY_ANCHOR.trim_start_matches("com.apple/").into(),
    )));
    let holds = |label: &str, action: &str| {
        let rules = filter::anchor_rules(&pfctl(&["-a", EARLY_ANCHOR, "-s", "rules"], None))
            .map(Anchor::rules);
        assert!(
            matches!(&rules, Ok(rules) if rules.len() == 1 && rules[0].starts_with(action)),
            "{label}: {EARLY_ANCHOR} holds one {action} rule: {rules:?}"
        );
    };

    // A pass rule: the case the refusal exists for, since it would pass
    // overlay traffic before the block anchor's deny rules.
    drift_closes(&a, "earlier-anchor-pass-rule", || {
        let rule = format!("pass quick inet from any to {PREFIX} no state\n");
        assert!(pfctl(&["-a", EARLY_ANCHOR, "-f", "-"], Some(&rule)).success);
    });
    holds("earlier-anchor-pass-rule", "pass");
    earlier_refused(&mut a, "earlier-anchor-pass-rule", &refused);

    // A block rule in its place: harmless in itself, refused all the same.
    let rule = "block drop quick inet from any to 192.0.2.99\n";
    assert!(pfctl(&["-a", EARLY_ANCHOR, "-f", "-"], Some(rule)).success);
    holds("earlier-anchor-block-rule", "block");
    earlier_refused(&mut a, "earlier-anchor-block-rule", &refused);

    // Flushed: pf keeps the anchor and lists it, so it still refuses.
    let flushed = pfctl(&["-a", EARLY_ANCHOR, "-F", "rules"], None);
    filter::quiet("-F rules", &flushed, &[filter::CLEARED]).expect("flush the foreign anchor");
    assert_eq!(
        filter::anchor_rules(&pfctl(&["-a", EARLY_ANCHOR, "-s", "rules"], None)),
        Ok(Anchor::Rules(Vec::new())),
        "earlier-anchor-flushed-refused: the flushed anchor holds no filter rule"
    );
    earlier_refused(&mut a, "earlier-anchor-flushed-refused", &refused);
    drop(a);

    // Evidence only: whether flushing everything pfctl can flush in the
    // anchor makes pf stop listing it. Nothing after this depends on it.
    pfctl(&["-a", EARLY_ANCHOR, "-F", "all"], None);
    println!(
        "EVIDENCE earlier-anchor teardown: after -F all pf lists {EARLY_ANCHOR}: {}",
        foreign_listed()
    );
    drop(pf);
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
    let _pf = Provisioned::new(&prefixes);
    let mut a = MacosAdapter::open(
        MacosConfig {
            scope: scope(),
            node: node_id(1),
            overlay_prefixes: prefixes,
            underlay: "lo0".into(),
            runtime: runtime.path().into(),
            provisioning: PROVISIONED.into(),
            // Earlier fixtures on this runner left their pass anchors
            // listed; nothing else differs from production.
            fixture_peers: fixture_peers(1),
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
