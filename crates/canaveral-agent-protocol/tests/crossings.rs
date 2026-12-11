//! Every pair of messages that can cross on the wire, from the table in
//! `docs/core/capabilities.md`. Each test runs the pair crossed (both sent
//! before either arrives) and in both sequential orders.

use canaveral_agent_protocol::*;
use canaveral_capability::{Advertisement, Bytes, Error, Limits, Operation, Reply, Request};
use serde_json::json;
use std::collections::VecDeque;
use uuid::Uuid;

const NODE: Side = Side::Node;
const AGENT: Side = Side::Agent;

fn binding() -> Binding {
    Binding {
        target: Uuid::from_u128(1),
        generation: 7,
        session: Uuid::from_u128(2),
    }
}

fn hello() -> Message {
    Message::Hello {
        versions: vec![VERSION],
        contract_versions: vec![canaveral_capability::VERSION],
        binding: binding(),
    }
}

fn ready() -> Message {
    Message::Ready {
        version: VERSION,
        binding: binding(),
        advertisement: Advertisement {
            managed_staging: false,
            version: canaveral_capability::VERSION,
            operations: vec![Operation::FilesRead],
            limits: Limits::default(),
        },
    }
}

/// Two session ends joined by one ordered queue per direction.
struct Wire {
    node: Session,
    agent: Session,
    to_node: VecDeque<Message>,
    to_agent: VecDeque<Message>,
}

impl Wire {
    fn new() -> Self {
        Self {
            node: Session::new(NODE, binding()).unwrap(),
            agent: Session::new(AGENT, binding()).unwrap(),
            to_node: VecDeque::new(),
            to_agent: VecDeque::new(),
        }
    }

    fn active() -> Self {
        let mut wire = Self::new();
        wire.exchange(NODE, hello());
        wire.exchange(AGENT, ready());
        wire
    }

    fn end(&mut self, side: Side) -> &mut Session {
        match side {
            Side::Node => &mut self.node,
            _ => &mut self.agent,
        }
    }

    fn send(&mut self, from: Side, message: Message) -> Result<()> {
        self.end(from).outgoing(&message)?;
        // A producer releases its own charge once the bytes are written.
        if let Message::StreamData { id, data, .. } = &message {
            self.end(from)
                .consumed(*id, from, data.as_slice().len() as u32)?;
        }
        match from {
            Side::Node => self.to_agent.push_back(message),
            _ => self.to_node.push_back(message),
        }
        Ok(())
    }

    fn deliver(&mut self, to: Side) -> Result<()> {
        let message = match to {
            Side::Node => self.to_node.pop_front(),
            _ => self.to_agent.pop_front(),
        }
        .expect("a message in flight");
        self.end(to).incoming(&message)
    }

    fn deliver_all(&mut self, to: Side) {
        while !match to {
            Side::Node => self.to_node.is_empty(),
            _ => self.to_agent.is_empty(),
        } {
            self.deliver(to).unwrap();
        }
    }

    fn exchange(&mut self, from: Side, message: Message) {
        self.send(from, message).unwrap();
        self.deliver_all(peer(from));
    }

    /// Both ends remain connected and agree on which of `ids` are open.
    fn settled(&self, ids: &[u64], open: bool) {
        assert!(self.node.active() && self.agent.active());
        assert!(self.to_node.is_empty() && self.to_agent.is_empty());
        for &id in ids {
            assert_eq!(self.node.stream_live(id), open, "node stream {id}");
            assert_eq!(self.agent.stream_live(id), open, "agent stream {id}");
        }
    }
}

fn peer(side: Side) -> Side {
    match side {
        Side::Node => AGENT,
        _ => NODE,
    }
}

fn abort(id: u64) -> Message {
    Message::StreamAbort {
        id,
        error: Error::Cancelled,
    }
}

fn aborted(id: u64) -> Message {
    Message::StreamAborted { id }
}

fn drained(id: u64) -> Message {
    Message::StreamWriteDrained { id }
}

fn credit(id: u64, bytes: u32) -> Message {
    Message::StreamCredit { id, bytes }
}

