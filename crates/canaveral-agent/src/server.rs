//! The agent's side of one channel.
//!
//! # Abort-acknowledgement deadline contract
//!
//! When this side sends an abort that the node does not acknowledge within
//! the documented 10 s (`Deadlines::stream_abort_ack`), the agent
//! guarantees:
//!
//! 1. Every individual write system call on the transport is immediately
//!    preceded by a deadline check, with nothing between the check and the
//!    call but the call itself: no await point, no lock and no allocation.
//!    A call interrupted by a signal (`EINTR`) is retried only after a
//!    fresh check. The agent makes no flush call, because no transport it
//!    accepts buffers. After the deadline the agent therefore begins at
//!    most one further write call per channel, namely one whose check
//!    passed before the deadline; that call is non-blocking and writes at
//!    most [`MAX_WRITE_BYTES`] (4096) bytes.
//! 2. No new frame is started after the deadline, and a frame in progress
//!    is cut short.
//! 3. The channel is closed with `PeerDeadline(AbortAck)` no later than
//!    10 s after the unacknowledged abort plus the scheduling delay of the
//!    agent process. The node must treat the channel as failed at its own
//!    deadline and must not rely on the agent's silence as the only signal.
//!    It can receive a frame that was cut short.
//! 4. This holds on transports whose writes are cancel-safe and
//!    non-blocking. The sealed [`Transport`] trait carries that
//!    requirement: [`serve`] accepts only the transports this crate ships.
//!
//! No user-space program can make a clock check atomic with a system call:
//! a thread descheduled between a passing check and its call still makes
//! that call after the deadline. That is the one bounded call in (1).
//!
//! How the agent keeps it:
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
//! - Every frame is encoded first, then the earliest deadline is checked,
//!   then the bytes are written in calls through the transport's checked
//!   write ([`crate::transport::checked`]), each handed at most
//!   [`MAX_WRITE_BYTES`]. The whole write is also cut off at the deadline.
//! - The transport is released before disconnect cleanup runs. That
//!   cleanup is itself a target call, so it waits for a call still running
//!   on the blocking thread, after the channel has closed.
//!
//! # Work after close
//!
//! A guard owns the transport for the whole of [`serve_with_tick`] and
//! closes the channel on every exit: return, error, cancellation of the
//! `serve` future and panic. Closing sets the channel's closed marker, then
//! releases the transport, then schedules `disconnected` on the blocking
//! pool; on a return `serve` waits for it. Every call checks the marker
//! after it has acquired the target and does not start once it is set, so
//! a call queued behind a running one never runs after close. A call
//! already running when the channel closes may complete; a mutation's
//! reply then stays in its receipt for a retry, and `disconnected` runs
//! after it returns. `disconnected` runs exactly once per `serve` call,
//! also when the handshake fails, and no call of that channel starts after
//! it.
//!
//! `disconnected` is not lost when it cannot be scheduled. Outside a Tokio
//! runtime it runs inline. When the runtime is shutting down, the blocking
//! pool drops the job without running it, or drains it unrun from its
//! queue; dropping the job runs `disconnected` on the thread that drops
//! it, still after any running call. It is skipped only if the process
//! exits before that thread gets there, for example right after
//! `Runtime::shutdown_background`; the executable runs `Agent::shutdown`
//! itself after that.
//!
//! # A target call that panicked
//!
//! The panic is reported as a failed call: the channel that made the call
//! closes with `Fault::Io`, and no further call of that channel starts.
//! The target's lock stays poisoned, so every later call through any
//! channel fails the same way and closes its channel, and the broker's own
//! tick ends the broker. The target then receives only `disconnected`,
//! once for each channel that was open or opens later, and what its owner
//! does through [`Shared::lock`], such as `Agent::shutdown`. Both see the
//! target as the panic left it, so a target must keep its cleanup state
//! usable when a call stops part way.
//!
//! What still runs synchronously on the connection task is in-memory
//! session bookkeeping and the JSON encoding and decoding of one frame of
//! at most 128 KiB. No target code and no file or process system call runs
//! there. The Network relay's loopback TCP sockets are non-blocking and
//! driven by the reactor; they never block that task.
//!
//! # Input while the agent writes or waits
//!
//! Frames are read by their own branch of the connection task into a queue
//! of [`FRAME_QUEUE_DEPTH`] frames, so the node's EOF is observed while
//! the request loop waits on a write or a target call. A queue that stays
//! full for [`FRAME_QUEUE_STALL`] closes the channel. The request loop
//! takes at most [`MAX_INPUT_BEFORE_DISPATCH`] input frames while a request
//! is pending before it dispatches one, and after a tick it gives ready
//! input or dispatch a turn before ticking again.

