//! Direction-aware accounting for one negotiated connection.
//!
//! # Stream admission invariant
//!
//! Both ends compute the admission count from wire-visible facts only, in
//! the same way, so an open or a reserving request that is valid for the
//! node is never refused by the agent for the limit. The count is the
//! number of admitted streams plus reservations (a pending reserving request
//! or an approved, unopened one). A stream is admitted from its
//! `StreamOpen` until both of its directions have ended on the wire, each by
//! its producer's `StreamEnd` or by either end's `StreamAbort`, and no
//! ticket on it is outstanding. The node's direction of a duplex stream
//! ends only when the agent has also sent `StreamWriteDrained` for it. An
//! abort ends both directions and every outstanding ticket for admission at
//! once.
//!
//! Every fact that ends an admission is a frame, and each end learns it
//! when it sends or receives that frame, so the count only falls as an end
//! learns more. The agent opens nothing and issues tickets only on a
//! direction that has not ended, so the frames it sends can only lower the
//! count. When the agent receives an open, it has seen every node frame
//! the node had sent before it and at least every agent frame the node had
//! seen, so its count is never above the node's count when it sent the
//! open.
//!
//! Abort-acknowledgement bookkeeping (`closing`, retired acknowledgements)
//! is separate. It never holds or reclaims an admission slot. Its own bound
//! is `MAX_ABORTING` per end. Unread bytes are separate too: a stream that
//! is no longer admitted keeps its unread bytes charged to the connection
//! window until the application consumes or discards them.

use crate::{Binding, Fault, Message, Result, Side, StreamBinding, StreamEvent, VERSION};
use canaveral_capability::{
    ContractVersion, Error, Reply, ReplyValidator, Request, StreamRole, Verifier, CHUNK_BYTES,
};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_VERSIONS: usize = 8;
pub const MAX_PENDING: usize = 16;
/// Admitted streams plus reservations, counted as the module documentation
/// states.
pub const MAX_STREAMS: usize = 16;
/// Credit-refusal threshold: while this end holds unread bytes from this
/// many streams that are no longer admitted, it refuses to grant credit.
/// It is not a bound on such streams; see `MAX_CLOSED_UNREAD_STREAMS`.
pub const CLOSED_UNREAD_CREDIT_THRESHOLD: usize = MAX_STREAMS;
/// The true bound on streams that are no longer admitted but whose unread
/// bytes this end still holds. Credit is granted only below the threshold,
/// and only streams admitted at the last grant can still receive bytes:
/// `CLOSED_UNREAD_CREDIT_THRESHOLD - 1 + MAX_STREAMS`.
pub const MAX_CLOSED_UNREAD_STREAMS: usize = CLOSED_UNREAD_CREDIT_THRESHOLD - 1 + MAX_STREAMS;
/// Aborts one end may have awaiting acknowledgement. The sender refuses
/// another locally; a receiver that would owe more treats it as a
/// violation. It is independent of admission.
pub const MAX_ABORTING: usize = 2 * MAX_STREAMS;
pub const MAX_STREAM_CREDIT: u32 = 128 * 1024;
pub const CONTROL_EVENT_CREDIT: u32 = 1024;
pub const MAX_CONNECTION_CREDIT: u32 = 1024 * 1024;
pub const MAX_STREAM_TRANSFER_BYTES: u64 = 64 * 1024 * 1024;
/// Separate ranges of stream IDs the node skipped on one connection. Each
/// open above `watermark + 1` adds a range; a node that needs more reconnects.
pub const MAX_SKIPPED_RANGES: usize = 1024;

#[derive(Default, Eq, PartialEq)]
enum Phase {
    #[default]
    Initial,
    Offered,
    Active,
    Failed,
}

#[derive(Default)]
struct Lane {
    ended: bool,
    credit: u32,
    buffered: u32,
    offset: u64,
    check: Option<Verifier>,
}

