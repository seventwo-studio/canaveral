use super::{contract_error, CapabilityResult, CAPABILITY_SESSION_IDLE};
use canaveral_agent_protocol::{
    self as wire, DriverEvent, Fault, Message, NodeDriver, Side, StreamBinding, StreamEvent,
    CONTROL_EVENT_CREDIT,
};
use canaveral_capability::{
    Bytes, Error, NetworkForward, NetworkTunnel, Operation, Reply, Request, CHUNK_BYTES,
};
use canaveral_domain::ErrorCode;
use serde::Deserialize;
use std::collections::{BTreeMap, VecDeque};
use std::future::{pending, Future};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, Notify};
use tokio::time::{interval, sleep_until, Instant, Interval, MissedTickBehavior};
use uuid::Uuid;

const STREAM_WINDOW: u32 = CHUNK_BYTES as u32;
const COMMAND_DEPTH: usize = 8;
const OPEN_DEPTH: usize = 4;
pub(super) const CLEANUP_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(tag = "operation", deny_unknown_fields)]
pub enum NetworkOperation {
    #[serde(rename = "network.tunnel")]
    Tunnel { port: u16 },
    #[serde(rename = "network.forward")]
    Forward { port: u16 },
    #[serde(rename = "accept")]
    Accept { ticket: Uuid },
}

pub enum NetworkEvent {
    Ready,
    Credit(u32),
    Data(Vec<u8>),
    Incoming(Uuid),
    HalfClose,
    Close(CapabilityResult<()>),
}

#[derive(Default)]
struct Output {
    ready: bool,
    credit: u32,
    data: VecDeque<u8>,
    ticket: Option<Uuid>,
    half_close: bool,
    end: Option<CapabilityResult<()>>,
    close: Option<CloseReason>,
}

#[derive(Clone, Copy)]
enum CloseReason {
    Requested,
    Dropped,
}

#[derive(Default)]
struct Mailbox {
    state: Mutex<Output>,
    wake: Notify,
}

impl Mailbox {
    fn update(&self, change: impl FnOnce(&mut Output)) {
        if let Ok(mut output) = self.state.lock() {
            change(&mut output);
        }
        self.wake.notify_one();
    }

    fn gone(&self) -> bool {
        self.close_reason().is_some()
    }

    fn close_reason(&self) -> Option<CloseReason> {
        self.state
            .lock()
            .map_or(Some(CloseReason::Dropped), |s| s.close)
    }

    fn request_close(&self, reason: CloseReason) {
        self.update(|output| {
            output.close.get_or_insert(reason);
            output.ticket = None;
        });
    }

    fn end(&self) -> Option<CapabilityResult<()>> {
        self.state
            .lock()
            .map_or(Some(Err(ErrorCode::Internal)), |s| s.end)
    }

    fn event(&self) -> Option<NetworkEvent> {
        let Ok(mut output) = self.state.lock() else {
            return Some(NetworkEvent::Close(Err(ErrorCode::Internal)));
        };
        if let Some(Err(error)) = output.end {
            return Some(NetworkEvent::Close(Err(error)));
        }
        if std::mem::take(&mut output.ready) {
            return Some(NetworkEvent::Ready);
        }
        if output.credit != 0 {
            return Some(NetworkEvent::Credit(std::mem::take(&mut output.credit)));
        }
        if let Some(ticket) = output.ticket.take() {
            return Some(NetworkEvent::Incoming(ticket));
        }
        if !output.data.is_empty() {
            return Some(NetworkEvent::Data(output.data.drain(..).collect()));
        }
        if std::mem::take(&mut output.half_close) {
            return Some(NetworkEvent::HalfClose);
        }
        output.end.map(NetworkEvent::Close)
    }
}

/// A network socket is scoped to the authorized host channel that created it.
pub struct NetworkHandle {
    key: Uuid,
    mailbox: Arc<Mailbox>,
    commands: mpsc::Sender<Command>,
}

impl NetworkHandle {
    pub async fn next(&self) -> NetworkEvent {
        loop {
            let wake = self.mailbox.wake.notified();
            if let Some(event) = self.mailbox.event() {
                return event;
            }
            wake.await;
        }
    }

