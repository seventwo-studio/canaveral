use crate::{Binding, Fault, Message, Result, Side, VERSION};
use canaveral_capability::{Error, Reply, Verifier, CHUNK_BYTES};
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

struct Flow {
    source: Side,
    ready: bool,
    ended: bool,
    credit: u32,
    buffered: u32,
    offset: u64,
    check: Option<Verifier>,
}

/// One generation, one connection. Count received data as buffered until the
/// consumer explicitly releases it. Nothing here queues payloads.
pub struct Session {
    local: Side,
    binding: Binding,
    phase: Phase,
    request_watermark: u64,
    stream_watermark: u64,
    requests: BTreeMap<u64, bool>,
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

    pub fn outgoing(&mut self, message: &Message) -> Result<()> {
        self.apply(self.local, message)
    }

    pub fn incoming(&mut self, message: &Message) -> Result<()> {
        self.apply(self.local.peer(), message)
    }

    pub fn send_credit(&self, id: u64) -> u32 {
        self.streams
            .get(&id)
            .filter(|flow| flow.source == self.local && flow.ready)
            .map_or(0, |flow| flow.credit)
    }

    /// The consumer has finished with data, or the producer has handed its
    /// frame to the bounded writer. A consumer may now send a credit grant.
    pub fn consumed(&mut self, id: u64, bytes: u32) -> Result<()> {
        let flow = self.streams.get_mut(&id).ok_or(Fault::Unexpected)?;
        flow.buffered = flow.buffered.checked_sub(bytes).ok_or(Fault::Flow)?;
        self.reserved -= bytes;
        if flow.ended && flow.buffered == 0 {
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
            (Side::Node, Message::Hello { versions, binding }) if self.phase == Phase::Initial => {
                if binding != &self.binding {
                    return Err(Fault::Binding);
                }
                if versions.len() > MAX_VERSIONS || !versions.contains(&VERSION) {
                    return Err(Fault::Version);
                }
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
                if *version != VERSION || advertisement.version != canaveral_capability::VERSION {
                    return Err(Fault::Version);
                }
                if advertisement.operations.len() > canaveral_capability::Operation::ALL.len() {
                    return Err(Fault::Limit);
                }
                self.phase = Phase::Active;
                return Ok(());
            }
            _ if !self.active() => return Err(Fault::Unexpected),
            _ => {}
        }

        match (from, message) {
            (Side::Node, Message::Request { id, .. }) if *id > self.request_watermark => {
                if self.requests.len() == MAX_PENDING {
                    return Err(Fault::Limit);
                }
                self.requests.insert(*id, false);
                self.request_watermark = *id;
            }
            (Side::Agent, Message::Reply { id, reply }) => {
                if matches!(reply, Reply::Unknown) || self.requests.remove(id).is_none() {
                    return Err(Fault::Unexpected);
                }
            }
            (Side::Node, Message::Cancel { id }) if *id != 0 && *id <= self.request_watermark => {
                // A reply may cross a cancellation on the wire. Retired IDs
                // have no effect and are never reused.
                if let Some(cancelled) = self.requests.get_mut(id) {
                    if *cancelled {
                        return Err(Fault::Unexpected);
                    }
                    *cancelled = true;
                }
            }
            (
                Side::Node,
                Message::StreamOpen {
                    id,
                    source,
                    manifest,
                    terminal,
                },
            ) if *id > self.stream_watermark => {
                if self.streams.len() == MAX_STREAMS {
                    return Err(Fault::Limit);
                }
                source.index()?;
                if terminal.is_some() && (*source != Side::Agent || manifest.is_some()) {
                    return Err(Fault::Unexpected);
                }
                let check = manifest
                    .clone()
                    .map(|value| {
                        Verifier::new(value, MAX_STREAM_TRANSFER_BYTES)
                            .map_err(|_| Fault::Integrity)
                    })
                    .transpose()?;
                self.streams.insert(
                    *id,
                    Flow {
                        source: *source,
                        ready: false,
                        ended: false,
                        credit: 0,
                        buffered: 0,
                        offset: terminal.as_ref().map_or(0, |terminal| terminal.cursor),
                        check,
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
                if from != self.local
                    && *id > 0
                    && *id <= self.stream_watermark
                    && self.streams.get(id).is_none_or(|flow| flow.ended)
                {
                    return Ok(());
                }
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                if !flow.ready
                    || flow.source == from
                    || flow.ended
                    || flow.credit + flow.buffered + bytes > MAX_STREAM_CREDIT
                {
                    return Err(Fault::Flow);
                }
                if self.reserved + bytes > MAX_CONNECTION_CREDIT {
                    return Err(Fault::Limit);
                }
                self.reserved += bytes;
                flow.credit += bytes;
            }
            (_, Message::StreamData { id, offset, data }) => {
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                let bytes = data.as_slice().len();
                if !flow.ready
                    || flow.ended
                    || flow.source != from
                    || *offset != flow.offset
                    || bytes == 0
                    || bytes > CHUNK_BYTES
                    || bytes as u32 > flow.credit
                {
                    return Err(Fault::Flow);
                }
                if let Some(check) = &mut flow.check {
                    check.chunk(*offset, data).map_err(|_| Fault::Integrity)?;
                }
                flow.offset = offset.checked_add(bytes as u64).ok_or(Fault::Flow)?;
                flow.credit -= bytes as u32;
                flow.buffered += bytes as u32;
            }
            (_, Message::StreamEnd { id }) => {
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                if !flow.ready || flow.ended || flow.source != from {
                    return Err(Fault::Flow);
                }
                if let Some(check) = &flow.check {
                    check.finish().map_err(|_| Fault::Integrity)?;
                }
                self.reserved -= flow.credit;
                flow.credit = 0;
                flow.ended = true;
                if flow.buffered == 0 {
                    self.streams.remove(id);
                }
            }
            (_, Message::StreamAbort { id, error }) => {
                if *error == Error::Unknown {
                    return Err(Fault::Unexpected);
                }
                let flow = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                if flow.ended {
                    return Err(Fault::Unexpected);
                }
                // In-flight credit can be released, but bytes already handed
                // to the caller remain charged until the caller discards them.
                self.reserved -= flow.credit;
                flow.credit = 0;
                flow.ended = true;
                if flow.buffered == 0 {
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
