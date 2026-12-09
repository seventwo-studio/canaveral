use super::{
    CapabilityFuture, CapabilityProvider, CapabilityResult, HostCapabilityProvider,
    ProviderBindings,
};
use canaveral_capability::{
    Advertisement, DisplayFrame, DisplayFrames, Empty, Manifest, Operation, Reply, Request, ViewId,
};
use canaveral_domain::{ErrorCode, LeaseTarget};
use input::{Held, Input, MAX_INPUT_EVENTS_PER_SECOND};
use protocol::{Framebuffer, Size};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::{interval, sleep_until, timeout, Instant, MissedTickBehavior};
use uuid::Uuid;

mod input;
mod png;
mod protocol;

pub(crate) const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const UPDATE_PERIOD: Duration = Duration::from_millis(250);
const RELEASE_TIMEOUT: Duration = Duration::from_millis(500);
const VIEW_ACTIVITY: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// An authenticated, connected Unix socket. Construct it from a supervisor
/// path, never from a lease client's request.
pub struct RfbSocket(UnixStream);

impl RfbSocket {
    pub async fn connect(path: &Path) -> io::Result<Self> {
        let denied =
            || io::Error::new(io::ErrorKind::PermissionDenied, "RFB socket is not private");
        let uid = rustix::process::geteuid().as_raw();
        if !path.is_absolute() {
            return Err(denied());
        }
        let parent = std::fs::symlink_metadata(path.parent().ok_or_else(denied)?)?;
        let before = std::fs::symlink_metadata(path)?;
        if !parent.is_dir()
            || parent.uid() != uid
            || parent.mode() & 0o077 != 0
            || !before.file_type().is_socket()
            || before.uid() != uid
            || before.mode() & 0o077 != 0
        {
            return Err(denied());
        }
        let socket = UnixStream::connect(path).await?;
        let after = std::fs::symlink_metadata(path)?;
        if before.dev() != after.dev()
            || before.ino() != after.ino()
            || before.mode() != after.mode()
            || after.uid() != uid
            || socket.peer_cred()?.uid() != uid
        {
            return Err(denied());
        }
        Ok(Self(socket))
    }
}

/// The VM supervisor binds an endpoint to one lease target and returns that
/// execution's private socket. A replacement execution must use a fresh path.
pub trait RfbEndpoint: Send + Sync {
    fn connect(&self, target: LeaseTarget) -> CapabilityFuture<'_, RfbSocket>;
}

type Latest = CapabilityResult<Option<Arc<Frame>>>;

pub struct Frame {
    pub descriptor: DisplayFrame,
    pub bytes: Vec<u8>,
}

/// A viewer holds at most one snapshot and reads only the newest complete one.
pub struct DisplayStream {
    view: Arc<View>,
    frames: watch::Receiver<Latest>,
    cursor: u64,
    demand: mpsc::Sender<Demand>,
    release: Arc<Notify>,
    pub(super) progress: Option<Arc<Notify>>,
}

impl DisplayStream {
    pub(crate) fn delivered(&self) {
        if let Some(progress) = &self.progress {
            progress.notify_one();
        }
    }

    pub async fn closed(&self) -> ErrorCode {
        let mut closed = self.view.closed.subscribe();
        closed
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|reason| *reason)
            .unwrap_or(ErrorCode::CapabilityChannelLost)
    }

    pub async fn next(&mut self) -> CapabilityResult<Arc<Frame>> {
        let latest = self.frames.borrow().clone()?;
        if let Some(frame) = latest.filter(|frame| frame.descriptor.sequence > self.cursor) {
            self.cursor = frame.descriptor.sequence;
            return Ok(frame);
        }
        let (deliver, mut result) = oneshot::channel();
        let mut closed = self.view.closed.subscribe();
        self.demand
            .send(Demand {
                limit: self.view.allowed,
                deliver,
            })
            .await
            .map_err(|_| ErrorCode::CapabilityChannelLost)?;
        let mut activity = interval(VIEW_ACTIVITY);
        activity.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let frame = loop {
            tokio::select! {
                biased;
                reason = async {
                    closed.wait_for(Option::is_some).await.ok().and_then(|reason| *reason)
                        .unwrap_or(ErrorCode::CapabilityChannelLost)
                } => return Err(reason),
                received = &mut result => {
                    match received {
                        Ok(frame) => break frame?,
                        Err(_) => {
                            let terminal = self.frames.wait_for(Result::is_err).await;
                            return Err(terminal.ok().and_then(|state| state.as_ref().err().copied())
                                .unwrap_or(ErrorCode::CapabilityChannelLost));
                        }
                    }
                }
                _ = activity.tick() => self.delivered(),
            }
        };
        self.cursor = frame.descriptor.sequence;
        Ok(frame)
    }
}

