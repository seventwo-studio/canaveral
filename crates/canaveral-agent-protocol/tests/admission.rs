//! Stream admission, tested as an invariant rather than as scenarios. See
//! "Stream admission" in `docs/core/capabilities.md`.
//!
//! Invariant: both ends compute the admission count from wire-visible facts
//! only, in the same way, so an open or a reserving request that is valid for
//! the node is never refused by the agent for the limit. A stream stops
//! counting exactly when both directions have ended on the wire (by
//! `StreamEnd` or by either end's `StreamAbort`, and for the node's
//! direction of a duplex stream also the agent's `StreamWriteDrained`) and
//! no ticket on it is outstanding. Abort-acknowledgement bookkeeping never
//! holds or reclaims a slot.
//!
//! The model drives two `Session` ends with seeded random interleavings of
//! every stream event (open, ready, credit, data, end, write drain, abort,
//! abort acknowledgement, reserving request, reply, cancel, ticket issue, ticket
//! acceptance and rejection, and the application consuming bytes), starting
//! from and repeatedly returning to full capacity. Frames wait in one ordered
//! queue per direction and are delivered in random order between the two
//! queues, so every pair of messages can cross. It checks:
//!
//! 1. every frame one end's session sends is accepted by the other end's;
//! 2. whenever no frame is in flight, both ends count the same admitted
//!    streams and reservations;
//! 3. neither end ever counts more than `MAX_STREAMS`, holds unread bytes
//!    from more than `MAX_CLOSED_UNREAD_STREAMS` closed streams, or owes more
//!    than `MAX_ABORTING` acknowledgements.

use canaveral_agent_protocol::*;
use canaveral_capability::{
    Advertisement, Bytes, Error, Limits, NetworkForward, NetworkTunnel, Operation, Reply, Request,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;

const NODE: Side = Side::Node;
const AGENT: Side = Side::Agent;
const SEEDS: u64 = 3_000;
const STEPS: usize = 400;

fn binding() -> Binding {
    Binding {
        target: Uuid::from_u128(1),
        generation: 7,
        session: Uuid::from_u128(2),
    }
}

/// splitmix64: small, deterministic and dependency free.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> Option<T> {
        (!items.is_empty()).then(|| items[self.below(items.len() as u64) as usize])
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

#[derive(Default, Debug)]
struct Stats {
    sent: u64,
    delivered: u64,
    refused: u64,
    opens_at_capacity: u64,
    requests_at_capacity: u64,
    aborts_crossing_end: u64,
    duplex_opens: u64,
    write_drains: u64,
    tickets_accepted: u64,
    orphans: u64,
    quiescent_checks: u64,
    refusals: BTreeMap<String, u64>,
}

fn short(message: &Message) -> &'static str {
    match message {
        Message::StreamOpen { .. } => "open",
        Message::StreamReady { .. } => "ready",
        Message::StreamCredit { .. } => "credit",
        Message::StreamData { .. } => "data",
        Message::StreamEnd { .. } => "end",
        Message::StreamWriteDrained { .. } => "drained",
        Message::StreamAbort { .. } => "abort",
        Message::StreamAborted { .. } => "aborted",
        Message::StreamEvent { .. } => "event",
        Message::StreamEventReject { .. } => "reject",
        Message::Request { .. } => "request",
        Message::Reply { .. } => "reply",
        Message::Cancel { .. } => "cancel",
        _ => "other",
    }
}

