use crate::{Binding, Fault, Message, Result, Side, StreamBinding, StreamEvent, VERSION};
use canaveral_capability::{
    Error, Reply, ReplyValidator, Request, StreamRole, Verifier, CHUNK_BYTES,
};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_VERSIONS: usize = 8;
pub const MAX_PENDING: usize = 16;
pub const MAX_STREAMS: usize = 16;
pub const MAX_STREAM_CREDIT: u32 = 128 * 1024;
pub const CONTROL_EVENT_CREDIT: u32 = 1024;
pub const MAX_CONNECTION_CREDIT: u32 = 1024 * 1024;
pub const MAX_STREAM_TRANSFER_BYTES: u64 = 64 * 1024 * 1024;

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
    closing: [bool; 2],
    node_write_drained: bool,
}

impl Flow {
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
    contract: Option<u16>,
    request_watermark: u64,
    stream_watermark: u64,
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

    pub fn contract_version(&self) -> Option<u16> {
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

    pub fn pending_capacity(&self) -> usize {
        MAX_PENDING - self.requests.len()
    }

    pub fn receive_credit(&self, id: u64) -> u32 {
        self.streams
            .get(&id)
            .and_then(|flow| flow.lanes[self.local.peer().index().ok()?].as_ref())
            .map_or(0, |lane| lane.credit)
    }

    pub(crate) fn locally_aborting(&self, id: u64) -> bool {
        self.local
            .index()
            .ok()
            .and_then(|index| self.streams.get(&id).map(|flow| flow.closing[index]))
            .unwrap_or(false)
    }

    pub(crate) fn can_reserve_stream(&self) -> bool {
        let pending = self
            .requests
            .values()
            .filter(|request| request.plan.is_some())
            .count();
        self.streams.len() + self.planned.len() + pending < MAX_STREAMS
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
                if *version != VERSION || !self.offered_contracts.contains(&advertisement.version) {
                    return Err(Fault::Version);
                }
                if advertisement.operations.len() > canaveral_capability::Operation::ALL.len()
                    || advertisement
                        .limits
                        .network
                        .is_some_and(|limits| !limits.is_valid())
                {
                    return Err(Fault::Limit);
                }
                self.contract = Some(advertisement.version);
                self.phase = Phase::Active;
                return Ok(());
            }
            _ if !self.active() => return Err(Fault::Unexpected),
            _ => {}
        }

        match (from, message) {
            (Side::Node, Message::Request { id, request }) if *id > self.request_watermark => {
                if Some(request.version) != self.contract {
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
                        validate: request.success_validator(),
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
                if flow.ready {
                    return Err(Fault::Unexpected);
                }
                flow.ready = true;
            }
            (_, Message::StreamCredit { id, bytes }) => {
                if *bytes == 0 || *bytes > MAX_STREAM_CREDIT {
                    return Err(Fault::Flow);
                }
                let index = from.peer().index()?;
                // Credit can cross the producer's half-close.
                if from != self.local
                    && *id > 0
                    && *id <= self.stream_watermark
                    && self.streams.get(id).is_none_or(|flow| {
                        flow.lanes[index].as_ref().is_some_and(|lane| lane.ended)
                    })
                {
                    return Ok(());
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
                if from != self.local
                    && *id > 0
                    && *id <= self.stream_watermark
                    && !self.streams.contains_key(id)
                {
                    if self.retired_abort_acks.len() == MAX_STREAMS {
                        return Err(Fault::Limit);
                    }
                    if !self.retired_abort_acks.insert(*id) {
                        return Err(Fault::Unexpected);
                    }
                    return Ok(());
                }
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                if flow.closing[index] {
                    return Err(Fault::Unexpected);
                }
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
                // A node redemption already sent can cross an agent's listener abort.
                // Keep the ticket checks and reserve the child for a typed refusal.
                let crosses_agent_abort = self.local == Side::Agent
                    && parent.closing == [false, true]
                    && matches!(binding, StreamBinding::ForwardConnection { .. });
                if parent.closing != [false, false] && !crosses_agent_abort {
                    return Err(Fault::Unexpected);
                }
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
                closing: [false, false],
                node_write_drained: !binding.duplex(),
            },
        );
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