impl Drop for DisplayStream {
    fn drop(&mut self) {
        self.release.notify_one();
        self.view
            .subscribed
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

struct View {
    id: u64,
    allowed: Size,
    closed: watch::Sender<Option<ErrorCode>>,
    subscribed: std::sync::atomic::AtomicBool,
}

struct Demand {
    limit: Size,
    deliver: oneshot::Sender<CapabilityResult<Arc<Frame>>>,
}

struct Writer {
    socket: OwnedWriteHalf,
    held: Held,
    pending: Vec<u8>,
    written: usize,
}

impl Writer {
    async fn finish_packet(&mut self) -> io::Result<()> {
        while self.written < self.pending.len() {
            let count = self.socket.write(&self.pending[self.written..]).await?;
            if count == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero));
            }
            self.written += count;
        }
        self.held.packet(&self.pending);
        self.pending.clear();
        self.written = 0;
        Ok(())
    }

    async fn input(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let len = if bytes[0] == 4 { 8 } else { 6 };
            let (packet, remaining) = bytes.split_at(len);
            self.pending.extend_from_slice(packet);
            self.finish_packet().await?;
            bytes = remaining;
        }
        Ok(())
    }

    async fn release(&mut self) -> io::Result<()> {
        if self.written > 0 {
            self.finish_packet().await?;
        } else {
            self.pending.clear();
        }
        let releases = self.held.release();
        self.input(&releases).await
    }
}

struct Connection {
    writer: Arc<tokio::sync::Mutex<Writer>>,
    size: watch::Receiver<Size>,
    frames: watch::Receiver<Latest>,
    demand: mpsc::Sender<Demand>,
    release: Arc<Notify>,
    stop: watch::Sender<()>,
    drained: watch::Receiver<bool>,
    task: JoinHandle<()>,
}

