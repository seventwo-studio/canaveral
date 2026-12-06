use super::*;
use crate::{FileRevisionStore, Mesh, PathEvidence, Peer, PeerPlan, Registration};
use std::io::{BufRead, Write};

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
            println!("OK foreign");
            return;
        }
        Err(error) => panic!("open Linux WireGuard/TCX adapter: {error}"),
    };
    assert!(std::env::var_os("MESH_EXPECT_FOREIGN").is_none());
    let clock = LinuxClock::open().unwrap();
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
    .unwrap();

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
                println!("OK gate {}", deadline.as_millis());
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
