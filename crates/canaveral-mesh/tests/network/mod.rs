use super::*;
use std::net::Ipv4Addr;

/// A datagram arrives at a relay listener, and the daemon's receive loop
/// reads it through the mesh and forwards the receipt at once.
fn relayed(
    relay: &mut Relay<Authority>,
    mesh: &mut TestMesh,
    data: &MemoryHandle<Clock>,
    listener: SocketAddr,
    source: SocketAddr,
    payload: &[u8],
) -> Result<bool, RelayError> {
    mesh.bind_relay(listener).unwrap();
    data.deliver_relay(listener, source, payload);
    let mut buffer = [0; MAX_DATAGRAM_BYTES + 1];
    match mesh.receive_relay(listener, &mut buffer).unwrap() {
        Some(receipt) => relay.forward(mesh, receipt, &buffer),
        None => Ok(false),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Nat {
    Public,
    FullCone,
    Restricted,
    Symmetric,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Frame {
    Probe(u64),
    Reply(u64),
    ToRelay { token: u64, reply: bool },
    FromRelay { token: u64, reply: bool },
}

#[derive(Clone, Copy)]
struct Event {
    from: SocketAddr,
    to: SocketAddr,
    frame: Frame,
    arrival: Tick,
}

struct Binding {
    node: usize,
    allowed: BTreeSet<SocketAddr>,
}

struct Wire {
    random: Seed,
    nat: [Nat; 3],
    mappings: BTreeMap<(usize, Option<SocketAddr>), SocketAddr>,
    bindings: BTreeMap<SocketAddr, Binding>,
    cuts: BTreeSet<(usize, usize)>,
    pending: Vec<Event>,
    now: Tick,
    sent: usize,
    dropped: usize,
    duplicated: usize,
    reordered: bool,
}

impl Wire {
    fn new(random: Seed, left: Nat, right: Nat) -> Self {
        Self {
            random,
            nat: [left, right, Nat::Public],
            mappings: BTreeMap::new(),
            bindings: BTreeMap::new(),
            cuts: BTreeSet::new(),
            pending: vec![],
            now: Tick::ZERO,
            sent: 0,
            dropped: 0,
            duplicated: 0,
            reordered: false,
        }
    }

    fn outward(&mut self, node: usize, to: SocketAddr) -> SocketAddr {
        let key = (node, (self.nat[node] == Nat::Symmetric).then_some(to));
        let next_port = 8000 + self.mappings.len() as u16;
        let endpoint = *self
            .mappings
            .entry(key)
            .or_insert_with(|| (Ipv4Addr::new(198, 51, 100, node as u8 + 1), next_port).into());
        self.bindings
            .entry(endpoint)
            .or_insert_with(|| Binding {
                node,
                allowed: BTreeSet::new(),
            })
            .allowed
            .insert(to);
        endpoint
    }

    fn send(&mut self, source: usize, to: SocketAddr, frame: Frame) {
        let from = self.outward(source, to);
        self.sent += 1;
        if self.random.sample(5) == 0 {
            self.dropped += 1;
            return;
        }
        let copies = if self.random.sample(4) == 0 {
            self.duplicated += 1;
            2
        } else {
            1
        };
        for _ in 0..copies {
            let arrival = self.now + Tick::from_millis(20 + self.random.sample(430));
            self.reordered |= self
                .pending
                .last()
                .is_some_and(|last| last.arrival > arrival);
            self.pending.push(Event {
                from,
                to,
                frame,
                arrival,
            });
        }
    }

    fn next(&mut self, end: Tick) -> Option<(usize, Event)> {
        while let Some((index, _)) = self
            .pending
            .iter()
            .enumerate()
            .filter(|(_, event)| event.arrival <= end)
            .min_by_key(|(_, event)| event.arrival)
        {
            let event = self.pending.swap_remove(index);
            self.now = event.arrival;
            let source = self.bindings[&event.from].node;
            let destination = &self.bindings[&event.to];
            let allowed = match self.nat[destination.node] {
                Nat::Public | Nat::FullCone => true,
                Nat::Restricted => destination
                    .allowed
                    .iter()
                    .any(|address| address.ip() == event.from.ip()),
                Nat::Symmetric => destination.allowed.contains(&event.from),
            };
            if allowed && !self.cuts.contains(&(source, destination.node)) {
                return Some((destination.node, event));
            }
        }
        self.now = end;
        None
    }
}

struct Authority;

impl RelayAuthority for Authority {
    type RegistrationProof = Registration;
    type RevocationProof = (NodeId, Scope, u64, Pair);

    fn authorize_registration(
        &self,
        registration: &Registration,
        proof: &Registration,
        _: Tick,
    ) -> bool {
        registration == proof
    }

    fn authorize_revoke(
        &self,
        relay: NodeId,
        scope: Scope,
        revision: u64,
        pair: Pair,
        proof: &Self::RevocationProof,
    ) -> bool {
        (relay, scope, revision, pair) == *proof
    }
}

struct Scenario {
    wire: Wire,
    clock: Clock,
    mesh: [TestMesh; 3],
    data: [MemoryHandle<Clock>; 3],
    candidates: [SocketAddr; 2],
    listener: SocketAddr,
    identities: [PeerIdentity; 3],
    relay: Relay<Authority>,
    registration: Registration,
    challenge: u64,
    forwarded: usize,
}

impl Scenario {
    fn new(seed: Seed, left: Nat, right: Nat) -> Self {
        let mut wire = Wire::new(seed, left, right);
        let listener = wire.outward(2, address(3));
        // A reachable observer learns both addresses from outbound packets.
        let candidates = [wire.outward(0, listener), wire.outward(1, listener)];
        let peers = [
            peer(1, candidates[0]),
            peer(2, candidates[1]),
            peer(3, listener),
        ];
        let identities = peers.clone().map(|peer| peer.identity);
        let clock = Clock::default();
        let (a, a_data) = mesh(&clock, 1);
        let (b, b_data) = mesh(&clock, 2);
        let (c, c_data) = mesh(&clock, 3);
        let mut mesh = [a, b, c];
        for (index, mesh) in mesh.iter_mut().enumerate() {
            mesh.apply(plan(
                1,
                peers
                    .iter()
                    .enumerate()
                    .filter(|(other, _)| *other != index)
                    .map(|(_, peer)| peer.clone()),
            ))
            .unwrap();
            mesh.set_gate(Some(gate(1, 120))).unwrap();
        }
        let registration = Registration {
            scope: scope(),
            relay: id(3),
            revision: 1,
            pair: Pair::new(identities[0], identities[1]).unwrap(),
            sequence: 1,
            listener,
            endpoints: candidates,
            deadline: seconds(55),
        };
        let mut relay = Relay::new(Authority, RelayLimits::default());
        relay
            .register(&mut mesh[2], registration, &registration)
            .unwrap();
        Self {
            wire,
            clock,
            mesh,
            data: [a_data, b_data, c_data],
            candidates,
            listener,
            identities,
            relay,
            registration,
            challenge: 0,
            forwarded: 0,
        }
    }

    fn round(&mut self) {
        let start = self.wire.now;
        let end = start + seconds(1);
        let challenge = self.challenge;
        self.challenge += 2;
        for (node, candidate) in self.candidates.into_iter().rev().enumerate() {
            self.wire
                .send(node, candidate, Frame::Probe(challenge + node as u64));
            self.wire.send(
                node,
                self.listener,
                Frame::ToRelay {
                    token: challenge + node as u64,
                    reply: false,
                },
            );
        }
        while let Some((target, event)) = self.wire.next(end) {
            self.clock.set(event.arrival);
            match event.frame {
                Frame::Probe(value) => self.wire.send(target, event.from, Frame::Reply(value)),
                Frame::Reply(value) => {
                    let remote = 1 - target;
                    if value == challenge + target as u64 && event.from == self.candidates[remote] {
                        self.observe(target, Path::Direct(event.from), start);
                    }
                }
                Frame::ToRelay { token, reply } => {
                    let mut opaque = [0; 9];
                    opaque[..8].copy_from_slice(&token.to_be_bytes());
                    opaque[8] = u8::from(reply);
                    if relayed(
                        &mut self.relay,
                        &mut self.mesh[2],
                        &self.data[2],
                        event.to,
                        event.from,
                        &opaque,
                    )
                    .unwrap()
                    {
                        let packet = self.data[2].take_relay().unwrap();
                        assert_eq!(packet.payload, opaque);
                        self.forwarded += 1;
                        self.wire
                            .send(2, packet.destination, Frame::FromRelay { token, reply });
                    }
                }
                Frame::FromRelay {
                    token,
                    reply: false,
                } => {
                    self.wire
                        .send(target, self.listener, Frame::ToRelay { token, reply: true });
                }
                Frame::FromRelay { token, reply: true } => {
                    let round_token = challenge + target as u64;
                    if token == round_token || round_token.checked_sub(2) == Some(token) {
                        let sent_at = if token == round_token {
                            start
                        } else {
                            start - seconds(1)
                        };
                        self.observe(
                            target,
                            Path::Relay {
                                relay: self.identities[2],
                                endpoint: self.listener,
                            },
                            sent_at,
                        );
                    }
                }
            }
        }
        self.clock.set(end);
        for node in 0..2 {
            self.mesh[node]
                .refresh_path(self.identities[1 - node].node)
                .unwrap();
        }
    }

    fn observe(&mut self, target: usize, path: Path, sent_at: Tick) {
        self.mesh[target]
            .observe_path(PathEvidence {
                scope: scope(),
                revision: 1,
                peer: self.identities[1 - target],
                path,
                sent_at,
            })
            .unwrap();
    }

    fn path(&self, node: usize) -> Option<Path> {
        self.data[node].path(self.identities[1 - node].node)
    }
}

#[test]
fn observed_addresses_and_outbound_probes_connect_full_cone_and_restricted_nodes() {
    seeded(0x1265, |seed| {
        let mut scenario = Scenario::new(seed, Nat::FullCone, Nat::Restricted);
        for _ in 0..16 {
            scenario.round();
        }
        for node in 0..2 {
            assert_eq!(
                scenario.path(node),
                Some(Path::Direct(scenario.candidates[1 - node]))
            );
        }
        assert!(
            scenario.wire.sent > 0
                && scenario.wire.dropped > 0
                && scenario.wire.duplicated > 0
                && scenario.wire.reordered
        );
    });
}

#[test]
fn symmetric_nat_nodes_send_opaque_datagrams_through_the_relay() {
    seeded(0xd38f, |seed| {
        let mut scenario = Scenario::new(seed, Nat::Symmetric, Nat::Symmetric);
        for _ in 0..16 {
            scenario.round();
        }
        for node in 0..2 {
            assert!(matches!(scenario.path(node), Some(Path::Relay { .. })));
        }
        assert!(scenario.forwarded > 0);
        let before = scenario.forwarded;
        let proof = (id(3), scope(), 1, scenario.registration.pair);
        scenario
            .relay
            .revoke(&mut scenario.mesh[2], scenario.registration.pair, &proof)
            .unwrap();
        for _ in 0..3 {
            scenario.round();
        }
        assert_eq!(scenario.forwarded, before);
    });
}

#[test]
fn one_way_cut_uses_relay_then_recovers_direct_without_flapping() {
    seeded(0x8946, |seed| {
        let mut scenario = Scenario::new(seed, Nat::Restricted, Nat::Restricted);
        for _ in 0..12 {
            scenario.round();
        }
        assert!(matches!(scenario.path(0), Some(Path::Direct(_))));
        scenario.wire.cuts.insert((0, 1));
        while !matches!(scenario.path(0), Some(Path::Relay { .. })) {
            assert!(scenario.clock.now() < seconds(36));
            scenario.round();
        }
        let switched = scenario.clock.now();
        scenario.wire.cuts.clear();
        // Direct proofs can arrive quickly, but must not change paths during hold-down.
        for _ in 0..4 {
            scenario.round();
            assert!(matches!(scenario.path(0), Some(Path::Relay { .. })));
        }
        while !matches!(scenario.path(0), Some(Path::Direct(_))) {
            assert!(scenario.clock.now() < switched + seconds(12));
            scenario.round();
        }
    });
}

#[test]
fn a_relay_receipt_is_refused_once_its_admission_has_ended() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 3);
    let a = peer(1, address(1));
    let b = peer(2, address(2));
    mesh.apply(plan(1, [a.clone(), b.clone()])).unwrap();
    mesh.set_gate(Some(gate(1, 20))).unwrap();
    let registration = Registration {
        scope: scope(),
        relay: id(3),
        revision: 1,
        pair: Pair::new(a.identity, b.identity).unwrap(),
        sequence: 1,
        listener: address(3),
        endpoints: [address(1), address(2)],
        deadline: seconds(45),
    };
    let mut relay = Relay::new(Authority, RelayLimits::default());
    relay
        .register(&mut mesh, registration, &registration)
        .unwrap();
    mesh.bind_relay(address(3)).unwrap();
    let mut buffer = [0; MAX_DATAGRAM_BYTES + 1];
    let read = |mesh: &mut TestMesh, buffer: &mut [u8]| {
        wire.deliver_relay(address(3), address(1), b"held");
        mesh.receive_relay(address(3), buffer).unwrap().unwrap()
    };

    // An in-place renewal keeps the admission: the receipt is forwarded.
    let receipt = read(&mut mesh, &mut buffer);
    assert_eq!(
        (receipt.listener(), receipt.source(), receipt.size()),
        (address(3), address(1), 4)
    );
    mesh.set_gate(Some(gate(1, 30))).unwrap();
    assert!(relay.forward(&mut mesh, receipt, &buffer).unwrap());
    assert_eq!(wire.take_relay().unwrap().payload, b"held");

    // A close and a fresh admission end it: a receipt held across them is
    // refused, though the new grant admits.
    let receipt = read(&mut mesh, &mut buffer);
    mesh.set_gate(None).unwrap();
    mesh.set_gate(Some(gate(1, 40))).unwrap();
    assert!(!relay.forward(&mut mesh, receipt, &buffer).unwrap());
    assert!(wire.take_relay().is_none());
    let receipt = read(&mut mesh, &mut buffer);
    assert!(relay.forward(&mut mesh, receipt, &buffer).unwrap());
    assert_eq!(wire.take_relay().unwrap().payload, b"held");

    // So does an apply, which closes the gate while it installs.
    let receipt = read(&mut mesh, &mut buffer);
    mesh.apply(plan(2, [a, b])).unwrap();
    assert!(!relay.forward(&mut mesh, receipt, &buffer).unwrap());
    assert!(wire.take_relay().is_none());
}

#[test]
fn relay_binds_pair_revision_and_source_and_drops_on_lease_expiry() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 3);
    let a = peer(1, address(1));
    let b = peer(2, address(2));
    mesh.apply(plan(1, [a.clone(), b.clone()])).unwrap();
    mesh.set_gate(Some(gate(1, 20))).unwrap();
    let pair = Pair::new(a.identity, b.identity).unwrap();
    assert_eq!(Pair::new(b.identity, a.identity), Some(pair));
    assert_eq!(pair.peers(), [a.identity, b.identity]);
    assert_eq!(Pair::new(a.identity, a.identity), None);
    let registration = Registration {
        scope: scope(),
        relay: id(3),
        revision: 1,
        pair,
        sequence: 1,
        listener: address(3),
        endpoints: [address(1), address(2)],
        deadline: seconds(45),
    };
    let mut relay = Relay::new(Authority, RelayLimits::default());
    let exceeds_ttl = Registration {
        deadline: MAX_REGISTRATION_TTL + seconds(1),
        ..registration
    };
    assert!(matches!(
        relay.register(&mut mesh, exceeds_ttl, &exceeds_ttl),
        Err(RelayError::InvalidRegistration)
    ));
    let foreign_relay = Registration {
        relay: id(4),
        ..registration
    };
    assert!(matches!(
        relay.register(&mut mesh, foreign_relay, &foreign_relay),
        Err(RelayError::InvalidRegistration)
    ));
    let fake = Registration {
        endpoints: [address(4), address(2)],
        ..registration
    };
    assert!(matches!(
        relay.register(&mut mesh, fake, &registration),
        Err(RelayError::Unauthorized)
    ));
    relay
        .register(&mut mesh, registration, &registration)
        .unwrap();
    assert!(!relayed(
        &mut relay,
        &mut mesh,
        &wire,
        address(3),
        address(4),
        b"unverified"
    )
    .unwrap());
    let spoof = SocketAddr::new(address(1).ip(), 6000);
    assert!(!relayed(&mut relay, &mut mesh, &wire, address(3), spoof, b"spoofed").unwrap());
    assert!(wire.take_relay().is_none());
    assert!(!relayed(
        &mut relay,
        &mut mesh,
        &wire,
        address(4),
        address(1),
        b"wrong listener"
    )
    .unwrap());
    for payload in [&[][..], &[0; MAX_DATAGRAM_BYTES + 1][..]] {
        assert!(!relayed(
            &mut relay,
            &mut mesh,
            &wire,
            address(3),
            address(1),
            payload
        )
        .unwrap());
    }
    assert!(wire.take_relay().is_none());
    let maximum = [0; MAX_DATAGRAM_BYTES];
    assert!(relayed(
        &mut relay,
        &mut mesh,
        &wire,
        address(3),
        address(1),
        &maximum
    )
    .unwrap());
    assert_eq!(wire.take_relay().unwrap().payload, maximum);
    let data = b"ciphertext";
    assert!(relayed(&mut relay, &mut mesh, &wire, address(3), address(1), data).unwrap());
    let forwarded = wire.take_relay().unwrap();
    assert_eq!(forwarded.payload, data);
    assert_eq!(forwarded.destination, address(2));
    clock.set(seconds(20));
    assert!(!relayed(&mut relay, &mut mesh, &wire, address(3), address(1), data).unwrap());
    mesh.set_gate(Some(gate(2, 60))).unwrap();
    assert!(!relayed(&mut relay, &mut mesh, &wire, address(3), address(1), data).unwrap());
    mesh.apply(plan(2, [a.clone(), b])).unwrap();
    assert!(relayed(&mut relay, &mut mesh, &wire, address(3), address(1), data).unwrap());
    assert_eq!(wire.take_relay().unwrap().payload, data);
    assert!(matches!(
        relay.register(&mut mesh, registration, &registration),
        Err(RelayError::InvalidRegistration)
    ));
    mesh.apply(plan(3, [a])).unwrap();
    assert!(!relayed(&mut relay, &mut mesh, &wire, address(3), address(1), data).unwrap());
}