#[derive(Default)]
struct Model {
    node: Option<Session>,
    agent: Option<Session>,
    to_node: VecDeque<Message>,
    to_agent: VecDeque<Message>,
    next_stream: u64,
    next_request: u64,
    /// Every stream ID the node has opened, with its binding.
    opened: BTreeMap<u64, StreamBinding>,
    /// Opens the agent has received and not yet answered.
    unanswered: BTreeSet<u64>,
    /// Requests the node sent with a reservation: request -> (stream, op).
    reserving: BTreeMap<u64, (u64, Operation)>,
    /// Reservations the node saw approved and has not opened or cancelled.
    approved: BTreeSet<u64>,
    /// Requests the agent received and has not answered.
    unreplied: BTreeSet<u64>,
    /// Next data offset per producer and stream.
    offsets: BTreeMap<(usize, u64), u64>,
    /// Next ticket number per control stream (agent side).
    events: BTreeMap<u64, u64>,
    /// Tickets the node has received and not yet resolved.
    tickets: BTreeSet<(u64, u64)>,
    /// Aborts each end has received and must acknowledge.
    owed: [Vec<u64>; 2],
    /// End frames each end has sent, for counting abort/end crossings.
    ended: BTreeSet<(usize, u64)>,
    trace: VecDeque<String>,
    stats: Stats,
}

fn index(side: Side) -> usize {
    match side {
        Side::Node => 0,
        _ => 1,
    }
}

fn peer(side: Side) -> Side {
    match side {
        Side::Node => AGENT,
        _ => NODE,
    }
}

impl Model {
    fn new() -> Self {
        let mut model = Self {
            node: Some(Session::new(NODE, binding()).unwrap()),
            agent: Some(Session::new(AGENT, binding()).unwrap()),
            next_stream: 1,
            next_request: 1,
            ..Self::default()
        };
        let hello = Message::Hello {
            versions: vec![VERSION],
            contract_versions: vec![canaveral_capability::VERSION],
            binding: binding(),
        };
        model.end(NODE).outgoing(&hello).unwrap();
        model.end(AGENT).incoming(&hello).unwrap();
        let ready = Message::Ready {
            version: VERSION,
            binding: binding(),
            advertisement: Advertisement {
                managed_staging: false,
                version: canaveral_capability::VERSION,
                operations: vec![Operation::NetworkTunnel, Operation::NetworkForward],
                limits: Limits::default(),
            },
        };
        model.end(AGENT).outgoing(&ready).unwrap();
        model.end(NODE).incoming(&ready).unwrap();
        model
    }

    fn end(&mut self, side: Side) -> &mut Session {
        match side {
            Side::Node => self.node.as_mut().unwrap(),
            _ => self.agent.as_mut().unwrap(),
        }
    }

    fn view(&self, side: Side) -> &Session {
        match side {
            Side::Node => self.node.as_ref().unwrap(),
            _ => self.agent.as_ref().unwrap(),
        }
    }

    fn note(&mut self, line: String) {
        if self.trace.len() == 60 {
            self.trace.pop_front();
        }
        self.trace.push_back(line);
    }

    fn fail(&self, seed: u64, what: String) -> ! {
        let trace: Vec<_> = self.trace.iter().cloned().collect();
        panic!("seed {seed}: {what}\nlast frames:\n{}", trace.join("\n"));
    }

    /// Offer one frame to the sender's session. A local refusal changes
    /// nothing; an accepted frame goes on the wire.
    fn send(&mut self, from: Side, message: Message) -> bool {
        self.try_send(from, message).is_ok()
    }

    fn try_send(&mut self, from: Side, message: Message) -> Result<()> {
        if let Err(fault) = self.end(from).outgoing(&message) {
            self.stats.refused += 1;
            let kind = format!("{from:?} {fault:?}");
            *self
                .stats
                .refusals
                .entry(format!("{kind} {}", short(&message)))
                .or_default() += 1;
            return Err(fault);
        }
        self.stats.sent += 1;
        self.note(format!("{from:?} sends {message:?}"));
        match &message {
            Message::StreamData { id, data, .. } => {
                let len = data.as_slice().len() as u32;
                *self.offsets.entry((index(from), *id)).or_default() += u64::from(len);
                // A producer releases its own charge once the bytes are written.
                self.end(from).consumed(*id, from, len).unwrap();
            }
            Message::StreamEnd { id } => {
                self.ended.insert((index(from), *id));
            }
            Message::StreamWriteDrained { .. } => {
                self.stats.write_drains += 1;
            }
            Message::StreamAbort { id, .. } if self.ended.contains(&(index(peer(from)), *id)) => {
                self.stats.aborts_crossing_end += 1;
            }
            _ => {}
        }
        match from {
            Side::Node => self.to_agent.push_back(message),
            _ => self.to_node.push_back(message),
        }
        Ok(())
    }