fn data(id: u64, offset: u64) -> Message {
    Message::StreamData {
        id,
        offset,
        data: Bytes::new(b"abcd".to_vec()).unwrap(),
    }
}

fn transfer(wire: &mut Wire, id: u64, source: Side) {
    wire.exchange(
        NODE,
        Message::StreamOpen {
            id,
            binding: StreamBinding::Transfer {
                transfer: id,
                source,
                manifest: None,
            },
        },
    );
    wire.exchange(AGENT, Message::StreamReady { id });
}

fn tunnel(wire: &mut Wire, id: u64) {
    reserve(wire, id, Operation::NetworkTunnel);
    wire.exchange(
        NODE,
        Message::StreamOpen {
            id,
            binding: StreamBinding::Tunnel {
                request: id,
                port: 443,
            },
        },
    );
    wire.exchange(AGENT, Message::StreamReady { id });
}

fn reserve(wire: &mut Wire, id: u64, operation: Operation) {
    let request = match operation {
        Operation::NetworkTunnel => Request::new(
            operation,
            None,
            canaveral_capability::NetworkTunnel {
                port: 443,
                stream: id,
            },
        ),
        _ => Request::new(
            operation,
            None,
            canaveral_capability::NetworkForward {
                port: 8443,
                control: id,
            },
        ),
    }
    .unwrap();
    wire.exchange(NODE, Message::Request { id, request });
    wire.exchange(
        AGENT,
        Message::Reply {
            id,
            reply: Reply::Ok(json!({})),
        },
    );
}

/// A forward control stream 1 with one outstanding connection ticket 0.
fn ticket() -> Wire {
    let mut wire = Wire::active();
    reserve(&mut wire, 1, Operation::NetworkForward);
    wire.exchange(
        NODE,
        Message::StreamOpen {
            id: 1,
            binding: StreamBinding::ForwardControl {
                request: 1,
                port: 8443,
            },
        },
    );
    wire.exchange(AGENT, Message::StreamReady { id: 1 });
    wire.exchange(NODE, credit(1, CONTROL_EVENT_CREDIT));
    wire.exchange(
        AGENT,
        Message::StreamEvent {
            id: 1,
            event: 0,
            notification: StreamEvent::ForwardConnection,
        },
    );
    wire
}

fn accept_ticket() -> Message {
    Message::StreamOpen {
        id: 2,
        binding: StreamBinding::ForwardConnection {
            control: 1,
            event: 0,
        },
    }
}

/// Both ends close `id` after `from` aborted it.
fn acknowledge(wire: &mut Wire, from: Side, id: u64) {
    wire.exchange(peer(from), aborted(id));
}

#[test]
fn crossing_ticket_acceptance_and_control_abort() {
    // Crossed: the node accepts the ticket before it sees the agent's abort.
    let mut wire = ticket();
    wire.send(AGENT, abort(1)).unwrap();
    wire.send(NODE, accept_ticket()).unwrap();
    wire.deliver_all(NODE);
    wire.send(NODE, aborted(1)).unwrap();
    wire.deliver_all(AGENT);
    // Only the orphaned connection closes; the connection stays up.
    assert!(wire.agent.orphaned(2));
    assert_eq!(
        wire.agent.outgoing(&Message::StreamReady { id: 2 }),
        Err(Fault::Unexpected)
    );
    wire.exchange(AGENT, abort(2));
    acknowledge(&mut wire, AGENT, 2);
    wire.settled(&[1, 2], false);
    transfer(&mut wire, 3, AGENT);
    wire.settled(&[3], true);

    // The node's acceptance arrives first: an ordinary connection that
    // outlives the control stream's later abort.
    let mut wire = ticket();
    wire.exchange(NODE, accept_ticket());
    assert!(!wire.agent.orphaned(2));
    wire.exchange(AGENT, Message::StreamReady { id: 2 });
    wire.exchange(AGENT, abort(1));
    acknowledge(&mut wire, AGENT, 1);
    wire.settled(&[1], false);
    wire.settled(&[2], true);

    // The agent's abort arrives first: the ticket is gone and the node's own
    // session refuses the acceptance without closing the connection.
    let mut wire = ticket();
    wire.exchange(AGENT, abort(1));
    assert_eq!(wire.send(NODE, accept_ticket()), Err(Fault::Unexpected));
    acknowledge(&mut wire, AGENT, 1);
    wire.settled(&[1, 2], false);
}