#[test]
fn relay_enforces_pair_packets_source_bytes_registration_expiry_and_revoke() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 4);
    let a = peer(1, address(1)).identity;
    let b = peer(2, address(2)).identity;
    let c = peer(3, address(3)).identity;
    mesh.apply(plan(1, (1..=3).map(|node| peer(node, address(node)))))
        .unwrap();
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    let mut relay = Relay::new(
        Authority,
        RelayLimits {
            per_pair: Quota {
                packets: 1,
                bytes: 8,
            },
            per_source: Quota {
                packets: 3,
                bytes: 8,
            },
            registrations: 2,
            sources: 2,
        },
    );
    let register = |pair, endpoints, listener| Registration {
        scope: scope(),
        relay: id(4),
        revision: 1,
        pair,
        sequence: 1,
        listener,
        endpoints,
        deadline: seconds(3),
    };
    let left = register(
        Pair::new(a, b).unwrap(),
        [address(1), address(2)],
        address(4),
    );
    let other_port = SocketAddr::new(address(1).ip(), 6000);
    let right = register(
        Pair::new(a, c).unwrap(),
        [other_port, address(3)],
        address(5),
    );
    let overflow = register(
        Pair::new(b, c).unwrap(),
        [address(2), address(3)],
        address(6),
    );
    for registration in [left, right] {
        relay
            .register(&mut mesh, registration, &registration)
            .unwrap();
    }
    assert!(matches!(
        relay.register(&mut mesh, overflow, &overflow),
        Err(RelayError::Capacity)
    ));
    assert!(matches!(
        relay.revoke(
            &mut mesh,
            overflow.pair,
            &(id(4), scope(), 1, overflow.pair)
        ),
        Err(RelayError::Capacity)
    ));
    assert!(relayed(
        &mut relay,
        &mut mesh,
        &wire,
        address(4),
        address(1),
        &[0; 5]
    )
    .unwrap());
    assert!(!relayed(
        &mut relay,
        &mut mesh,
        &wire,
        address(4),
        address(2),
        &[0; 1]
    )
    .unwrap());
    assert!(!relayed(
        &mut relay,
        &mut mesh,
        &wire,
        address(5),
        other_port,
        &[0; 4]
    )
    .unwrap());
    assert!(relayed(
        &mut relay,
        &mut mesh,
        &wire,
        address(5),
        other_port,
        &[0; 3]
    )
    .unwrap());
    assert_eq!(wire.take_relay().unwrap().payload.len(), 3);
    clock.set(seconds(1));
    assert!(relayed(
        &mut relay,
        &mut mesh,
        &wire,
        address(5),
        other_port,
        &[0; 8]
    )
    .unwrap());
    assert!(relay
        .revoke(&mut mesh, right.pair, &(id(4), scope(), 2, right.pair))
        .is_err());
    relay
        .revoke(&mut mesh, right.pair, &(id(4), scope(), 1, right.pair))
        .unwrap();
    assert!(!relayed(
        &mut relay,
        &mut mesh,
        &wire,
        address(5),
        other_port,
        b"test"
    )
    .unwrap());
    let renewed = Registration {
        sequence: 2,
        ..right
    };
    assert!(matches!(
        relay.register(&mut mesh, renewed, &renewed),
        Err(RelayError::StaleRegistration)
    ));
    clock.set(seconds(3));
    assert!(!relayed(
        &mut relay,
        &mut mesh,
        &wire,
        address(4),
        address(1),
        b"expired"
    )
    .unwrap());
}