pub use crate::transport::{Transport, MAX_WRITE_BYTES};
use canaveral_agent_protocol::{
    self as protocol, Binding, DeadlineKind, Deadlines, Fault, Message, Session, Side,
    StreamBinding, IO_TIMEOUT,
};
use canaveral_capability::{
    Advertisement, ByteRange, Empty, Error, NetworkForward, NetworkTunnel, Operation, Reply,
    Request, Target, TerminalRead,
};
use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinError;
use tokio::time::Instant;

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

    /// A tick outside any channel: the broker's, between channels.
    #[cfg(unix)]
    pub(crate) async fn tick(&self) -> protocol::Result<()> {
        self.run(None, |target| target.tick())
            .await?
            .map_err(|_| Fault::Io)
    }

    /// Run `work` on a blocking thread once it holds the target, unless
    /// `closed` is set by then. Dropping the returned future leaves the
    /// call running, or queued for the target, and discards its result.
    async fn run<R: Send + 'static>(
        &self,
        closed: Option<Arc<AtomicBool>>,
        work: impl FnOnce(&mut T) -> R + Send + 'static,
    ) -> protocol::Result<R> {
        let target = Arc::clone(&self.target);
        tokio::task::spawn_blocking(move || {
            // A call that panicked may have left the target inconsistent;
            // the channel closes instead of serving it.
            let mut target = target.lock().map_err(|_| Fault::Io)?;
            // Checked while holding the target: a call that sees the marker
            // clear runs to completion before `disconnected` can start.
            if closed.is_some_and(|closed| closed.load(Ordering::SeqCst)) {
                return Err(Fault::Disconnected);
            }
            Ok(work(&mut target))
        })
        .await
        .map_err(|_| Fault::Io)?
    }
}

/// One channel's access to the target. Calls of a closed channel never
/// start.
struct Channel<'a, T> {
    shared: &'a Shared<T>,
    closed: Arc<AtomicBool>,
}

impl<T: ServedTarget + Send + 'static> Channel<'_, T> {
    fn advertisement(&self) -> &Advertisement {
        self.shared.advertisement()
    }

    async fn call<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut T) -> R + Send + 'static,
    ) -> protocol::Result<R> {
        self.shared.run(Some(Arc::clone(&self.closed)), work).await
    }

    async fn tick(&self) -> protocol::Result<()> {
        self.call(|target| target.tick())
            .await?
            .map_err(|_| Fault::Io)
    }
}

/// Owns a channel's transport and closes the channel on every exit of
/// `serve`: return, error, cancellation and panic.
struct Open<T: ServedTarget + Send + 'static, X> {
    target: Arc<Mutex<T>>,
    closed: Arc<AtomicBool>,
    transport: Option<X>,
    scheduled: bool,
}

