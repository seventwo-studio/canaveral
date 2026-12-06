use canaveral_agent_protocol::{
    self as protocol, Binding, Fault, Message, Session, Side, StreamBinding, IO_TIMEOUT,
};
use canaveral_capability::{
    ByteRange, Empty, Error, NetworkForward, NetworkTunnel, Operation, Reply, Request, Target,
    TerminalRead,
};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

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
    let ready = Message::Ready {
        version: protocol::VERSION,
        binding: binding.clone(),
        advertisement: target.advertisement().clone(),
    };
    session.outgoing(&ready)?;
    protocol::send(&mut writer, &ready, IO_TIMEOUT).await?;

    // Keep reading while sending a frame. Both peers can have bytes to send
    // when the transport buffer is smaller than one encoded data frame.
    let (outbound, frames) = mpsc::channel(protocol::MAX_PENDING + protocol::MAX_STREAMS * 3);
    let result = tokio::select! {
        result = active(target, &mut session, &mut reader, &outbound, tick) => result,
        result = write_frames(&mut writer, frames) => result,
    };
    target.disconnected();
    result
}

async fn write_frames(
    writer: &mut (impl AsyncWrite + Unpin),
    mut frames: mpsc::Receiver<Message>,
) -> protocol::Result<()> {
    while let Some(message) = frames.recv().await {
        protocol::send(writer, &message, IO_TIMEOUT).await?;
    }
    Ok(())
}

pub(crate) async fn emit(
    session: &mut Session,
    writer: &mpsc::Sender<Message>,
    message: Message,
) -> protocol::Result<()> {
    session.outgoing(&message)?;
    writer.send(message).await.map_err(|_| Fault::Disconnected)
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
    writer: &mpsc::Sender<Message>,
    mut tick: tokio::time::Interval,
) -> protocol::Result<()> {
    let mut pending = BTreeMap::<u64, Option<Request>>::new();
    let mut terminals = BTreeMap::<u64, TerminalRead>::new();

    let mut network = target
        .advertisement()
        .limits
        .network
        .map(crate::network::Network::new);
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
                Event::Tick => {
                    target.tick().map_err(|_| Fault::Io)?;
                    pump(target, session, writer, &mut terminals).await?;
                    if let Some(network) = &mut network {
                        network.tick(session, writer).await?;
                    }
                }
                Event::Dispatch => {
                    let Some((id, request)) = pending.pop_first() else {
                        return Err(Fault::Unexpected);
                    };
                    let reply = request.map_or(Reply::Error(Error::Cancelled), |call| {
                        if matches!(
                            call.operation,
                            Operation::NetworkTunnel | Operation::NetworkForward
                        ) && network.is_some()
                        {
                            if target.advertisement().supports(call.operation) {
                                Reply::from_result(network_intent(&call))
                            } else {
                                Reply::Error(Error::CapabilityUnsupported)
                            }
                        } else {
                            target.invoke(call)
                        }
                    });
                    emit(session, writer, Message::Reply { id, reply }).await?;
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
            Message::Ping { nonce } => emit(session, writer, Message::Pong { nonce }).await?,
            Message::Pong { .. } | Message::StreamCredit { .. } => {}
            message @ Message::StreamOpen {
                binding:
                    StreamBinding::Tunnel { .. }
                    | StreamBinding::ForwardControl { .. }
                    | StreamBinding::ForwardConnection { .. },
                ..
            } => {
                let Some(network) = &mut network else {
                    return Err(Fault::Unexpected);
                };
                network.message(message, session, writer).await?;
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
                        emit(session, writer, Message::StreamReady { id }).await?;
                    }
                    Err(error) => emit(session, writer, Message::StreamAbort { id, error }).await?,
                }
            }
            message @ (Message::StreamAborted { .. }
            | Message::StreamData { .. }
            | Message::StreamEnd { .. }
            | Message::StreamEventReject { .. }) => {
                if let Some(network) = &mut network {
                    network.message(message, session, writer).await?;
                } else if !matches!(message, Message::StreamAborted { .. }) {
                    return Err(Fault::Unexpected);
                }
            }
            Message::StreamAbort { id, .. } => {
                if let Some(network) = &mut network {
                    network
                        .close(id, true, Error::Cancelled, session, writer)
                        .await?;
                }
                if let Some(terminal) = terminals.remove(&id) {
                    target.detach_terminal(terminal.session);
                }
                emit(session, writer, Message::StreamAborted { id }).await?;
            }
            _ => return Err(Fault::Unexpected),
        }
    }
}

fn network_intent(call: &Request) -> canaveral_capability::Result<Empty> {
    let (port, id) = match call.operation {
        Operation::NetworkTunnel => {
            let args = call.args::<NetworkTunnel>()?;
            (args.port, args.stream)
        }
        Operation::NetworkForward => {
            let args = call.args::<NetworkForward>()?;
            (args.port, args.control)
        }
        _ => return Err(Error::CapabilityUnsupported),
    };
    if call.mutation.is_some() || port == 0 || id == 0 {
        return Err(Error::InvalidRequest);
    }
    Ok(Empty {})
}

async fn pump(
    target: &mut impl ServedTarget,
    session: &mut Session,
    writer: &mpsc::Sender<Message>,
    terminals: &mut BTreeMap<u64, TerminalRead>,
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
                    emit(session, writer, Message::StreamEnd { id }).await?;
                    ended.push(id);
                }
            }
            Err(error) => {
                emit(session, writer, Message::StreamAbort { id, error }).await?;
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