#[test]
fn rejects_local_listeners_in_both_registration_orders_and_own_interface() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 9);
    let peers = (1..=6)
        .map(|node| peer(node, address(node)))
        .collect::<Vec<_>>();
    mesh.apply(plan(1, peers.clone())).unwrap();
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    let registration = |first: usize, listener, endpoints| Registration {
        scope: scope(),
        relay: id(9),
        revision: 1,
        pair: Pair::new(peers[first].identity, peers[first + 1].identity).unwrap(),
        sequence: 1,
        listener,
        endpoints,
        deadline: seconds(50),
    };
    let a = registration(0, address(10), [address(1), address(11)]);
    let b = registration(2, address(11), [address(1), address(12)]);
    let c = registration(4, address(12), [address(1), address(10)]);
    for [first, second, third] in [[a, b, c], [c, b, a]] {
        let mut relay = Relay::new(Authority, RelayLimits::default());
        relay.register(&mut mesh, first, &first).unwrap();
        for rejected in [
            second,
            third,
            Registration {
                endpoints: [address(1), address(9)],
                ..second
            },
        ] {
            assert!(matches!(
                relay.register(&mut mesh, rejected, &rejected),
                Err(RelayError::InvalidRegistration)
            ));
        }
        assert!(relayed(
            &mut relay,
            &mut mesh,
            &wire,
            first.listener,
            first.endpoints[0],
            b"one datagram"
        )
        .unwrap());
        let emitted = wire.take_relay().unwrap();
        assert!(!relayed(
            &mut relay,
            &mut mesh,
            &wire,
            emitted.destination,
            emitted.listener,
            &emitted.payload
        )
        .unwrap());
        assert!(wire.take_relay().is_none());
    }
}