impl<T: ServedTarget + Send + 'static, X> Open<T, X> {
    /// Set the closed marker, so no queued or later call of this channel
    /// starts, release the transport, then schedule `disconnected` once, to
    /// run after any call that is already running. Later calls do nothing.
    fn close(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        if std::mem::replace(&mut self.scheduled, true) {
            return None;
        }
        self.closed.store(true, Ordering::SeqCst);
        drop(self.transport.take());
        let disconnect = Disconnect(Some(Arc::clone(&self.target)));
        match tokio::runtime::Handle::try_current() {
            // A pool that is shutting down drops the job unrun; dropping
            // `disconnect` then runs it on the dropping thread.
            Ok(runtime) => Some(runtime.spawn_blocking(move || disconnect.run())),
            Err(_) => {
                disconnect.run();
                None
            }
        }
    }

    /// Close on return and wait for `disconnected`.
    async fn finish(mut self) -> protocol::Result<()> {
        match self.close() {
            Some(cleanup) => cleanup.await.map_err(|_| Fault::Io),
            None => Ok(()),
        }
    }
}

impl<T: ServedTarget + Send + 'static, X> Drop for Open<T, X> {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// Runs `disconnected` once: when run, or else when dropped. It takes the
/// target as a panicked call left it, so cleanup still runs.
struct Disconnect<T: ServedTarget>(Option<Arc<Mutex<T>>>);

impl<T: ServedTarget> Disconnect<T> {
    fn run(mut self) {
        self.now();
    }

    fn now(&mut self) {
        if let Some(target) = self.0.take() {
            target
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .disconnected();
        }
    }
}

impl<T: ServedTarget> Drop for Disconnect<T> {
    fn drop(&mut self) {
        self.now();
    }
}

/// Serve one caller over a driver-provided byte stream. The binding is supplied
/// by the driver, never inferred from the peer's hello. Keep the same target
/// alive across connections for reconnect; its generation must stay fixed.
///
/// The writer must be a [`Transport`]: one of the non-blocking, cancel-safe
/// transports this crate ships, on which the abort-acknowledgement contract
/// holds. Dropping the returned future closes the channel as a return does,
/// and `disconnected` still runs once.
pub async fn serve<T: ServedTarget + Send + 'static>(
    target: &Shared<T>,
    binding: Binding,
    reader: impl AsyncRead + Unpin,
    writer: impl Transport,
) -> protocol::Result<()> {
    serve_with_tick(target, Some(binding), reader, writer, TICK).await
}

/// With a private broker, the transport's authenticated node provides the
/// connection UUID. The target still checks its own target and incarnation.
pub async fn serve_with_tick<T: ServedTarget + Send + 'static>(
    shared: &Shared<T>,
    expected: Option<Binding>,
    reader: impl AsyncRead + Unpin,
    writer: impl Transport,
    interval: Duration,
) -> protocol::Result<()> {
    let mut open = Open {
        target: Arc::clone(&shared.target),
        closed: Arc::new(AtomicBool::new(false)),
        transport: Some((reader, writer)),
        scheduled: false,
    };
    let channel = Channel {
        shared,
        closed: Arc::clone(&open.closed),
    };
    let result = match open.transport.as_mut() {
        Some((reader, writer)) => session(&channel, expected, reader, writer, interval).await,
        None => Err(Fault::Unexpected),
    };
    // Mark the channel closed, then release the transport: the node sees
    // the channel close even while a target call is still running.
    let cleaned = open.finish().await;
    result.and(cleaned)
}

async fn session<T: ServedTarget + Send + 'static>(
    target: &Channel<'_, T>,
    expected: Option<Binding>,
    mut reader: &mut (impl AsyncRead + Unpin),
    writer: &mut impl Transport,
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
        writer,
        &aborts,
        Message::Ready {
            version: protocol::VERSION,
            binding: binding.clone(),
            advertisement: target.advertisement().clone(),
        },
    )
    .await?;
    let watchdog = aborts.watchdog();
    // EOF must be observable while the request loop waits on a write or a
    // target call.
    let (incoming, mut input) = mpsc::channel(FRAME_QUEUE_DEPTH);
    let mut out = Out {
        writer,
        aborts: &mut aborts,
    };
    tokio::select! {
        biased;
        () = watchdog.expired() => Err(Fault::PeerDeadline(DeadlineKind::AbortAck)),
        result = read_frames(reader, incoming) => result,
        result = active(target, &mut session, &mut input, &mut out, tick) => result,
    }
}