    fn deliver(&mut self, seed: u64, to: Side) {
        let Some(message) = (match to {
            Side::Node => self.to_node.pop_front(),
            _ => self.to_agent.pop_front(),
        }) else {
            return;
        };
        self.note(format!("{to:?} receives {message:?}"));
        if let Err(fault) = self.end(to).incoming(&message) {
            self.fail(
                seed,
                format!("{to:?} refused a valid {message:?}: {fault:?}"),
            );
        }
        self.stats.delivered += 1;
        match (to, &message) {
            (Side::Agent, Message::StreamOpen { id, .. }) => {
                self.unanswered.insert(*id);
                if self.view(AGENT).orphaned(*id) {
                    self.stats.orphans += 1;
                }
            }
            (Side::Agent, Message::Request { id, .. }) => {
                self.unreplied.insert(*id);
            }
            (Side::Node, Message::Reply { id, reply }) => {
                if matches!(reply, Reply::Ok(_)) && self.reserving.contains_key(id) {
                    self.approved.insert(*id);
                } else {
                    self.reserving.remove(id);
                }
            }
            (Side::Node, Message::StreamEvent { id, event, .. }) => {
                // A node that aborted the control stream discards the event.
                if !self.view(NODE).aborting(*id) {
                    self.tickets.insert((*id, *event));
                }
            }
            (_, Message::StreamAbort { id, .. }) => {
                self.owed[index(to)].push(*id);
                self.unanswered.remove(id);
                self.tickets.retain(|(control, _)| control != id);
            }
            _ => {}
        }
    }

    fn check(&self, seed: u64) {
        for side in [NODE, AGENT] {
            let end = self.view(side);
            if end.admission() > MAX_STREAMS {
                self.fail(seed, format!("{side:?} counts {}", end.admission()));
            }
            if end.closed_unread() > MAX_CLOSED_UNREAD_STREAMS {
                self.fail(seed, format!("{side:?} unread {}", end.closed_unread()));
            }
            if end.owed_abort_acks() > MAX_ABORTING {
                self.fail(seed, format!("{side:?} owes {}", end.owed_abort_acks()));
            }
        }
        if self.to_node.is_empty() && self.to_agent.is_empty() {
            let (node, agent) = (self.view(NODE), self.view(AGENT));
            if node.admission() != agent.admission() || node.open_streams() != agent.open_streams()
            {
                self.fail(
                    seed,
                    format!(
                        "quiescent counts differ: node {}/{} agent {}/{}",
                        node.open_streams(),
                        node.admission(),
                        agent.open_streams(),
                        agent.admission()
                    ),
                );
            }
        }
    }

    /// Mostly streams this end still tracks, sometimes any opened stream,
    /// so late frames for closed streams are exercised too.
    fn pick_stream(&self, rng: &mut Rng, side: Side) -> u64 {
        let live: Vec<_> = self
            .opened
            .keys()
            .copied()
            .filter(|&id| self.view(side).stream_live(id))
            .collect();
        if !live.is_empty() && rng.chance(90) {
            return rng.pick(&live).unwrap();
        }
        let all: Vec<_> = self.opened.keys().copied().collect();
        rng.pick(&all).unwrap_or(1)
    }

    fn controls(&self, side: Side) -> Vec<u64> {
        self.opened
            .iter()
            .filter(|(&id, binding)| {
                matches!(binding, StreamBinding::ForwardControl { .. })
                    && self.view(side).stream_live(id)
            })
            .map(|(&id, _)| id)
            .collect()
    }

