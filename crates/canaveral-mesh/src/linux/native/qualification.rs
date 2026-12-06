use super::*;
use crate::{FileRevisionStore, Mesh, PathEvidence, Peer, PeerPlan, Registration};
use std::io::{BufRead, Write};

#[test]
#[ignore = "requires the Linux mesh namespace and capabilities fixture"]
fn linux_kernel_preflight() {
    let pins =
        PathBuf::from(std::env::var_os("MESH_FIXTURE_PINS").expect("set preflight bpffs root"));
    let mut passed = preflight(
        "adapter WireGuard generic-netlink family",
        wireguard_family(),
    )
    .is_some();
    let index = preflight(
        "rtnetlink veth g-in",
        netlink::link("g-in").and_then(|link| {
            link.filter(|link| link.kind == "veth")
                .map(|link| link.index)
                .ok_or_else(|| invalid("missing preflight veth g-in"))
        }),
    );
    passed &= index.is_some();
    if let Some(index) = index {
        for (name, attach_type) in [("ingress", program::INGRESS), ("egress", program::EGRESS)] {
            passed &= preflight(
                &format!("BPF SCHED_CLS and TCX {name} link"),
                super::super::gate::probe_tcx(index, attach_type),
            )
            .is_some();
        }
    }

    match preflight(
        "BPF hash maps, bpffs pins and state read/write",
        KernelGate::open(&pins.join("kernel-preflight")),
    ) {
        Some(mut gate) => {
            if let Some(index) = index {
                let grant = (|| {
                    gate.protect("probe-in", index, program::INGRESS, program::Mode::Release)?;
                    gate.protect(
                        "probe-out",
                        index,
                        program::EGRESS,
                        program::Mode::Tag {
                            accepts_relay: true,
                        },
                    )?;
                    gate.stamp(Some(AppliedRevision {
                        epoch: 1,
                        revision: 1,
                    }))?;
                    gate.open_grant(Gate {
                        deadline: boot_time()? + Duration::from_secs(2),
                        required_revision: 1,
                        epoch: 1,
                    })
                })();
                passed &=
                    preflight("TCX permit ordering and BPF boot-time helper", grant).is_some();
            }
            passed &= preflight("remove preflight BPF pins and links", gate.remove()).is_some();
        }
        None => {
            println!("PREFLIGHT TCX permit ordering and BPF boot-time helper unavailable for testing without pinned maps");
            passed = false;
        }
    }
    assert!(
        passed,
        "Linux kernel preflight failed. See the named checks above."
    );
}

fn preflight<T>(name: &str, result: io::Result<T>) -> Option<T> {
    match result {
        Ok(value) => {
            println!("PREFLIGHT {name} OK");
            Some(value)
        }
        Err(error) => {
            eprintln!("PREFLIGHT {name} failed: {error}");
            None
        }
    }
}