    async fn command(&self, action: Action) -> CapabilityResult<()> {
        self.commands
            .send(Command {
                key: self.key,
                action,
            })
            .await
            .map_err(|_| ErrorCode::CapabilityChannelLost)
    }

    pub async fn data(&self, data: Vec<u8>) -> CapabilityResult<()> {
        let bytes = Bytes::new(data).map_err(contract_error)?;
        self.command(Action::Data(bytes)).await
    }

    pub async fn consumed(&self, bytes: u32) -> CapabilityResult<()> {
        self.command(Action::Consumed(bytes)).await
    }

    pub async fn half_close(&self) -> CapabilityResult<()> {
        self.command(Action::HalfClose).await
    }

    pub async fn close(&self) -> CapabilityResult<()> {
        self.mailbox.request_close(CloseReason::Requested);
        loop {
            let wake = self.mailbox.wake.notified();
            if let Some(result) = self.mailbox.end() {
                return result;
            }
            wake.await;
        }
    }

    pub async fn reject(&self, ticket: Uuid) -> CapabilityResult<()> {
        self.command(Action::Reject(ticket)).await
    }
}

impl Drop for NetworkHandle {
    fn drop(&mut self) {
        self.mailbox.request_close(CloseReason::Dropped);
    }
}

pub(super) struct Open {
    pub(super) operation: NetworkOperation,
    key: Uuid,
    mailbox: Option<Arc<Mailbox>>,
}

impl Open {
    pub(super) fn abandoned(&self) -> bool {
        self.mailbox.as_ref().is_none_or(|mailbox| mailbox.gone())
    }