    fn open(&mut self, rng: &mut Rng) {
        let full = self.view(NODE).admission() >= MAX_STREAMS - 1;
        let id = self.next_stream;
        let approved: Vec<_> = self.approved.iter().copied().collect();
        let tickets: Vec<_> = self.tickets.iter().copied().collect();
        // A reservation blocks every higher stream ID, so the node usually
        // opens its lowest approved reservation first.
        let choice = if !approved.is_empty() && rng.chance(70) {
            0
        } else if !tickets.is_empty() && rng.chance(60) {
            1
        } else {
            2
        };
        let (binding, request) = match choice {
            0 => {
                let request = *approved
                    .iter()
                    .min_by_key(|request| self.reserving[request].0)
                    .unwrap();
                let (stream, operation) = self.reserving[&request];
                let binding = match operation {
                    Operation::NetworkTunnel => StreamBinding::Tunnel { request, port: 443 },
                    _ => StreamBinding::ForwardControl {
                        request,
                        port: 8443,
                    },
                };
                (Some((stream, binding)), Some(request))
            }
            1 => {
                let (control, event) = rng.pick(&tickets).unwrap();
                let binding = StreamBinding::ForwardConnection { control, event };
                match self.try_send(
                    NODE,
                    Message::StreamOpen {
                        id,
                        binding: binding.clone(),
                    },
                ) {
                    Ok(()) => {}
                    // At capacity the ticket stays outstanding.
                    Err(Fault::Limit) => return,
                    Err(_) => {
                        self.tickets.remove(&(control, event));
                        return;
                    }
                }
                self.tickets.remove(&(control, event));
                self.stats.tickets_accepted += 1;
                self.stats.duplex_opens += 1;
                self.opened.insert(id, binding);
                self.next_stream += 1;
                self.stats.opens_at_capacity += u64::from(full);
                return;
            }
            _ => {
                let source = if rng.chance(50) { NODE } else { AGENT };
                (
                    Some((
                        id,
                        StreamBinding::Transfer {
                            transfer: id,
                            source,
                            manifest: None,
                        },
                    )),
                    None,
                )
            }
        };
        let Some((stream, binding)) = binding else {
            return;
        };
        if self.send(
            NODE,
            Message::StreamOpen {
                id: stream,
                binding: binding.clone(),
            },
        ) {
            if let Some(request) = request {
                self.approved.remove(&request);
                self.reserving.remove(&request);
            } else {
                self.next_stream += 1;
            }
            if matches!(binding, StreamBinding::Tunnel { .. }) {
                self.stats.duplex_opens += 1;
            }
            self.opened.insert(stream, binding);
            self.stats.opens_at_capacity += u64::from(full);
        }
    }

    fn reserve(&mut self, rng: &mut Rng) {
        let full = self.view(NODE).admission() >= MAX_STREAMS - 1;
        let (id, stream) = (self.next_request, self.next_stream);
        let operation = if rng.chance(50) {
            Operation::NetworkTunnel
        } else {
            Operation::NetworkForward
        };
        let request = match operation {
            Operation::NetworkTunnel => {
                Request::new(operation, None, NetworkTunnel { port: 443, stream })
            }
            _ => Request::new(
                operation,
                None,
                NetworkForward {
                    port: 8443,
                    control: stream,
                },
            ),
        }
        .unwrap();
        if self.send(NODE, Message::Request { id, request }) {
            self.next_request += 1;
            self.next_stream += 1;
            self.reserving.insert(id, (stream, operation));
            self.stats.requests_at_capacity += u64::from(full);
        }
    }