#[test]
#[ignore = "requires the Linux mesh namespace and capabilities fixture"]
fn linux_wire_fixture() {
    let dir = PathBuf::from(std::env::var_os("MESH_FIXTURE_DIR").unwrap());
    let pins = PathBuf::from(std::env::var_os("MESH_FIXTURE_PINS").unwrap());
    let node: u8 = std::env::var("MESH_FIXTURE_NODE").unwrap().parse().unwrap();
    let private: u8 = std::env::var("MESH_FIXTURE_KEY").unwrap().parse().unwrap();
    let local = |ip| IpAddr::from([10, 123, 42, ip]);
    let remote_addr = |ip| SocketAddr::from(([198, 18, 123, ip], 51820));
    let scope = Scope {
        installation: Uuid::from_u128(17),
        epoch: 1,
    };
    let id = Uuid::from_u128(node.into());
    let config = LinuxConfig {
        scope,
        node: id,
        wireguard: "mesh-wg".to_owned(),
        inside: "g-in".to_owned(),
        outside: "g-out".to_owned(),
        underlay: "mesh-lan".to_owned(),
        bpffs: pins,
        runtime: dir.clone(),
    };
    let adapter = match LinuxAdapter::open(config) {
        Ok(adapter) => adapter,
        Err(error)
            if std::env::var_os("MESH_EXPECT_FOREIGN").is_some()
                && error.kind() == io::ErrorKind::PermissionDenied =>
        {
            assert_eq!(error.to_string(), "foreign Linux mesh interface");
            println!("OK foreign");
            return;
        }
        Err(error) => panic!("open Linux WireGuard/TCX adapter: {error}"),
    };
    assert!(std::env::var_os("MESH_EXPECT_FOREIGN").is_none());
    let clock = LinuxClock::open().unwrap();
    assert_eq!(clock.boot_id(), LinuxClock::open().unwrap().boot_id());
    let journal = dir.join("journal");
    let mut mesh = Mesh::new(
        adapter,
        clock,
        || {
            if journal.exists() {
                FileRevisionStore::open(&journal)
            } else {
                fs::create_dir(&journal)?;
                FileRevisionStore::initialize(&journal, scope, id)
            }
        },
        InterfaceConfig {
            scope,
            node: id,
            private_key: [private; 32],
            overlay_addresses: BTreeSet::from([local(node)]),
            listen: remote_addr(node),
        },
    )
    .expect("initialize fenced adapter mesh-wg and its revision journal");

    println!("OK ready");
    io::stdout().flush().unwrap();
    for line in io::stdin().lock().lines() {
        let line = line.unwrap();
        let fields: Vec<_> = line.split_whitespace().collect();
        match fields.as_slice() {
            ["apply", revision, peers @ ..] => {
                let revision = revision.parse().unwrap();
                let mut plan = PeerPlan {
                    installation: scope.installation,
                    epoch: scope.epoch,
                    revision,
                    peers: BTreeMap::new(),
                };
                let (peers, remainder) = peers.as_chunks::<2>();
                assert!(remainder.is_empty());
                for pair in peers {
                    let remote: u8 = pair[0].parse().unwrap();
                    let peer = PeerIdentity {
                        node: Uuid::from_u128(remote.into()),
                        incarnation: 1,
                        public_key: decode_key(pair[1]),
                    };
                    plan.peers.insert(
                        peer.node,
                        Peer {
                            identity: peer,
                            overlay_addresses: BTreeSet::from([local(remote)]),
                            candidate_endpoints: BTreeSet::from([remote_addr(remote)]),
                            may_relay: true,
                            rotation: None,
                        },
                    );
                }
                mesh.apply(plan).unwrap();
                print_gate_state(&mesh.adapter);
                println!("OK apply {revision}");
            }
            ["path", remote] => {
                let remote: u8 = remote.parse().unwrap();
                let peer = mesh.peer(Uuid::from_u128(remote.into())).unwrap().identity;
                mesh.observe_path(PathEvidence {
                    scope,
                    revision: mesh.enforced().unwrap().revision,
                    peer,
                    path: Path::Direct(remote_addr(remote)),
                    sent_at: clock.now(),
                })
                .unwrap();
                assert_eq!(
                    mesh.adapter.kernel_endpoints().unwrap()[&peer.public_key],
                    Some(remote_addr(remote))
                );
                println!("OK path");
            }
            ["gate", minimum, lifetime] => {
                let deadline = clock.now() + Duration::from_millis(lifetime.parse().unwrap());
                mesh.set_gate(Some(Gate {
                    deadline,
                    required_revision: minimum.parse().unwrap(),
                    epoch: scope.epoch,
                }))
                .unwrap();
                print_gate_state(&mesh.adapter);
                println!("OK gate {}", deadline.as_millis());
            }
            ["stats", remote] => {
                let stats = mesh
                    .peer_stats(Uuid::from_u128(remote.parse().unwrap()))
                    .unwrap()
                    .unwrap();
                assert!(
                    stats.received_bytes > 0
                        && stats.sent_bytes > 0
                        && stats.last_handshake.is_some()
                );
                println!("OK stats");
            }
            ["bind-relay"] => {
                mesh.adapter
                    .bind_relay(SocketAddr::from(([198, 18, 123, node], 4505)))
                    .unwrap();
                println!("OK bind-relay");
            }
            ["receive-relay"] => {
                let listener = SocketAddr::from(([198, 18, 123, node], 4505));
                let mut bytes = [0; crate::MAX_DATAGRAM_BYTES + 1];
                let deadline = clock.now() + Duration::from_secs(2);
                loop {
                    if let Some((length, source)) =
                        mesh.adapter.receive_relay(listener, &mut bytes).unwrap()
                    {
                        assert_eq!(source.ip(), IpAddr::from([198, 18, 123, 2]));
                        assert_eq!(&bytes[..length], b"relay receive fixture");
                        break;
                    }
                    assert!(
                        clock.now() < deadline,
                        "relay listener did not receive UDP fixture"
                    );
                    std::thread::yield_now();
                }
                println!("OK receive-relay");
            }
            ["revoke-relay"] => {
                let listener = SocketAddr::from(([198, 18, 123, node], 4505));
                let (pair, mark, ..) = mesh.adapter.relay_sockets[&listener].permit.unwrap();
                assert!(mesh.adapter.gate.has_relay_permit(mark).unwrap());
                mesh.adapter.revoke_relay(pair).unwrap();
                assert!(!mesh.adapter.gate.has_relay_permit(mark).unwrap());
                println!("OK revoke-relay");
            }
            ["relay", first, second, ttl] => {
                let identity = |raw: &str| {
                    let node = Uuid::from_u128(raw.parse().unwrap());
                    mesh.peer(node).unwrap().identity
                };
                let pair = Pair::new(identity(first), identity(second)).unwrap();
                let stamp = mesh.enforced().unwrap();
                let gate = mesh.gate.unwrap();
                let listener = SocketAddr::from(([198, 18, 123, node], 4505));
                let destination = SocketAddr::from(([198, 18, 123, 2], 4506));
                mesh.adapter.bind_relay(listener).unwrap();
                assert!(mesh
                    .adapter
                    .send_relay(RelayDatagram {
                        registration: Registration {
                            scope,
                            relay: id,
                            revision: stamp.revision,
                            pair,
                            sequence: 1,
                            listener,
                            endpoints: [destination, SocketAddr::from(([198, 18, 123, 3], 4506))],
                            deadline: clock.now() + Duration::from_millis(ttl.parse().unwrap()),
                        },
                        enforced: stamp,
                        gate,
                        direction: crate::Direction::SecondToFirst,
                        destination,
                        payload: b"canaveral opaque wire fixture",
                    })
                    .unwrap());
                println!("OK relay");
            }
            ["mismatch"] => {
                let read = mesh.adapter.read_back();
                assert!(read.is_err() || read.unwrap() != mesh.adapter.expected);
                println!("OK mismatch");
            }
            ["capture"] => {
                let index = mesh.adapter.index().unwrap();
                let frames = netlink::generic()
                    .unwrap()
                    .request(mesh.adapter.family, wire::DUMP, &wire::get_peers(index))
                    .unwrap();
                let sanitized: Vec<_> = frames.iter().map(|frame| public_fixture(frame)).collect();
                let sample = wire::peers(index, &sanitized).unwrap();
                assert!(sample.keys().eq(mesh.adapter.peers().unwrap().keys()));
                for frame in sanitized {
                    use std::fmt::Write as _;
                    let mut hex = String::new();
                    for byte in frame {
                        write!(&mut hex, "{byte:02x}").unwrap();
                    }
                    println!("NETLINK_FIXTURE {hex}");
                }
                println!("OK capture");
            }
            ["uninstall"] => {
                mesh.adapter.uninstall().unwrap();
                println!("OK uninstall");
                return;
            }
            ["quit"] => return,
            _ => panic!("unknown Linux mesh fixture command"),
        }
        io::stdout().flush().unwrap();
    }
}