    pub(super) fn fail(mut self, code: ErrorCode) {
        if let Some(mailbox) = self.mailbox.take() {
            mailbox.update(|output| output.end = Some(Err(code)));
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        if let Some(mailbox) = self.mailbox.take() {
            mailbox.update(|output| output.end = Some(Err(ErrorCode::CapabilityChannelLost)));
        }
    }
}

#[derive(Clone)]
pub(super) struct Outbound {
    opens: mpsc::Sender<Open>,
    commands: mpsc::Sender<Command>,
}

impl Outbound {
    pub(super) fn open(&self, operation: NetworkOperation) -> CapabilityResult<NetworkHandle> {
        let key = Uuid::new_v4();
        let mailbox = Arc::new(Mailbox::default());
        self.opens
            .try_send(Open {
                operation,
                key,
                mailbox: Some(mailbox.clone()),
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => ErrorCode::CapabilityBusy,
                mpsc::error::TrySendError::Closed(_) => ErrorCode::CapabilityChannelLost,
            })?;
        Ok(NetworkHandle {
            key,
            mailbox,
            commands: self.commands.clone(),
        })
    }
}

pub(super) fn channels() -> (Outbound, mpsc::Receiver<Open>, Lane) {
    let (opens, inbound) = mpsc::channel(OPEN_DEPTH);
    let (commands, rx) = mpsc::channel(COMMAND_DEPTH);
    let mut cleanup = interval(CLEANUP_INTERVAL);
    cleanup.set_missed_tick_behavior(MissedTickBehavior::Skip);
    (
        Outbound { opens, commands },
        inbound,
        Lane {
            commands: rx,
            cleanup,
            streams: BTreeMap::new(),
            last_close: Instant::now(),
        },
    )
}

struct Command {
    key: Uuid,
    action: Action,
}

enum Action {
    Data(Bytes),
    Consumed(u32),
    HalfClose,
    Reject(Uuid),
}

struct Stream {
    key: Uuid,
    mailbox: Arc<Mailbox>,
    listener: bool,
    ready: bool,
    credit: u32,
    ticket: Option<Ticket>,
    offset: u64,
    buffered: u32,
    node_ends: bool,
    guest_ends: bool,
    node_write_drained: bool,
    waiting_for_close: bool,
}

impl Stream {
    fn live_ticket(&self, token: Uuid, now: Instant) -> Option<Ticket> {
        self.ticket.filter(|offered| {
            offered.token == token && offered.expires > now && !self.mailbox.gone()
        })
    }
}

#[derive(Clone, Copy)]
struct Ticket {
    token: Uuid,
    event: u64,
    expires: Instant,
}

pub(super) struct Lane {
    commands: mpsc::Receiver<Command>,
    cleanup: Interval,
    streams: BTreeMap<u64, Stream>,
    last_close: Instant,
}

type Driver<R, W> = NodeDriver<R, W>;

impl Lane {
    pub(super) async fn open<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        driver: &mut Driver<R, W>,
        id: u64,
        mut open: Open,
    ) -> wire::Result<()> {
        let Some(limits) = driver.advertisement().limits.network else {
            open.fail(ErrorCode::CapabilityUnsupported);
            return Ok(());
        };
        if self.streams.len() >= limits.streams as usize || !driver.can_reserve_stream() {
            open.fail(ErrorCode::CapabilityBusy);
            return Ok(());
        }
        if matches!(open.operation, NetworkOperation::Forward { .. })
            && self
                .streams
                .values()
                .filter(|stream| stream.listener)
                .count()
                >= limits.listeners as usize
        {
            open.fail(ErrorCode::CapabilityBusy);
            return Ok(());
        }
        let binding = match open.operation {
            NetworkOperation::Tunnel { port } => {
                let request = Request::new(
                    Operation::NetworkTunnel,
                    None,
                    NetworkTunnel { port, stream: id },
                )
                .map_err(|_| Fault::Unexpected)?;
                if !self.approve(driver, id, request, &mut open).await? {
                    return Ok(());
                }
                StreamBinding::Tunnel { request: id, port }
            }
            NetworkOperation::Forward { port } => {
                let request = Request::new(
                    Operation::NetworkForward,
                    None,
                    NetworkForward { port, control: id },
                )
                .map_err(|_| Fault::Unexpected)?;
                if !self.approve(driver, id, request, &mut open).await? {
                    return Ok(());
                }
                StreamBinding::ForwardControl { request: id, port }
            }
            NetworkOperation::Accept { ticket } => {
                let Some((&control, ticket)) = self.streams.iter().find_map(|(id, stream)| {
                    stream
                        .live_ticket(ticket, Instant::now())
                        .map(|ticket| (id, ticket))
                }) else {
                    open.fail(ErrorCode::NotFound);
                    return Ok(());
                };
                match driver
                    .send(Message::StreamOpen {
                        id,
                        binding: StreamBinding::ForwardConnection {
                            control,
                            event: ticket.event,
                        },
                    })
                    .await
                {
                    Ok(()) => {}
                    Err(error) => return Err(error),
                }
                if let Some(listener) = self.streams.get_mut(&control) {
                    listener.ticket = None;
                    listener.mailbox.update(|output| output.ticket = None);
                }
                driver
                    .send(Message::StreamCredit {
                        id: control,
                        bytes: CONTROL_EVENT_CREDIT,
                    })
                    .await?;
                self.register(id, open);
                return Ok(());
            }
        };
        if open.abandoned() {
            driver.send(Message::Cancel { id }).await?;
            return Ok(());
        }
        driver.send(Message::StreamOpen { id, binding }).await?;
        self.register(id, open);
        Ok(())
    }