    fn step(&mut self, seed: u64, rng: &mut Rng) {
        let side = if rng.chance(50) { NODE } else { AGENT };
        let id = self.pick_stream(rng, side);
        match rng.below(100) {
            0..=19 => self.deliver(seed, AGENT),
            20..=39 => self.deliver(seed, NODE),
            40..=49 => self.open(rng),
            50..=53 => self.reserve(rng),
            54 => {
                let requests: Vec<_> = self.reserving.keys().copied().collect();
                if let Some(request) = rng.pick(&requests) {
                    if self.send(NODE, Message::Cancel { id: request }) {
                        self.reserving.remove(&request);
                        self.approved.remove(&request);
                    }
                }
            }
            55..=58 => {
                let requests: Vec<_> = self.unreplied.iter().copied().collect();
                if let Some(request) = rng.pick(&requests) {
                    let reply = if rng.chance(75) {
                        Reply::Ok(json!({}))
                    } else {
                        Reply::Error(Error::Conflict)
                    };
                    if self.send(AGENT, Message::Reply { id: request, reply }) {
                        self.unreplied.remove(&request);
                    }
                }
            }
            59..=64 => {
                let opens: Vec<_> = self.unanswered.iter().copied().collect();
                if let Some(open) = rng.pick(&opens) {
                    self.unanswered.remove(&open);
                    self.send(AGENT, Message::StreamReady { id: open });
                }
            }
            65..=71 => {
                let controls = self.controls(NODE);
                if rng.chance(30) && !controls.is_empty() {
                    let id = rng.pick(&controls).unwrap();
                    let bytes = CONTROL_EVENT_CREDIT * (1 + rng.below(3) as u32);
                    self.send(NODE, Message::StreamCredit { id, bytes });
                } else {
                    let bytes = 1 + rng.below(16) as u32;
                    self.send(side, Message::StreamCredit { id, bytes });
                }
            }
            72..=78 => {
                let credit = self.view(side).send_credit(id).min(8);
                if credit > 0 {
                    let len = 1 + rng.below(u64::from(credit)) as usize;
                    let offset = self.offsets.get(&(index(side), id)).copied().unwrap_or(0);
                    self.send(
                        side,
                        Message::StreamData {
                            id,
                            offset,
                            data: Bytes::new(vec![7; len]).unwrap(),
                        },
                    );
                }
            }
            79..=81 => {
                self.send(side, Message::StreamEnd { id });
            }
            82..=84 => {
                // The agent confirms it wrote the node's direction out; the
                // node's End usually precedes it, so retry until accepted.
                if side == AGENT || rng.chance(20) {
                    self.send(side, Message::StreamWriteDrained { id });
                } else {
                    self.send(side, Message::StreamEnd { id });
                }
            }
            85..=87 => {
                self.send(
                    side,
                    Message::StreamAbort {
                        id,
                        error: Error::Cancelled,
                    },
                );
            }
            88..=93 => {
                let owed = &mut self.owed[index(side)];
                if !owed.is_empty() {
                    let at = rng.below(owed.len() as u64) as usize;
                    let ack = owed.remove(at);
                    if !self.send(side, Message::StreamAborted { id: ack }) {
                        self.fail(seed, format!("{side:?} could not acknowledge {ack}"));
                    }
                }
            }
            94..=95 => {
                let controls = self.controls(AGENT);
                if let Some(id) = rng.pick(&controls) {
                    let event = self.events.get(&id).copied().unwrap_or(0);
                    if self.send(
                        AGENT,
                        Message::StreamEvent {
                            id,
                            event,
                            notification: StreamEvent::ForwardConnection,
                        },
                    ) {
                        self.events.insert(id, event + 1);
                    }
                }
            }
            96 => {
                let tickets: Vec<_> = self.tickets.iter().copied().collect();
                if let Some((control, event)) = rng.pick(&tickets) {
                    self.tickets.remove(&(control, event));
                    self.send(NODE, Message::StreamEventReject { id: control, event });
                }
            }
            _ => {
                let source = if rng.chance(50) { NODE } else { AGENT };
                let unread = self.view(side).unread(id, source);
                if unread > 0 && source != side {
                    let bytes = 1 + rng.below(u64::from(unread)) as u32;
                    self.end(side).consumed(id, source, bytes).unwrap();
                    self.note(format!("{side:?} consumes {bytes} of {id}"));
                }
            }
        }
        self.check(seed);
    }