#[test]
fn zero_limits_drop_and_a_failed_revocation_fences_the_revision() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 3);
    let a = peer(1, address(1));
    let b = peer(2, address(2));
    mesh.apply(plan(1, [a.clone(), b.clone()])).unwrap();
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    let registration = Registration {
        scope: scope(),
        relay: id(3),
        revision: 1,
        pair: Pair::new(a.identity, b.identity).unwrap(),
        sequence: 1,
        listener: address(3),
        endpoints: [address(1), address(2)],
        deadline: seconds(45),
    };
    let mut relay = Relay::new(
        Authority,
        RelayLimits {
            registrations: 0,
            ..RelayLimits::default()
        },
    );
    assert!(matches!(
        relay.register(&mut mesh, registration, &registration),
        Err(RelayError::Capacity)
    ));
    for limits in [
        RelayLimits {
            sources: 0,
            ..RelayLimits::default()
        },
        RelayLimits {
            per_source: Quota::default(),
            ..RelayLimits::default()
        },
        RelayLimits {
            per_pair: Quota::default(),
            ..RelayLimits::default()
        },
    ] {
        let mut relay = Relay::new(Authority, limits);
        relay
            .register(&mut mesh, registration, &registration)
            .unwrap();
        assert!(!relayed(
            &mut relay,
            &mut mesh,
            &wire,
            address(3),
            address(1),
            b"opaque"
        )
        .unwrap());
        assert!(wire.take_relay().is_none());
    }

    let mut relay = Relay::new(Authority, RelayLimits::default());
    relay
        .register(&mut mesh, registration, &registration)
        .unwrap();
    wire.inject(Fault::RevokeRelay);
    assert!(matches!(
        relay.revoke(
            &mut mesh,
            registration.pair,
            &(id(3), scope(), 1, registration.pair)
        ),
        Err(RelayError::Mesh(MeshError::Adapter(_)))
    ));
    mesh.set_gate(Some(gate(1, 100))).unwrap();
    assert_eq!(mesh.enforced(), None);
    assert!(!wire.release_overlay(packet(a.identity, 1)));
    assert!(!relayed(
        &mut relay,
        &mut mesh,
        &wire,
        address(3),
        address(1),
        b"opaque"
    )
    .unwrap());
}