async fn read_frames(
    reader: &mut (impl AsyncRead + Unpin),
    incoming: mpsc::Sender<Message>,
) -> protocol::Result<()> {
    let mut last_input = Instant::now();
    loop {
        let message = protocol::receive_active(reader, last_input).await?;
        last_input = Instant::now();
        tokio::time::timeout(FRAME_QUEUE_STALL, incoming.send(message))
            .await
            .map_err(|_| Fault::Deadline)?
            .map_err(|_| Fault::Disconnected)?;
    }
}

/// Where the request loop and the Network relay send frames.
pub(crate) trait Frames {
    /// Send a frame other than `StreamAbort`.
    fn emit(
        &mut self,
        session: &mut Session,
        message: Message,
    ) -> impl Future<Output = protocol::Result<()>>;

    /// Send `StreamAbort`, which the node must acknowledge in time.
    fn abort(
        &mut self,
        session: &mut Session,
        id: u64,
        error: Error,
    ) -> impl Future<Output = protocol::Result<()>>;

    /// The node acknowledged this side's abort.
    fn acknowledged(&mut self, id: u64) -> protocol::Result<()>;
}

/// The channel's checked writer with its abort deadlines.
struct Out<'a, W> {
    writer: &'a mut W,
    aborts: &'a mut Aborts,
}

impl<W: Transport> Frames for Out<'_, W> {
    async fn emit(&mut self, session: &mut Session, message: Message) -> protocol::Result<()> {
        emit(session, self.writer, self.aborts, message).await
    }

    async fn abort(
        &mut self,
        session: &mut Session,
        id: u64,
        error: Error,
    ) -> protocol::Result<()> {
        self.aborts.send(session, self.writer, id, error).await
    }

    fn acknowledged(&mut self, id: u64) -> protocol::Result<()> {
        self.aborts.acknowledged(id)
    }
}

async fn emit(
    session: &mut Session,
    writer: &mut impl Transport,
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
        writer: &mut impl Transport,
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

    fn acknowledged(&mut self, id: u64) -> protocol::Result<()> {
        // The watchdog may have polled just before the deadline. Reject
        // expiry before removing any pending deadline, even when this
        // acknowledgement is for a different stream.
        if self.earliest().is_some_and(|at| Instant::now() >= at) {
            return Err(Fault::PeerDeadline(DeadlineKind::AbortAck));
        }
        self.pending.remove(&id);
        self.publish();
        Ok(())
    }

    fn earliest(&self) -> Option<Instant> {
        self.pending.values().min().copied()
    }

    /// Write one frame within the frame timeout and before the earliest
    /// outstanding abort deadline. The frame is encoded first, then the
    /// deadline is checked, then the bytes are written by
    /// [`write_frame`], whose every write call is immediately preceded by
    /// the same check and is handed at most [`MAX_WRITE_BYTES`]. The whole
    /// write is also cut off at the deadline, so a frame can end short; the
    /// channel then closes. The checks come before the timer because a
    /// timeout polls its future first and a ready writer would otherwise
    /// still send.
    async fn write(&self, writer: &mut impl Transport, message: &Message) -> protocol::Result<()> {
        let frame = protocol::encode(message)?;
        let deadline = self.earliest();
        let expired = || Fault::PeerDeadline(DeadlineKind::AbortAck);
        if deadline.is_some_and(|at| Instant::now() >= at) {
            return Err(expired());
        }
        let budget = Instant::now() + IO_TIMEOUT;
        let cutoff = deadline.map_or(budget, |at| at.min(budget));
        let refused = AtomicBool::new(false);
        let mut check = || {
            if deadline.is_some_and(|at| Instant::now() >= at) {
                refused.store(true, Ordering::Relaxed);
                return Err(io::ErrorKind::TimedOut.into());
            }
            Ok(())
        };
        let written =
            tokio::time::timeout_at(cutoff, write_frame(writer, &frame, &mut check)).await;
        match written {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) if refused.load(Ordering::Relaxed) => Err(expired()),
            Ok(Err(_)) => Err(Fault::Io),
            Err(_) if deadline.is_some_and(|at| at <= budget) => Err(expired()),
            Err(_) => Err(Fault::Deadline),
        }
    }
}

