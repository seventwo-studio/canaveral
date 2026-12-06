use super::{
    CapabilityFuture, CapabilityProvider, CapabilityResult, HostCapabilityProvider,
    ProviderBindings,
};
use canaveral_capability::{
    Advertisement, DisplayFrame, DisplayFrames, Empty, Manifest, Operation, Reply, Request, ViewId,
};
use canaveral_domain::{ErrorCode, LeaseTarget};
use input::{Events, MAX_INPUT_EVENTS_PER_SECOND};
use protocol::{Framebuffer, Size};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, timeout, Instant};
use uuid::Uuid;

mod input;
mod png;
mod protocol;

pub(crate) const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const UPDATE_PERIOD: Duration = Duration::from_millis(250);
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
        let view = &self.view;
        let mut closed = view.closed.subscribe();
        let receive = async {
            loop {
                let latest = self.frames.borrow_and_update().clone()?;
                if let Some(frame) = latest.filter(|frame| frame.descriptor.sequence > self.cursor)
                {
                    if u32::from(view.allowed.width) < frame.descriptor.width
                        || u32::from(view.allowed.height) < frame.descriptor.height
                    {
                        return Err(ErrorCode::CapabilityLimitExceeded);
                    }
                    self.cursor = frame.descriptor.sequence;
                    return Ok(frame);
                }
                self.frames
                    .changed()
                    .await
                    .map_err(|_| ErrorCode::CapabilityChannelLost)?;
            }
        };
        tokio::select! {
            biased;
            reason = closed.wait_for(Option::is_some) => Err(reason.ok().and_then(|reason| *reason).unwrap_or(ErrorCode::CapabilityChannelLost)),
            result = receive => result,
        }
    }
}

impl Drop for DisplayStream {
    fn drop(&mut self) {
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

struct Connection {
    writer: Arc<tokio::sync::Mutex<OwnedWriteHalf>>,
    size: watch::Receiver<Size>,
    frames: watch::Receiver<Latest>,
    task: JoinHandle<()>,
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
        {
            let state = self.state.lock().map_err(|_| ErrorCode::Internal)?;
            if let Some(state) = state.as_ref() {
                if state.channel != channel {
                    return Err(ErrorCode::CapabilityChannelLost);
                }
                state
                    .connection
                    .frames
                    .borrow()
                    .as_ref()
                    .map_err(|error| *error)?;
                return Ok(state.connection.clone());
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
        let (reader, writer) = socket.into_split();
        let writer = Arc::new(tokio::sync::Mutex::new(writer));
        let (size, sizes) = watch::channel(framebuffer.size);
        let (frames, updates) = watch::channel(Ok(None));
        let task = tokio::spawn({
            let writer = writer.clone();
            async move {
                let result = pump(reader, writer, framebuffer, &size, &frames).await;
                let _ = frames.send_replace(result.map(|()| None));
            }
        });
        let connection = Arc::new(Connection {
            writer,
            size: sizes,
            frames: updates,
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
        events: Events,
    ) -> CapabilityResult<()> {
        {
            let mut slot = self.state.lock().map_err(|_| ErrorCode::Internal)?;
            Self::state(&mut slot, channel)?;
            self.input
                .lock()
                .map_err(|_| ErrorCode::Internal)?
                .charge(events.count)?;
        }
        // The authorized caller owns this future until the write completes.
        // No detached queue can send input after its channel has closed.
        let mut writer = connection.writer.lock().await;
        connection
            .frames
            .borrow()
            .as_ref()
            .map_err(|error| *error)?;
        protocol::write(&mut *writer, &events.bytes).await
    }
}

async fn pump(
    mut reader: impl tokio::io::AsyncRead + Unpin,
    writer: Arc<tokio::sync::Mutex<OwnedWriteHalf>>,
    mut framebuffer: Framebuffer,
    size: &watch::Sender<Size>,
    frames: &watch::Sender<Latest>,
) -> CapabilityResult<()> {
    let mut next = Instant::now();
    let mut sequence = 0u64;
    loop {
        sleep_until(next).await;
        // Full requests have a bounded reply even on an unchanged screen.
        // The decoder also accepts CopyRect on initialized rectangles.
        {
            let mut writer = writer.lock().await;
            protocol::write(&mut *writer, &framebuffer.request(false)).await?;
        }
        if framebuffer.update(&mut reader).await? {
            size.send_replace(framebuffer.size);
            next = Instant::now() + UPDATE_PERIOD;
            continue;
        }
        let bytes = png::encode(&framebuffer);
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(ErrorCode::CapabilityLimitExceeded);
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
        let _ = frames.send_replace(Ok(Some(Arc::new(Frame { descriptor, bytes }))));
        next = Instant::now() + UPDATE_PERIOD;
    }
}

impl HostCapabilityProvider for RfbProvider {
    fn advertisement(&self, target: LeaseTarget) -> Advertisement {
        Advertisement {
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
                    let mut state = self.state.lock().map_err(|_| ErrorCode::Internal)?;
                    let state = Self::state(&mut state, channel)?;
                    if let Some(view) = state.view.take_if(|view| view.id == args.view) {
                        view.closed
                            .send_replace(Some(ErrorCode::CapabilityCancelled));
                        Ok(Reply::from_result(Ok(Empty {})))
                    } else {
                        Err(ErrorCode::CapabilityNotFound)
                    }
                }
                InputPointer | InputKeys | InputText => {
                    let connection = self.connection(channel).await?;
                    let events = match request.operation {
                        InputPointer => input::pointer(
                            request.args().map_err(super::contract_error)?,
                            *connection.size.borrow(),
                        ),
                        InputKeys => input::keys(request.args().map_err(super::contract_error)?),
                        InputText => input::text(request.args().map_err(super::contract_error)?),
                        _ => unreachable!("selected input operation"),
                    }?;
                    self.send_input(channel, connection, events).await?;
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
                progress: None,
            })
        })
    }

    fn disconnected(&self, target: LeaseTarget, channel: Uuid) {
        if target != self.target {
            return;
        }
        if let Ok(mut state) = self.state.lock() {
            if let Some(state) = state.take_if(|state| state.channel == channel) {
                if let Some(view) = state.view {
                    view.closed
                        .send_replace(Some(ErrorCode::CapabilityChannelLost));
                }
            }
        }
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
        let mut viewer = DisplayStream {
            view,
            frames,
            cursor: 0,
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