#[test]
fn relay_path_survives_unrelated_revision_and_requires_a_planned_endpoint() {
    let clock = Clock::default();
    let (mut mesh, wire) = mesh(&clock, 1);
    let target = peer(2, address(2));
    let relay = peer(3, address(3));
    mesh.apply(plan(1, [target.clone(), relay.clone()]))
        .unwrap();
    let path = Path::Relay {
        relay: relay.identity,
        endpoint: address(3),
    };
    let evidence = PathEvidence {
        scope: scope(),
        revision: 1,
        peer: target.identity,
        path,
        sent_at: Tick::ZERO,
    };
    assert!(matches!(
        mesh.observe_path(PathEvidence {
            path: Path::Relay {
                relay: relay.identity,
                endpoint: address(4)
            },
            ..evidence
        }),
        Err(MeshError::InvalidEvidence)
    ));
    mesh.observe_path(evidence).unwrap();
    mesh.apply(plan(
        2,
        [target.clone(), relay.clone(), peer(4, address(4))],
    ))
    .unwrap();
    assert_eq!(wire.path(target.identity.node), Some(path));
    let mut relay = relay;
    relay.candidate_endpoints = BTreeSet::from([address(4)]);
    mesh.apply(plan(3, [target.clone(), relay])).unwrap();
    assert_eq!(wire.path(target.identity.node), None);
}

