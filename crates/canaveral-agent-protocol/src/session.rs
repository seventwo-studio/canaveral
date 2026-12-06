use crate::{Binding, Fault, Message, Result, Side, StreamKind, VERSION};
use canaveral_capability::{Error, Reply, ReplyValidator, Verifier, CHUNK_BYTES};
use std::collections::BTreeMap;

pub const MAX_VERSIONS: usize = 8;
pub const MAX_PENDING: usize = 16;
pub const MAX_STREAMS: usize = 16;
pub const MAX_STREAM_CREDIT: u32 = 128 * 1024;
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
}

impl Flow {
    fn drained(&self) -> bool {
        self.lanes
            .iter()
            .flatten()
            .all(|lane| lane.ended && lane.buffered == 0)
    }
}

struct Pending {
    cancelled: bool,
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
    reserved: u32,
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
            reserved: 0,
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
        self.apply(self.local, message)
    }

    pub fn incoming(&mut self, message: &Message) -> Result<()> {
        self.apply(self.local.peer(), message)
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
        let lane = flow.lanes[source.index()?].as_mut().ok_or(Fault::Flow)?;
        lane.buffered = lane.buffered.checked_sub(bytes).ok_or(Fault::Flow)?;
        self.reserved -= bytes;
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
                if advertisement.operations.len() > canaveral_capability::Operation::ALL.len() {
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
                self.requests.insert(
                    *id,
                    Pending {
                        cancelled: false,
                        validate: request.success_validator(),
                    },
                );
                self.request_watermark = *id;
            }
            (Side::Agent, Message::Reply { id, reply }) => {
                let pending = self.requests.remove(id).ok_or(Fault::Unexpected)?;
                match reply {
                    Reply::Ok(value) if !(pending.validate)(value) => return Err(Fault::PeerReply),
                    Reply::Unknown | Reply::Error(Error::Unknown) => return Err(Fault::PeerReply),
                    _ => {}
                }
            }
            (Side::Node, Message::Cancel { id }) if *id != 0 && *id <= self.request_watermark => {
                if let Some(pending) = self.requests.get_mut(id) {
                    if pending.cancelled {
                        return Err(Fault::Unexpected);
                    }
                    pending.cancelled = true;
                }
            }
            (
                Side::Node,
                Message::StreamOpen {
                    id,
                    source,
                    kind,
                    manifest,
                    terminal,
                },
            ) if *id > self.stream_watermark => {
                if self.streams.len() == MAX_STREAMS {
                    return Err(Fault::Limit);
                }
                let index = source.index()?;
                match kind {
                    StreamKind::Terminal
                        if *source == Side::Agent && terminal.is_some() && manifest.is_none() => {}
                    StreamKind::Network if terminal.is_none() && manifest.is_none() => {}
                    StreamKind::Display
                        if *source == Side::Agent && terminal.is_none() && manifest.is_some() => {}
                    StreamKind::Transfer if terminal.is_none() => {}
                    _ => return Err(Fault::Unexpected),
                }
                let check = manifest
                    .clone()
                    .map(|value| {
                        Verifier::new(value, MAX_STREAM_TRANSFER_BYTES)
                            .map_err(|_| Fault::Integrity)
                    })
                    .transpose()?;
                let mut lanes = [None, None];
                lanes[index] = Some(Lane {
                    offset: terminal.as_ref().map_or(0, |request| request.cursor),
                    check,
                    ..Lane::default()
                });
                if *kind == StreamKind::Network {
                    lanes[1 - index] = Some(Lane::default());
                }
                self.streams.insert(
                    *id,
                    Flow {
                        ready: false,
                        lanes,
                    },
                );
                self.stream_watermark = *id;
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
                if self.reserved + bytes > MAX_CONNECTION_CREDIT {
                    return Err(Fault::Limit);
                }
                self.reserved += bytes;
                lane.credit += bytes;
            }
            (_, Message::StreamData { id, offset, data }) => {
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                let lane = flow.lanes[from.index()?].as_mut().ok_or(Fault::Flow)?;
                let bytes = data.as_slice().len();
                if !flow.ready
                    || lane.ended
                    || *offset != lane.offset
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
                lane.buffered += bytes as u32;
            }
            (_, Message::StreamEnd { id }) => {
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                let lane = flow.lanes[from.index()?].as_mut().ok_or(Fault::Flow)?;
                if !flow.ready || lane.ended {
                    return Err(Fault::Flow);
                }
                if let Some(check) = &lane.check {
                    check.finish().map_err(|_| Fault::Integrity)?;
                }
                self.reserved -= lane.credit;
                lane.credit = 0;
                lane.ended = true;
                if flow.drained() {
                    self.streams.remove(id);
                }
            }
            (_, Message::StreamAbort { id, error }) => {
                if *error == Error::Unknown {
                    return Err(Fault::PeerReply);
                }
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                if flow.lanes.iter().flatten().all(|lane| lane.ended) {
                    return Err(Fault::Unexpected);
                }
                for lane in flow.lanes.iter_mut().flatten() {
                    self.reserved -= lane.credit;
                    lane.credit = 0;
                    lane.ended = true;
                }
                if flow.drained() {
                    self.streams.remove(id);
                }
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
}
