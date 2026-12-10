//! The agent's side of one channel.
//!
//! # Abort-acknowledgement deadline invariant
//!
//! The channel closes with `PeerDeadline(AbortAck)` no later than the
//! documented 10 s (`Deadlines::stream_abort_ack`) after this side sends an
//! abort that the node does not acknowledge, whatever the request loop is
//! doing, and no frame is written after that deadline.
//!
//! - The deadline is taken when the session accepts the abort, before its
//!   frame is written.
//! - Every synchronous target call (invoke, tick, terminal output, detach)
//!   runs on a blocking thread through [`Shared`], never on the task that
//!   serves the channel. The request loop only awaits its result.
//! - A watchdog is the first, biased branch of the connection task. It
//!   sleeps until the earliest outstanding deadline and, when it fires,
//!   drops the request loop wherever it is waiting, including in a target
//!   call, whose result is then discarded.
//! - Every frame write first checks the earliest deadline and refuses to
//!   start after it; a write already in progress is cut off at it.
//! - The transport is dropped before disconnect cleanup runs. That cleanup
//!   is itself a target call, so it waits for a call still running on the
//!   blocking thread, after the channel has closed.
//!
//! What still runs synchronously on the connection task is in-memory
//! session bookkeeping and the JSON encoding and decoding of one frame of
//! at most 128 KiB. No target code and no file or process system call runs
//! there.

use canaveral_agent_protocol::{
    self as protocol, Binding, DeadlineKind, Deadlines, Fault, Message, Session, Side,
    StreamBinding, IO_TIMEOUT,
};
use canaveral_capability::{Advertisement, ByteRange, Error, Reply, Request, Target, TerminalRead};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio::time::Instant;

pub const TICK: Duration = Duration::from_millis(20);

pub trait ServedTarget: Target {
    fn accepts(&self, binding: &Binding) -> bool;
    fn tick(&mut self) -> canaveral_capability::Result<()> {
        Ok(())
    }
    fn disconnected(&mut self) {}
    fn detach_terminal(&mut self, _session: u64) {}
    fn terminal_output(
        &mut self,
        _args: TerminalRead,
        _cap: u32,
    ) -> canaveral_capability::Result<ByteRange> {
        Err(Error::CapabilityUnsupported)
    }
}

/// A target whose synchronous calls run on blocking threads, so that no
/// call can hold up the task that serves a channel. One call runs at a
/// time. Keep the same `Shared` across connections for reconnect.
pub struct Shared<T> {
    target: Arc<Mutex<T>>,
    advertisement: Advertisement,
}

impl<T: ServedTarget + Send + 'static> Shared<T> {
    /// The advertisement is read once here; it must not change afterwards.
    pub fn new(target: T) -> Self {
        Self {
            advertisement: target.advertisement().clone(),
            target: Arc::new(Mutex::new(target)),
        }
    }

    /// Lock the target outside a channel, for example to collect unresolved
    /// cleanup or to shut it down. This blocks while a target call is still
    /// running, including one whose channel has already closed. A target
    /// whose call panicked is returned as it was left, so cleanup can still
    /// run.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.target.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn advertisement(&self) -> &Advertisement {
        &self.advertisement
    }

    pub(crate) async fn tick(&self) -> protocol::Result<()> {
        self.call(|target| target.tick())
            .await?
            .map_err(|_| Fault::Io)
    }

    /// Run `work` on a blocking thread. Dropping the returned future leaves
    /// the call running and discards its result.
    async fn call<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut T) -> R + Send + 'static,
    ) -> protocol::Result<R> {
        let target = Arc::clone(&self.target);
        tokio::task::spawn_blocking(move || {
            // A call that panicked may have left the target inconsistent;
            // the channel closes instead of serving it.
            let mut target = target.lock().map_err(|_| Fault::Io)?;
            Ok(work(&mut target))
        })
        .await
        .map_err(|_| Fault::Io)?
    }
}

/// Serve one caller over a driver-provided byte stream. The binding is supplied
/// by the driver, never inferred from the peer's hello. Keep the same target
/// alive across connections for reconnect; its generation must stay fixed.
pub async fn serve<T: ServedTarget + Send + 'static>(
    target: &Shared<T>,
    binding: Binding,
    reader: impl AsyncRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> protocol::Result<()> {
    serve_with_tick(target, Some(binding), reader, writer, TICK).await
}