#[test]
fn crossing_ticket_rejection_and_control_abort() {
    let mut wire = ticket();
    wire.send(AGENT, abort(1)).unwrap();
    wire.send(NODE, Message::StreamEventReject { id: 1, event: 0 })
        .unwrap();
    wire.deliver_all(NODE);
    wire.send(NODE, aborted(1)).unwrap();
    wire.deliver_all(AGENT);
    wire.settled(&[1], false);

    let mut wire = ticket();
    wire.exchange(NODE, Message::StreamEventReject { id: 1, event: 0 });
    wire.exchange(AGENT, abort(1));
    acknowledge(&mut wire, AGENT, 1);
    wire.settled(&[1], false);

    let mut wire = ticket();
    wire.exchange(AGENT, abort(1));
    assert_eq!(
        wire.send(NODE, Message::StreamEventReject { id: 1, event: 0 }),
        Err(Fault::Unexpected)
    );
    acknowledge(&mut wire, AGENT, 1);
    wire.settled(&[1], false);
}

#[test]
fn crossing_ticket_issue_and_node_control_abort() {
    let event = || Message::StreamEvent {
        id: 1,
        event: 1,
        notification: StreamEvent::ForwardConnection,
    };
    let prepared = || {
        let mut wire = ticket();
        wire.exchange(NODE, Message::StreamEventReject { id: 1, event: 0 });
        wire.exchange(NODE, credit(1, CONTROL_EVENT_CREDIT));
        wire
    };
    let mut wire = prepared();
    wire.send(NODE, abort(1)).unwrap();
    wire.send(AGENT, event()).unwrap();
    wire.deliver_all(NODE);
    wire.deliver_all(AGENT);
    acknowledge(&mut wire, NODE, 1);
    wire.settled(&[1], false);

    let mut wire = prepared();
    wire.exchange(AGENT, event());
    wire.exchange(NODE, abort(1));
    acknowledge(&mut wire, NODE, 1);
    wire.settled(&[1], false);

    let mut wire = prepared();
    wire.exchange(NODE, abort(1));
    assert_eq!(wire.send(AGENT, event()), Err(Fault::Flow));
    acknowledge(&mut wire, NODE, 1);
    wire.settled(&[1], false);
}

#[test]
fn crossing_open_and_abort_of_the_same_stream() {
    let open = || Message::StreamOpen {
        id: 1,
        binding: StreamBinding::Transfer {
            transfer: 1,
            source: AGENT,
            manifest: None,
        },
    };
    for answer in [Message::StreamReady { id: 1 }, abort(1)] {
        // The node aborts its open before the agent's answer arrives.
        let mut wire = Wire::active();
        wire.exchange(NODE, open());
        wire.send(NODE, abort(1)).unwrap();
        wire.send(AGENT, answer.clone()).unwrap();
        wire.deliver_all(NODE);
        wire.deliver_all(AGENT);
        if matches!(answer, Message::StreamAbort { .. }) {
            wire.exchange(NODE, aborted(1));
        }
        acknowledge(&mut wire, NODE, 1);
        wire.settled(&[1], false);

        // The agent's answer arrives first.
        let mut wire = Wire::active();
        wire.exchange(NODE, open());
        wire.exchange(AGENT, answer.clone());
        if matches!(answer, Message::StreamAbort { .. }) {
            acknowledge(&mut wire, AGENT, 1);
            assert_eq!(wire.send(NODE, abort(1)), Err(Fault::Unexpected));
        } else {
            wire.exchange(NODE, abort(1));
            acknowledge(&mut wire, NODE, 1);
        }
        wire.settled(&[1], false);
    }

    // The node's abort arrives first: the agent can no longer answer.
    let mut wire = Wire::active();
    wire.exchange(NODE, open());
    wire.exchange(NODE, abort(1));
    acknowledge(&mut wire, NODE, 1);
    assert_eq!(
        wire.send(AGENT, Message::StreamReady { id: 1 }),
        Err(Fault::Unexpected)
    );
    wire.settled(&[1], false);
}

