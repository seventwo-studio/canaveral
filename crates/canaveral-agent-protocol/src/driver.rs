use crate::codec::{send_encoded, FrameReader};
use crate::{
    encode, receive, send, Binding, Fault, Message, Result, Session, Side, StreamBinding,
    StreamKind, IO_TIMEOUT, KEEPALIVE_INTERVAL, PEER_IDLE_TIMEOUT, VERSION,
};
use canaveral_capability::Error;
use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::{sleep_until, Instant};

pub const MANAGED_FILE_WORK_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeadlineKind {
    RequestCancel,
    CancellationGrace,
    StreamReady,
    StreamCredit,
    StreamData,
    StreamIdle,
    StreamLifetime,
    AbortAck,
}

#[derive(Clone, Debug)]
pub struct Deadlines {
    pub request: Duration,
    pub cancellation_grace: Duration,
    pub stream_ready: Duration,
    pub stream_credit: Duration,
    pub stream_data: Duration,
    pub stream_abort_ack: Duration,
    pub transfer_lifetime: Duration,
    pub terminal_lifetime: Duration,
    pub display_lifetime: Duration,
    pub network_lifetime: Duration,
    pub network_idle: Duration,
}

impl Default for Deadlines {
    fn default() -> Self {
        Self {
            request: Duration::from_secs(30),
            cancellation_grace: Duration::from_secs(5),
            stream_ready: Duration::from_secs(10),
            stream_credit: Duration::from_secs(10),
            stream_data: Duration::from_secs(30),
            stream_abort_ack: Duration::from_secs(10),
            transfer_lifetime: Duration::from_secs(600),
            terminal_lifetime: Duration::from_secs(3600),
            display_lifetime: Duration::from_secs(600),
            network_lifetime: Duration::from_secs(3600),
            network_idle: Duration::from_secs(900),
        }
    }
}

struct Stream {
    ready: Option<Instant>,
    credit: Option<Instant>,
    data: Option<Instant>,
    lifetime: Instant,
    node_ends: bool,
    agent_ends: bool,
    node_write_drained: bool,
    progress: Progress,
}

enum Progress {
    Starvation,
    NetworkIdle(Instant),
    Control,
}

impl Stream {
    fn new(binding: &StreamBinding, policy: &Deadlines, now: Instant) -> Result<Self> {
        let duration = match binding.kind() {
            StreamKind::Transfer => policy.transfer_lifetime,
            StreamKind::Terminal => policy.terminal_lifetime,
            StreamKind::Display => policy.display_lifetime,
            StreamKind::Network => policy.network_lifetime,
            StreamKind::Unknown => return Err(Fault::Unexpected),
        };
        Ok(Self {
            ready: Some(now + policy.stream_ready),
            credit: None,
            data: None,
            lifetime: now + duration,
            node_ends: binding.source() != Side::Node && !binding.duplex(),
            agent_ends: binding.source() != Side::Agent && !binding.duplex(),
            node_write_drained: !binding.duplex(),
            progress: if binding.duplex() {
                Progress::NetworkIdle(now + policy.network_idle)
            } else if binding.control() {
                Progress::Control
            } else {
                Progress::Starvation
            },
        })
    }
}

#[derive(Debug)]
pub enum DriverEvent {
    Received(Message),
    Sent,
    Refused(Fault),
    StreamExpired { id: u64, reason: DeadlineKind },
}