impl Connection {
    async fn shutdown(&self) {
        let mut drained = self.drained.clone();
        self.stop.send_replace(());
        let _ = timeout(
            RELEASE_TIMEOUT + Duration::from_millis(100),
            drained.wait_for(|done| *done),
        )
        .await;
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct State {
    channel: Uuid,
    connection: Arc<Connection>,
    view: Option<Arc<View>>,
}

pub struct RfbProvider {
    target: LeaseTarget,
    endpoint: Arc<dyn RfbEndpoint>,
    state: Mutex<Option<State>>,
    input: Mutex<InputBudget>,
}

struct InputBudget {
    window: Instant,
    events: u32,
}

impl InputBudget {
    fn new() -> Self {
        Self {
            window: Instant::now(),
            events: 0,
        }
    }

    fn charge(&mut self, events: u32) -> CapabilityResult<()> {
        if self.window.elapsed() >= Duration::from_secs(1) {
            *self = Self::new();
        }
        if events > MAX_INPUT_EVENTS_PER_SECOND - self.events {
            return Err(ErrorCode::CapabilityBusy);
        }
        self.events += events;
        Ok(())
    }
}

const OPERATIONS: [Operation; 6] = [
    Operation::DisplayOpen,
    Operation::DisplayFrames,
    Operation::DisplayClose,
    Operation::InputPointer,
    Operation::InputKeys,
    Operation::InputText,
];

impl RfbProvider {
    pub fn new(target: LeaseTarget, endpoint: Arc<dyn RfbEndpoint>) -> Arc<Self> {
        Arc::new(Self {
            target,
            endpoint,
            state: Mutex::new(None),
            input: Mutex::new(InputBudget::new()),
        })
    }

    pub fn bind(self: &Arc<Self>, bindings: &mut ProviderBindings) {
        for operation in OPERATIONS {
            bindings.bind(operation, Some(CapabilityProvider::Host(self.clone())));
        }
    }

    async fn connection(&self, channel: Uuid) -> CapabilityResult<Arc<Connection>> {
        let old = {
            let mut state = self.state.lock().map_err(|_| ErrorCode::Internal)?;
            if let Some(active) = state.as_ref() {
                if active.channel != channel {
                    return Err(ErrorCode::CapabilityChannelLost);
                }
                if active.connection.frames.borrow().is_ok() {
                    return Ok(active.connection.clone());
                }
            }
            state.take()
        };
        if let Some(old) = old {
            old.connection.shutdown().await;
            if let Some(view) = old.view {
                let error = old.connection.frames.borrow().as_ref().err().copied();
                view.closed
                    .send_replace(error.or(Some(ErrorCode::CapabilityChannelLost)));
            }
        }
        let mut socket = timeout(CONNECT_TIMEOUT, self.endpoint.connect(self.target))
            .await
            .map_err(|_| ErrorCode::CapabilityDeadlineExceeded)??
            .0;
        let framebuffer = Framebuffer::handshake(
            &mut socket,
            Size::new(protocol::MAX_WIDTH.into(), protocol::MAX_HEIGHT.into())?,
        )
        .await?;
        let (mut reader, writer) = socket.into_split();
        let writer = Arc::new(tokio::sync::Mutex::new(Writer {
            socket: writer,
            held: Held::default(),
            pending: Vec::new(),
            written: 0,
        }));
        let (size, sizes) = watch::channel(framebuffer.size);
        let (frames, updates) = watch::channel(Ok(None));
        let (demand, requests) = mpsc::channel(1);
        let (stop, mut stopping) = watch::channel(());
        let (drained, cleanup) = watch::channel(false);
        let release = Arc::new(Notify::new());
        let task = tokio::spawn({
            let writer = writer.clone();
            let release = release.clone();
            async move {
                let detached = async {
                    loop {
                        release.notified().await;
                        if !matches!(
                            timeout(RELEASE_TIMEOUT, async {
                                writer.lock().await.release().await
                            })
                            .await,
                            Ok(Ok(()))
                        ) {
                            break ErrorCode::CapabilityChannelLost;
                        }
                    }
                };
                let error = tokio::select! {
                    biased;
                    _ = stopping.changed() => ErrorCode::CapabilityChannelLost,
                    result = pump(&mut reader, &writer, framebuffer, &size, &frames, requests) => {
                        if result == Err(ErrorCode::CapabilityDisplaySizeExceeded) {
                            ErrorCode::CapabilityDisplaySizeExceeded
                        } else {
                            ErrorCode::CapabilityChannelLost
                        }
                    }
                    error = detached => error,
                };
                let _ = frames.send_replace(Err(error));
                let _ = timeout(RELEASE_TIMEOUT, async {
                    writer.lock().await.release().await
                })
                .await;
                drained.send_replace(true);
            }
        });
        let connection = Arc::new(Connection {
            writer,
            size: sizes,
            frames: updates,
            demand,
            release,
            stop,
            drained: cleanup,
            task,
        });
        let mut state = self.state.lock().map_err(|_| ErrorCode::Internal)?;
        if state.is_some() {
            return Err(ErrorCode::CapabilityBusy);
        }
        *state = Some(State {
            channel,
            connection: connection.clone(),
            view: None,
        });
        Ok(connection)
    }

    fn state(state: &mut Option<State>, channel: Uuid) -> CapabilityResult<&mut State> {
        state
            .as_mut()
            .filter(|state| state.channel == channel)
            .ok_or(ErrorCode::CapabilityChannelLost)
    }

    async fn send_input(
        &self,
        channel: Uuid,
        connection: Arc<Connection>,
        input: Input,
    ) -> CapabilityResult<()> {
        {
            let mut slot = self.state.lock().map_err(|_| ErrorCode::Internal)?;
            Self::state(&mut slot, channel)?;
        }
        let mut writer = connection.writer.lock().await;
        connection
            .frames
            .borrow()
            .as_ref()
            .map_err(|_| ErrorCode::CapabilityChannelLost)?;
        let events = writer.held.encode(input, *connection.size.borrow())?;
        self.input
            .lock()
            .map_err(|_| ErrorCode::Internal)?
            .charge(events.count)?;
        // The authorized caller sends one packet at a time. Teardown can
        // finish a partial packet, then release the resulting held inputs.
        let result = timeout(CONNECT_TIMEOUT, writer.input(&events.bytes)).await;
        if matches!(result, Ok(Ok(()))) {
            return Ok(());
        }
        drop(writer);
        connection.shutdown().await;
        Err(ErrorCode::CapabilityChannelLost)
    }

    fn take_connection(&self, channel: Uuid, view: Option<u64>) -> CapabilityResult<Option<State>> {
        let mut slot = self.state.lock().map_err(|_| ErrorCode::Internal)?;
        Ok(slot.take_if(|state| {
            state.channel == channel
                && view.is_none_or(|id| state.view.as_ref().is_some_and(|view| view.id == id))
        }))
    }
}

async fn pump(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    writer: &tokio::sync::Mutex<Writer>,
    mut framebuffer: Framebuffer,
    size: &watch::Sender<Size>,
    frames: &watch::Sender<Latest>,
    mut requests: mpsc::Receiver<Demand>,
) -> CapabilityResult<()> {
    let mut next = Instant::now();
    let mut sequence = 0u64;
    let mut incremental = false;
    while let Some(mut request) = requests.recv().await {
        loop {
            tokio::select! {
                biased;
                () = request.deliver.closed() => {
                    let Some(replacement) = requests.recv().await else { return Ok(()) };
                    request = replacement;
                    continue;
                }
                () = sleep_until(next) => {}
            }
            {
                let mut writer = writer.lock().await;
                writer.pending.extend(framebuffer.request(incremental));
                timeout(CONNECT_TIMEOUT, writer.finish_packet())
                    .await
                    .map_err(|_| ErrorCode::CapabilityDeadlineExceeded)?
                    .map_err(|_| ErrorCode::CapabilityIo)?;
            }
            let resized = {
                let update = framebuffer.update(reader, incremental);
                tokio::pin!(update);
                loop {
                    tokio::select! {
                        biased;
                        () = request.deliver.closed() => {
                            let Some(replacement) = requests.recv().await else { return Ok(()) };
                            request = replacement;
                        }
                        result = &mut update => break result?,
                    }
                }
            };
            let current = framebuffer.size;
            size.send_replace(current);
            if current.width > request.limit.width || current.height > request.limit.height {
                return Err(ErrorCode::CapabilityDisplaySizeExceeded);
            }
            next = Instant::now() + UPDATE_PERIOD;
            incremental = !resized;
            if !resized {
                break;
            }
        }
        if request.deliver.is_closed() {
            continue;
        }
        let bytes = png::encode(&framebuffer);
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(ErrorCode::CapabilityDisplaySizeExceeded);
        }
        sequence = sequence
            .checked_add(1)
            .ok_or(ErrorCode::CapabilityChannelLost)?;
        let descriptor = DisplayFrame {
            sequence,
            width: framebuffer.size.width.into(),
            height: framebuffer.size.height.into(),
            mime: "image/png".into(),
            manifest: Manifest::of(&bytes),
        };
        let frame = Arc::new(Frame { descriptor, bytes });
        let _ = frames.send_replace(Ok(Some(frame.clone())));
        let _ = request.deliver.send(Ok(frame));
        next = Instant::now() + UPDATE_PERIOD;
    }
    Ok(())
}

impl HostCapabilityProvider for RfbProvider {
    fn advertisement(&self, target: LeaseTarget) -> Advertisement {
        Advertisement {
            managed_staging: false,
            version: canaveral_capability::VERSION,
            operations: if target == self.target {
                OPERATIONS.to_vec()
            } else {
                Vec::new()
            },
            limits: Default::default(),
        }
    }