#[test]
fn crossing_credit_and_close() {
    // Credit crosses the producer's StreamEnd and is discarded.
    let mut wire = Wire::active();
    transfer(&mut wire, 1, AGENT);
    wire.send(NODE, credit(1, 8)).unwrap();
    wire.send(AGENT, Message::StreamEnd { id: 1 }).unwrap();
    wire.deliver_all(NODE);
    wire.deliver_all(AGENT);
    wire.settled(&[1], false);

    let mut wire = Wire::active();
    transfer(&mut wire, 1, AGENT);
    wire.exchange(NODE, credit(1, 8));
    wire.exchange(AGENT, Message::StreamEnd { id: 1 });
    wire.settled(&[1], false);

    let mut wire = Wire::active();
    transfer(&mut wire, 1, AGENT);
    wire.exchange(AGENT, Message::StreamEnd { id: 1 });
    assert_eq!(wire.send(NODE, credit(1, 8)), Err(Fault::Unexpected));
    wire.settled(&[1], false);

    // Credit from the consumer crosses the producer's abort and is
    // released with the stream.
    for producer in [AGENT, NODE] {
        let consumer = peer(producer);
        let mut wire = Wire::active();
        transfer(&mut wire, 1, producer);
        wire.send(producer, abort(1)).unwrap();
        wire.send(consumer, credit(1, 8)).unwrap();
        wire.deliver_all(NODE);
        wire.deliver_all(AGENT);
        acknowledge(&mut wire, producer, 1);
        wire.settled(&[1], false);

        let mut wire = Wire::active();
        transfer(&mut wire, 1, producer);
        wire.exchange(consumer, credit(1, 8));
        wire.exchange(producer, abort(1));
        acknowledge(&mut wire, producer, 1);
        wire.settled(&[1], false);

        let mut wire = Wire::active();
        transfer(&mut wire, 1, producer);
        wire.exchange(producer, abort(1));
        assert_eq!(wire.send(consumer, credit(1, 8)), Err(Fault::Flow));
        acknowledge(&mut wire, producer, 1);
        wire.settled(&[1], false);
    }
}

#[test]
fn crossing_data_and_abort() {
    // Data from the producer crosses the consumer's abort. The consumer
    // discards it and releases its credit; the producer sends nothing more.
    for producer in [AGENT, NODE] {
        let consumer = peer(producer);
        let prepared = || {
            let mut wire = Wire::active();
            transfer(&mut wire, 1, producer);
            wire.exchange(consumer, credit(1, 8));
            wire
        };
        let mut wire = prepared();
        wire.send(consumer, abort(1)).unwrap();
        wire.send(producer, data(1, 0)).unwrap();
        wire.deliver_all(NODE);
        wire.deliver_all(AGENT);
        acknowledge(&mut wire, consumer, 1);
        wire.settled(&[1], false);

        let mut wire = prepared();
        wire.exchange(producer, data(1, 0));
        wire.end(consumer).consumed(1, producer, 4).unwrap();
        wire.exchange(consumer, abort(1));
        acknowledge(&mut wire, consumer, 1);
        wire.settled(&[1], false);

        let mut wire = prepared();
        wire.exchange(consumer, abort(1));
        assert_eq!(wire.send(producer, data(1, 0)), Err(Fault::Flow));
        acknowledge(&mut wire, consumer, 1);
        wire.settled(&[1], false);
    }
}