/// With a private broker, the transport's authenticated node provides the
/// connection UUID. The target still checks its own target and incarnation.
pub async fn serve_with_tick<T: ServedTarget + Send + 'static>(
    target: &Shared<T>,
    expected: Option<Binding>,
    mut reader: impl AsyncRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
    interval: Duration,
) -> protocol::Result<()> {
    if interval.is_zero() {
        return Err(Fault::Limit);
    }
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let hello = {
        let receive = protocol::receive(&mut reader, IO_TIMEOUT);
        tokio::pin!(receive);
        loop {
            tokio::select! {
                result = &mut receive => break result?,
                _ = tick.tick() => target.tick().await?,
            }
        }
    };
    let Message::Hello {
        binding,
        contract_versions,
        ..
    } = &hello
    else {
        return Err(Fault::Unexpected);
    };
    let accepted = {
        let binding = binding.clone();
        target.call(move |target| target.accepts(&binding)).await?
    };
    if expected
        .as_ref()
        .is_some_and(|expected| expected != binding)
        || !accepted
    {
        return Err(Fault::Binding);
    }
    let mut session = Session::new(Side::Agent, binding.clone())?;
    session.incoming(&hello)?;
    // This adapter implements one contract version today. The channel selects
    // it only when the node also offered it.
    if !contract_versions.contains(&target.advertisement().version) {
        return Err(Fault::Version);
    }
    let mut aborts = Aborts::default();
    emit(
        &mut session,
        &mut writer,
        &aborts,
        Message::Ready {
            version: protocol::VERSION,
            binding: binding.clone(),
            advertisement: target.advertisement().clone(),
        },
    )
    .await?;
    let watchdog = aborts.watchdog();
    let result = tokio::select! {
        biased;
        () = watchdog.expired() => Err(Fault::PeerDeadline(DeadlineKind::AbortAck)),
        result = active(target, &mut session, &mut reader, &mut writer, tick, &mut aborts) => result,
    };
    // Release the transport first: the node sees the channel close even
    // while a target call is still running.
    drop(reader);
    drop(writer);
    target.call(|target| target.disconnected()).await?;
    result
}

async fn emit(
    session: &mut Session,
    writer: &mut (impl AsyncWrite + Unpin),
    aborts: &Aborts,
    message: Message,
) -> protocol::Result<()> {
    session.outgoing(&message)?;
    aborts.write(writer, &message).await
}

/// Resolves at `deadline`, or never without one.
async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// This side's aborts that the node has not yet acknowledged, with the time
/// by which it must. The node is required to acknowledge every abort; one
/// that does not within the deadline violates the protocol even if it keeps
/// the channel alive with Ping, and the channel closes.
struct Aborts {
    pending: BTreeMap<u64, Instant>,
    earliest: watch::Sender<Option<Instant>>,
}

impl Default for Aborts {
    fn default() -> Self {
        Self {
            pending: BTreeMap::new(),
            earliest: watch::Sender::new(None),
        }
    }
}

/// Fires at the earliest outstanding abort deadline, following every change.
struct Watchdog(watch::Receiver<Option<Instant>>);

impl Watchdog {
    async fn expired(mut self) {
        loop {
            let at = *self.0.borrow_and_update();
            tokio::select! {
                () = until(at) => {
                    if self.0.borrow().is_some_and(|at| at <= Instant::now()) {
                        return;
                    }
                }
                changed = self.0.changed() => {
                    if changed.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            }
        }
    }
}

impl Aborts {
    fn watchdog(&self) -> Watchdog {
        Watchdog(self.earliest.subscribe())
    }

    fn publish(&self) {
        self.earliest.send_replace(self.earliest());
    }

    async fn send(
        &mut self,
        session: &mut Session,
        writer: &mut (impl AsyncWrite + Unpin),
        id: u64,
        error: Error,
    ) -> protocol::Result<()> {
        let message = Message::StreamAbort { id, error };
        session.outgoing(&message)?;
        // The abort counts as sent once the session accepts it, so its own
        // write is capped by its deadline too.
        let deadline = Instant::now() + Deadlines::default().stream_abort_ack;
        self.pending.insert(id, deadline);
        self.publish();
        self.write(writer, &message).await
    }

    fn acknowledged(&mut self, id: u64) {
        self.pending.remove(&id);
        self.publish();
    }

    fn earliest(&self) -> Option<Instant> {
        self.pending.values().min().copied()
    }