    fn invoke(
        &self,
        target: LeaseTarget,
        channel: Uuid,
        request: Request,
    ) -> CapabilityFuture<'_, Reply> {
        Box::pin(async move {
            use Operation::*;
            if target != self.target {
                return Err(ErrorCode::CapabilityUnsupported);
            }
            match request.operation {
                DisplayOpen => {
                    let args = request
                        .args::<canaveral_capability::DisplayOpen>()
                        .map_err(super::contract_error)?;
                    let allowed = Size::new(args.max_width, args.max_height)?;
                    let connection = self.connection(channel).await?;
                    let actual = *connection.size.borrow();
                    if actual.width > allowed.width || actual.height > allowed.height {
                        return Err(ErrorCode::CapabilityLimitExceeded);
                    }
                    let mut state = self.state.lock().map_err(|_| ErrorCode::Internal)?;
                    let state = Self::state(&mut state, channel)?;
                    if state.view.is_some() {
                        return Err(ErrorCode::CapabilityConflict);
                    }
                    let id = request.mutation.ok_or(ErrorCode::InvalidRequest)?;
                    let (closed, _) = watch::channel(None);
                    state.view = Some(Arc::new(View {
                        id,
                        allowed,
                        closed,
                        subscribed: Default::default(),
                    }));
                    Ok(Reply::from_result(Ok(ViewId { view: id })))
                }
                DisplayClose => {
                    let args = request.args::<ViewId>().map_err(super::contract_error)?;
                    let state = self
                        .take_connection(channel, Some(args.view))?
                        .ok_or(ErrorCode::CapabilityNotFound)?;
                    if let Some(view) = state.view {
                        view.closed
                            .send_replace(Some(ErrorCode::CapabilityCancelled));
                    }
                    state.connection.shutdown().await;
                    Ok(Reply::from_result(Ok(Empty {})))
                }
                InputPointer | InputKeys | InputText => {
                    let input = match request.operation {
                        InputPointer => {
                            Input::Pointer(request.args().map_err(super::contract_error)?)
                        }
                        InputKeys => Input::Keys(request.args().map_err(super::contract_error)?),
                        InputText => Input::Text(request.args().map_err(super::contract_error)?),
                        _ => unreachable!("selected input operation"),
                    };
                    let connection = self.connection(channel).await?;
                    self.send_input(channel, connection, input).await?;
                    Ok(Reply::from_result(Ok(Empty {})))
                }
                _ => Err(ErrorCode::CapabilityUnsupported),
            }
        })
    }