#[test]
fn crossing_close_and_close() {
    // End crosses End on a duplex stream. The stream closes once the agent
    // has also written the node's direction out.
    let mut wire = Wire::active();
    tunnel(&mut wire, 1);
    wire.send(NODE, Message::StreamEnd { id: 1 }).unwrap();
    wire.send(AGENT, Message::StreamEnd { id: 1 }).unwrap();
    wire.deliver_all(NODE);
    wire.deliver_all(AGENT);
    wire.settled(&[1], true);
    wire.exchange(AGENT, drained(1));
    wire.settled(&[1], false);
    for first in [NODE, AGENT] {
        let mut wire = Wire::active();
        tunnel(&mut wire, 1);
        wire.exchange(first, Message::StreamEnd { id: 1 });
        wire.exchange(peer(first), Message::StreamEnd { id: 1 });
        wire.settled(&[1], true);
        wire.exchange(AGENT, drained(1));
        wire.settled(&[1], false);
    }

    // Abort crosses abort: each end acknowledges the other's.
    let mut wire = Wire::active();
    transfer(&mut wire, 1, AGENT);
    wire.send(NODE, abort(1)).unwrap();
    wire.send(AGENT, abort(1)).unwrap();
    wire.deliver_all(NODE);
    wire.deliver_all(AGENT);
    wire.send(NODE, aborted(1)).unwrap();
    wire.send(AGENT, aborted(1)).unwrap();
    wire.deliver_all(NODE);
    wire.deliver_all(AGENT);
    wire.settled(&[1], false);
    for first in [NODE, AGENT] {
        let mut wire = Wire::active();
        transfer(&mut wire, 1, AGENT);
        wire.exchange(first, abort(1));
        acknowledge(&mut wire, first, 1);
        assert_eq!(wire.send(peer(first), abort(1)), Err(Fault::Unexpected));
        wire.settled(&[1], false);
    }

    // The node aborts while the agent's frame that retires the duplex
    // stream is in flight: its own End after it drained the node's
    // direction, or its StreamWriteDrained after both Ends.
    for (earlier, last) in [
        (
            [Message::StreamEnd { id: 1 }, drained(1)],
            Message::StreamEnd { id: 1 },
        ),
        (
            [Message::StreamEnd { id: 1 }, Message::StreamEnd { id: 1 }],
            drained(1),
        ),
    ] {
        let prepared = || {
            let mut wire = Wire::active();
            tunnel(&mut wire, 1);
            wire.exchange(NODE, earlier[0].clone());
            wire.exchange(AGENT, earlier[1].clone());
            wire
        };
        let mut wire = prepared();
        wire.send(AGENT, last.clone()).unwrap();
        wire.send(NODE, abort(1)).unwrap();
        wire.deliver_all(AGENT);
        wire.deliver_all(NODE);
        acknowledge(&mut wire, NODE, 1);
        wire.settled(&[1], false);

        let mut wire = prepared();
        wire.exchange(AGENT, last.clone());
        assert_eq!(wire.send(NODE, abort(1)), Err(Fault::Unexpected));
        wire.settled(&[1], false);

        let mut wire = prepared();
        wire.exchange(NODE, abort(1));
        assert_eq!(wire.send(AGENT, last.clone()), Err(Fault::Flow));
        acknowledge(&mut wire, NODE, 1);
        wire.settled(&[1], false);
    }

    // The node's End does not retire a duplex stream: the agent can still
    // abort it, crossed or not, until it has drained the node's direction.
    let prepared = || {
        let mut wire = Wire::active();
        tunnel(&mut wire, 1);
        wire.exchange(AGENT, Message::StreamEnd { id: 1 });
        wire
    };
    let mut wire = prepared();
    wire.send(NODE, Message::StreamEnd { id: 1 }).unwrap();
    wire.send(AGENT, abort(1)).unwrap();
    wire.deliver_all(NODE);
    wire.deliver_all(AGENT);
    acknowledge(&mut wire, AGENT, 1);
    wire.settled(&[1], false);

    let mut wire = prepared();
    wire.exchange(NODE, Message::StreamEnd { id: 1 });
    wire.exchange(AGENT, abort(1));
    acknowledge(&mut wire, AGENT, 1);
    wire.settled(&[1], false);

    let mut wire = prepared();
    wire.exchange(NODE, Message::StreamEnd { id: 1 });
    wire.exchange(AGENT, drained(1));
    assert_eq!(wire.send(AGENT, abort(1)), Err(Fault::Unexpected));
    wire.settled(&[1], false);

    let mut wire = prepared();
    wire.exchange(AGENT, abort(1));
    assert_eq!(
        wire.send(NODE, Message::StreamEnd { id: 1 }),
        Err(Fault::Flow)
    );
    acknowledge(&mut wire, AGENT, 1);
    wire.settled(&[1], false);
}