fn print_gate_state(adapter: &LinuxAdapter) {
    match adapter.gate.state() {
        Ok(state) => println!(
            "GATE_STATE applied={:?} required={} grant_epoch={} deadline_boot_ms={} generation={}",
            state.stamp,
            state.required,
            state.epoch,
            Duration::from_nanos(state.deadline).as_millis(),
            state.generation
        ),
        Err(error) => println!("GATE_STATE read failed: {error}"),
    }
}

fn public_fixture(frame: &[u8]) -> Vec<u8> {
    let mut fixture = frame[..4].to_vec();
    for wire::Attr(kind, value) in wire::attrs(&frame[4..]).unwrap() {
        match kind {
            1 => wire::attr(&mut fixture, kind, value),
            8 => {
                let mut public_peers = Vec::new();
                for wire::Attr(id, raw_peer) in wire::attrs(value).unwrap() {
                    let mut peer = Vec::new();
                    for wire::Attr(field, value) in wire::attrs(raw_peer).unwrap() {
                        match field {
                            1 | 4 => wire::attr(&mut peer, field, value),
                            9 => wire::attr(&mut peer, field | 0x8000, value),
                            _ => {}
                        }
                    }
                    wire::attr(&mut public_peers, id | 0x8000, &peer);
                }
                wire::attr(&mut fixture, kind | 0x8000, &public_peers);
            }
            _ => {}
        }
    }
    fixture
}

fn decode_key(hex: &str) -> PublicKey {
    let mut key = [0; 32];
    assert_eq!(hex.len(), 64);
    for (index, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * index..2 * index + 2], 16).unwrap();
    }
    key
}