struct Flow {
    ready: bool,
    lanes: [Option<Lane>; 2],
    binding: StreamBinding,
    events: BTreeMap<u64, StreamEvent>,
    /// Which ends have sent `StreamAbort` for this stream: a wire fact.
    aborted: [bool; 2],
    /// Which ends' aborts still await acknowledgement: bookkeeping only.
    closing: [bool; 2],
    /// Whether the agent has written every byte of a duplex stream's node
    /// direction to its target: set by `StreamWriteDrained`, a wire fact.
    /// Simplex streams start with it set.
    node_write_drained: bool,
    /// Opened by a ticket that crossed the agent's abort of its control
    /// stream. The agent must answer with StreamAbort, never StreamReady.
    orphan: bool,
}

impl Flow {
    /// Counts against `MAX_STREAMS`. Computed from wire facts only: an
    /// abort by either end, each direction's end, the agent's write-drain
    /// confirmation on a duplex stream, and outstanding tickets. Whether an
    /// abort has been acknowledged plays no part.
    fn admitted(&self) -> bool {
        self.aborted == [false, false]
            && !(self.events.is_empty()
                && self.node_write_drained
                && self.lanes.iter().flatten().all(|lane| lane.ended))
    }

    /// No longer admitted, and this end still holds unread data from it.
    fn closed_unread(&self) -> bool {
        !self.admitted()
            && !self.binding.control()
            && self.lanes.iter().flatten().any(|lane| lane.buffered > 0)
    }

    fn drained(&self) -> bool {
        self.closing == [false, false]
            && self.node_write_drained
            && self
                .lanes
                .iter()
                .flatten()
                .all(|lane| lane.ended && lane.buffered == 0)
    }
}

struct Pending {
    plan: Option<(u64, StreamBinding)>,
    validate: ReplyValidator,
}

/// Direction and bounded accounting for one negotiated connection.
pub struct Session {
    local: Side,
    binding: Binding,
    phase: Phase,
    offered_contracts: Vec<u16>,
    contract: Option<ContractVersion>,
    request_watermark: u64,
    stream_watermark: u64,
    /// Inclusive ranges at or below the watermark that were never opened.
    skipped: BTreeMap<u64, u64>,
    requests: BTreeMap<u64, Pending>,
    streams: BTreeMap<u64, Flow>,
    planned: BTreeMap<u64, StreamBinding>,
    retired_abort_acks: BTreeSet<u64>,
    reserved: [u32; 2],
    pings: [Option<u64>; 2],
}

impl Session {
    pub fn new(local: Side, binding: Binding) -> Result<Self> {
        local.index()?;
        if !binding.valid() {
            return Err(Fault::Binding);
        }
        Ok(Self {
            local,
            binding,
            phase: Phase::Initial,
            offered_contracts: Vec::new(),
            contract: None,
            request_watermark: 0,
            stream_watermark: 0,
            skipped: BTreeMap::new(),
            requests: BTreeMap::new(),
            streams: BTreeMap::new(),
            planned: BTreeMap::new(),
            retired_abort_acks: BTreeSet::new(),
            reserved: [0; 2],
            pings: [None; 2],
        })
    }

    pub fn active(&self) -> bool {
        self.phase == Phase::Active
    }

    pub fn contract_version(&self) -> Option<ContractVersion> {
        self.contract
    }

    pub fn outgoing(&mut self, message: &Message) -> Result<()> {
        match message {
            Message::StreamData { id, .. }
            | Message::StreamCredit { id, .. }
            | Message::StreamEvent { id, .. }
            | Message::StreamEventReject { id, .. }
            | Message::StreamReady { id }
            | Message::StreamEnd { id }
            | Message::StreamWriteDrained { id }
                if self.locally_aborting(*id) =>
            {
                return Err(Fault::Unexpected)
            }
            _ => {}
        }
        self.apply_message(self.local, message)
    }

    pub fn incoming(&mut self, message: &Message) -> Result<()> {
        self.apply(self.local.peer(), message)
    }