    /// Write one frame within the frame timeout and before the earliest
    /// outstanding abort deadline. No frame starts at or after it: the
    /// check comes first, because a timeout polls its future before its
    /// timer and a ready writer would otherwise still send.
    async fn write(
        &self,
        writer: &mut (impl AsyncWrite + Unpin),
        message: &Message,
    ) -> protocol::Result<()> {
        let expired = || Fault::PeerDeadline(DeadlineKind::AbortAck);
        match self.earliest() {
            Some(at) if Instant::now() >= at => Err(expired()),
            Some(at) => tokio::time::timeout_at(at, protocol::send(writer, message, IO_TIMEOUT))
                .await
                .map_err(|_| expired())?,
            None => protocol::send(writer, message, IO_TIMEOUT).await,
        }
    }
}

enum Event {
    Message(Message),
    Tick,
    Dispatch,
}

async fn active<T: ServedTarget + Send + 'static>(
    target: &Shared<T>,
    session: &mut Session,
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
    mut tick: tokio::time::Interval,
    aborts: &mut Aborts,
) -> protocol::Result<()> {
    let mut pending = BTreeMap::<u64, Option<Request>>::new();
    let mut terminals = BTreeMap::<u64, TerminalRead>::new();

    let mut last_input = tokio::time::Instant::now();
    loop {
        // Keep the frame future alive over ticks and dispatch so an interrupted
        // read can never make a payload look like a subsequent frame header.
        let input = protocol::receive_active(reader, last_input);
        tokio::pin!(input);
        let message = loop {
            let event = tokio::select! {
                biased;
                _ = tick.tick() => Event::Tick,
                result = &mut input => Event::Message(result?),
                _ = std::future::ready(()), if !pending.is_empty() => Event::Dispatch,
            };
            match event {
                Event::Message(message) => break message,
                Event::Tick => pump(target, session, writer, &mut terminals, aborts).await?,
                Event::Dispatch => {
                    let Some((id, request)) = pending.pop_first() else {
                        return Err(Fault::Unexpected);
                    };
                    let reply = match request {
                        None => Reply::Error(Error::Cancelled),
                        Some(call) => target.call(move |target| target.invoke(call)).await?,
                    };
                    emit(session, writer, aborts, Message::Reply { id, reply }).await?;
                }
            }
        };
        session.incoming(&message)?;
        last_input = tokio::time::Instant::now();
        match message {
            Message::Request { id, request } => {
                pending.insert(id, Some(request));
            }
            Message::Cancel { id } => {
                if let Some(request) = pending.get_mut(&id) {
                    *request = None;
                }
            }
            Message::Ping { nonce } => {
                emit(session, writer, aborts, Message::Pong { nonce }).await?;
            }
            Message::Pong { .. } | Message::StreamCredit { .. } => {}
            Message::StreamOpen { id, .. } if session.orphaned(id) => {
                // A ticket crossed this side's abort of its control stream.
                aborts.send(session, writer, id, Error::Cancelled).await?;
            }
            Message::StreamOpen { id, binding } => {
                let terminal = match binding {
                    StreamBinding::Terminal { terminal } => Some(terminal),
                    _ => None,
                };
                let check = match &terminal {
                    None => Err(Error::CapabilityUnsupported),
                    Some(request)
                        if terminals
                            .values()
                            .any(|current| current.session == request.session) =>
                    {
                        Err(Error::Conflict)
                    }
                    Some(request) => {
                        let request = request.clone();
                        target
                            .call(move |target| target.terminal_output(request, 0))
                            .await?
                    }
                };
                match check {
                    Ok(_) => {
                        terminals.insert(id, terminal.ok_or(Fault::Unexpected)?);
                        emit(session, writer, aborts, Message::StreamReady { id }).await?;
                    }
                    Err(error) => aborts.send(session, writer, id, error).await?,
                }
            }
            Message::StreamAborted { id } => aborts.acknowledged(id),
            Message::StreamAbort { id, .. } => {
                if let Some(terminal) = terminals.remove(&id) {
                    target
                        .call(move |target| target.detach_terminal(terminal.session))
                        .await?;
                }
                emit(session, writer, aborts, Message::StreamAborted { id }).await?;
            }
            _ => return Err(Fault::Unexpected),
        }
    }
}

/// Tick the target and read every attached terminal's output in one call,
/// then write the frames.
async fn pump<T: ServedTarget + Send + 'static>(
    target: &Shared<T>,
    session: &mut Session,
    writer: &mut (impl AsyncWrite + Unpin),
    terminals: &mut BTreeMap<u64, TerminalRead>,
    aborts: &mut Aborts,
) -> protocol::Result<()> {
    let chunk = target.advertisement().limits.chunk_bytes;
    let reads: Vec<_> = terminals
        .iter()
        .map(|(&id, terminal)| (id, terminal.clone(), session.send_credit(id).min(chunk)))
        .collect();
    let outputs = target
        .call(move |target| {
            target.tick()?;
            Ok(reads
                .into_iter()
                .map(|(id, terminal, cap)| (id, target.terminal_output(terminal, cap)))
                .collect::<Vec<_>>())
        })
        .await?
        .map_err(|_: Error| Fault::Io)?;
    let mut ended = Vec::new();
    for (id, output) in outputs {
        let Some(terminal) = terminals.get_mut(&id) else {
            return Err(Fault::Unexpected);
        };
        match output {
            Ok(output) => {
                let bytes = output.data.as_slice().len() as u32;
                if bytes != 0 {
                    emit(
                        session,
                        writer,
                        aborts,
                        Message::StreamData {
                            id,
                            offset: output.offset,
                            data: output.data,
                        },
                    )
                    .await?;
                    session.consumed(id, Side::Agent, bytes)?;
                    terminal.cursor += u64::from(bytes);
                }
                if output.eof {
                    emit(session, writer, aborts, Message::StreamEnd { id }).await?;
                    ended.push(id);
                }
            }
            Err(error) => {
                aborts.send(session, writer, id, error).await?;
                ended.push(id);
            }
        }
    }
    let detached: Vec<_> = ended
        .into_iter()
        .filter_map(|id| terminals.remove(&id))
        .map(|terminal| terminal.session)
        .collect();
    if !detached.is_empty() {
        target
            .call(move |target| {
                for session in detached {
                    target.detach_terminal(session);
                }
            })
            .await?;
    }
    Ok(())
}
