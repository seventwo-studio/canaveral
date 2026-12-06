use super::*;
use crate::{AppliedRevision, EnforcedPeer};
use gotatun::x25519;
use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const PREFIX: &str = "198.18.221.0/24";
const SPARE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(198, 18, 221, 77));

fn ip(node: u8) -> IpAddr {
    [198, 18, 221, node].into()
}

fn key(private: u8) -> PublicKey {
    *x25519::PublicKey::from(&x25519::StaticSecret::from([private; 32])).as_bytes()
}

fn prefix() -> OverlayPrefix {
    OverlayPrefix::new(ip(0), 24).unwrap()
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
    adapter.routing.get_mut().scope_for_fixture();
    adapter
        .configure(&InterfaceConfig {
            scope: scope(),
            node: node_id(node),
            private_key: [private; 32],
            overlay_addresses: [ip(node)].into(),
            listen,
        })
        .expect("configure owned utun and bound UDP socket");
    adapter
}

fn enforcement(revision: u64, remote: u8, private: u8) -> Enforcement {
    let host = EnforcedPeer {
        allowed_addresses: [ip(remote)].into(),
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

fn apply(a: &mut MacosAdapter, revision: u64, remote: u8, private: u8, endpoint: SocketAddr) {
    let mut expected = enforcement(revision, remote, private);
    if remote == 2 && private != 0 {
        expected
            .peers
            .get_mut(&key(private))
            .unwrap()
            .allowed_addresses
            .insert(SPARE);
    }
    a.install(&expected)
        .expect("install macOS host routes and WireGuard peers");
    assert_eq!(
        a.read_back().expect("native macOS WireGuard read-back"),
        Some(expected)
    );
    if private != 0 {
        a.set_path(identity(remote, private), Some(Path::Direct(endpoint)))
            .unwrap();
        assert_eq!(a.kernel_endpoints()[&key(private)], Some(endpoint));
    }
}

fn identity(node: u8, private: u8) -> PeerIdentity {
    PeerIdentity {
        node: node_id(node),
        incarnation: 1,
        public_key: key(private),
    }
}

fn grant(adapter: &mut MacosAdapter, minimum: u64, millis: u64) {
    adapter
        .set_gate(Some(Gate {
            deadline: adapter.clock.now() + Duration::from_millis(millis),
            required_revision: minimum,
            epoch: 1,
        }))
        .expect("set macOS mesh grant");
}

fn local_socket() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").unwrap()
}

fn overlay_socket(adapter: &MacosAdapter, node: u8) -> UdpSocket {
    let tunnel = adapter.interface_name().unwrap();
    let index = system::interface_index(&CString::new(tunnel).unwrap()).unwrap();
    overlay_socket_on(index, node)
}

fn overlay_socket_on(index: u16, node: u8) -> UdpSocket {
    system::bind_udp(SocketAddr::new(ip(node), 0), index).unwrap()
}

fn delivery(driver: &mut MacosAdapter, sender: &UdpSocket, receiver: &UdpSocket, expected: bool) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let payload = NEXT.fetch_add(1, Ordering::Relaxed).to_be_bytes();
    let until = Instant::now()
        + if expected {
            Duration::from_secs(3)
        } else {
            Duration::from_millis(300)
        };
    let destination = receiver.local_addr().unwrap();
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
        driver.drive().expect("drive macOS fixture");
        if let Some((size, source)) = nonblocking(receiver.recv_from(&mut buffer)).unwrap() {
            if buffer[..size] != payload {
                continue;
            }
            assert_eq!(source, sender.local_addr().unwrap());
            assert!(expected, "unexpected overlay delivery to {destination}");
            return;
        }
        thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !expected,
        "expected overlay delivery to {destination}, last send error {last_error:?}"
    );
}