    pub(crate) fn has_stream(&self, id: u64) -> bool {
        self.streams.contains_key(&id)
    }

    /// Whether `id` is still admitted on the wire, so this end may abort it.
    /// A stream that has closed but whose unread bytes this end still holds
    /// is bookkeeping only: the holder discards those bytes by consuming
    /// them and must not abort it.
    pub fn stream_admitted(&self, id: u64) -> bool {
        self.streams.get(&id).is_some_and(Flow::admitted)
    }

    pub fn pending_capacity(&self) -> usize {
        MAX_PENDING - self.requests.len()
    }

    pub fn receive_credit(&self, id: u64) -> u32 {
        self.streams
            .get(&id)
            .and_then(|flow| flow.lanes[self.local.peer().index().ok()?].as_ref())
            .map_or(0, |lane| lane.credit)
    }

    /// Whether `id` was opened on this connection and has since retired.
    fn retired(&self, id: u64) -> bool {
        id > 0
            && id <= self.stream_watermark
            && !self.streams.contains_key(&id)
            && self
                .skipped
                .range(..=id)
                .next_back()
                .is_none_or(|(_, &end)| id > end)
    }

    /// Whether the stream was opened by a ticket that crossed the agent's
    /// abort of its control stream and must be answered with an abort.
    pub fn orphaned(&self, id: u64) -> bool {
        self.streams.get(&id).is_some_and(|flow| flow.orphan)
    }

    /// Whether `id` is open on this end, including a stream that is closing
    /// and a closed stream whose unread bytes this end still holds.
    pub fn stream_live(&self, id: u64) -> bool {
        self.streams.contains_key(&id)
    }

    /// Admitted streams. Both ends agree on this count once no message is
    /// in flight.
    pub fn open_streams(&self) -> usize {
        self.streams.values().filter(|flow| flow.admitted()).count()
    }

    /// Streams no longer admitted whose unread bytes this end still holds.
    pub fn closed_unread(&self) -> usize {
        self.streams
            .values()
            .filter(|flow| flow.closed_unread())
            .count()
    }

    /// Bytes from `source` on stream `id` that this end holds unread.
    pub fn unread(&self, id: u64, source: Side) -> u32 {
        source
            .index()
            .ok()
            .and_then(|index| self.streams.get(&id)?.lanes[index].as_ref())
            .filter(|_| {
                self.streams
                    .get(&id)
                    .is_some_and(|flow| !flow.binding.control())
            })
            .map_or(0, |lane| lane.buffered)
    }

    /// The admission count: admitted streams plus every reservation a
    /// request holds or may hold. Both ends agree on it once no message is
    /// in flight. When the agent receives a node frame that opens a stream or
    /// reserves one, its count is not above the node's count at the time the
    /// node sent that frame; at other moments the agent's count can be the
    /// higher one, while frames that lower it are still in flight.
    pub fn admission(&self) -> usize {
        let pending = self
            .requests
            .values()
            .filter(|request| request.plan.is_some())
            .count();
        self.open_streams() + self.planned.len() + pending
    }

    /// Whether a pending or approved request holds `id` as a reservation.
    pub fn stream_reserved(&self, id: u64) -> bool {
        self.planned.contains_key(&id)
            || self.requests.values().any(|request| {
                request
                    .plan
                    .as_ref()
                    .is_some_and(|(stream, _)| *stream == id)
            })
    }

    /// The peer's aborts this end has processed and not yet acknowledged.
    pub fn owed_abort_acks(&self) -> usize {
        self.retired_abort_acks.len() + self.awaiting_ack(self.local.peer())
    }

    /// Aborts sent by `side` that still await acknowledgement.
    fn awaiting_ack(&self, side: Side) -> usize {
        side.index().map_or(0, |index| {
            self.streams
                .values()
                .filter(|flow| flow.closing[index])
                .count()
        })
    }