    async fn approve<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        driver: &mut Driver<R, W>,
        id: u64,
        request: Request,
        open: &mut Open,
    ) -> wire::Result<bool> {
        let operation = request.operation;
        let error = if !driver.advertisement().supports(operation) {
            ErrorCode::CapabilityUnsupported
        } else {
            match driver.send(Message::Request { id, request }).await {
                Err(error) => return Err(error),
                Ok(()) => match self.response(driver).await? {
                    Message::Reply {
                        id: reply,
                        reply: Reply::Ok(_),
                    } if reply == id => return Ok(true),
                    Message::Reply {
                        id: reply,
                        reply: Reply::Error(error),
                    } if reply == id => contract_error(error),
                    _ => return Err(Fault::Unexpected),
                },
            }
        };
        if let Some(mailbox) = open.mailbox.take() {
            mailbox.update(|output| output.end = Some(Err(error)));
        }
        Ok(false)
    }

    fn register(&mut self, id: u64, mut open: Open) {
        if let Some(mailbox) = open.mailbox.take() {
            self.streams.insert(
                id,
                Stream {
                    key: open.key,
                    mailbox,
                    listener: matches!(open.operation, NetworkOperation::Forward { .. }),
                    ready: false,
                    credit: 0,
                    ticket: None,
                    offset: 0,
                    buffered: 0,
                    node_ends: false,
                    guest_ends: false,
                    node_write_drained: false,
                    waiting_for_close: false,
                },
            );
        }
    }

    /// Drive network streams without waiting on any caller or socket.
    pub(super) async fn drive<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        driver: &mut Driver<R, W>,
        outbound: impl Future<Output = Option<Message>>,
        idle: Option<Instant>,
    ) -> wire::Result<Option<DriverEvent>> {
        tokio::pin!(outbound);
        enum Wake {
            Tick,
            Command(Command),
            Outbound,
            Idle,
        }
        loop {
            let mut work = Wake::Outbound;
            let no_streams = self.streams.is_empty();
            let timeout_at = idle.map(|idle| idle.max(self.last_close) + CAPABILITY_SESSION_IDLE);
            let event = driver.next_with_wakeup(async {
                tokio::select! {
                    command = next_command(&mut self.commands) => { work = Wake::Command(command); None }
                    _ = self.cleanup.tick(), if !no_streams => { work = Wake::Tick; None }
                    _ = idle_alarm(timeout_at), if no_streams => { work = Wake::Idle; None }
                    message = &mut outbound => message,
                }
            }).await?;
            match (work, event) {
                (Wake::Command(command), _) => self.command(driver, command).await?,
                (Wake::Tick, _) => {
                    let closes: Vec<_> = self
                        .streams
                        .iter()
                        .filter(|(_, s)| !s.waiting_for_close)
                        .filter_map(|(&id, s)| {
                            s.mailbox
                                .close_reason()
                                .map(|reason| (id, s.listener, reason))
                        })
                        .collect();
                    for (id, listener, reason) in closes {
                        if listener && matches!(reason, CloseReason::Requested) {
                            self.close_listener(driver, id).await?;
                        } else {
                            self.abort(driver, id, ErrorCode::CapabilityCancelled)
                                .await?;
                        }
                    }
                    let now = Instant::now();
                    let expired: Vec<_> = self
                        .streams
                        .iter()
                        .filter_map(|(&id, stream)| {
                            stream
                                .ticket
                                .filter(|ticket| now >= ticket.expires)
                                .map(|ticket| (id, ticket))
                        })
                        .collect();
                    for (id, ticket) in expired {
                        self.reject(driver, id, ticket).await?;
                    }
                }
                (Wake::Idle, _) => return Err(Fault::Idle),
                (Wake::Outbound, Some(DriverEvent::Received(message))) => {
                    if let Some(message) = self.incoming(driver, message).await? {
                        return Ok(Some(DriverEvent::Received(message)));
                    }
                }
                (Wake::Outbound, Some(DriverEvent::StreamExpired { id, .. }))
                    if self.streams.contains_key(&id) =>
                {
                    self.retire(driver, id, Err(ErrorCode::CapabilityDeadlineExceeded))?;
                }
                (Wake::Outbound, result) => return Ok(result),
            }
        }
    }

    pub(super) async fn response<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        driver: &mut Driver<R, W>,
    ) -> wire::Result<Message> {
        loop {
            match self.drive(driver, pending(), None).await? {
                Some(DriverEvent::Received(Message::Pong { .. })) => {}
                Some(DriverEvent::Received(message)) => return Ok(message),
                Some(DriverEvent::StreamExpired { id, .. }) => {
                    return Ok(Message::StreamAbort {
                        id,
                        error: Error::DeadlineExceeded,
                    })
                }
                Some(DriverEvent::Refused(fault)) => return Err(fault),
                _ => return Err(Fault::Unexpected),
            }
        }
    }

    async fn incoming<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        driver: &mut Driver<R, W>,
        message: Message,
    ) -> wire::Result<Option<Message>> {
        if let Message::StreamAborted { id } = message {
            if self
                .streams
                .get(&id)
                .is_some_and(|stream| stream.waiting_for_close)
            {
                self.retire(driver, id, Ok(()))?;
            }
            return Ok(None);
        }
        let id = match &message {
            Message::StreamReady { id }
            | Message::StreamCredit { id, .. }
            | Message::StreamEvent { id, .. }
            | Message::StreamData { id, .. }
            | Message::StreamAbort { id, .. }
            | Message::StreamEnd { id }
            | Message::StreamWriteDrained { id } => *id,
            _ => return Ok(Some(message)),
        };
        let Some(stream) = self.streams.get_mut(&id) else {
            // Credit can cross a retired network stream. PTY StreamReady/Abort
            // still need to reach their request owner.
            if matches!(message, Message::StreamCredit { .. }) {
                return Ok(None);
            }
            return Ok(Some(message));
        };
        let limits = driver
            .advertisement()
            .limits
            .network
            .ok_or(Fault::Unexpected)?;
        let window = limits.window_bytes.min(STREAM_WINDOW);
        match message {
            Message::StreamReady { .. } => {
                stream.ready = true;
                stream.mailbox.update(|output| output.ready = true);
                let bytes = if stream.listener {
                    CONTROL_EVENT_CREDIT
                } else {
                    window
                };
                driver.send(Message::StreamCredit { id, bytes }).await?;
            }
            Message::StreamCredit { bytes, .. } if !stream.node_ends => {
                stream.credit = stream.credit.checked_add(bytes).ok_or(Fault::Flow)?;
                if stream.credit > window {
                    return Err(Fault::Flow);
                }
                stream.mailbox.update(|output| output.credit += bytes);
            }
            Message::StreamCredit { .. } => {}
            Message::StreamData { data, .. } => {
                stream.buffered += data.as_slice().len() as u32;
                if stream.buffered > window {
                    return Err(Fault::Flow);
                }
                stream
                    .mailbox
                    .update(|output| output.data.extend(data.as_slice()));
            }
            Message::StreamEvent {
                event,
                notification: StreamEvent::ForwardConnection,
                ..
            } => {
                let token = Uuid::new_v4();
                let limits = driver
                    .advertisement()
                    .limits
                    .network
                    .ok_or(Fault::Unexpected)?;
                stream.ticket = Some(Ticket {
                    token,
                    event,
                    expires: Instant::now() + Duration::from_millis(u64::from(limits.accept_ms)),
                });
                stream.mailbox.update(|output| {
                    if output.close.is_none() {
                        output.ticket = Some(token);
                    }
                });
            }
            Message::StreamEnd { .. } => {
                stream.guest_ends = true;
                stream.mailbox.update(|output| output.half_close = true);
                self.finish_if_drained(driver, id)?;
            }
            Message::StreamWriteDrained { .. } => {
                stream.node_write_drained = true;
                self.finish_if_drained(driver, id)?;
            }
            Message::StreamAbort { error, .. } => {
                self.retire(driver, id, Err(contract_error(error)))?
            }
            _ => return Err(Fault::Unexpected),
        }
        Ok(None)
    }

    async fn command<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        driver: &mut Driver<R, W>,
        command: Command,
    ) -> wire::Result<()> {
        let Some((&id, stream)) = self
            .streams
            .iter_mut()
            .find(|(_, stream)| stream.key == command.key && !stream.waiting_for_close)
        else {
            return Ok(());
        };
        match command.action {
            Action::Data(data)
                if stream.ready
                    && !stream.node_ends
                    && !stream.listener
                    && !data.as_slice().is_empty()
                    && data.as_slice().len() as u32 <= stream.credit =>
            {
                let bytes = data.as_slice().len();
                driver
                    .send(Message::StreamData {
                        id,
                        offset: stream.offset,
                        data,
                    })
                    .await?;
                stream.offset = stream.offset.checked_add(bytes as u64).ok_or(Fault::Flow)?;
                stream.credit -= bytes as u32;
            }
            Action::HalfClose if stream.ready && !stream.node_ends && !stream.listener => {
                stream.node_ends = true;
                driver.send(Message::StreamEnd { id }).await?;
            }
            Action::Consumed(bytes) if bytes != 0 && bytes <= stream.buffered => {
                driver.consumed(id, Side::Agent, bytes)?;
                stream.buffered -= bytes;
                if !stream.guest_ends {
                    driver.send(Message::StreamCredit { id, bytes }).await?;
                }
            }
            Action::Reject(token) => {
                if let Some(ticket) = stream.ticket.filter(|ticket| ticket.token == token) {
                    self.reject(driver, id, ticket).await?;
                } else {
                    self.abort(driver, id, ErrorCode::NotFound).await?;
                }
            }
            _ => self.abort(driver, id, ErrorCode::InvalidRequest).await?,
        }
        self.finish_if_drained(driver, id)
    }

    async fn reject<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        driver: &mut Driver<R, W>,
        id: u64,
        ticket: Ticket,
    ) -> wire::Result<()> {
        if let Some(listener) = self.streams.get_mut(&id) {
            listener.ticket = None;
            listener.mailbox.update(|output| output.ticket = None);
        }
        driver
            .send(Message::StreamEventReject {
                id,
                event: ticket.event,
            })
            .await?;
        driver
            .send(Message::StreamCredit {
                id,
                bytes: CONTROL_EVENT_CREDIT,
            })
            .await
    }

    fn finish_if_drained<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        driver: &mut Driver<R, W>,
        id: u64,
    ) -> wire::Result<()> {
        if self
            .streams
            .get(&id)
            .is_some_and(|s| s.node_ends && s.guest_ends && s.node_write_drained && s.buffered == 0)
        {
            self.retire(driver, id, Ok(()))?;
        }
        Ok(())
    }

    async fn close_listener<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        driver: &mut Driver<R, W>,
        id: u64,
    ) -> wire::Result<()> {
        if let Some(listener) = self.streams.get_mut(&id) {
            listener.ticket = None;
            listener.waiting_for_close = true;
        }
        if driver.stream_admitted(id) {
            driver
                .send(Message::StreamAbort {
                    id,
                    error: Error::Cancelled,
                })
                .await
        } else {
            self.retire(driver, id, Ok(()))
        }
    }

    async fn abort<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        driver: &mut Driver<R, W>,
        id: u64,
        code: ErrorCode,
    ) -> wire::Result<()> {
        // A stream that already closed on the wire may still hold unread
        // bytes. Retiring discards them; an abort there is a protocol error
        // that would end the whole lease channel.
        if driver.stream_admitted(id) {
            driver
                .send(Message::StreamAbort {
                    id,
                    error: Error::Cancelled,
                })
                .await?;
        }
        self.retire(driver, id, Err(code))
    }

    fn retire<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        driver: &mut Driver<R, W>,
        id: u64,
        result: CapabilityResult<()>,
    ) -> wire::Result<()> {
        if let Some(stream) = self.streams.remove(&id) {
            if stream.buffered != 0 {
                driver.consumed(id, Side::Agent, stream.buffered)?;
            }
            stream.mailbox.update(|output| {
                if result.is_err() {
                    output.data.clear();
                }
                output.end = Some(result);
            });
            self.last_close = Instant::now();
        }
        Ok(())
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        for stream in self.streams.values() {
            stream
                .mailbox
                .update(|output| output.end = Some(Err(ErrorCode::CapabilityChannelLost)));
        }
    }
}