/// Write `frame` in write calls of at most [`MAX_WRITE_BYTES`], each
/// immediately preceded by `check`, which refuses at or after the abort
/// deadline. No flush follows: a [`Transport`] does not buffer.
async fn write_frame(
    writer: &mut impl Transport,
    frame: &[u8],
    check: &mut (impl FnMut() -> io::Result<()> + Send),
) -> io::Result<()> {
    let mut written = 0;
    while written < frame.len() {
        let rest = &frame[written..frame.len().min(written + MAX_WRITE_BYTES)];
        let bytes = std::future::poll_fn(|cx| writer.poll_write_checked(cx, rest, check)).await?;
        if bytes == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        written += bytes;
    }
    Ok(())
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

async fn active<T: ServedTarget + Send + 'static>(
    target: &Channel<'_, T>,
    session: &mut Session,
    incoming: &mut mpsc::Receiver<Message>,
    out: &mut Out<'_, impl Transport>,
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
                    pump(target, session, out, &mut terminals).await?;
                    if let Some(network) = &mut network {
                        network.tick(session, out).await?;
                    }
                }
                Event::Completed(completion) => {
                    let job = running.take().ok_or(Fault::Unexpected)?;
                    let finish = completion.map_err(|_| Fault::Io)?;
                    let cancelled = job.reply.cancelled.load(Ordering::Acquire);
                    let reply = target.call(move |target| finish(target, cancelled)).await?;
                    out.emit(session, Message::Reply { id: job.id, reply })
                        .await?;
                }
                Event::Dispatch => {
                    input_while_pending = 0;
                    let Some((id, request)) = pending.pop_first() else {
                        return Err(Fault::Unexpected);
                    };
                    let reply = match request {
                        None => Reply::Error(Error::Cancelled),
                        Some(call)
                            if network.is_some()
                                && matches!(
                                    call.operation,
                                    Operation::NetworkTunnel | Operation::NetworkForward
                                ) =>
                        {
                            if target.advertisement().supports(call.operation) {
                                Reply::from_result(network_intent(&call))
                            } else {
                                Reply::Error(Error::CapabilityUnsupported)
                            }
                        }
                        Some(call) => {
                            match target
                                .call(move |target| {
                                    target
                                        .defer(&call)
                                        .unwrap_or_else(|| Err(target.invoke(call)))
                                })
                                .await?
                            {
                                Ok(reply) => {
                                    running = Some(Running { id, reply });
                                    continue;
                                }
                                Err(reply) => reply,
                            }
                        }
                    };
                    out.emit(session, Message::Reply { id, reply }).await?;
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
            Message::Ping { nonce } => out.emit(session, Message::Pong { nonce }).await?,
            Message::Pong { .. } | Message::StreamCredit { .. } => {}
            Message::StreamOpen { id, .. } if session.orphaned(id) => {
                // A ticket crossed this side's abort of its control stream.
                out.abort(session, id, Error::Cancelled).await?;
            }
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
                network.message(message, session, out).await?;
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
                        out.emit(session, Message::StreamReady { id }).await?;
                    }
                    Err(error) => out.abort(session, id, error).await?,
                }
            }
            Message::StreamAborted { id } => out.acknowledged(id)?,
            message @ (Message::StreamData { .. }
            | Message::StreamEnd { .. }
            | Message::StreamEventReject { .. }) => {
                let Some(network) = &mut network else {
                    return Err(Fault::Unexpected);
                };
                network.message(message, session, out).await?;
            }
            Message::StreamAbort { id, .. } => {
                if let Some(network) = &mut network {
                    network
                        .close(id, true, Error::Cancelled, session, out)
                        .await?;
                }
                if let Some(terminal) = terminals.remove(&id) {
                    target
                        .call(move |target| target.detach_terminal(terminal.session))
                        .await?;
                }
                out.emit(session, Message::StreamAborted { id }).await?;
            }
            _ => return Err(Fault::Unexpected),
        }
    }
}

