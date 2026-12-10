//! The agent's side of one channel.
//!
//! # Abort-acknowledgement deadline invariant
//!
//! The channel closes with `PeerDeadline(AbortAck)` no later than the
//! documented 10 s (`Deadlines::stream_abort_ack`) after this side sends an
//! abort that the node does not acknowledge, whatever the loop is doing. The
//! deadline is taken when the session accepts the abort, before its frame is
//! written. The earliest outstanding deadline bounds the active loop's wait
//! for input and caps every frame write, including the abort's own, so
//! neither a quiet node nor one that stops reading can stretch it to the
//! 30 s frame timeout. Synchronous target calls are not preempted: one that
//! blocks delays the close until it returns, and the next wait or write then
//! fails at once.

use canaveral_agent_protocol::{
    self as protocol, Binding, DeadlineKind, Deadlines, Fault, Message, Session, Side,
    StreamBinding, IO_TIMEOUT,
};
use canaveral_capability::{ByteRange, Error, Reply, Request, Target, TerminalRead};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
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

/// Serve one caller over a driver-provided byte stream. The binding is supplied
/// by the driver, never inferred from the peer's hello. Keep the same target
/// alive across connections for reconnect; its generation must stay fixed.
pub async fn serve(
    target: &mut impl ServedTarget,
    binding: Binding,
    reader: impl AsyncRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> protocol::Result<()> {
    serve_with_tick(target, Some(binding), reader, writer, TICK).await
}

/// With a private broker, the transport's authenticated node provides the
/// connection UUID. The target still checks its own target and incarnation.
pub async fn serve_with_tick(
    target: &mut impl ServedTarget,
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
                _ = tick.tick() => target.tick().map_err(|_| Fault::Io)?,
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
    if expected
        .as_ref()
        .is_some_and(|expected| expected != binding)
        || !target.accepts(binding)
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
    emit(
        &mut session,
        &mut writer,
        &Aborts::default(),
        Message::Ready {
            version: protocol::VERSION,
            binding: binding.clone(),
            advertisement: target.advertisement().clone(),
        },
    )
    .await?;
    let result = active(target, &mut session, &mut reader, &mut writer, tick).await;
    target.disconnected();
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
#[derive(Default)]
struct Aborts(BTreeMap<u64, Instant>);

impl Aborts {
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
        self.0.insert(id, deadline);
        self.write(writer, &message).await
    }

    fn acknowledged(&mut self, id: u64) {
        self.0.remove(&id);
    }

    fn earliest(&self) -> Option<Instant> {
        self.0.values().min().copied()
    }

    /// Write one frame within the frame timeout and before the earliest
    /// outstanding abort deadline.
    async fn write(
        &self,
        writer: &mut (impl AsyncWrite + Unpin),
        message: &Message,
    ) -> protocol::Result<()> {
        let send = protocol::send(writer, message, IO_TIMEOUT);
        match self.earliest() {
            Some(at) => tokio::time::timeout_at(at, send)
                .await
                .map_err(|_| Fault::PeerDeadline(DeadlineKind::AbortAck))?,
            None => send.await,
        }
    }
}

enum Event {
    Message(Message),
    Tick,
    Dispatch,
}

async fn active(
    target: &mut impl ServedTarget,
    session: &mut Session,
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
    mut tick: tokio::time::Interval,
) -> protocol::Result<()> {
    let mut pending = BTreeMap::<u64, Option<Request>>::new();
    let mut terminals = BTreeMap::<u64, TerminalRead>::new();
    let mut aborts = Aborts::default();

    let mut last_input = tokio::time::Instant::now();
    loop {
        // Keep the frame future alive over ticks and dispatch so an interrupted
        // read can never make a payload look like a subsequent frame header.
        let input = protocol::receive_active(reader, last_input);
        tokio::pin!(input);
        let message = loop {
            let event = tokio::select! {
                biased;
                () = until(aborts.earliest()) => {
                    return Err(Fault::PeerDeadline(DeadlineKind::AbortAck));
                }
                _ = tick.tick() => Event::Tick,
                result = &mut input => Event::Message(result?),
                _ = std::future::ready(()), if !pending.is_empty() => Event::Dispatch,
            };
            match event {
                Event::Message(message) => break message,
                Event::Tick => {
                    target.tick().map_err(|_| Fault::Io)?;
                    pump(target, session, writer, &mut terminals, &mut aborts).await?;
                }
                Event::Dispatch => {
                    let Some((id, request)) = pending.pop_first() else {
                        return Err(Fault::Unexpected);
                    };
                    let reply =
                        request.map_or(Reply::Error(Error::Cancelled), |call| target.invoke(call));
                    emit(session, writer, &aborts, Message::Reply { id, reply }).await?;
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
                emit(session, writer, &aborts, Message::Pong { nonce }).await?;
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
                let check =
                    terminal
                        .as_ref()
                        .map_or(Err(Error::CapabilityUnsupported), |request| {
                            if terminals
                                .values()
                                .any(|current| current.session == request.session)
                            {
                                Err(Error::Conflict)
                            } else {
                                target.terminal_output(request.clone(), 0)
                            }
                        });
                match check {
                    Ok(_) => {
                        terminals.insert(id, terminal.ok_or(Fault::Unexpected)?);
                        emit(session, writer, &aborts, Message::StreamReady { id }).await?;
                    }
                    Err(error) => aborts.send(session, writer, id, error).await?,
                }
            }
            Message::StreamAborted { id } => aborts.acknowledged(id),
            Message::StreamAbort { id, .. } => {
                if let Some(terminal) = terminals.remove(&id) {
                    target.detach_terminal(terminal.session);
                }
                emit(session, writer, &aborts, Message::StreamAborted { id }).await?;
            }
            _ => return Err(Fault::Unexpected),
        }
    }
}

async fn pump(
    target: &mut impl ServedTarget,
    session: &mut Session,
    writer: &mut (impl AsyncWrite + Unpin),
    terminals: &mut BTreeMap<u64, TerminalRead>,
    aborts: &mut Aborts,
) -> protocol::Result<()> {
    let mut ended = Vec::new();
    let chunk = target.advertisement().limits.chunk_bytes;
    for (&id, terminal) in terminals.iter_mut() {
        let cap = session.send_credit(id).min(chunk);

        match target.terminal_output(terminal.clone(), cap) {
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
    for id in ended {
        if let Some(terminal) = terminals.remove(&id) {
            target.detach_terminal(terminal.session);
        }
    }
    Ok(())
}