async fn idle_alarm(at: Option<Instant>) {
    if let Some(at) = at {
        sleep_until(at).await;
    } else {
        pending().await
    }
}

async fn next_command(commands: &mut mpsc::Receiver<Command>) -> Command {
    match commands.recv().await {
        Some(command) => command,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn close_invalidates_ticket_before_stream_retirement() {
        let mailbox = Arc::new(Mailbox::default());
        let token = Uuid::from_u128(1);
        let id = Uuid::from_u128(2);
        let now = Instant::now();
        let (commands, _) = mpsc::channel(1);
        let handle = NetworkHandle {
            key: id,
            mailbox: mailbox.clone(),
            commands,
        };
        let listener = Stream {
            key: id,
            mailbox: mailbox.clone(),
            listener: true,
            ready: true,
            credit: 0,
            ticket: Some(Ticket {
                token,
                event: 0,
                expires: now + Duration::from_secs(10),
            }),
            offset: 0,
            buffered: 0,
            node_ends: false,
            guest_ends: false,
            node_write_drained: false,
            waiting_for_close: false,
        };
        mailbox.update(|output| output.ticket = Some(token));
        assert!(listener.live_ticket(token, now).is_some());
        let close = handle.close();
        tokio::pin!(close);
        std::future::poll_fn(|cx| {
            assert!(close.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        // The serialized host lane has not yet handled the listener close.
        assert!(listener.ticket.is_some());
        assert!(listener.live_ticket(token, now).is_none());
        assert!(mailbox.event().is_none());
        mailbox.update(|output| output.end = Some(Ok(())));
        assert_eq!(close.await, Ok(()));
    }
}