/// Check a Network request before the node opens its stream. The relay
/// itself starts when the stream opens.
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

/// Tick the target and read every attached terminal's output in one call,
/// then write the frames.
async fn pump<T: ServedTarget + Send + 'static>(
    target: &Channel<'_, T>,
    session: &mut Session,
    out: &mut Out<'_, impl Transport>,
    terminals: &mut BTreeMap<u64, TerminalRead>,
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
                    out.emit(
                        session,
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
                    out.emit(session, Message::StreamEnd { id }).await?;
                    ended.push(id);
                }
            }
            Err(error) => {
                out.abort(session, id, error).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;
    use std::task::{Context, Poll};

    /// What a recording transport has seen.
    #[derive(Default)]
    struct Seen {
        /// Write calls it still accepts before it reports pending.
        ready: usize,
        /// The most bytes one call accepts.
        accept: usize,
        /// The length of the slice handed to each call that was made.
        calls: Vec<usize>,
        /// Checks that refused, so no call was made.
        refused: usize,
    }

    /// A transport that checks first, as the shipped ones do, then records
    /// the call. It reports pending, before checking, once it has accepted
    /// its ready calls.
    #[derive(Clone, Default)]
    struct Recorder(Rc<std::cell::RefCell<Seen>>);

    impl Recorder {
        fn new(ready: usize, accept: usize) -> Self {
            Self(Rc::new(std::cell::RefCell::new(Seen {
                ready,
                accept,
                ..Seen::default()
            })))
        }
    }

    impl crate::transport::sealed::Sealed for Recorder {
        fn poll_write_checked(
            &mut self,
            _cx: &mut Context<'_>,
            data: &[u8],
            check: &mut dyn FnMut() -> io::Result<()>,
        ) -> Poll<io::Result<usize>> {
            let mut seen = self.0.borrow_mut();
            if seen.ready == 0 {
                return Poll::Pending;
            }
            if let Err(error) = check() {
                seen.refused += 1;
                return Poll::Ready(Err(error));
            }
            seen.ready -= 1;
            seen.calls.push(data.len());
            Poll::Ready(Ok(data.len().min(seen.accept)))
        }
    }

    /// Poll `future` once and report whether it finished.
    async fn poll_once<F: std::future::Future + Unpin>(future: &mut F) -> Poll<F::Output> {
        std::future::poll_fn(|cx| Poll::Ready(std::pin::Pin::new(&mut *future).poll(cx))).await
    }

    #[tokio::test(start_paused = true)]
    async fn acknowledgements_at_the_deadline_cannot_clear_expiry() {
        let mut aborts = Aborts::default();
        let cutoff = Instant::now() + Duration::from_secs(1);
        aborts.pending.insert(1, cutoff);
        aborts.pending.insert(2, cutoff);
        aborts.pending.insert(3, cutoff + Duration::from_secs(1));
        aborts.publish();

        aborts.acknowledged(1).unwrap();
        assert!(!aborts.pending.contains_key(&1));
        tokio::time::advance(Duration::from_secs(1)).await;

        for id in [3, 2] {
            assert!(matches!(
                aborts.acknowledged(id),
                Err(Fault::PeerDeadline(DeadlineKind::AbortAck))
            ));
            assert!(aborts.pending.contains_key(&id));
            assert_eq!(aborts.earliest(), Some(cutoff));
            assert_eq!(*aborts.earliest.borrow(), Some(cutoff));
        }
    }

    /// A frame in progress is cut short at the deadline: the write call
    /// after it is checked and refused, and no call is made.
    #[tokio::test(start_paused = true)]
    async fn every_write_call_checks_the_deadline() {
        let mut aborts = Aborts::default();
        aborts
            .pending
            .insert(1, Instant::now() + Duration::from_millis(10));
        let recorder = Recorder::new(3, 1);
        let mut transport = recorder.clone();
        let message = Message::Pong { nonce: 1 };
        let mut write = Box::pin(aborts.write(&mut transport, &message));
        assert!(poll_once(&mut write).await.is_pending());
        assert_eq!(recorder.0.borrow().calls.len(), 3);
        tokio::time::advance(Duration::from_millis(10)).await;
        // The transport is ready again, so only the check stops the write.
        recorder.0.borrow_mut().ready = usize::MAX;
        assert_eq!(
            poll_once(&mut write).await,
            Poll::Ready(Err(Fault::PeerDeadline(DeadlineKind::AbortAck)))
        );
        drop(write);
        let seen = recorder.0.borrow();
        assert_eq!((seen.calls.len(), seen.refused), (3, 1));
    }

    /// A frame is encoded before the deadline is checked, and a frame whose
    /// deadline has passed writes nothing.
    #[tokio::test(start_paused = true)]
    async fn an_expired_frame_writes_nothing() {
        let mut aborts = Aborts::default();
        aborts.pending.insert(1, Instant::now());
        let recorder = Recorder::new(usize::MAX, usize::MAX);
        let mut transport = recorder.clone();
        assert_eq!(
            aborts
                .write(&mut transport, &Message::Pong { nonce: 1 })
                .await,
            Err(Fault::PeerDeadline(DeadlineKind::AbortAck))
        );
        assert!(recorder.0.borrow().calls.is_empty());
        let source = include_str!("server.rs");
        let write = &source[source.find("    async fn write(").unwrap()..];
        let encode = write.find("protocol::encode(message)").unwrap();
        let check = write.find("Instant::now() >= at").unwrap();
        let send = write.find("write_frame(writer, &frame").unwrap();
        assert!(encode < check && check < send, "encode, check, then write");
    }

    /// No write call is handed more than `MAX_WRITE_BYTES`, so a frame
    /// with a full data chunk goes out in bounded calls.
    #[tokio::test(start_paused = true)]
    async fn write_calls_are_capped() {
        let mut aborts = Aborts::default();
        aborts
            .pending
            .insert(1, Instant::now() + Duration::from_secs(10));
        let recorder = Recorder::new(usize::MAX, usize::MAX);
        let mut transport = recorder.clone();
        let message = Message::StreamData {
            id: 1,
            offset: 0,
            data: canaveral_capability::Bytes::new(vec![7; canaveral_capability::CHUNK_BYTES])
                .unwrap(),
        };
        let frame = protocol::encode(&message).unwrap();
        aborts.write(&mut transport, &message).await.unwrap();
        let seen = recorder.0.borrow();
        assert!(seen.calls.iter().all(|&bytes| bytes <= MAX_WRITE_BYTES));
        assert_eq!(seen.calls.iter().sum::<usize>(), frame.len());
        assert!(seen.calls.len() > frame.len() / MAX_WRITE_BYTES);
    }

    /// A target whose `disconnected` is counted.
    struct Counted {
        advertisement: Advertisement,
        disconnected: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Target for Counted {
        fn advertisement(&self) -> &Advertisement {
            &self.advertisement
        }

        fn invoke(&mut self, _request: Request) -> Reply {
            Reply::Error(Error::Io)
        }
    }

    impl ServedTarget for Counted {
        fn accepts(&self, _binding: &Binding) -> bool {
            true
        }

        fn disconnected(&mut self) {
            self.disconnected.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn counted(count: &Arc<std::sync::atomic::AtomicUsize>) -> Arc<Mutex<Counted>> {
        Arc::new(Mutex::new(Counted {
            advertisement: Advertisement {
                managed_staging: false,
                version: canaveral_capability::VERSION,
                operations: Vec::new(),
                limits: Default::default(),
            },
            disconnected: Arc::clone(count),
        }))
    }

    fn open(target: &Arc<Mutex<Counted>>) -> Open<Counted, ()> {
        Open {
            target: Arc::clone(target),
            closed: Arc::new(AtomicBool::new(false)),
            transport: Some(()),
            scheduled: false,
        }
    }

    /// Counts ticks and records the tick at which a request dispatched.
    struct BusyTarget {
        advertisement: Advertisement,
        ticks: Arc<std::sync::atomic::AtomicUsize>,
        dispatch: Arc<Mutex<Option<usize>>>,
    }

    impl Target for BusyTarget {
        fn advertisement(&self) -> &Advertisement {
            &self.advertisement
        }

        fn invoke(&mut self, _: Request) -> Reply {
            *self.dispatch.lock().unwrap() = Some(self.ticks.load(Ordering::SeqCst));
            Reply::from_result(Ok(Empty {}))
        }
    }

    impl ServedTarget for BusyTarget {
        fn accepts(&self, _: &Binding) -> bool {
            true
        }

        fn tick(&mut self) -> canaveral_capability::Result<()> {
            let ticks = self.ticks.fetch_add(1, Ordering::SeqCst) + 1;
            if self.dispatch.lock().unwrap().is_none() {
                assert!(ticks <= 9, "a ready tick starved an ordinary request");
            }
            Ok(())
        }
    }

    /// A tick that is always ready.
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
            version: canaveral_capability::VERSION,
            operations: vec![Operation::FilesDelete],
            limits: Default::default(),
        };
        let mut session = Session::new(Side::Agent, binding.clone()).unwrap();
        session
            .incoming(&Message::Hello {
                versions: vec![protocol::VERSION],
                contract_versions: vec![canaveral_capability::VERSION],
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
        let dispatch = Arc::new(Mutex::new(None));
        let shared = Shared::new(BusyTarget {
            advertisement,
            ticks: Arc::default(),
            dispatch: Arc::clone(&dispatch),
        });
        let channel = Channel {
            shared: &shared,
            closed: Arc::new(AtomicBool::new(false)),
        };
        let (input, mut incoming) = mpsc::channel(FRAME_QUEUE_DEPTH);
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
        let (mut writer, mut reader) = tokio::io::duplex(1 << 20);
        let mut aborts = Aborts::default();
        let mut out = Out {
            writer: &mut writer,
            aborts: &mut aborts,
        };
        let serve = active(&channel, &mut session, &mut incoming, &mut out, ReadyTicks);
        let receive = async {
            for _ in 0..=MAX_INPUT_BEFORE_DISPATCH {
                match protocol::receive(&mut reader, IO_TIMEOUT).await.unwrap() {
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
        assert!(matches!(*dispatch.lock().unwrap(), Some(1..=9)));
    }

    /// `disconnected` is not lost when it cannot be scheduled: outside a
    /// runtime it runs inline, and on a runtime that is shutting down the
    /// pool drops the job unrun, which runs it on the dropping thread.
    /// Either way it runs once, after the marker is set and the transport
    /// released.
    #[test]
    fn disconnect_runs_once_without_a_runtime_and_during_shutdown() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let target = counted(&count);
        let mut outside = open(&target);
        assert!(outside.close().is_none());
        assert!(outside.closed.load(Ordering::SeqCst) && outside.transport.is_none());
        assert_eq!(count.load(Ordering::SeqCst), 1);
        drop(outside);
        assert_eq!(count.load(Ordering::SeqCst), 1, "exactly once");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.shutdown_background();
        let _entered = handle.enter();
        drop(open(&target));
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }
}