#[test]
fn relay_registration_cannot_skip_a_removal_or_key_change() {
    for rekey in [false, true] {
        let clock = Clock::default();
        let (mut mesh, wire) = mesh(&clock, 3);
        let a = peer(1, address(1));
        let b = peer(2, address(2));
        mesh.apply(plan(1, [a.clone(), b.clone()])).unwrap();
        mesh.set_gate(Some(gate(1, 100))).unwrap();
        let registration = Registration {
            scope: scope(),
            relay: id(3),
            revision: 1,
            pair: Pair::new(a.identity, b.identity).unwrap(),
            sequence: 1,
            listener: address(3),
            endpoints: [address(1), address(2)],
            deadline: seconds(45),
        };
        let mut relay = Relay::new(Authority, RelayLimits::default());
        relay
            .register(&mut mesh, registration, &registration)
            .unwrap();
        assert!(relayed(
            &mut relay,
            &mut mesh,
            &wire,
            address(3),
            address(1),
            b"before"
        )
        .unwrap());
        wire.take_relay().unwrap();
        if rekey {
            let mut other = b.clone();
            other.identity.public_key = [22; 32];
            mesh.apply(plan(2, [a.clone(), other])).unwrap();
        } else {
            mesh.apply(plan(2, [a.clone()])).unwrap();
        }
        // Deliberately skip all calls to the relay until the identity returns.
        mesh.apply(plan(3, [a, b])).unwrap();
        assert!(!relayed(
            &mut relay,
            &mut mesh,
            &wire,
            address(3),
            address(1),
            b"old authorization"
        )
        .unwrap());
        assert!(wire.take_relay().is_none());
        let registration = Registration {
            revision: 3,
            ..registration
        };
        relay
            .register(&mut mesh, registration, &registration)
            .unwrap();
        assert!(relayed(
            &mut relay,
            &mut mesh,
            &wire,
            address(3),
            address(1),
            b"new authorization"
        )
        .unwrap());
    }
}
