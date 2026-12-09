use canaveral_agent_protocol::{
    self as protocol, Binding, Fault, Message, Session, Side, StreamBinding, IO_TIMEOUT,
};
use canaveral_capability::{
    ByteRange, Empty, Error, NetworkForward, NetworkTunnel, Operation, Reply, Request, Target,
    TerminalRead,
};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinError;

pub const TICK: Duration = Duration::from_millis(20);
const FRAME_QUEUE_DEPTH: usize = protocol::MAX_PENDING + protocol::MAX_STREAMS * 3;
const FRAME_QUEUE_STALL: Duration = Duration::from_secs(1);
const MAX_INPUT_BEFORE_DISPATCH: usize = 8;

type FinishReply<T> = Box<dyn FnOnce(&mut T, bool) -> Reply + Send>;

type RunningReply<T> = Pin<Box<dyn Future<Output = Result<FinishReply<T>, JoinError>> + Send>>;

pub struct DeferredReply<T> {
    cancelled: Arc<AtomicBool>,
    worker: RunningReply<T>,
}

impl<T: 'static> DeferredReply<T> {
    pub fn spawn(work: impl FnOnce(Arc<AtomicBool>) -> FinishReply<T> + Send + 'static) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let signal = cancelled.clone();
        let worker = Box::pin(tokio::task::spawn_blocking(move || work(signal)));
        Self { cancelled, worker }
    }
}

impl<T> Drop for DeferredReply<T> {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

pub trait ServedTarget: Target + Sized {
    fn defer(&mut self, _request: &Request) -> Option<Result<DeferredReply<Self>, Reply>> {
        None
    }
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