#[test]
fn crossing_reply_and_cancel() {
    let call = || Message::Request {
        id: 1,
        request: Request::new(
            Operation::NetworkTunnel,
            None,
            canaveral_capability::NetworkTunnel {
                port: 443,
                stream: 1,
            },
        )
        .unwrap(),
    };
    let approve = || Message::Reply {
        id: 1,
        reply: Reply::Ok(json!({})),
    };
    let open = || Message::StreamOpen {
        id: 1,
        binding: StreamBinding::Tunnel {
            request: 1,
            port: 443,
        },
    };
    // An approval crossing Cancel releases the reservation on both ends.
    let mut wire = Wire::active();
    wire.exchange(NODE, call());
    wire.send(AGENT, approve()).unwrap();
    wire.send(NODE, Message::Cancel { id: 1 }).unwrap();
    wire.deliver_all(NODE);
    wire.deliver_all(AGENT);
    assert!(!wire.node.stream_reserved(1) && !wire.agent.stream_reserved(1));
    assert_eq!(wire.send(NODE, open()), Err(Fault::Unexpected));

    let mut wire = Wire::active();
    wire.exchange(NODE, call());
    wire.exchange(AGENT, approve());
    wire.exchange(NODE, Message::Cancel { id: 1 });
    assert!(!wire.node.stream_reserved(1) && !wire.agent.stream_reserved(1));

    let mut wire = Wire::active();
    wire.exchange(NODE, call());
    wire.exchange(NODE, Message::Cancel { id: 1 });
    wire.exchange(
        AGENT,
        Message::Reply {
            id: 1,
            reply: Reply::Error(Error::Cancelled),
        },
    );
    assert!(!wire.node.stream_reserved(1) && !wire.agent.stream_reserved(1));
    wire.settled(&[1], false);
}

#[test]
fn crossing_negotiation_and_anything() {
    // The node sends nothing between Hello and Ready.
    let mut wire = Wire::new();
    wire.send(NODE, hello()).unwrap();
    assert_eq!(
        wire.send(NODE, Message::Ping { nonce: 1 }),
        Err(Fault::Unexpected)
    );
    wire.deliver_all(AGENT);
    wire.exchange(AGENT, ready());
    wire.settled(&[], false);

    // The agent sends nothing before Ready, and nothing precedes Hello.
    let mut wire = Wire::new();
    assert_eq!(
        wire.send(AGENT, Message::Ping { nonce: 1 }),
        Err(Fault::Unexpected)
    );
    assert_eq!(
        wire.agent.incoming(&Message::Ping { nonce: 1 }),
        Err(Fault::Unexpected)
    );
    assert!(!wire.agent.active());

    // A node that receives anything but Ready after Hello faults.
    let mut wire = Wire::new();
    wire.send(NODE, hello()).unwrap();
    assert_eq!(
        wire.node.incoming(&Message::Pong { nonce: 1 }),
        Err(Fault::Unexpected)
    );
    assert!(!wire.node.active());

    // Once the agent sends Ready it may receive the node's next message.
    let mut wire = Wire::new();
    wire.exchange(NODE, hello());
    wire.send(AGENT, ready()).unwrap();
    wire.send(AGENT, Message::Ping { nonce: 9 }).unwrap();
    wire.deliver_all(NODE);
    wire.exchange(NODE, Message::Pong { nonce: 9 });
    wire.settled(&[], false);
}

#[test]
fn crossing_heartbeat_and_anything() {
    let mut wire = Wire::active();
    transfer(&mut wire, 1, AGENT);
    wire.send(NODE, Message::Ping { nonce: 1 }).unwrap();
    wire.send(AGENT, Message::Ping { nonce: 2 }).unwrap();
    wire.send(AGENT, abort(1)).unwrap();
    wire.send(NODE, credit(1, 8)).unwrap();
    wire.deliver_all(NODE);
    wire.deliver_all(AGENT);
    wire.send(NODE, Message::Pong { nonce: 2 }).unwrap();
    wire.send(NODE, aborted(1)).unwrap();
    wire.send(AGENT, Message::Pong { nonce: 1 }).unwrap();
    wire.deliver_all(NODE);
    wire.deliver_all(AGENT);
    wire.settled(&[1], false);
}