/// Keep polling while connected, including during idle periods. Local
/// refusals preserve the session. Peer violations and transport failures
/// close it. Dropping an in-flight call retires its transport ownership.
pub struct NodeDriver<R, W> {
    frame: FrameReader,
    reader: Option<R>,
    writer: Option<W>,
    session: Session,
    deadlines: Deadlines,
    requests: BTreeMap<u64, (Instant, DeadlineKind)>,
    streams: BTreeMap<u64, Stream>,
    aborts: BTreeMap<u64, Instant>,
    advertisement: canaveral_capability::Advertisement,
    last_received: Instant,
    next_ping: Instant,
    pending_ping: Option<Instant>,
    nonce: u64,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> NodeDriver<R, W> {
    pub async fn connect(
        mut reader: R,
        mut writer: W,
        binding: Binding,
        contract_versions: Vec<u16>,
        deadlines: Deadlines,
    ) -> Result<Self> {
        let mut session = Session::new(Side::Node, binding.clone())?;
        let hello = Message::Hello {
            versions: vec![VERSION],
            contract_versions,
            binding,
        };
        session.outgoing(&hello)?;
        send(&mut writer, &hello, IO_TIMEOUT).await?;
        let ready = receive(&mut reader, IO_TIMEOUT).await?;
        session.incoming(&ready)?;
        let Message::Ready { advertisement, .. } = ready else {
            return Err(Fault::Unexpected);
        };
        let now = Instant::now();
        Ok(Self {
            frame: FrameReader::default(),
            reader: Some(reader),
            writer: Some(writer),
            session,
            deadlines,
            requests: BTreeMap::new(),
            streams: BTreeMap::new(),
            aborts: BTreeMap::new(),
            advertisement,
            last_received: now,
            next_ping: now + KEEPALIVE_INTERVAL,
            pending_ping: None,
            nonce: 0,
        })
    }

    pub fn advertisement(&self) -> &canaveral_capability::Advertisement {
        &self.advertisement
    }

    /// Includes acknowledged, pending, and aborting stream reservations.
    pub fn can_reserve_stream(&self) -> bool {
        self.session.can_reserve_stream()
    }

    /// Includes a closed stream whose unread bytes this end still holds.
    pub fn has_stream(&self, id: u64) -> bool {
        self.session.has_stream(id)
    }

    /// Whether `id` is admitted on the wire and may still be aborted.
    pub fn stream_admitted(&self, id: u64) -> bool {
        self.session.stream_admitted(id)
    }

    pub fn pending_capacity(&self) -> usize {
        self.session.pending_capacity()
    }

    pub fn send_credit(&self, id: u64) -> u32 {
        self.session.send_credit(id)
    }

    pub fn consumed(&mut self, id: u64, source: Side, bytes: u32) -> Result<()> {
        self.session.consumed(id, source, bytes)
    }

    fn earliest(&self) -> Option<(Instant, DeadlineKind, u64)> {
        let requests = self
            .requests
            .iter()
            .map(|(&id, &(time, kind))| (time, kind, id));
        let aborts = self
            .aborts
            .iter()
            .map(|(&id, &at)| (at, DeadlineKind::AbortAck, id));
        let streams = self.streams.iter().flat_map(|(&id, stream)| {
            [
                stream.ready.map(|at| (at, DeadlineKind::StreamReady, id)),
                stream.credit.map(|at| (at, DeadlineKind::StreamCredit, id)),
                stream.data.map(|at| (at, DeadlineKind::StreamData, id)),
                match stream.progress {
                    Progress::NetworkIdle(at) => Some((at, DeadlineKind::StreamIdle, id)),
                    _ => None,
                },
                Some((stream.lifetime, DeadlineKind::StreamLifetime, id)),
            ]
            .into_iter()
            .flatten()
        });
        requests
            .chain(aborts)
            .chain(streams)
            .min_by_key(|&(time, _, _)| time)
    }

    pub async fn send(&mut self, message: Message) -> Result<()> {
        if self.reader.is_none() {
            self.writer = None;
            return Err(Fault::Disconnected);
        }
        let result = self.emit(&message).await;
        if self.writer.is_none() {
            self.reader = None;
        }
        result
    }

    async fn emit(&mut self, message: &Message) -> Result<()> {
        if self.writer.is_none() {
            return Err(Fault::Disconnected);
        }
        if let Message::Cancel { id } = message {
            if self
                .requests
                .get(id)
                .is_some_and(|(_, kind)| *kind == DeadlineKind::CancellationGrace)
            {
                return Ok(());
            }
        }
        let frame = encode(message)?;
        let now = Instant::now();
        let opened = match message {
            Message::StreamOpen { binding, .. } => {
                Some(Stream::new(binding, &self.deadlines, now)?)
            }
            _ => None,
        };
        self.session.outgoing(message)?;
        match message {
            Message::Request { id, request } => {
                let budget = if self.advertisement.managed_staging && request.managed_file_work() {
                    MANAGED_FILE_WORK_TIMEOUT
                } else {
                    self.deadlines.request
                };
                self.requests
                    .insert(*id, (now + budget, DeadlineKind::RequestCancel));
            }
            Message::Cancel { id } => {
                if let Some(request) = self.requests.get_mut(id) {
                    *request = (
                        now + self.deadlines.cancellation_grace,
                        DeadlineKind::CancellationGrace,
                    );
                }
            }
            Message::StreamOpen { id, .. } => {
                if let Some(stream) = opened {
                    self.streams.insert(*id, stream);
                }
            }
            Message::StreamData { id, data, .. } => {
                if let Some(stream) = self.streams.get_mut(id) {
                    match &mut stream.progress {
                        Progress::Starvation if self.session.send_credit(*id) == 0 => {
                            stream.credit = Some(now + self.deadlines.stream_credit);
                        }
                        Progress::NetworkIdle(at) => *at = now + self.deadlines.network_idle,
                        _ => {}
                    }
                }
                self.session
                    .consumed(*id, Side::Node, data.as_slice().len() as u32)?;
            }
            Message::StreamCredit { id, .. } => {
                if let Some(stream) = self.streams.get_mut(id) {
                    if matches!(stream.progress, Progress::Starvation) && !stream.agent_ends {
                        stream.data.get_or_insert(now + self.deadlines.stream_data);
                    }
                }
            }
            Message::StreamEnd { id } => {
                if let Some(stream) = self.streams.get_mut(id) {
                    stream.node_ends = true;
                    stream.credit = None;
                }
                self.retire(*id);
            }
            Message::StreamAbort { id, .. } => {
                self.streams.remove(id);
                self.aborts
                    .insert(*id, now + self.deadlines.stream_abort_ack);
            }
            Message::Ping { .. } => {
                self.pending_ping = Some(now + PEER_IDLE_TIMEOUT);
                self.next_ping = now + KEEPALIVE_INTERVAL;
            }
            _ => {}
        }
        // Take ownership only after all fallible local validation. Cancellation
        // or a failed write cannot leave a reusable, partially written frame.
        let mut writer = self.writer.take().ok_or(Fault::Disconnected)?;
        send_encoded(&mut writer, &frame, IO_TIMEOUT).await?;
        self.writer = Some(writer);
        Ok(())
    }

    fn retire(&mut self, id: u64) {
        if self.streams.get(&id).is_some_and(|stream| {
            stream.node_ends && stream.agent_ends && stream.node_write_drained
        }) {
            self.streams.remove(&id);
        }
    }

    pub async fn next(&mut self) -> Result<Message> {
        match self.next_with(std::future::pending()).await? {
            DriverEvent::Received(message) => Ok(message),
            DriverEvent::StreamExpired { id, .. } => Ok(Message::StreamAbort {
                id,
                error: Error::DeadlineExceeded,
            }),
            DriverEvent::Refused(fault) => Err(fault),
            DriverEvent::Sent => unreachable!("pending outbound never completes"),
        }
    }

    pub async fn next_with(
        &mut self,
        outbound: impl Future<Output = Message>,
    ) -> Result<DriverEvent> {
        tokio::pin!(outbound);
        loop {
            let event = self
                .next_with_wakeup(async { Some((&mut outbound).await) })
                .await?
                .ok_or(Fault::Unexpected)?;
            if !matches!(event, DriverEvent::Received(Message::StreamAborted { .. })) {
                return Ok(event);
            }
        }
    }

    /// A local wakeup preserves partial frames and the transport.
    /// Multiplexed callers also receive stream abort acknowledgments.
    pub async fn next_with_wakeup(
        &mut self,
        outbound: impl Future<Output = Option<Message>>,
    ) -> Result<Option<DriverEvent>> {
        if self.writer.is_none() {
            self.reader = None;
            return Err(Fault::Disconnected);
        }
        let mut reader = self.reader.take().ok_or(Fault::Disconnected)?;
        let result = self.next_message(&mut reader, outbound).await;
        if result.is_ok() {
            self.reader = Some(reader);
        } else {
            self.writer = None;
        }
        result
    }

    async fn next_message(
        &mut self,
        reader: &mut R,
        outbound: impl Future<Output = Option<Message>>,
    ) -> Result<Option<DriverEvent>> {
        enum Work {
            Timer(DeadlineKind, u64),
            Incoming(Result<Message>),
            Outbound(Option<Message>),
            Heartbeat,
        }
        tokio::pin!(outbound);
        loop {
            let deadline = self.earliest();
            let timer = async {
                match deadline {
                    Some((at, kind, id)) => {
                        sleep_until(at).await;
                        (kind, id)
                    }
                    None => std::future::pending().await,
                }
            };
            let heartbeat = self.pending_ping.unwrap_or(self.next_ping);
            let work = tokio::select! {
                biased;
                (kind, id) = timer => Work::Timer(kind, id),
                _ = sleep_until(heartbeat) => Work::Heartbeat,
                work = async {
                    tokio::select! {
                        message = self.frame.receive_active(reader, self.last_received) => Work::Incoming(message),
                        message = &mut outbound => Work::Outbound(message),
                    }
                } => work,
            };
            let message = match work {
                Work::Heartbeat => {
                    if self.pending_ping.is_some() {
                        return Err(Fault::Idle);
                    }
                    self.nonce = self.nonce.wrapping_add(1).max(1);
                    self.emit(&Message::Ping { nonce: self.nonce }).await?;
                    continue;
                }
                Work::Timer(DeadlineKind::RequestCancel, id) => {
                    self.emit(&Message::Cancel { id }).await?;
                    continue;
                }
                Work::Timer(
                    reason @ (DeadlineKind::StreamLifetime
                    | DeadlineKind::StreamIdle
                    | DeadlineKind::StreamCredit
                    | DeadlineKind::StreamData),
                    id,
                ) => {
                    self.emit(&Message::StreamAbort {
                        id,
                        error: Error::DeadlineExceeded,
                    })
                    .await?;
                    return Ok(Some(DriverEvent::StreamExpired { id, reason }));
                }
                Work::Timer(kind, _) => return Err(Fault::PeerDeadline(kind)),
                Work::Outbound(None) => return Ok(None),
                Work::Outbound(Some(message)) => {
                    return match self.emit(&message).await {
                        Ok(()) => Ok(Some(DriverEvent::Sent)),
                        Err(error) if self.writer.is_some() => {
                            Ok(Some(DriverEvent::Refused(error)))
                        }
                        Err(error) => Err(error),
                    };
                }
                Work::Incoming(message) => message?,
            };
            self.session.incoming(&message)?;
            self.last_received = Instant::now();
            let id = match &message {
                Message::StreamReady { id }
                | Message::StreamCredit { id, .. }
                | Message::StreamData { id, .. }
                | Message::StreamEvent { id, .. }
                | Message::StreamEnd { id }
                | Message::StreamWriteDrained { id } => Some(*id),
                _ => None,
            };
            if id.is_some_and(|id| self.session.locally_aborting(id)) {
                continue;
            }
            match &message {
                Message::Reply { id, .. } => {
                    self.requests.remove(id);
                }
                Message::StreamReady { id } => {
                    let stream = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                    stream.ready = None;
                    if matches!(stream.progress, Progress::Starvation) && !stream.node_ends {
                        stream.credit = Some(Instant::now() + self.deadlines.stream_credit);
                    }
                }
                Message::StreamCredit { id, .. } => {
                    if let Some(stream) = self.streams.get_mut(id) {
                        stream.credit = None;
                    }
                }
                Message::StreamData { id, .. } => {
                    if let Some(stream) = self.streams.get_mut(id) {
                        let now = Instant::now();
                        match &mut stream.progress {
                            Progress::Starvation => {
                                stream.data = (self.session.receive_credit(*id) > 0)
                                    .then(|| now + self.deadlines.stream_data);
                            }
                            Progress::NetworkIdle(at) => *at = now + self.deadlines.network_idle,
                            Progress::Control => {}
                        }
                    }
                }
                Message::StreamEnd { id } => {
                    if let Some(stream) = self.streams.get_mut(id) {
                        stream.agent_ends = true;
                        stream.data = None;
                    }
                    self.retire(*id);
                }
                Message::StreamWriteDrained { id } => {
                    let stream = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                    stream.node_write_drained = true;
                    self.retire(*id);
                }
                Message::StreamAbort { id, .. } => {
                    let was_open = self.streams.remove(id).is_some();
                    self.emit(&Message::StreamAborted { id: *id }).await?;
                    if !was_open {
                        continue;
                    }
                }
                Message::StreamAborted { id } => {
                    self.aborts.remove(id);
                }
                Message::Ping { nonce } => {
                    self.emit(&Message::Pong { nonce: *nonce }).await?;
                    continue;
                }
                Message::Pong { .. } => {
                    self.pending_ping = None;
                }
                _ => {}
            }
            return Ok(Some(DriverEvent::Received(message)));
        }
    }
}
