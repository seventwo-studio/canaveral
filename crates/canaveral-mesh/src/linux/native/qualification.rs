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
        passed &= preflight(
            "refuse missing state and substituted deny program",
            super::super::gate::probe_pin_integrity(&pins.join("pin-preflight"), index),
        )
        .is_some();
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
                passed &= preflight(
                    "BPF_PROG_RUN renewal commit reads the kernel boot clock",
                    renewal_commit(&gate),
                )
                .is_some();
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

// Runs the verifier-loaded commit program directly: an in-time renewal and a
// shortening commit, a renewal after the boot clock passed the deadline is
// refused with the state unchanged, and a stale expected state is refused.
fn renewal_commit(gate: &KernelGate) -> io::Result<()> {
    let now = || boot_time().map(|time| time.as_nanos() as u64);
    let current = gate.state()?;
    let next = super::super::gate::State {
        deadline: now()? + 3_000_000_000,
        ..current
    };
    if !gate.commit(current, next)? || gate.state()? != next {
        return Err(invalid("in-time renewal was not committed"));
    }
    let short = super::super::gate::State {
        deadline: now()? + 20_000_000,
        ..next
    };
    if !gate.commit(next, short)? {
        return Err(invalid("in-time shortening was refused"));
    }
    let limit = std::time::Instant::now() + Duration::from_secs(2);
    while now()? < short.deadline {
        if std::time::Instant::now() >= limit {
            return Err(invalid("boot clock did not pass the preflight deadline"));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let late = super::super::gate::State {
        deadline: now()? + 3_000_000_000,
        ..short
    };
    if gate.commit(short, late)? || gate.state()? != short {
        return Err(invalid("renewal after expiry revived the grant"));
    }
    let stale = super::super::gate::State {
        generation: short.generation + 1,
        ..short
    };
    match gate.commit(stale, late) {
        Err(error) if error.to_string().contains("changed during renewal") => {}
        _ => return Err(invalid("renewal from a stale state was not refused")),
    }
    if gate.state()? != short {
        return Err(invalid("refused renewal changed the state"));
    }
    Ok(())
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
    if std::env::var_os("MESH_FIXTURE_RESUME_UNINSTALL").is_some() {
        LinuxAdapter::resume_uninstall(&config)
            .expect("retry Linux mesh pin cleanup after device removal");
        println!("OK uninstall-retry");
        return;
    }
    if std::env::var_os("MESH_EXPECT_PROBE_REFUSAL").is_some() {
        let lock = config.runtime.join(config.owner_directory());
        let pin_dir = config.bpffs.join(config.owner_directory());
        // Linux capability ABI v3: header (version, pid) and two zeroed
        // effective/permitted/inheritable groups. This disposable child
        // cannot regain any of the privileges it drops.
        let mut header = [0x2008_0522u32, 0];
        let capabilities = [0u32; 6];
        // SAFETY: both arrays match the UAPI representation and stay live.
        assert_eq!(
            unsafe { libc::syscall(libc::SYS_capset, header.as_mut_ptr(), capabilities.as_ptr()) },
            0
        );
        let error = LinuxAdapter::open(config)
            .err()
            .expect("unprivileged mesh adapter was opened");
        assert!(
            error.to_string().contains("probe mesh BPF program load"),
            "{error}"
        );
        assert!(!lock.exists() && !pin_dir.exists());
        println!("OK probe-refusal");
        return;
    }
    let adapter = match LinuxAdapter::open(config) {
        Ok(adapter) => adapter,
        Err(error)
            if std::env::var_os("MESH_EXPECT_FOREIGN").is_some()
                && error.kind() == io::ErrorKind::PermissionDenied =>
        {
            assert!(
                error
                    .to_string()
                    .starts_with("foreign Linux mesh interface mesh-wg;"),
                "{error}"
            );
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
            private_key: crate::PrivateKey::new([private; 32]),
            overlay_addresses: BTreeSet::from([local(node)]),
            listen: remote_addr(node),
        },
    )
    .expect("initialize fenced adapter mesh-wg and its revision journal");

    // Project prefixes for the next apply only, by remote node.
    let mut projects: BTreeMap<u8, BTreeSet<crate::ProjectPrefix>> = BTreeMap::new();
    println!("OK ready");
    io::stdout().flush().unwrap();
    for line in io::stdin().lock().lines() {
        let line = line.unwrap();
        let fields: Vec<_> = line.split_whitespace().collect();
        match fields.as_slice() {
            ["apply", revision, peers @ ..] => {
                let revision = revision.parse().unwrap();
                let mut plan = PeerPlan {
                    project_prefixes: Default::default(),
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
                for (remote, prefixes) in std::mem::take(&mut projects) {
                    plan.project_prefixes
                        .insert(Uuid::from_u128(remote.into()), prefixes);
                }
                mesh.apply(plan).unwrap();
                print_gate_state(&mesh.adapter);
                println!("OK apply {revision}");
            }
            ["project", remote, prefix] => {
                let prefix =
                    crate::ProjectPrefix::try_from(prefix.parse::<std::net::Ipv4Addr>().unwrap())
                        .unwrap();
                projects
                    .entry(remote.parse().unwrap())
                    .or_default()
                    .insert(prefix);
                println!("OK project");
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
                let generation = mesh.adapter.gate.state().unwrap().generation;
                let admission = mesh.adapter.admission();
                let started = std::time::Instant::now();
                mesh.set_gate(Some(Gate {
                    deadline,
                    required_revision: minimum.parse().unwrap(),
                    epoch: scope.epoch,
                }))
                .unwrap();
                let live = mesh.adapter.gate.state().unwrap().generation == generation;
                if live {
                    println!("GATE_UPDATE live_us={}", started.elapsed().as_micros());
                }
                // Relay receipts follow the kernel gate: the admission
                // generation moves exactly when the kernel generation does.
                assert_eq!(
                    mesh.adapter.admission() == admission,
                    live,
                    "the admission generation and the kernel gate generation disagree"
                );
                print_gate_state(&mesh.adapter);
                println!("OK gate {} {minimum} {lifetime}", deadline.as_millis());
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
            ["close"] => {
                mesh.set_gate(None).unwrap();
                println!("OK close");
            }
            [command @ ("repair" | "hold-repair"), revision, flags @ ..] => {
                let revision: u64 = revision.parse().unwrap();
                if *command == "hold-repair" {
                    // Peers and routes are rewritten but the stamp is not yet
                    // published: the driver probes the wire, then signals.
                    let signal = dir.join("continue-install");
                    mesh.adapter.before_stamp = Some(Box::new(move || {
                        println!("INSTALLING");
                        io::stdout().flush().unwrap();
                        let deadline = std::time::Instant::now() + Duration::from_secs(30);
                        while !signal.exists() {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "install held too long"
                            );
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        fs::remove_file(&signal).unwrap();
                    }));
                }
                // After needs-operator, the divergence was already reported.
                let reported = flags == ["reported"];
                let mut detected = false;
                assert!(mesh.reconcile(|_| detected = true).unwrap());
                assert_eq!(detected, !reported);
                assert_eq!(mesh.enforced().unwrap().revision, revision);
                assert_eq!(mesh.adapter.gate.state().unwrap().deadline, 0);
                assert!(!mesh.reconcile(|_| panic!("continued drift")).unwrap());
                mesh.adapter.before_stamp = None;
                println!("OK repair {revision}");
            }
            ["needs-operator"] => {
                for attempt in 0..3 {
                    let mut detected = false;
                    let error = mesh
                        .reconcile(|_| detected = true)
                        .expect_err("drift needing an operator must not repair");
                    assert!(
                        matches!(&error, crate::MeshError::NeedsOperator(cause)
                            if crate::NeedsOperator::is(cause)),
                        "{error:?}"
                    );
                    assert_eq!(detected, attempt == 0);
                    assert!(mesh.enforced().is_none());
                    assert_eq!(mesh.adapter.gate.state().unwrap().deadline, 0);
                }
                println!("OK needs-operator");
            }
            ["pause-renewal"] => {
                mesh.adapter.gate.pause_renewal.set(true);
                println!("OK pause-renewal");
            }
            ["keep-permits-on-death"] => {
                assert_eq!(
                    std::env::var("MESH_FIXTURE_MUTATION").as_deref(),
                    Ok("killed")
                );
                assert!(mesh.gate.is_some_and(|gate| clock.now() < gate.deadline));
                mesh.adapter.gate.keep_permits_on_death().unwrap();
                println!("OK keep-permits-on-death");
            }
            ["reject-gate" | "reject-live-gate" | "reject-downstream"] => {
                let stamp = mesh.enforced().unwrap();
                let before = mesh.adapter.gate.state().unwrap();
                let next = Gate {
                    epoch: stamp.epoch,
                    required_revision: stamp.revision,
                    deadline: clock.now() + Duration::from_secs(60),
                };
                let live = line == "reject-live-gate";
                if live {
                    assert!(wire::live_renewal(
                        clock.now(),
                        Some(stamp),
                        mesh.adapter
                            .grant
                            .expect("live grant before widening check"),
                        next,
                    ));
                }
                let result = mesh.set_gate(Some(next));
                if line == "reject-downstream" && result.is_ok() {
                    eprintln!("WIRE_ASSERT_FAIL downstream-qdisc");
                }
                let error = result.expect_err("out-of-band Linux changes must deny admission");
                if line == "reject-downstream" {
                    assert!(matches!(&error, crate::MeshError::Adapter(error)
                        if error.to_string().contains("mesh downstream interface uplink requires noqueue")));
                }
                let after = mesh.adapter.gate.state().unwrap();
                if live {
                    println!(
                        "DRIFT_FENCE generation={}->{} deadline_boot_ms={}->{} error={error:?}",
                        before.generation,
                        after.generation,
                        Duration::from_nanos(before.deadline).as_millis(),
                        Duration::from_nanos(after.deadline).as_millis(),
                    );
                    assert!(matches!(&error, crate::MeshError::Adapter(error)
                        if error.kind() == io::ErrorKind::InvalidData
                            && error.to_string() == "native overlay entry is not a host prefix"));
                }
                if live && std::env::var("MESH_FIXTURE_MUTATION").as_deref() == Ok("drift") {
                    assert_eq!(after.generation, before.generation);
                    assert_eq!(after.deadline, before.deadline);
                    assert!(u128::from(after.deadline) > clock.now().as_nanos());
                } else {
                    assert_eq!(after.deadline, 0);
                    assert!(after.generation > before.generation);
                }
                assert!(mesh.enforced().is_none());
                println!("REJECTED_GRANT {error:?}");
                println!("OK {line}");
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
                mesh.uninstall().unwrap();
                println!("OK uninstall");
                return;
            }
            ["deferred-uninstall"] => {
                mesh.uninstall()
                    .expect_err("an extra fixture directory must block final pin cleanup");
                assert!(netlink::link("g-in").unwrap().is_none());
                assert!(netlink::link("mesh-wg").unwrap().is_none());
                println!("OK deferred-uninstall");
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