    fn open_display(
        &self,
        target: LeaseTarget,
        channel: Uuid,
        args: DisplayFrames,
    ) -> CapabilityFuture<'_, DisplayStream> {
        Box::pin(async move {
            if target != self.target || args.control == 0 {
                return Err(ErrorCode::InvalidRequest);
            }
            let state = self.state.lock().map_err(|_| ErrorCode::Internal)?;
            let state = state.as_ref().ok_or(ErrorCode::CapabilityNotFound)?;
            if state.channel != channel {
                return Err(ErrorCode::CapabilityChannelLost);
            }
            let view = state
                .view
                .as_ref()
                .filter(|view| view.id == args.view)
                .ok_or(ErrorCode::CapabilityNotFound)?;
            let last = state
                .connection
                .frames
                .borrow()
                .as_ref()
                .map_err(|error| *error)?
                .as_ref()
                .map_or(0, |frame| frame.descriptor.sequence);
            if args.cursor > last {
                return Err(ErrorCode::InvalidRequest);
            }
            if view
                .subscribed
                .swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                return Err(ErrorCode::CapabilityBusy);
            }
            Ok(DisplayStream {
                view: view.clone(),
                frames: state.connection.frames.clone(),
                cursor: args.cursor,
                demand: state.connection.demand.clone(),
                release: state.connection.release.clone(),
                progress: None,
            })
        })
    }

    fn disconnected(&self, target: LeaseTarget, channel: Uuid) -> CapabilityFuture<'_, ()> {
        Box::pin(async move {
            if target == self.target {
                if let Some(state) = self.take_connection(channel, None)? {
                    state.connection.shutdown().await;
                    if let Some(view) = state.view {
                        view.closed
                            .send_replace(Some(ErrorCode::CapabilityChannelLost));
                    }
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn superseded_display_images_are_released_while_the_viewer_is_stalled() {
        let (closed, _) = watch::channel(None);
        let view = Arc::new(View {
            id: 1,
            allowed: Size::new(1, 1).unwrap(),
            closed,
            subscribed: true.into(),
        });
        let (publish, frames) = watch::channel(Ok(None));
        let (demand, _requests) = mpsc::channel(1);
        let mut viewer = DisplayStream {
            view,
            frames,
            cursor: 0,
            demand,
            release: Arc::default(),
            progress: None,
        };
        let frame = |sequence| {
            let bytes = vec![0];
            Arc::new(Frame {
                descriptor: DisplayFrame {
                    sequence,
                    width: 1,
                    height: 1,
                    mime: "image/png".into(),
                    manifest: Manifest::of(&bytes),
                },
                bytes,
            })
        };
        let _ = publish.send_replace(Ok(Some(frame(1))));
        let held = viewer.next().await.unwrap();
        let mut last = Arc::downgrade(&held);
        for sequence in 2..=257 {
            let next = frame(sequence);
            let reference = Arc::downgrade(&next);
            let _ = publish.send_replace(Ok(Some(next)));
            if sequence > 2 {
                assert!(last.upgrade().is_none());
            }
            last = reference;
        }
        assert_eq!(Arc::strong_count(&held), 1);
        assert_eq!(viewer.next().await.unwrap().descriptor.sequence, 257);
    }

    struct UnusedEndpoint;
    impl RfbEndpoint for UnusedEndpoint {
        fn connect(&self, _: LeaseTarget) -> CapabilityFuture<'_, RfbSocket> {
            panic!("channel test uses an existing socket")
        }
    }

    #[tokio::test]
    async fn stale_channel_cannot_write_input_on_a_live_rfb_connection() {
        let target = LeaseTarget {
            scope: canaveral_domain::LeaseScope {
                project: canaveral_domain::ProjectScope {
                    organisation_id: Uuid::from_u128(1),
                    project_id: Uuid::from_u128(2),
                },
                request_id: Uuid::from_u128(3),
                lease_id: Uuid::from_u128(4),
            },
            node: canaveral_domain::NodeActor {
                node_id: Uuid::from_u128(5),
                incarnation: 1,
            },
        };
        let provider = RfbProvider::new(target, Arc::new(UnusedEndpoint));
        let (socket, peer) = UnixStream::pair().unwrap();
        let (_reader, writer) = socket.into_split();
        let (_sizes, size) = watch::channel(Size::new(1, 1).unwrap());
        let (_frames, frames) = watch::channel(Ok(None));
        let (demand, _demands) = mpsc::channel(1);
        let (stop, _) = watch::channel(());
        let (_, drained) = watch::channel(false);
        let connection = Arc::new(Connection {
            writer: Arc::new(tokio::sync::Mutex::new(Writer {
                socket: writer,
                held: Held::default(),
                pending: Vec::new(),
                written: 0,
            })),
            size,
            frames,
            demand,
            release: Arc::default(),
            stop,
            drained,
            task: tokio::spawn(std::future::pending()),
        });
        *provider.state.lock().unwrap() = Some(State {
            channel: Uuid::from_u128(6),
            connection: connection.clone(),
            view: None,
        });
        assert_eq!(
            provider
                .send_input(
                    Uuid::from_u128(7),
                    connection,
                    Input::Keys(canaveral_capability::Keys {
                        codes: vec!["ShiftLeft".into()],
                        pressed: true,
                    })
                )
                .await,
            Err(ErrorCode::CapabilityChannelLost),
        );
        assert_eq!(provider.input.lock().unwrap().events, 0);
        assert_eq!(
            peer.try_read(&mut [0; 8]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[tokio::test(start_paused = true)]
    async fn input_budget_refuses_excess_and_refills_once_per_second() {
        let mut budget = InputBudget::new();
        assert_eq!(budget.charge(MAX_INPUT_EVENTS_PER_SECOND), Ok(()));
        assert_eq!(budget.charge(1), Err(ErrorCode::CapabilityBusy));
        tokio::time::advance(Duration::from_millis(999)).await;
        assert_eq!(budget.charge(1), Err(ErrorCode::CapabilityBusy));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(budget.charge(1), Ok(()));
        assert_eq!(
            budget.charge(MAX_INPUT_EVENTS_PER_SECOND),
            Err(ErrorCode::CapabilityBusy)
        );
    }
}