    // EOF must be observable while dispatch is parked on a full output queue.
    let (incoming, mut input) = mpsc::channel(FRAME_QUEUE_DEPTH);
    let (outbound, frames) = mpsc::channel(FRAME_QUEUE_DEPTH);
    let result = tokio::select! {
        biased;
        result = read_frames(&mut reader, incoming) => result,
        result = active(target, &mut session, &mut input, &outbound, tick) => result,
        result = write_frames(&mut writer, frames) => result,
    };
    target.disconnected();
    result
}

async fn read_frames(
    reader: &mut (impl AsyncRead + Unpin),
    incoming: mpsc::Sender<Message>,
) -> protocol::Result<()> {
    let mut last_input = tokio::time::Instant::now();
    loop {
        let message = protocol::receive_active(reader, last_input).await?;
        last_input = tokio::time::Instant::now();
        tokio::time::timeout(FRAME_QUEUE_STALL, incoming.send(message))
            .await
            .map_err(|_| Fault::Deadline)?
            .map_err(|_| Fault::Disconnected)?;
    }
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

enum Event<T> {
    Message(Message),
    Tick,
    Dispatch,
    Completed(Result<FinishReply<T>, JoinError>),
}

struct Running<T> {
    id: u64,
    reply: DeferredReply<T>,
}

trait Tick {
    fn next(&mut self) -> impl Future<Output = ()> + Send;
}

impl Tick for tokio::time::Interval {
    async fn next(&mut self) {
        self.tick().await;
    }
}

async fn active(
    target: &mut impl ServedTarget,
    session: &mut Session,
    incoming: &mut mpsc::Receiver<Message>,
    writer: &mpsc::Sender<Message>,
    mut tick: impl Tick,
) -> protocol::Result<()> {
    let mut pending = BTreeMap::<u64, Option<Request>>::new();
    let mut running: Option<Running<_>> = None;
    let mut terminals = BTreeMap::<u64, TerminalRead>::new();

    let mut network = target
        .advertisement()
        .limits
        .network
        .map(crate::network::Network::new);
    let mut input_while_pending = 0;
    let mut previous_tick = false;
    loop {
        let message = loop {
            let event = if running.is_none() && input_while_pending >= MAX_INPUT_BEFORE_DISPATCH {
                Event::Dispatch
            } else {
                let idle_worker = running.is_none();
                let work = async {
                    tokio::select! {
                        biased;
                        result = async {
                            match &mut running {
                                Some(work) => (&mut work.reply.worker).await,
                                None => std::future::pending().await,
                            }
                        } => Ok(Event::Completed(result)),
                        result = incoming.recv() => Ok(Event::Message(result.ok_or(Fault::Disconnected)?)),
                        _ = std::future::ready(()), if idle_worker && !pending.is_empty() => Ok(Event::Dispatch),
                    }
                };
                let timer = tick.next();
                tokio::pin!(work, timer);
                // After one tick, give ready input or dispatch a turn before
                // ticking again. When work is idle, ticks keep running.
                if previous_tick {
                    tokio::select! {
                        biased;
                        event = &mut work => event?,
                        () = &mut timer => Event::Tick,
                    }
                } else {
                    tokio::select! {
                        biased;
                        () = &mut timer => Event::Tick,
                        event = &mut work => event?,
                    }
                }
            };
            previous_tick = matches!(event, Event::Tick);
            match event {
                Event::Message(message) => break message,
                Event::Tick => {
                    target.tick().map_err(|_| Fault::Io)?;
                    pump(target, session, writer, &mut terminals).await?;
                    if let Some(network) = &mut network {
                        network.tick(session, writer).await?;
                    }
                }
                Event::Completed(completion) => {
                    let job = running.take().ok_or(Fault::Unexpected)?;
                    let finish = completion.map_err(|_| Fault::Io)?;
                    let reply = finish(target, job.reply.cancelled.load(Ordering::Acquire));
                    emit(session, writer, Message::Reply { id: job.id, reply }).await?;
                }
                Event::Dispatch => {
                    input_while_pending = 0;
                    let Some((id, request)) = pending.pop_first() else {
                        return Err(Fault::Unexpected);
                    };
                    let deferred = request.as_ref().and_then(|call| target.defer(call));
                    let reply = match deferred {
                        Some(Ok(reply)) => {
                            running = Some(Running { id, reply });
                            continue;
                        }
                        Some(Err(reply)) => reply,
                        None => request.map_or(Reply::Error(Error::Cancelled), |call| {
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
                        }),
                    };
                    emit(session, writer, Message::Reply { id, reply }).await?;
                }
            }
        };
        session.incoming(&message)?;
        if !pending.is_empty() {
            input_while_pending += 1;
        }
        match message {
            Message::Request { id, request } => {
                pending.insert(id, Some(request));
            }
            Message::Cancel { id } => {
                if let Some(work) = running.as_ref().filter(|work| work.id == id) {
                    work.reply.cancelled.store(true, Ordering::Release);
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_capability::{Advertisement, VERSION};
    use std::cell::Cell;

    struct BusyTarget<'a> {
        advertisement: Advertisement,
        ticks: &'a Cell<usize>,
        dispatch: &'a Cell<Option<usize>>,
    }

    impl Target for BusyTarget<'_> {
        fn advertisement(&self) -> &Advertisement {
            &self.advertisement
        }

        fn invoke(&mut self, _: Request) -> Reply {
            self.dispatch.set(Some(self.ticks.get()));
            Reply::from_result(Ok(Empty {}))
        }
    }

    impl ServedTarget for BusyTarget<'_> {
        fn accepts(&self, _: &Binding) -> bool {
            true
        }

        fn tick(&mut self) -> canaveral_capability::Result<()> {
            let ticks = self.ticks.get() + 1;
            self.ticks.set(ticks);
            if self.dispatch.get().is_none() {
                assert!(ticks <= 9, "a ready tick starved an ordinary request");
            }
            Ok(())
        }
    }

    struct ReadyTicks;

    impl Tick for ReadyTicks {
        async fn next(&mut self) {
            tokio::task::consume_budget().await;
        }
    }

    #[tokio::test]
    async fn saturated_ticks_and_input_dispatch_within_nine_ticks() {
        let binding: Binding = serde_json::from_value(serde_json::json!({
            "target": "00000000-0000-0000-0000-000000000001",
            "generation": 1,
            "session": "00000000-0000-0000-0000-000000000002",
        }))
        .unwrap();
        let advertisement = Advertisement {
            managed_staging: false,
            version: VERSION,
            operations: vec![Operation::FilesDelete],
            limits: Default::default(),
        };
        let mut session = Session::new(Side::Agent, binding.clone()).unwrap();
        session
            .incoming(&Message::Hello {
                versions: vec![protocol::VERSION],
                contract_versions: vec![VERSION],
                binding: binding.clone(),
            })
            .unwrap();
        session
            .outgoing(&Message::Ready {
                version: protocol::VERSION,
                binding,
                advertisement: advertisement.clone(),
            })
            .unwrap();
        let ticks = Cell::new(0);
        let dispatch = Cell::new(None);
        let mut target = BusyTarget {
            advertisement,
            ticks: &ticks,
            dispatch: &dispatch,
        };
        let (input, mut incoming) = mpsc::channel(FRAME_QUEUE_DEPTH);
        let (output, mut outgoing) = mpsc::channel(FRAME_QUEUE_DEPTH);
        input
            .try_send(Message::Request {
                id: 1,
                request: Request::new(
                    Operation::FilesDelete,
                    Some(1),
                    serde_json::json!({"path":"entry"}),
                )
                .unwrap(),
            })
            .unwrap();
        for nonce in 1..FRAME_QUEUE_DEPTH as u64 {
            input.try_send(Message::Ping { nonce }).unwrap();
        }
        let serve = active(
            &mut target,
            &mut session,
            &mut incoming,
            &output,
            ReadyTicks,
        );
        let receive = async {
            for _ in 0..=MAX_INPUT_BEFORE_DISPATCH {
                match outgoing.recv().await.unwrap() {
                    Message::Reply {
                        id: 1,
                        reply: Reply::Ok(_),
                    } => return,
                    Message::Pong { .. } => {}
                    other => panic!("unexpected frame {other:?}"),
                }
            }
            panic!("an ordinary request did not dispatch within the input bound");
        };
        tokio::select! {
            result = serve => panic!("agent exited: {result:?}"),
            () = receive => {}
        }
        assert!(matches!(dispatch.get(), Some(1..=9)));
    }
}