#[test]
fn late_messages_are_admitted_only_for_opened_streams() {
    // The node skips IDs 2 and 3. They were never opened, so credit or an
    // abort naming them is a violation, while late messages for the retired
    // stream 1 stay valid.
    for message in [credit(2, 8), abort(3)] {
        let mut wire = Wire::active();
        transfer(&mut wire, 1, AGENT);
        wire.exchange(AGENT, Message::StreamEnd { id: 1 });
        transfer(&mut wire, 4, AGENT);
        assert_eq!(wire.agent.incoming(&message), Err(Fault::Unexpected));
        assert!(!wire.agent.active());

        let mut wire = Wire::active();
        transfer(&mut wire, 1, AGENT);
        wire.exchange(AGENT, Message::StreamEnd { id: 1 });
        transfer(&mut wire, 4, AGENT);
        assert_eq!(wire.node.incoming(&message), Err(Fault::Unexpected));
        assert!(!wire.node.active());
    }
    let mut wire = Wire::active();
    transfer(&mut wire, 1, AGENT);
    wire.exchange(AGENT, Message::StreamEnd { id: 1 });
    transfer(&mut wire, 4, AGENT);
    wire.agent.incoming(&credit(1, 8)).unwrap();
    wire.agent.incoming(&abort(1)).unwrap();
    wire.agent.outgoing(&aborted(1)).unwrap();
    assert!(wire.agent.active());
}

#[test]
fn skipped_ranges_are_bounded() {
    let mut wire = Wire::active();
    for range in 0..MAX_SKIPPED_RANGES as u64 {
        let id = 2 * range + 2;
        transfer(&mut wire, id, AGENT);
        wire.exchange(AGENT, abort(id));
        acknowledge(&mut wire, AGENT, id);
    }
    let next = 2 * MAX_SKIPPED_RANGES as u64 + 2;
    let skip = Message::StreamOpen {
        id: next,
        binding: StreamBinding::Transfer {
            transfer: next,
            source: AGENT,
            manifest: None,
        },
    };
    assert_eq!(wire.send(NODE, skip.clone()), Err(Fault::Limit));
    assert!(wire.node.active());
    // A contiguous open still works; a peer that skips again is cut off.
    transfer(&mut wire, next - 1, AGENT);
    let skip = Message::StreamOpen {
        id: next + 1,
        binding: StreamBinding::Transfer {
            transfer: next + 1,
            source: AGENT,
            manifest: None,
        },
    };
    assert_eq!(wire.agent.incoming(&skip), Err(Fault::Limit));
    assert!(!wire.agent.active());
}

#[test]
fn data_after_abort_releases_credit_on_both_ends() {
    let mut wire = Wire::active();
    transfer(&mut wire, 1, AGENT);
    wire.exchange(NODE, credit(1, 4));
    wire.send(NODE, abort(1)).unwrap();
    wire.send(AGENT, data(1, 0)).unwrap();
    wire.deliver_all(NODE);
    wire.deliver_all(AGENT);
    acknowledge(&mut wire, NODE, 1);
    wire.settled(&[1], false);
    // The full connection window is available again on both ends.
    transfer(&mut wire, 2, AGENT);
    wire.exchange(NODE, credit(2, MAX_STREAM_CREDIT));
    wire.settled(&[2], true);
}