    /// Whether this end aborted `id` and awaits the acknowledgement.
    pub fn aborting(&self, id: u64) -> bool {
        self.locally_aborting(id)
    }

    pub(crate) fn locally_aborting(&self, id: u64) -> bool {
        self.local
            .index()
            .ok()
            .and_then(|index| self.streams.get(&id).map(|flow| flow.closing[index]))
            .unwrap_or(false)
    }

    pub(crate) fn can_reserve_stream(&self) -> bool {
        self.admission() < MAX_STREAMS
    }

    pub fn send_credit(&self, id: u64) -> u32 {
        self.local
            .index()
            .ok()
            .and_then(|index| {
                self.streams.get(&id).filter(|flow| flow.ready)?.lanes[index].as_ref()
            })
            .map_or(0, |lane| lane.credit)
    }

    /// Release bytes already consumed or discarded, for the named producer.
    pub fn consumed(&mut self, id: u64, source: Side, bytes: u32) -> Result<()> {
        let flow = self.streams.get_mut(&id).ok_or(Fault::Unexpected)?;
        if flow.binding.control() {
            return Err(Fault::Flow);
        }
        let lane = flow.lanes[source.index()?].as_mut().ok_or(Fault::Flow)?;
        lane.buffered = lane.buffered.checked_sub(bytes).ok_or(Fault::Flow)?;
        self.reserved[source.index()?] -= bytes;
        if flow.drained() {
            self.streams.remove(&id);
        }
        Ok(())
    }

    fn apply(&mut self, from: Side, message: &Message) -> Result<()> {
        let result = self.apply_message(from, message);
        if result.is_err() {
            self.phase = Phase::Failed;
        }
        result
    }