    /// Deliver everything and acknowledge every abort, until nothing is in
    /// flight and nothing is owed.
    fn quiesce(&mut self, seed: u64) {
        loop {
            while !self.to_agent.is_empty() || !self.to_node.is_empty() {
                self.deliver(seed, AGENT);
                self.deliver(seed, NODE);
            }
            let mut acked = false;
            for side in [NODE, AGENT] {
                while let Some(id) = self.owed[index(side)].pop() {
                    acked = true;
                    if !self.send(side, Message::StreamAborted { id }) {
                        self.fail(seed, format!("{side:?} could not acknowledge {id}"));
                    }
                }
            }
            if !acked {
                break;
            }
        }
        self.check(seed);
        self.stats.quiescent_checks += 1;
    }
}

fn run(seed: u64, stats: &mut Stats) {
    let mut rng = Rng(seed);
    let mut model = Model::new();
    // Fill every slot first, with a mix of duplex and single-producer
    // streams, then explore from full capacity.
    while model.view(NODE).admission() < MAX_STREAMS {
        if rng.chance(50) {
            model.reserve(&mut rng);
            model.deliver(seed, AGENT);
            let request = model.next_request - 1;
            model.send(
                AGENT,
                Message::Reply {
                    id: request,
                    reply: Reply::Ok(json!({})),
                },
            );
            model.unreplied.remove(&request);
            model.deliver(seed, NODE);
        }
        model.open(&mut rng);
        model.quiesce(seed);
    }
    for _ in 0..STEPS {
        model.step(seed, &mut rng);
        if rng.chance(3) {
            model.quiesce(seed);
        }
    }
    model.quiesce(seed);
    let s = &model.stats;
    stats.sent += s.sent;
    stats.delivered += s.delivered;
    stats.refused += s.refused;
    stats.opens_at_capacity += s.opens_at_capacity;
    stats.requests_at_capacity += s.requests_at_capacity;
    stats.aborts_crossing_end += s.aborts_crossing_end;
    stats.duplex_opens += s.duplex_opens;
    stats.write_drains += s.write_drains;
    stats.tickets_accepted += s.tickets_accepted;
    stats.orphans += s.orphans;
    stats.quiescent_checks += s.quiescent_checks;
    for (key, count) in &s.refusals {
        *stats.refusals.entry(key.clone()).or_default() += count;
    }
}

#[test]
fn admission_model_never_refuses_a_valid_open() {
    let mut stats = Stats::default();
    for seed in 0..SEEDS {
        run(seed, &mut stats);
    }
    eprintln!("{SEEDS} seeds x {STEPS} steps: {stats:?}");
    // The exploration reaches the region the invariant is about.
    assert!(stats.opens_at_capacity > 10_000, "{stats:?}");
    assert!(stats.requests_at_capacity > 1_000, "{stats:?}");
    assert!(stats.aborts_crossing_end > 1_000, "{stats:?}");
    assert!(stats.tickets_accepted > 100, "{stats:?}");
    assert!(stats.orphans > 0, "{stats:?}");
    assert!(stats.write_drains > 100, "{stats:?}");
}

fn transfer(model: &mut Model, id: u64, source: Side) {
    assert!(model.send(
        NODE,
        Message::StreamOpen {
            id,
            binding: StreamBinding::Transfer {
                transfer: id,
                source,
                manifest: None,
            },
        },
    ));
    model.opened.insert(
        id,
        StreamBinding::Tunnel {
            request: 0,
            port: 0,
        },
    );
    model.next_stream = id + 1;
    model.deliver(0, AGENT);
    assert!(model.send(AGENT, Message::StreamReady { id }));
    model.deliver(0, NODE);
}