fn check_relay(adapter: &mut MacosAdapter) {
    let first = local_socket();
    let second = local_socket();
    let reserve = local_socket();
    let listener = reserve.local_addr().unwrap();
    drop(reserve);
    adapter.bind_relay(listener).unwrap();
    let endpoints = [first.local_addr().unwrap(), second.local_addr().unwrap()];
    let pair = Pair::new(identity(1, 11), identity(3, 44)).unwrap();
    let gate = adapter.admission.grant.unwrap();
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
    let enforced = adapter.admission.stamp.unwrap();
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

struct RejectRoute;

impl RejectRoute {
    fn install() -> Self {
        let status = Command::new("/sbin/route")
            .args(["-n", "add", "-net", PREFIX, "127.0.0.1", "-reject"])
            .status()
            .unwrap();
        assert!(
            status.success(),
            "macOS runner could not provision an IPv4 overlay reject route"
        );
        Self
    }
}

impl Drop for RejectRoute {
    fn drop(&mut self) {
        let _ = Command::new("/sbin/route")
            .args(["-n", "delete", "-net", PREFIX, "127.0.0.1", "-reject"])
            .status();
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
            let until = Instant::now() + Duration::from_secs(2);
            loop {
                let state = Command::new("/bin/ps")
                    .args(["-o", "state=", "-p", &self.child.id().to_string()])
                    .output()
                    .unwrap();
                if String::from_utf8_lossy(&state.stdout)
                    .trim_start()
                    .starts_with('T')
                {
                    break;
                }
                assert!(Instant::now() < until, "macOS fixture child did not stop");
                thread::sleep(Duration::from_millis(10));
            }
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
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    println!("READY {}", adapter.interface_name().unwrap());
    loop {
        match receive.try_recv() {
            Ok(line) => {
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
                        let devices = adapter.devices.as_mut().unwrap();
                        adapter
                            .routing
                            .get_mut()
                            .delete(&devices.tunnel, SPARE)
                            .unwrap();
                        assert!(adapter.read_back().is_err());
                        let devices = adapter.devices.as_mut().unwrap();
                        adapter
                            .routing
                            .get_mut()
                            .add(&devices.tunnel, SPARE)
                            .unwrap();
                        assert!(adapter.read_back().unwrap().is_some());
                    }
                    ["uninstall"] => {
                        adapter.uninstall().unwrap();
                        println!("OK uninstall");
                        return;
                    }
                    other => panic!("unknown macOS fixture command {other:?}"),
                }
                println!("OK {line}");
            }
            Err(mpsc::TryRecvError::Disconnected) => return,
            Err(mpsc::TryRecvError::Empty) => {}
        }
        adapter.drive().unwrap();
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
#[ignore = "requires privileged macOS utun and routing socket fixture"]
fn macos_wire_fixture() {
    privileged_runner();
    let _guard = RejectRoute::install();
    let mut foreign = Tunnel::open().expect("macOS runner cannot allocate utun via kernel control");
    let foreign_index = system::interface_index(foreign.name()).unwrap();
    let mut routing = RoutingSocket::open().expect("macOS runner cannot open PF_ROUTE");
    routing
        .verify_guard(SPARE, prefix())
        .expect("read provisioned overlay reject route");
    foreign
        .add_address(ip(3))
        .expect("macOS runner cannot add a utun IPv4 host address");
    foreign.up().expect("macOS runner cannot bring utun up");
    let foreign_host = ip(78);
    routing
        .add(&foreign, foreign_host)
        .expect("macOS runner cannot add an unscoped utun host route");
    routing.verify_host(&foreign, foreign_host).unwrap();
    assert!(routing.verify_guard(foreign_host, prefix()).is_err());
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
    println!("PREFLIGHT macOS utun allocation, address ioctl, PF_ROUTE host add/read/delete, and reject route passed");

    let runtime = tempfile::tempdir().unwrap();
    let clock = MacosClock::open().unwrap();
    let (reserve_a, reserve_b) = (local_socket(), local_socket());
    let (first, second) = (
        reserve_a.local_addr().unwrap(),
        reserve_b.local_addr().unwrap(),
    );
    drop((reserve_a, reserve_b));
    let mut b = configure(runtime.path().into(), clock, 2, 22, second);
    let mut a = Process::start(runtime.path(), first, second);
    let source = overlay_socket_on(a.index, 1);
    let destination = overlay_socket(&b, 2);

    println!("ASSERT first-grant and required revision fencing");
    a.command("apply 1 22");
    apply(&mut b, 1, 1, 11, first);
    grant(&mut b, 1, 60_000);
    delivery(&mut b, &source, &destination, false);
    a.command("gate 2 60000");
    delivery(&mut b, &source, &destination, false);
    a.command("gate 1 60000");
    delivery(&mut b, &source, &destination, true);
    assert!(b
        .peer_stats(identity(1, 11))
        .unwrap()
        .unwrap()
        .last_handshake
        .is_some());
    delivery(&mut b, &destination, &source, true);
    println!("ASSERT macOS local relay UDP release");
    check_relay(&mut b);

    println!("ASSERT removal and zero-overlap rotation");
    a.command("apply 2 0");
    delivery(&mut b, &source, &destination, false);
    a.command("apply 3 33");
    a.command("gate 3 60000");
    grant(&mut b, 1, 60_000);
    delivery(&mut b, &destination, &source, false);
    drop(destination);
    b.uninstall().expect("uninstall node 2 before rotation");
    // Uninstall removes the tunnel. Drop releases the installation/node lock.
    drop(b);
    println!("STEP node 2 old adapter dropped before rotation reopen");
    let mut b = configure(runtime.path().into(), clock, 2, 33, second);
    apply(&mut b, 2, 1, 11, first);
    grant(&mut b, 2, 60_000);
    let destination = overlay_socket(&b, 2);
    delivery(&mut b, &source, &destination, true);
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
    delivery(&mut b, &source, &destination, true);
    a.signal("-STOP");
    delivery(&mut b, &source, &destination, false);
    thread::sleep(Duration::from_secs(4));
    a.signal("-CONT");
    delivery(&mut b, &source, &destination, false);
    a.command("gate 3 60000");
    delivery(&mut b, &source, &destination, true);

    println!("ASSERT SIGKILL removes the owned utun and restart starts fenced");
    a.signal("-KILL");
    assert!(!a.child.wait().unwrap().success());
    let until = Instant::now() + Duration::from_secs(2);
    while system::interface_index(&a.name).is_ok() && Instant::now() < until {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        system::interface_index(&a.name).is_err(),
        "killed process still owns its utun"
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
    delivery(&mut b, &source, &destination, false);
    a.command("apply 4 33");
    delivery(&mut b, &source, &destination, false);
    a.command("gate 4 60000");
    delivery(&mut b, &source, &destination, true);

    a.command("uninstall");
    assert!(a.child.wait().unwrap().success());
    b.uninstall().unwrap();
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