    fn apply_message(&mut self, from: Side, message: &Message) -> Result<()> {
        match (from, message) {
            (
                Side::Node,
                Message::Hello {
                    versions,
                    contract_versions,
                    binding,
                },
            ) if self.phase == Phase::Initial => {
                if binding != &self.binding {
                    return Err(Fault::Binding);
                }
                if versions.len() > MAX_VERSIONS
                    || !versions.contains(&VERSION)
                    || contract_versions.is_empty()
                    || contract_versions.len() > MAX_VERSIONS
                    || contract_versions.contains(&0)
                {
                    return Err(Fault::Version);
                }
                // A node offers only versions it implements. A newer node may
                // offer versions this side does not know; Ready selects one
                // that both implement.
                if from == self.local
                    && contract_versions
                        .iter()
                        .any(|&version| ContractVersion::from_wire(version).is_none())
                {
                    return Err(Fault::Version);
                }
                self.offered_contracts.clone_from(contract_versions);
                self.phase = Phase::Offered;
                return Ok(());
            }
            (
                Side::Agent,
                Message::Ready {
                    version,
                    binding,
                    advertisement,
                },
            ) if self.phase == Phase::Offered => {
                if binding != &self.binding {
                    return Err(Fault::Binding);
                }
                let selected = ContractVersion::from_wire(advertisement.version)
                    .filter(|_| self.offered_contracts.contains(&advertisement.version));
                let Some(selected) = selected.filter(|_| *version == VERSION) else {
                    return Err(Fault::Version);
                };
                if advertisement.operations.len() > canaveral_capability::Operation::ALL.len()
                    || advertisement
                        .limits
                        .network
                        .is_some_and(|limits| !limits.is_valid())
                {
                    return Err(Fault::Limit);
                }
                self.contract = Some(selected);
                self.phase = Phase::Active;
                return Ok(());
            }
            _ if !self.active() => return Err(Fault::Unexpected),
            _ => {}
        }

        match (from, message) {
            (Side::Node, Message::Request { id, request }) if *id > self.request_watermark => {
                let contract = self.contract.ok_or(Fault::Unexpected)?;
                if request.version != contract.wire() {
                    return Err(Fault::Version);
                }
                if self.requests.len() == MAX_PENDING {
                    return Err(Fault::Limit);
                }
                let plan = stream_plan(*id, request);
                if let Some((stream, _)) = &plan {
                    if *stream <= self.stream_watermark
                        || self.planned.contains_key(stream)
                        || self.requests.values().any(|request| {
                            request.plan.as_ref().is_some_and(|(id, _)| id == stream)
                        })
                    {
                        return Err(Fault::Unexpected);
                    }
                    if !self.can_reserve_stream() {
                        return Err(Fault::Limit);
                    }
                }
                self.requests.insert(
                    *id,
                    Pending {
                        plan,
                        validate: request.success_validator(contract),
                    },
                );
                self.request_watermark = *id;
            }
            (Side::Agent, Message::Reply { id, reply }) => {
                let pending = self.requests.get(id).ok_or(Fault::Unexpected)?;
                match reply {
                    Reply::Ok(value) if !(pending.validate)(value) => return Err(Fault::PeerReply),
                    Reply::Unknown | Reply::Error(Error::Unknown) => return Err(Fault::PeerReply),
                    _ => {}
                }
                if let Some(Pending {
                    plan: Some((stream, binding)),
                    ..
                }) = self.requests.remove(id)
                {
                    if matches!(reply, Reply::Ok(_)) {
                        self.planned.insert(stream, binding);
                    }
                }
            }
            (Side::Node, Message::Cancel { id }) if *id != 0 && *id <= self.request_watermark => {
                // A reply may cross cancellation. Once its outcome is known,
                // Cancel also releases an approved but unopened reservation.
                if let Some(pending) = self.requests.get_mut(id) {
                    pending.plan = None;
                }
                self.planned
                    .retain(|_, binding| plan_request(binding) != Some(*id));
            }
            (Side::Node, Message::StreamOpen { id, binding }) if *id > self.stream_watermark => {
                self.open_stream(*id, binding)?;
            }
            (Side::Agent, Message::StreamReady { id }) => {
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                if flow.ready || flow.orphan {
                    return Err(Fault::Unexpected);
                }
                flow.ready = true;
            }
            (_, Message::StreamCredit { id, bytes }) => {
                if *bytes == 0 || *bytes > MAX_STREAM_CREDIT {
                    return Err(Fault::Flow);
                }
                let index = from.peer().index()?;
                // Credit can cross the producer's half-close or the close of
                // a stream that was opened. It is discarded.
                if from != self.local
                    && (self.retired(*id)
                        || self.streams.get(id).is_some_and(|flow| {
                            flow.lanes[index].as_ref().is_some_and(|lane| lane.ended)
                        }))
                {
                    return Ok(());
                }
                // Unread bytes on closed streams are bounded on this end: it
                // grants no more credit until the application reads some.
                if from == self.local && self.closed_unread() >= CLOSED_UNREAD_CREDIT_THRESHOLD {
                    return Err(Fault::Limit);
                }
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                let lane = flow.lanes[index].as_mut().ok_or(Fault::Flow)?;
                if !flow.ready
                    || lane.ended
                    || lane.credit + lane.buffered + bytes > MAX_STREAM_CREDIT
                {
                    return Err(Fault::Flow);
                }
                if self.reserved[index] + bytes > MAX_CONNECTION_CREDIT {
                    return Err(Fault::Limit);
                }
                self.reserved[index] += bytes;
                lane.credit += bytes;
            }
            (_, Message::StreamData { id, offset, data }) => {
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                let index = from.index()?;
                let lane = flow.lanes[index].as_mut().ok_or(Fault::Flow)?;
                let bytes = data.as_slice().len();
                if !flow.ready
                    || lane.ended
                    || *offset != lane.offset
                    || flow.binding.control()
                    || bytes == 0
                    || bytes > CHUNK_BYTES
                    || bytes as u32 > lane.credit
                {
                    return Err(Fault::Flow);
                }
                if let Some(check) = &mut lane.check {
                    check.chunk(*offset, data).map_err(|_| Fault::Integrity)?;
                }
                lane.offset = offset.checked_add(bytes as u64).ok_or(Fault::Flow)?;
                lane.credit -= bytes as u32;
                if flow.closing[self.local.index()?] {
                    self.reserved[index] -= bytes as u32;
                } else {
                    lane.buffered += bytes as u32;
                }
            }
            (_, Message::StreamEnd { id }) => {
                let index = from.index()?;
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                let lane = flow.lanes[index].as_mut().ok_or(Fault::Flow)?;
                if !flow.ready || lane.ended {
                    return Err(Fault::Flow);
                }
                if let Some(check) = &lane.check {
                    check.finish().map_err(|_| Fault::Integrity)?;
                }
                self.reserved[index] -= lane.credit;
                lane.credit = 0;
                lane.ended = true;
                if flow.drained() {
                    self.streams.remove(id);
                }
            }
            (Side::Agent, Message::StreamWriteDrained { id }) => {
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                let lane = flow.lanes[Side::Node.index()?]
                    .as_ref()
                    .ok_or(Fault::Flow)?;
                if !flow.ready || flow.node_write_drained || !lane.ended || lane.buffered != 0 {
                    return Err(Fault::Flow);
                }
                flow.node_write_drained = true;
                if flow.drained() {
                    self.streams.remove(id);
                }
            }
            (
                Side::Agent,
                Message::StreamEvent {
                    id,
                    event,
                    notification,
                },
            ) => {
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                let valid = match (&flow.binding, notification) {
                    (StreamBinding::ForwardControl { .. }, StreamEvent::ForwardConnection) => true,
                    (
                        StreamBinding::DisplayControl { cursor, .. },
                        StreamEvent::DisplayFrame(frame),
                    ) => {
                        frame.sequence >= *cursor
                            && frame.width > 0
                            && frame.height > 0
                            && !frame.mime.is_empty()
                            && frame.mime.len() <= 128
                            && frame.manifest.validate(MAX_STREAM_TRANSFER_BYTES).is_ok()
                    }
                    _ => false,
                };
                let index = Side::Agent.index()?;
                let lane = flow.lanes[index].as_mut().ok_or(Fault::Flow)?;
                if !valid
                    || !flow.ready
                    || lane.ended
                    || *event != lane.offset
                    || lane.credit < CONTROL_EVENT_CREDIT
                {
                    return Err(Fault::Flow);
                }
                lane.offset = lane.offset.checked_add(1).ok_or(Fault::Flow)?;
                lane.credit -= CONTROL_EVENT_CREDIT;
                if flow.closing[self.local.index()?] {
                    self.reserved[index] -= CONTROL_EVENT_CREDIT;
                } else {
                    lane.buffered += CONTROL_EVENT_CREDIT;
                    flow.events.insert(*event, notification.clone());
                }
            }
            (Side::Node, Message::StreamEventReject { id, event }) => {
                self.resolve_event(*id, *event)?;
            }
            (_, Message::StreamAbort { id, error }) => {
                if *error == Error::Unknown {
                    return Err(Fault::PeerReply);
                }
                let index = from.index()?;
                if from == self.local {
                    // A stream that is no longer admitted has nothing left on
                    // the wire to abort, whether or not this end still holds
                    // unread bytes: consuming discards them.
                    let flow = self.streams.get(id).ok_or(Fault::Unexpected)?;
                    if !flow.admitted() {
                        return Err(Fault::Unexpected);
                    }
                    if self.awaiting_ack(from) >= MAX_ABORTING {
                        return Err(Fault::Limit);
                    }
                } else {
                    // Every owed acknowledgement is an abort the peer still
                    // counts as awaiting one, so a peer within its own bound
                    // never exceeds this.
                    if self.owed_abort_acks() >= MAX_ABORTING {
                        return Err(Fault::Limit);
                    }
                    // An abort can cross the close of a stream that was opened.
                    if self.retired(*id) {
                        if !self.retired_abort_acks.insert(*id) {
                            return Err(Fault::Unexpected);
                        }
                        return Ok(());
                    }
                    let flow = self.streams.get(id).ok_or(Fault::Unexpected)?;
                    if flow.aborted[index] {
                        return Err(Fault::Unexpected);
                    }
                }
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                flow.aborted[index] = true;
                flow.closing[index] = true;
                if from != self.local {
                    self.close_lanes(*id)?;
                }
            }
            (_, Message::StreamAborted { id }) => {
                if from == self.local && self.retired_abort_acks.remove(id) {
                    return Ok(());
                }
                let index = from.peer().index()?;
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                if !flow.closing[index] {
                    return Err(Fault::Unexpected);
                }
                flow.closing[index] = false;
                self.close_lanes(*id)?;
            }
            (_, Message::Ping { nonce }) => {
                let slot = &mut self.pings[from.index()?];
                if *nonce == 0 || slot.is_some() {
                    return Err(Fault::Unexpected);
                }
                *slot = Some(*nonce);
            }
            (_, Message::Pong { nonce }) => {
                let slot = &mut self.pings[from.peer().index()?];
                if *slot != Some(*nonce) {
                    return Err(Fault::Unexpected);
                }
                *slot = None;
            }
            _ => return Err(Fault::Unexpected),
        }
        Ok(())
    }
    fn open_stream(&mut self, id: u64, binding: &StreamBinding) -> Result<()> {
        let planned = self.planned.get(&id);
        if planned.is_none() && !self.can_reserve_stream() {
            return Err(Fault::Limit);
        }
        let mut ticket = None;
        let mut orphan = false;
        let (offset, manifest) = match binding {
            StreamBinding::Transfer {
                transfer, manifest, ..
            } if *transfer > 0 => (0, manifest.clone()),
            StreamBinding::Terminal { terminal } if terminal.session > 0 => (terminal.cursor, None),
            StreamBinding::Tunnel { .. }
            | StreamBinding::ForwardControl { .. }
            | StreamBinding::DisplayControl { .. }
                if planned == Some(binding) =>
            {
                (0, None)
            }
            StreamBinding::ForwardConnection { control, event }
            | StreamBinding::DisplayFrame { control, event } => {
                let parent = self.streams.get(control).ok_or(Fault::Unexpected)?;
                // The node never accepts a ticket after its own abort. It may
                // accept one before it sees the agent's abort: the agent keeps
                // the ticket until the node acknowledges that abort, so the
                // open is valid, consumes the ticket and creates an orphan
                // that the agent answers with StreamAbort. Once the node has
                // processed the agent's abort the ticket is gone, and its own
                // session refuses the open locally.
                if parent.aborted[Side::Node.index()?] {
                    return Err(Fault::Unexpected);
                }
                orphan = parent.aborted[Side::Agent.index()?];
                let notification = parent.events.get(event).ok_or(Fault::Unexpected)?;
                ticket = Some((*control, *event));
                match (binding, notification) {
                    (StreamBinding::ForwardConnection { .. }, StreamEvent::ForwardConnection) => {
                        (0, None)
                    }
                    (StreamBinding::DisplayFrame { .. }, StreamEvent::DisplayFrame(frame)) => {
                        (0, Some(frame.manifest.clone()))
                    }
                    _ => return Err(Fault::Unexpected),
                }
            }
            _ => return Err(Fault::Unexpected),
        };
        if planned.is_some() && planned != Some(binding) {
            return Err(Fault::Unexpected);
        }
        if self.requests.values().any(|request| {
            request
                .plan
                .as_ref()
                .is_some_and(|(reserved, _)| *reserved <= id)
        }) || self.planned.keys().any(|&reserved| reserved < id)
        {
            return Err(Fault::Unexpected);
        }
        let skipped = (id > self.stream_watermark + 1).then(|| (self.stream_watermark + 1, id - 1));
        if skipped.is_some() && self.skipped.len() == MAX_SKIPPED_RANGES {
            return Err(Fault::Limit);
        }
        let index = binding.source().index()?;
        let check = manifest
            .map(|value| {
                Verifier::new(value, MAX_STREAM_TRANSFER_BYTES).map_err(|_| Fault::Integrity)
            })
            .transpose()?;
        if let Some((control, event)) = ticket {
            self.resolve_event(control, event)?;
        }
        self.planned.remove(&id);
        let mut lanes = [None, None];
        lanes[index] = Some(Lane {
            offset,
            check,
            ..Lane::default()
        });
        if binding.duplex() {
            lanes[1 - index] = Some(Lane::default());
        }
        self.streams.insert(
            id,
            Flow {
                ready: false,
                lanes,
                binding: binding.clone(),
                events: BTreeMap::new(),
                aborted: [false, false],
                closing: [false, false],
                node_write_drained: !binding.duplex(),
                orphan,
            },
        );
        if let Some((start, end)) = skipped {
            self.skipped.insert(start, end);
        }
        self.stream_watermark = id;
        Ok(())
    }