/// A full channel whose stream 1 is a duplex tunnel and 2..=16 are transfers.
fn full_with_tunnel() -> Model {
    let mut model = Model::new();
    let request = Request::new(
        Operation::NetworkTunnel,
        None,
        NetworkTunnel {
            port: 443,
            stream: 1,
        },
    )
    .unwrap();
    assert!(model.send(NODE, Message::Request { id: 1, request }));
    model.deliver(0, AGENT);
    assert!(model.send(
        AGENT,
        Message::Reply {
            id: 1,
            reply: Reply::Ok(json!({})),
        },
    ));
    model.deliver(0, NODE);
    assert!(model.send(
        NODE,
        Message::StreamOpen {
            id: 1,
            binding: StreamBinding::Tunnel {
                request: 1,
                port: 443,
            },
        },
    ));
    model.deliver(0, AGENT);
    assert!(model.send(AGENT, Message::StreamReady { id: 1 }));
    model.deliver(0, NODE);
    for id in 2..=MAX_STREAMS as u64 {
        transfer(&mut model, id, AGENT);
    }
    for side in [NODE, AGENT] {
        assert_eq!(model.view(side).admission(), MAX_STREAMS);
    }
    model
}

/// The agent aborts a node-sourced transfer while the node's final
/// `StreamEnd` is in flight. The node, whose End retired the stream, sends
/// the next frame before it sees the abort. The agent must admit it even
/// though its abort is still unacknowledged. (A duplex stream cannot cross
/// this way: the agent's own `StreamWriteDrained` retires it.)
fn crossing_end_and_abort(next: Message) {
    let mut model = Model::new();
    transfer(&mut model, 1, NODE);
    for id in 2..=MAX_STREAMS as u64 {
        transfer(&mut model, id, AGENT);
    }
    for side in [NODE, AGENT] {
        assert_eq!(model.view(side).admission(), MAX_STREAMS);
    }
    assert!(model.send(
        AGENT,
        Message::StreamAbort {
            id: 1,
            error: Error::Cancelled,
        },
    ));
    assert!(model.send(NODE, Message::StreamEnd { id: 1 }));
    assert_eq!(model.view(NODE).admission(), MAX_STREAMS - 1);
    assert!(model.send(NODE, next), "valid for the node");
    model.deliver(0, AGENT);
    assert!(model.view(AGENT).aborting(1));
    model.deliver(0, AGENT);
    model.deliver(0, NODE);
    assert!(model.send(NODE, Message::StreamAborted { id: 1 }));
    model.deliver(0, AGENT);
    for side in [NODE, AGENT] {
        assert_eq!(model.view(side).admission(), MAX_STREAMS, "{side:?}");
        assert!(model.view(side).active());
    }
}

/// Both Ends do not retire a duplex tunnel: the node's direction ends when
/// the agent has written it out. The agent learns that first, so its count
/// is never above the node's, and the node's next open is admitted.
#[test]
fn duplex_tunnel_is_admitted_until_the_agent_drains_the_node_direction() {
    let mut model = full_with_tunnel();
    assert!(model.send(AGENT, Message::StreamEnd { id: 1 }));
    assert!(model.send(NODE, Message::StreamEnd { id: 1 }));
    model.deliver(0, NODE);
    model.deliver(0, AGENT);
    for side in [NODE, AGENT] {
        assert_eq!(model.view(side).admission(), MAX_STREAMS, "{side:?}");
        assert!(model.view(side).stream_live(1));
    }
    let open = Message::StreamOpen {
        id: 17,
        binding: StreamBinding::Transfer {
            transfer: 17,
            source: AGENT,
            manifest: None,
        },
    };
    assert_eq!(model.try_send(NODE, open.clone()), Err(Fault::Limit));
    assert!(model.send(AGENT, Message::StreamWriteDrained { id: 1 }));
    assert_eq!(model.view(AGENT).admission(), MAX_STREAMS - 1);
    assert_eq!(model.view(NODE).admission(), MAX_STREAMS);
    assert_eq!(
        model.try_send(AGENT, Message::StreamWriteDrained { id: 1 }),
        Err(Fault::Unexpected)
    );
    model.deliver(0, NODE);
    assert!(!model.view(NODE).stream_live(1));
    assert!(model.send(NODE, open));
    model.deliver(0, AGENT);
    for side in [NODE, AGENT] {
        assert_eq!(model.view(side).admission(), MAX_STREAMS, "{side:?}");
        assert!(model.view(side).active());
    }
}

