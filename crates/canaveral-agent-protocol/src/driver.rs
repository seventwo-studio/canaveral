use crate::codec::FrameReader;
use crate::{
    receive, send, Binding, Fault, Message, Result, Session, Side, StreamKind, IO_TIMEOUT, VERSION,
};
use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::{sleep_until, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeadlineKind {
    RequestCancel,
    CancellationGrace,
    StreamReady,
    StreamCredit,
    StreamLifetime,
}

#[derive(Clone, Debug)]
pub struct Deadlines {
    pub request: Duration,
    pub cancellation_grace: Duration,
    pub stream_ready: Duration,
    pub stream_credit: Duration,
    pub transfer_lifetime: Duration,
    pub terminal_lifetime: Duration,
    pub display_lifetime: Duration,
    pub network_lifetime: Duration,
}

impl Default for Deadlines {
    fn default() -> Self {
        Self {
            request: Duration::from_secs(30),
            cancellation_grace: Duration::from_secs(5),
            stream_ready: Duration::from_secs(10),
            stream_credit: Duration::from_secs(10),
            transfer_lifetime: Duration::from_secs(600),
            terminal_lifetime: Duration::from_secs(3600),
            display_lifetime: Duration::from_secs(600),
            network_lifetime: Duration::from_secs(3600),
        }
    }
}

struct Stream {
    ready: Option<Instant>,
    credit: Option<Instant>,
    lifetime: Instant,
    node_ends: bool,
    agent_ends: bool,
}

impl Stream {
    fn new(source: Side, kind: StreamKind, policy: &Deadlines, now: Instant) -> Result<Self> {
        let duration = match kind {
            StreamKind::Transfer => policy.transfer_lifetime,
            StreamKind::Terminal => policy.terminal_lifetime,
            StreamKind::Display => policy.display_lifetime,
            StreamKind::Network => policy.network_lifetime,
            StreamKind::Unknown => return Err(Fault::Unexpected),
        };
        let duplex = kind == StreamKind::Network;
        Ok(Self {
            ready: Some(now + policy.stream_ready),
            credit: None,
            lifetime: now + duration,
            node_ends: source != Side::Node && !duplex,
            agent_ends: source != Side::Agent && !duplex,
        })
    }
}

/// The node drives this object from its connection task. Keep polling `next`
/// even when there are no new calls. A dropped or failed I/O future retires the
/// connection. Every wire/integrity/deadline failure drops both transport halves.
pub enum DriverEvent {
    Received(Message),
    Sent,
}

pub struct NodeDriver<R, W> {
    frame: FrameReader,
    reader: Option<R>,
    writer: Option<W>,
    session: Session,
    deadlines: Deadlines,
    requests: BTreeMap<u64, (Instant, DeadlineKind)>,
    streams: BTreeMap<u64, Stream>,
    advertisement: canaveral_capability::Advertisement,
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
        Ok(Self {
            frame: FrameReader::default(),
            reader: Some(reader),
            writer: Some(writer),
            session,
            deadlines,
            requests: BTreeMap::new(),
            streams: BTreeMap::new(),
            advertisement,
        })
    }

    pub fn advertisement(&self) -> &canaveral_capability::Advertisement {
        &self.advertisement
    }

    pub fn consumed(&mut self, id: u64, source: Side, bytes: u32) -> Result<()> {
        self.session.consumed(id, source, bytes)
    }

    fn earliest(&self) -> Option<(Instant, DeadlineKind, u64)> {
        let requests = self
            .requests
            .iter()
            .map(|(&id, &(time, kind))| (time, kind, id));
        let streams = self.streams.iter().flat_map(|(&id, stream)| {
            [
                stream
                    .ready
                    .map(|time| (time, DeadlineKind::StreamReady, id)),
                stream
                    .credit
                    .map(|time| (time, DeadlineKind::StreamCredit, id)),
                Some((stream.lifetime, DeadlineKind::StreamLifetime, id)),
            ]
            .into_iter()
            .flatten()
        });
        requests.chain(streams).min_by_key(|&(time, _, _)| time)
    }

    pub async fn send(&mut self, message: Message) -> Result<()> {
        if self.reader.is_none() {
            self.writer = None;
            return Err(Fault::Disconnected);
        }
        let result = self.emit(&message).await;
        if result.is_err() {
            self.reader = None;
            self.writer = None;
        }
        result
    }

    async fn emit(&mut self, message: &Message) -> Result<()> {
        // Keep ownership in this future so cancelling it cannot resume a
        // partially written frame on this connection.
        let mut writer = self.writer.take().ok_or(Fault::Disconnected)?;
        let now = Instant::now();
        let expiry = self.earliest();
        if let Some((deadline, kind, _)) = expiry {
            if deadline <= now {
                return Err(Fault::PeerDeadline(kind));
            }
        }
        self.session.outgoing(message)?;
        match message {
            Message::Request { id, .. } => {
                self.requests.insert(
                    *id,
                    (now + self.deadlines.request, DeadlineKind::RequestCancel),
                );
            }
            Message::Cancel { id } => {
                if let Some(request) = self.requests.get_mut(id) {
                    *request = (
                        now + self.deadlines.cancellation_grace,
                        DeadlineKind::CancellationGrace,
                    );
                }
            }
            Message::StreamOpen {
                id, source, kind, ..
            } => {
                self.streams
                    .insert(*id, Stream::new(*source, *kind, &self.deadlines, now)?);
            }
            Message::StreamData { id, data, .. } => {
                if let Some(stream) = self.streams.get_mut(id) {
                    if self.session.send_credit(*id) == 0 {
                        stream.credit = Some(now + self.deadlines.stream_credit);
                    }
                }
                self.session
                    .consumed(*id, Side::Node, data.as_slice().len() as u32)?;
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
            }
            _ => {}
        }
        let deadline = self.earliest().filter(|(at, _, _)| *at <= now + IO_TIMEOUT);
        let budget = deadline.map_or(IO_TIMEOUT, |(at, _, _)| at.saturating_duration_since(now));
        match send(&mut writer, message, budget).await {
            Err(Fault::Deadline) if deadline.is_some() => {
                Err(Fault::PeerDeadline(deadline.unwrap().1))
            }
            Err(error) => Err(error),
            Ok(()) => {
                self.writer = Some(writer);
                Ok(())
            }
        }
    }

    fn retire(&mut self, id: u64) {
        if self
            .streams
            .get(&id)
            .is_some_and(|stream| stream.node_ends && stream.agent_ends)
        {
            self.streams.remove(&id);
        }
    }

    pub async fn next(&mut self) -> Result<Message> {
        match self.next_with(std::future::pending()).await? {
            DriverEvent::Received(message) => Ok(message),
            DriverEvent::Sent => unreachable!("pending outbound never completes"),
        }
    }

    /// Drive a bounded local command source and incoming traffic concurrently.
    /// The caller can supply a channel receive future or an outbound message.
    /// An incomplete incoming frame stays reserved across a Sent event.
    pub async fn next_with(
        &mut self,
        outbound: impl Future<Output = Message>,
    ) -> Result<DriverEvent> {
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
        outbound: impl Future<Output = Message>,
    ) -> Result<DriverEvent> {
        enum Work {
            Timer(DeadlineKind, u64),
            Incoming(Result<Message>),
            Outbound(Message),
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
            let work =
                if let Some((_, kind, id)) = deadline.filter(|(at, _, _)| *at <= Instant::now()) {
                    Work::Timer(kind, id)
                } else {
                    tokio::select! {
                        biased;
                        (kind, id) = timer => Work::Timer(kind, id),
                        message = &mut outbound => Work::Outbound(message),
                        message = self.frame.receive(reader, IO_TIMEOUT) => Work::Incoming(message),
                    }
                };
            let message = match work {
                Work::Timer(kind, id) => {
                    if kind != DeadlineKind::RequestCancel {
                        return Err(Fault::PeerDeadline(kind));
                    }
                    let now = Instant::now();
                    let due: Vec<_> = self
                        .requests
                        .iter_mut()
                        .filter_map(|(&id, (at, kind))| {
                            if *kind == DeadlineKind::RequestCancel && *at <= now {
                                *at = now + self.deadlines.cancellation_grace;
                                *kind = DeadlineKind::CancellationGrace;
                                Some(id)
                            } else {
                                None
                            }
                        })
                        .collect();
                    debug_assert!(due.contains(&id));
                    for id in due {
                        self.emit(&Message::Cancel { id }).await?;
                    }
                    continue;
                }
                Work::Outbound(message) => {
                    self.emit(&message).await?;
                    return Ok(DriverEvent::Sent);
                }
                Work::Incoming(message) => message?,
            };
            self.session.incoming(&message)?;
            match &message {
                Message::Reply { id, .. } => {
                    self.requests.remove(id);
                }
                Message::StreamReady { id } => {
                    let stream = self.streams.get_mut(id).ok_or(Fault::Unexpected)?;
                    stream.ready = None;
                    if !stream.node_ends {
                        stream.credit = Some(Instant::now() + self.deadlines.stream_credit);
                    }
                }
                Message::StreamCredit { id, .. } => {
                    if let Some(stream) = self.streams.get_mut(id) {
                        stream.credit = None;
                    }
                }
                Message::StreamEnd { id } => {
                    if let Some(stream) = self.streams.get_mut(id) {
                        stream.agent_ends = true;
                    }
                    self.retire(*id);
                }
                Message::StreamAbort { id, .. } => {
                    self.streams.remove(id);
                }
                Message::Ping { nonce } => {
                    self.emit(&Message::Pong { nonce: *nonce }).await?;
                    continue;
                }
                _ => {}
            }
            return Ok(DriverEvent::Received(message));
        }
    }
}