    fn resolve_event(&mut self, id: u64, event: u64) -> Result<()> {
        let flow = self.streams.get_mut(&id).ok_or(Fault::Unexpected)?;
        flow.events.remove(&event).ok_or(Fault::Unexpected)?;
        let index = Side::Agent.index()?;
        let lane = flow.lanes[index].as_mut().ok_or(Fault::Flow)?;
        lane.buffered -= CONTROL_EVENT_CREDIT;
        self.reserved[index] -= CONTROL_EVENT_CREDIT;
        if flow.drained() {
            self.streams.remove(&id);
        }
        Ok(())
    }

    fn close_lanes(&mut self, id: u64) -> Result<()> {
        let flow = self.streams.get_mut(&id).ok_or(Fault::Unexpected)?;
        flow.node_write_drained = true;
        let agent = Side::Agent.index()?;
        let tickets = flow.events.len() as u32 * CONTROL_EVENT_CREDIT;
        flow.events.clear();
        for (index, lane) in flow.lanes.iter_mut().enumerate() {
            if let Some(lane) = lane {
                self.reserved[index] -= lane.credit;
                lane.credit = 0;
                lane.ended = true;
                if index == agent {
                    self.reserved[index] -= tickets;
                    lane.buffered -= tickets;
                }
            }
        }
        if flow.drained() {
            self.streams.remove(&id);
        }
        Ok(())
    }
}