#[test]
fn replacement_open_crossing_an_unacknowledged_abort_is_admitted() {
    crossing_end_and_abort(Message::StreamOpen {
        id: 17,
        binding: StreamBinding::Transfer {
            transfer: 17,
            source: AGENT,
            manifest: None,
        },
    });
}

#[test]
fn reserving_request_crossing_an_unacknowledged_abort_is_admitted() {
    let request = Request::new(
        Operation::NetworkTunnel,
        None,
        NetworkTunnel {
            port: 443,
            stream: 17,
        },
    )
    .unwrap();
    crossing_end_and_abort(Message::Request { id: 2, request });
}

/// 16 is where an end stops granting credit, not a bound on closed streams
/// with unread bytes: streams admitted at the last grant can still close
/// with bytes, so the true bound is 15 + 16 = 31.
#[test]
fn closed_unread_streams_reach_the_stated_bound() {
    let mut model = Model::new();
    let mut id = 0;
    let deliver_and_close = |model: &mut Model, id: u64| {
        assert!(model.send(NODE, Message::StreamCredit { id, bytes: 1 }));
        model.deliver(0, AGENT);
        assert!(model.send(
            AGENT,
            Message::StreamData {
                id,
                offset: 0,
                data: Bytes::new(vec![1]).unwrap(),
            },
        ));
        assert!(model.send(AGENT, Message::StreamEnd { id }));
        model.deliver(0, NODE);
        model.deliver(0, NODE);
    };
    for _ in 0..CLOSED_UNREAD_CREDIT_THRESHOLD - 1 {
        id += 1;
        transfer(&mut model, id, AGENT);
        deliver_and_close(&mut model, id);
    }
    let held: Vec<_> = (0..MAX_STREAMS)
        .map(|_| {
            id += 1;
            transfer(&mut model, id, AGENT);
            assert!(model.send(NODE, Message::StreamCredit { id, bytes: 1 }));
            model.deliver(0, AGENT);
            id
        })
        .collect();
    for id in held {
        assert!(model.send(
            AGENT,
            Message::StreamData {
                id,
                offset: 0,
                data: Bytes::new(vec![1]).unwrap(),
            },
        ));
        assert!(model.send(AGENT, Message::StreamEnd { id }));
        model.deliver(0, NODE);
        model.deliver(0, NODE);
    }
    assert_eq!(model.view(NODE).closed_unread(), MAX_CLOSED_UNREAD_STREAMS);
    assert_eq!(MAX_CLOSED_UNREAD_STREAMS, 31);
    assert_eq!(model.view(NODE).admission(), 0);
    id += 1;
    transfer(&mut model, id, AGENT);
    assert_eq!(
        model.try_send(NODE, Message::StreamCredit { id, bytes: 1 }),
        Err(Fault::Limit)
    );
}

/// Unacknowledged aborts hold no slot but have their own bound: the sender
/// refuses another locally, and a receiver that would owe more refuses it.
#[test]
fn unacknowledged_aborts_have_their_own_bound() {
    let mut model = Model::new();
    for id in 1..=MAX_ABORTING as u64 {
        transfer(&mut model, id, AGENT);
        assert!(model.send(
            AGENT,
            Message::StreamAbort {
                id,
                error: Error::Cancelled,
            },
        ));
        model.deliver(0, NODE);
        for side in [NODE, AGENT] {
            assert_eq!(model.view(side).admission(), 0, "{side:?}");
        }
    }
    assert_eq!(model.view(NODE).owed_abort_acks(), MAX_ABORTING);
    let next = MAX_ABORTING as u64 + 1;
    transfer(&mut model, next, AGENT);
    let abort = Message::StreamAbort {
        id: next,
        error: Error::Cancelled,
    };
    assert_eq!(model.try_send(AGENT, abort.clone()), Err(Fault::Limit));
    assert_eq!(model.end(NODE).incoming(&abort), Err(Fault::Limit));
    assert!(!model.view(NODE).active());
}