/// Streams whose directions all ended stop counting against `MAX_STREAMS` on
/// both ends at once, even while the consumer still holds their unread bytes.
/// The peer may then open new streams, and the consumer bounds its unread
/// closed streams locally by refusing more credit.
#[test]
fn closed_streams_with_unread_bytes_free_their_slots() {
    let full = MAX_STREAMS as u64;
    for (producer, duplex) in [(NODE, false), (AGENT, false), (AGENT, true)] {
        let consumer = peer(producer);
        let mut wire = Wire::active();
        for id in 1..=full {
            if duplex {
                tunnel(&mut wire, id);
            } else {
                transfer(&mut wire, id, producer);
            }
            wire.exchange(consumer, credit(id, 4));
            wire.exchange(producer, data(id, 0));
            wire.exchange(producer, Message::StreamEnd { id });
            if duplex {
                wire.exchange(consumer, Message::StreamEnd { id });
                wire.exchange(AGENT, drained(id));
            }
        }
        for side in [NODE, AGENT] {
            assert_eq!(wire.end(side).open_streams(), 0, "{side:?}");
        }
        assert_eq!(wire.end(consumer).closed_unread(), MAX_STREAMS);
        assert!(wire.end(consumer).stream_live(1));
        assert!(!wire.end(producer).stream_live(1));
        // Nothing remains on the wire to abort; consuming discards.
        assert_eq!(wire.send(consumer, abort(1)), Err(Fault::Unexpected));

        // The node opens a full set of new streams and the agent accepts.
        for id in full + 1..=2 * full {
            transfer(&mut wire, id, producer);
        }
        for side in [NODE, AGENT] {
            assert_eq!(wire.end(side).open_streams(), MAX_STREAMS, "{side:?}");
        }
        let over = Message::StreamOpen {
            id: 2 * full + 1,
            binding: StreamBinding::Transfer {
                transfer: 2 * full + 1,
                source: producer,
                manifest: None,
            },
        };
        assert_eq!(wire.send(NODE, over.clone()), Err(Fault::Limit));

        // The consumer grants no credit until it reads a closed stream.
        assert_eq!(wire.send(consumer, credit(full + 1, 4)), Err(Fault::Limit));
        wire.end(consumer).consumed(1, producer, 4).unwrap();
        assert!(!wire.end(consumer).stream_live(1));
        wire.exchange(consumer, credit(full + 1, 4));
        for id in 2..=full {
            wire.end(consumer).consumed(id, producer, 4).unwrap();
        }
        wire.settled(&(1..=full).collect::<Vec<_>>(), false);
        wire.settled(&(full + 1..=2 * full).collect::<Vec<_>>(), true);
        // The agent counts the same: one more open is over its limit too.
        wire.to_agent.push_back(over);
        assert_eq!(wire.deliver(AGENT), Err(Fault::Limit));
    }
}

/// Unread node bytes on a duplex stream are bytes the agent has not written
/// out, so the node's direction has not ended: the stream stays admitted,
/// and either end may abort it, until the agent consumes them and sends
/// `StreamWriteDrained`.
#[test]
fn duplex_node_bytes_hold_the_slot_until_the_agent_drains_them() {
    let mut wire = Wire::active();
    tunnel(&mut wire, 1);
    wire.exchange(AGENT, credit(1, 4));
    wire.exchange(NODE, data(1, 0));
    wire.exchange(NODE, Message::StreamEnd { id: 1 });
    wire.exchange(AGENT, Message::StreamEnd { id: 1 });
    for side in [NODE, AGENT] {
        assert_eq!(wire.end(side).open_streams(), 1, "{side:?}");
    }
    assert_eq!(wire.end(AGENT).closed_unread(), 0);
    assert_eq!(wire.send(AGENT, drained(1)), Err(Fault::Flow));
    wire.end(AGENT).consumed(1, NODE, 4).unwrap();
    wire.exchange(AGENT, drained(1));
    wire.settled(&[1], false);

    let mut wire = Wire::active();
    tunnel(&mut wire, 1);
    wire.exchange(AGENT, credit(1, 4));
    wire.exchange(NODE, data(1, 0));
    wire.exchange(NODE, Message::StreamEnd { id: 1 });
    wire.exchange(AGENT, Message::StreamEnd { id: 1 });
    wire.exchange(NODE, abort(1));
    acknowledge(&mut wire, NODE, 1);
    // The agent discards the bytes it no longer writes out.
    assert_eq!(wire.end(AGENT).closed_unread(), 1);
    wire.end(AGENT).consumed(1, NODE, 4).unwrap();
    wire.settled(&[1], false);
}