fn plan_request(binding: &StreamBinding) -> Option<u64> {
    match binding {
        StreamBinding::Tunnel { request, .. }
        | StreamBinding::ForwardControl { request, .. }
        | StreamBinding::DisplayControl { request, .. } => Some(*request),
        _ => None,
    }
}

fn stream_plan(id: u64, request: &Request) -> Option<(u64, StreamBinding)> {
    match request.operation.stream_role() {
        Some(StreamRole::Tunnel) => {
            let args = request.args::<canaveral_capability::NetworkTunnel>().ok()?;
            Some((
                args.stream,
                StreamBinding::Tunnel {
                    request: id,
                    port: args.port,
                },
            ))
        }
        Some(StreamRole::ForwardControl) => {
            let args = request
                .args::<canaveral_capability::NetworkForward>()
                .ok()?;
            Some((
                args.control,
                StreamBinding::ForwardControl {
                    request: id,
                    port: args.port,
                },
            ))
        }
        Some(StreamRole::DisplayControl) => {
            let args = request.args::<canaveral_capability::DisplayFrames>().ok()?;
            Some((
                args.control,
                StreamBinding::DisplayControl {
                    request: id,
                    view: args.view,
                    cursor: args.cursor,
                },
            ))
        }
        _ => None,
    }
}
