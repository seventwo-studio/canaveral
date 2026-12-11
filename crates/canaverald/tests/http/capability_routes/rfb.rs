use super::*;
use canaverald::{
    LifecycleAttempt, LifecycleAuthority, LifecycleDriver, LifecycleObservation, LifecyclePower,
    LifecycleProvider, LifecycleSequence, LifecycleStatus, ProviderBindings, RfbEndpoint,
    RfbProvider, RfbSocket,
};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::{UnixListener, UnixStream};

const SUBPROTOCOL: &str = "canaveral.display.v1";
const FRAME_WINDOW: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy)]
enum Screen {
    Size(u16, u16),
    Stall,
    BadMessage,
    Notices,
    Idle,
}

#[derive(Debug)]
enum Received {
    Request(bool),
    Stalled,
    Key(bool, u32),
    Pointer(u8, u16, u16),
}

async fn initialise(peer: &mut UnixStream, width: u16, height: u16) -> std::io::Result<()> {
    peer.write_all(b"RFB 003.008\n").await?;
    let mut version = [0; 12];
    peer.read_exact(&mut version).await?;
    assert_eq!(&version, b"RFB 003.008\n");
    peer.write_all(&[1, 1]).await?;
    assert_eq!(peer.read_u8().await?, 1);
    peer.write_all(&[0; 4]).await?;
    assert_eq!(peer.read_u8().await?, 1);
    let mut init = Vec::new();
    init.extend(width.to_be_bytes());
    init.extend(height.to_be_bytes());
    init.extend([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
    init.extend(7u32.to_be_bytes());
    init.extend(b"fixture");
    peer.write_all(&init).await?;
    let mut format = [0; 20];
    peer.read_exact(&mut format).await?;
    assert_eq!(
        format,
        [0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]
    );
    let mut encodings = [0; 16];
    peer.read_exact(&mut encodings).await?;
    assert_eq!(
        encodings,
        [2, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 1, 255, 255, 255, 33]
    );
    Ok(())
}

async fn run_screen(
    mut peer: UnixStream,
    (mut width, mut height): (u16, u16),
    screen: watch::Receiver<Screen>,
    events: mpsc::UnboundedSender<Received>,
) -> std::io::Result<()> {
    initialise(&mut peer, width, height).await?;
    let mut updates = 0u64;
    loop {
        match peer.read_u8().await {
            Ok(3) => {
                let mut request = [0; 9];
                peer.read_exact(&mut request).await?;
                assert!(request[0] <= 1);
                assert_eq!(&request[1..5], &[0; 4]);
                let _ = events.send(Received::Request(request[0] == 1));
                assert_eq!(&request[5..7], &width.to_be_bytes());
                assert_eq!(&request[7..], &height.to_be_bytes());
                let mode = *screen.borrow();
                if matches!(mode, Screen::Idle) {
                    continue;
                }
                if matches!(mode, Screen::BadMessage) {
                    peer.write_all(&[255]).await?;
                    continue;
                }
                if matches!(mode, Screen::Notices) {
                    peer.write_all(&[2, 3, 0, 0, 0, 0, 0, 0, 1, b'x']).await?;
                }
                if let Screen::Size(w, h) = mode {
                    if (w, h) != (width, height) {
                        let mut resize = vec![0, 0, 0, 1, 0, 0, 0, 0];
                        resize.extend(w.to_be_bytes());
                        resize.extend(h.to_be_bytes());
                        resize.extend((-223i32).to_be_bytes());
                        peer.write_all(&resize).await?;
                        (width, height) = (w, h);
                        continue;
                    }
                }
                let mut raw = vec![0, 0, 0, 1, 0, 0, 0, 0];
                raw.extend(width.to_be_bytes());
                raw.extend(height.to_be_bytes());
                raw.extend([0; 4]);
                updates += 1;
                if matches!(mode, Screen::Stall) {
                    raw.extend([0; 3]);
                    peer.write_all(&raw).await?;
                    let _ = events.send(Received::Stalled);
                } else {
                    for _ in 0..usize::from(width) * usize::from(height) {
                        raw.extend([0, 0, updates as u8, 0]);
                    }
                    peer.write_all(&raw).await?;
                }
            }
            Ok(4) => {
                let pressed = peer.read_u8().await? == 1;
                assert_eq!(peer.read_u16().await?, 0);
                let key = peer.read_u32().await?;
                let _ = events.send(Received::Key(pressed, key));
            }
            Ok(5) => {
                let buttons = peer.read_u8().await?;
                let x = peer.read_u16().await?;
                let y = peer.read_u16().await?;
                let _ = events.send(Received::Pointer(buttons, x, y));
            }
            Ok(other) => panic!("unexpected RFB client message {other}"),
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}

pub(super) struct Scripted {
    screen: watch::Sender<Screen>,
    events: mpsc::UnboundedReceiver<Received>,
    pub(super) path: PathBuf,
    task: JoinHandle<()>,
    _root: tempfile::TempDir,
}

impl Scripted {
    pub(super) fn new(width: u16, height: u16) -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), PermissionsExt::from_mode(0o700)).unwrap();
        let path = root.path().join("rfb");
        let listener = UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o600)).unwrap();
        let (screen, selected) = watch::channel(Screen::Size(width, height));
        let (send, events) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            loop {
                let (peer, _) = listener.accept().await.unwrap();
                if let Err(error) =
                    run_screen(peer, (width, height), selected.clone(), send.clone()).await
                {
                    assert!(
                        matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::BrokenPipe
                                | std::io::ErrorKind::UnexpectedEof
                        ),
                        "{error}"
                    );
                }
            }
        });
        Self {
            screen,
            events,
            path,
            task,
            _root: root,
        }
    }

    async fn wait(&mut self, matches: impl Fn(Received) -> bool) {
        timeout(WAIT, async {
            while !matches(self.events.recv().await.unwrap()) {}
        })
        .await
        .unwrap();
    }
}

impl Drop for Scripted {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Endpoint {
    paths: Vec<PathBuf>,
    choice: AtomicUsize,
    connected: AtomicUsize,
}

impl RfbEndpoint for Endpoint {
    fn connect(&self, _: LeaseTarget) -> CapabilityFuture<'_, RfbSocket> {
        Box::pin(async {
            let path = &self.paths[self.choice.load(Ordering::SeqCst)];
            let socket = RfbSocket::connect(path)
                .await
                .map_err(|_| ErrorCode::CapabilityUnavailable)?;
            self.connected.fetch_add(1, Ordering::SeqCst);
            Ok(socket)
        })
    }
}

struct Power {
    endpoint: Arc<Endpoint>,
    sequence: Mutex<LifecycleSequence>,
}

impl LifecycleDriver for Power {
    fn status(&self, target: LeaseTarget) -> CapabilityFuture<'_, LifecycleStatus> {
        Box::pin(async move {
            Ok(LifecycleStatus {
                execution: target.scope.lease_id,
                power: LifecyclePower::Running { agent: None },
                ledger_sequence: *self.sequence.lock().unwrap(),
            })
        })
    }

    fn record_sequence(
        &self,
        target: LeaseTarget,
        execution: Uuid,
        expected: LifecycleSequence,
        next: LifecycleSequence,
    ) -> Result<(), ErrorCode> {
        assert_eq!(execution, target.scope.lease_id);
        let mut sequence = self.sequence.lock().unwrap();
        if *sequence != expected {
            return Err(ErrorCode::CapabilityUnavailable);
        }
        *sequence = next;
        Ok(())
    }

    fn apply<'a>(
        &'a self,
        attempt: LifecycleAttempt,
        authority: &'a dyn LifecycleAuthority,
    ) -> CapabilityFuture<'a, Option<LifecycleObservation>> {
        Box::pin(async move {
            authority.check().await?;
            self.endpoint.choice.store(1, Ordering::SeqCst);
            Ok(Some(LifecycleObservation {
                attempt,
                power: LifecyclePower::Running { agent: None },
                result: Ok(()),
            }))
        })
    }

    fn observe(&self, _: LifecycleAttempt) -> CapabilityFuture<'_, Option<LifecycleObservation>> {
        Box::pin(async { Ok(None) })
    }
}

struct Supervisor {
    target: LeaseTarget,
    desktop: Arc<RfbProvider>,
    lifecycle: Option<Arc<LifecycleProvider>>,
    guest: Option<Arc<Connector>>,
}

impl TargetConnector for Supervisor {
    fn connect(&self, target: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        self.guest
            .as_ref()
            .expect("only a guest binding starts a guest")
            .connect(target)
    }

    fn providers(&self, target: LeaseTarget) -> ProviderBindings {
        let mut bindings = if self.guest.is_some() {
            ProviderBindings::guest()
        } else {
            ProviderBindings::default()
        };
        if target == self.target {
            self.desktop.bind(&mut bindings);
        }
        bindings
    }

    fn lifecycle(&self, target: LeaseTarget) -> Option<Arc<LifecycleProvider>> {
        self.lifecycle.clone().filter(|_| self.target == target)
    }
}

struct Desktop {
    fixture: Fixture,
    server: CapabilityServer,
    base: String,
    key: Auth,
    lease: EphemeralLease,
    endpoint: Arc<Endpoint>,
    _root: tempfile::TempDir,
}

impl Desktop {
    async fn new(paths: Vec<PathBuf>, lifecycle: bool, mixed: bool) -> Self {
        let fixture = Fixture::build().await;
        seed_ephemeral_matrix(&fixture, "submitEphemeral").await;
        let (base, lease) = reserve(&fixture, 2600, 2601, 1).await;
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), PermissionsExt::from_mode(0o700)).unwrap();
        let assigned = LeaseTarget {
            scope: canaveral_domain::LeaseScope {
                project: fixture.project,
                request_id: id(2600),
                lease_id: lease.id,
            },
            node: lease.node,
        };
        let endpoint = Arc::new(Endpoint {
            paths,
            choice: AtomicUsize::new(0),
            connected: AtomicUsize::new(0),
        });
        let lifecycle = if lifecycle {
            let driver = Arc::new(Power {
                endpoint: endpoint.clone(),
                sequence: Mutex::new(LifecycleSequence::Uninitialized),
            });
            Some(
                LifecycleProvider::create(root.path(), assigned, driver)
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        let server = start(
            fixture.s.clone(),
            fixture.node,
            Arc::new(Supervisor {
                target: assigned,
                desktop: RfbProvider::new(assigned, endpoint.clone()),
                lifecycle,
                guest: mixed.then(|| connector(root.path()).0),
            }),
            ChangeSignal::default(),
        )
        .await;
        let key = claim(&server, &fixture, &base).await;
        Self {
            fixture,
            server,
            base,
            key,
            lease,
            endpoint,
            _root: root,
        }
    }

    async fn display(&self) -> Harness<'_> {
        Harness::new(&self.server, self.base.clone(), self.key.clone()).await
    }
}

pub(super) async fn open_view(h: &Harness<'_>, mutation: u64) -> cap::ViewId {
    let request = cap::Request::new(
        cap::Operation::DisplayOpen,
        Some(mutation),
        cap::DisplayOpen {
            max_width: 1280,
            max_height: 1024,
        },
    )
    .unwrap();
    let reply = h
        .server
        .send(
            Method::PUT,
            &format!("{}/capabilities/display.open", h.base),
            &h.key,
            Some(json!(CapabilityCall {
                channel: h.ad.channel,
                request
            })),
            None,
        )
        .await;
    assert_eq!(
        reply.status,
        200,
        "display.open problem code: {}",
        reply.json()["code"]
    );
    serde_json::from_slice(&reply.bytes).unwrap()
}

pub(super) async fn open_stream(h: &Harness<'_>, view: u64, cursor: u64) -> Socket {
    let mut socket = ws_protocol(h.server, &h.base, &h.key, SUBPROTOCOL)
        .await
        .unwrap();
    let request = cap::Request::new(
        cap::Operation::DisplayFrames,
        None,
        cap::DisplayFrames {
            view,
            cursor,
            control: 1,
        },
    )
    .unwrap();
    let open = json!(CapabilityCall {
        channel: h.ad.channel,
        request
    });
    check_schema(
        "display subscribe".into(),
        &json!({"$ref":"#/components/schemas/DisplaySubscribe"}),
        &open,
    );
    send_network(&mut socket, open).await;
    socket
}

pub(super) async fn event(socket: &mut Socket) -> Value {
    let Message::Text(text) = next_network(socket).await else {
        panic!("expected Display event")
    };
    let value: Value = serde_json::from_str(&text).unwrap();
    let name = if value.get("problem").is_some() {
        "CapabilityFrame"
    } else {
        "DisplayEvent"
    };
    check_schema(
        name.into(),
        &json!({"$ref":format!("#/components/schemas/{name}")}),
        &value,
    );
    value
}

pub(super) async fn credit(socket: &mut Socket) {
    send_network(socket, json!({"type":"credit", "bytes": FRAME_WINDOW})).await;
}

pub(super) async fn frame(socket: &mut Socket) -> cap::DisplayFrame {
    let meta = event(socket).await;
    assert_eq!(meta["type"], "frame");
    let descriptor: cap::DisplayFrame = serde_json::from_value(meta["frame"].clone()).unwrap();
    let mut image = Vec::new();
    assert!(descriptor.manifest.bytes <= FRAME_WINDOW as u64);
    while (image.len() as u64) < descriptor.manifest.bytes {
        let Message::Binary(bytes) = next_network(socket).await else {
            panic!("expected PNG data")
        };
        assert!(bytes.len() <= cap::CHUNK_BYTES);
        image.extend(bytes);
    }
    assert_eq!(
        event(socket).await,
        json!({"type": "frame_end", "sequence": descriptor.sequence})
    );
    assert_eq!(descriptor.mime, "image/png");
    assert_eq!(cap::Manifest::of(&image), descriptor.manifest);
    assert_eq!(&image[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(&image[16..20], &descriptor.width.to_be_bytes());
    assert_eq!(&image[20..24], &descriptor.height.to_be_bytes());
    descriptor
}

#[tokio::test]
async fn display_credit_controls_reads_and_input_reaches_only_the_bound_endpoint() {
    let mut guest = Scripted::new(2, 2);
    let d = Desktop::new(vec![guest.path.clone()], false, true).await;
    let mut h = d.display().await;
    let operations = &h.ad.advertisement.operations;
    assert!(operations.contains(&cap::Operation::FilesStat));
    assert!(operations.contains(&cap::Operation::DisplayFrames));
    assert!(operations.contains(&cap::Operation::InputText));
    assert!(!operations.contains(&cap::Operation::InputGestures));
    let (other, _) = reserve(&d.fixture, 2602, 2603, 1).await;
    let other_key = claim(&d.server, &d.fixture, &other).await;
    let other = target(&d.server, &other, &other_key).await;
    assert!(other.advertisement.supports(cap::Operation::FilesStat));
    assert!(!other.advertisement.supports(cap::Operation::DisplayOpen));
    assert!(!other.advertisement.supports(cap::Operation::InputKeys));

    assert_eq!(
        h.invoke::<cap::Empty>(
            cap::Operation::InputGestures,
            Some(1),
            cap::Gestures { points: Vec::new() }
        )
        .await,
        Err(cap::Error::CapabilityUnsupported),
    );
    let view = open_view(&h, 2).await;
    assert_eq!(
        h.invoke::<cap::ViewId>(
            cap::Operation::DisplayOpen,
            Some(3),
            cap::DisplayOpen {
                max_width: 2,
                max_height: 2
            }
        )
        .await,
        Err(cap::Error::Conflict),
    );
    let subscribe = cap::Request::new(
        cap::Operation::DisplayFrames,
        None,
        cap::DisplayFrames {
            view: view.view,
            cursor: 0,
            control: 1,
        },
    )
    .unwrap();
    h.server
        .send(
            Method::PUT,
            &format!("{}/capabilities/display.frames", h.base),
            &h.key,
            Some(json!(CapabilityCall {
                channel: h.ad.channel,
                request: subscribe
            })),
            None,
        )
        .await
        .code(ErrorCode::UpgradeRequired);
    let mut socket = open_stream(&h, view.view, 0).await;
    assert_eq!(event(&mut socket).await, json!({"type":"open"}));
    let mut duplicate = open_stream(&h, view.view, 0).await;
    network_problem(&mut duplicate, ErrorCode::CapabilityBusy, 1013).await;
    drop(duplicate);
    credit(&mut socket).await;
    let first = frame(&mut socket).await;
    assert_eq!((first.width, first.height), (2, 2));

    guest
        .wait(|event| matches!(event, Received::Request(false)))
        .await;
    assert!(timeout(Duration::from_millis(400), guest.events.recv())
        .await
        .is_err());
    credit(&mut socket).await;
    assert_eq!(frame(&mut socket).await.sequence, first.sequence + 1);
    guest
        .wait(|event| matches!(event, Received::Request(true)))
        .await;

    guest.screen.send_replace(Screen::Size(3, 2));
    credit(&mut socket).await;
    assert_eq!(
        event(&mut socket).await,
        json!({"type":"resize","width":3,"height":2})
    );
    let resized = frame(&mut socket).await;
    assert_eq!((resized.width, resized.height), (3, 2));

    let press = |pressed| cap::Keys {
        codes: vec!["KeyA".into()],
        pressed,
    };
    h.invoke::<cap::Empty>(cap::Operation::InputKeys, Some(4), press(true))
        .await
        .unwrap();
    h.invoke::<cap::Empty>(cap::Operation::InputKeys, Some(5), press(false))
        .await
        .unwrap();
    guest
        .wait(|message| matches!(message, Received::Key(true, 97)))
        .await;
    guest
        .wait(|message| matches!(message, Received::Key(false, 97)))
        .await;
    assert_eq!(
        h.invoke::<cap::Empty>(
            cap::Operation::InputKeys,
            Some(6),
            cap::Keys {
                codes: vec!["Unmapped".into()],
                pressed: true
            }
        )
        .await,
        Err(cap::Error::InvalidRequest)
    );
    h.invoke::<cap::Empty>(
        cap::Operation::InputPointer,
        Some(7),
        cap::Pointer {
            x: 2,
            y: 1,
            buttons: 9,
        },
    )
    .await
    .unwrap();
    for mask in [1, 9, 1] {
        guest
            .wait(|message| matches!(message, Received::Pointer(bits, 2, 1) if bits == mask))
            .await;
    }
    h.invoke::<cap::Empty>(
        cap::Operation::InputText,
        Some(8),
        cap::Text { text: "!".into() },
    )
    .await
    .unwrap();
    for (down, key) in [(true, 0xffe1), (true, 49), (false, 49), (false, 0xffe1)] {
        guest.wait(|message| matches!(message, Received::Key(pressed, symbol) if pressed == down && symbol == key)).await;
    }
    h.invoke::<cap::Empty>(cap::Operation::DisplayClose, Some(9), view)
        .await
        .unwrap();
    assert!(matches!(next_network(&mut socket).await, Message::Close(_)));
    guest
        .wait(|message| matches!(message, Received::Pointer(0, 2, 1)))
        .await;
    assert_eq!(d.endpoint.connected.load(Ordering::SeqCst), 1);
    d.server.stop().await;
}

async fn hold_shift(h: &mut Harness<'_>, mutation: u64) {
    h.invoke::<cap::Empty>(
        cap::Operation::InputKeys,
        Some(mutation),
        cap::Keys {
            codes: vec!["ShiftLeft".into()],
            pressed: true,
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn display_faults_release_held_input_and_reopen_the_endpoint() {
    for (mode, expected, close) in [
        (Screen::Stall, ErrorCode::CapabilityChannelLost, 4412),
        (Screen::BadMessage, ErrorCode::CapabilityChannelLost, 4412),
        (
            Screen::Size(1281, 2),
            ErrorCode::CapabilityDisplaySizeExceeded,
            4400,
        ),
    ] {
        let mut guest = Scripted::new(2, 2);
        let d = Desktop::new(vec![guest.path.clone()], false, false).await;
        let mut h = d.display().await;
        let view = open_view(&h, 1).await;
        hold_shift(&mut h, 2).await;
        guest
            .wait(|event| matches!(event, Received::Key(true, 0xffe1)))
            .await;
        let mut socket = open_stream(&h, view.view, 0).await;
        assert_eq!(event(&mut socket).await, json!({"type":"open"}));
        guest.screen.send_replace(mode);
        credit(&mut socket).await;
        network_problem(&mut socket, expected, close).await;
        guest
            .wait(|event| matches!(event, Received::Key(false, 0xffe1)))
            .await;
        guest.screen.send_replace(Screen::Notices);
        let view = open_view(&h, 3).await;
        assert_eq!(d.endpoint.connected.load(Ordering::SeqCst), 2);
        let mut socket = open_stream(&h, view.view, 0).await;
        assert_eq!(event(&mut socket).await, json!({"type":"open"}));
        credit(&mut socket).await;
        assert_eq!(frame(&mut socket).await.width, 2);
        drop(socket);
        d.server.stop().await;
    }
}

#[tokio::test]
async fn idle_display_keeps_the_view_and_detach_releases_input() {
    let mut guest = Scripted::new(2, 2);
    let d = Desktop::new(vec![guest.path.clone()], false, false).await;
    let mut h = d.display().await;
    let view = open_view(&h, 1).await;
    let mut socket = open_stream(&h, view.view, 0).await;
    assert_eq!(event(&mut socket).await, json!({"type":"open"}));
    credit(&mut socket).await;
    let cursor = frame(&mut socket).await.sequence;
    guest
        .wait(|event| matches!(event, Received::Request(false)))
        .await;
    hold_shift(&mut h, 2).await;
    guest
        .wait(|event| matches!(event, Received::Key(true, 0xffe1)))
        .await;
    guest.screen.send_replace(Screen::Idle);
    credit(&mut socket).await;
    guest
        .wait(|event| matches!(event, Received::Request(true)))
        .await;
    assert!(timeout(Duration::from_secs(4), socket.next())
        .await
        .is_err());
    send_network(&mut socket, json!({"type":"close"})).await;
    assert!(matches!(next_network(&mut socket).await, Message::Close(_)));
    guest
        .wait(|event| matches!(event, Received::Key(false, 0xffe1)))
        .await;
    let mut resumed = open_stream(&h, view.view, cursor).await;
    assert_eq!(event(&mut resumed).await, json!({"type":"open"}));
    assert_eq!(d.endpoint.connected.load(Ordering::SeqCst), 1);
    drop(resumed);
    d.server.stop().await;
}

#[tokio::test]
async fn input_only_applies_http_wire_event_budget_without_requesting_frames() {
    let mut guest = Scripted::new(2, 2);
    let d = Desktop::new(vec![guest.path.clone()], false, false).await;
    let mut h = d.display().await;
    let request = cap::Request::new(
        cap::Operation::InputText,
        Some(1),
        cap::Text {
            text: "Aa".repeat(32),
        },
    )
    .unwrap();
    d.server
        .send(
            Method::PUT,
            &format!("{}/capabilities/input.text", d.base),
            &d.key,
            Some(json!(CapabilityCall {
                channel: h.ad.channel,
                request
            })),
            None,
        )
        .await
        .code(ErrorCode::CapabilityBusy);
    hold_shift(&mut h, 2).await;
    assert!(matches!(
        timeout(WAIT, guest.events.recv()).await.unwrap(),
        Some(Received::Key(true, 0xffe1))
    ));
    assert!(timeout(Duration::from_millis(400), guest.events.recv())
        .await
        .is_err());
    d.server.stop().await;
    guest
        .wait(|event| matches!(event, Received::Key(false, 0xffe1)))
        .await;
}

#[tokio::test]
async fn display_truncated_frame_never_completes_after_lease_end() {
    for end in [End::Release, End::Expire, End::DisableOrganisation] {
        let mut guest = Scripted::new(2, 2);
        guest.screen.send_replace(Screen::Stall);
        let mut d = Desktop::new(vec![guest.path.clone()], false, false).await;
        let mut h = d.display().await;
        let view = open_view(&h, 1).await;
        hold_shift(&mut h, 2).await;
        guest
            .wait(|event| matches!(event, Received::Key(true, 0xffe1)))
            .await;
        let mut socket = open_stream(&h, view.view, 0).await;
        assert_eq!(event(&mut socket).await, json!({"type":"open"}));
        credit(&mut socket).await;
        guest
            .wait(|message| matches!(message, Received::Stalled))
            .await;
        // The pump stalls independently of the viewer. Wait for the
        // subscription to consume its outstanding credit before revoking.
        socket.send(Message::Ping(vec![42].into())).await.unwrap();
        assert!(
            matches!(next_network(&mut socket).await, Message::Pong(bytes) if bytes.as_ref() == [42])
        );
        let channel = h.ad.channel;
        drop(h);
        revoke(end, &d.fixture, &mut d.server, &d.lease, 2600).await;
        network_problem(&mut socket, ErrorCode::CapabilityLeaseEnded, 4410).await;
        guest
            .wait(|event| matches!(event, Received::Key(false, 0xffe1)))
            .await;
        let request = cap::Request::new(
            cap::Operation::InputKeys,
            Some(3),
            cap::Keys {
                codes: vec!["KeyA".into()],
                pressed: true,
            },
        )
        .unwrap();
        d.server
            .send(
                Method::PUT,
                &format!("{}/capabilities/input.keys", d.base),
                &d.key,
                Some(json!(CapabilityCall { channel, request })),
                None,
            )
            .await
            .code(ErrorCode::NotFound);
        d.server
            .send(
                Method::GET,
                &format!("{}/capabilities", d.base),
                &d.key,
                None,
                None,
            )
            .await
            .code(ErrorCode::NotFound);
        d.server.stop().await;
    }
}

#[tokio::test]
async fn display_restart_ends_the_old_view_and_uses_the_new_endpoint() {
    let mut guest = Scripted::new(2, 2);
    let replacement = Scripted::new(3, 3);
    let d = Desktop::new(
        vec![guest.path.clone(), replacement.path.clone()],
        true,
        false,
    )
    .await;
    let mut h = d.display().await;
    let view = open_view(&h, 1).await;
    hold_shift(&mut h, 2).await;
    guest
        .wait(|message| matches!(message, Received::Key(true, 0xffe1)))
        .await;
    let mut old = open_stream(&h, view.view, 0).await;
    assert_eq!(event(&mut old).await, json!({"type":"open"}));
    credit(&mut old).await;
    assert_eq!(frame(&mut old).await.width, 2);
    d.server
        .send_id(
            Method::PUT,
            &format!("{}/capabilities/lifecycle.restart", d.base),
            &d.key,
            Some(json!(CapabilityCall {
                channel: h.ad.channel,
                request: cap::Request::new(cap::Operation::LifecycleRestart, None, cap::Empty {})
                    .unwrap(),
            })),
            None,
            id(2604),
        )
        .await
        .assert_status(200);
    network_problem(&mut old, ErrorCode::CapabilityChannelLost, 4412).await;
    guest
        .wait(|message| matches!(message, Received::Key(false, 0xffe1)))
        .await;
    let mut stale = open_stream(&h, view.view, 0).await;
    network_problem(&mut stale, ErrorCode::CapabilityChannelLost, 4412).await;
    let fresh = d.display().await;
    assert_ne!(fresh.ad.channel, h.ad.channel);
    let mut missing = open_stream(&fresh, view.view, 0).await;
    network_problem(&mut missing, ErrorCode::CapabilityNotFound, 4404).await;
    let view = open_view(&fresh, 1).await;
    let mut socket = open_stream(&fresh, view.view, 0).await;
    assert_eq!(event(&mut socket).await, json!({"type":"open"}));
    credit(&mut socket).await;
    assert_eq!(frame(&mut socket).await.width, 3);
    assert_eq!(d.endpoint.connected.load(Ordering::SeqCst), 2);
    drop(socket);
    d.server.stop().await;
}

#[tokio::test]
async fn rfb_socket_refuses_public_paths_symlinks_and_regular_files() {
    use std::io::ErrorKind::PermissionDenied;
    let guest = Scripted::new(1, 1);
    let rejected = |result: std::io::Result<RfbSocket>| {
        assert_eq!(result.err().unwrap().kind(), PermissionDenied)
    };
    let link = guest._root.path().join("link");
    let file = guest._root.path().join("file");
    std::os::unix::fs::symlink(&guest.path, &link).unwrap();
    std::fs::write(&file, []).unwrap();
    rejected(RfbSocket::connect(&link).await);
    rejected(RfbSocket::connect(&file).await);
    rejected(RfbSocket::connect(Path::new("rfb")).await);
    std::fs::set_permissions(&guest.path, PermissionsExt::from_mode(0o666)).unwrap();
    rejected(RfbSocket::connect(&guest.path).await);
    std::fs::set_permissions(&guest.path, PermissionsExt::from_mode(0o600)).unwrap();
    std::fs::set_permissions(guest._root.path(), PermissionsExt::from_mode(0o755)).unwrap();
    rejected(RfbSocket::connect(&guest.path).await);
    std::fs::set_permissions(guest._root.path(), PermissionsExt::from_mode(0o700)).unwrap();
    assert!(RfbSocket::connect(&guest.path).await.is_ok());
}

async fn wait_for_rfb_socket(child: &mut tokio::process::Child, path: &Path) {
    use std::os::unix::fs::FileTypeExt;
    timeout(WAIT, async {
        while !std::fs::symlink_metadata(path).is_ok_and(|entry| entry.file_type().is_socket()) {
            assert!(
                child.try_wait().unwrap().is_none(),
                "RFB child exited before creating its socket"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("RFB child socket deadline");
    std::fs::set_permissions(path, PermissionsExt::from_mode(0o600)).unwrap();
}

#[tokio::test]
async fn scripted_rfb_child() {
    let Some(path) = std::env::var_os("CANAVERAL_TEST_RFB_PATH") else {
        return;
    };
    let socket = UnixListener::bind(path).unwrap();
    let (screen, selected) = watch::channel(Screen::Size(2, 2));
    let (events, _) = mpsc::unbounded_channel();
    let peer = timeout(WAIT, socket.accept()).await.unwrap().unwrap().0;
    run_screen(peer, (2, 2), selected, events).await.unwrap();
    drop(screen);
}

#[tokio::test]
async fn display_child_endpoint_refuses_excess_credit_and_allows_resume() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), PermissionsExt::from_mode(0o700)).unwrap();
    let path = root.path().join("rfb");
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "capability_routes::rfb::scripted_rfb_child"])
        .env("CANAVERAL_TEST_RFB_PATH", &path)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_for_rfb_socket(&mut child, &path).await;
    let d = Desktop::new(vec![path], false, false).await;
    let h = d.display().await;
    let view = open_view(&h, 1).await;
    let mut first = open_stream(&h, view.view, 0).await;
    assert_eq!(event(&mut first).await, json!({"type":"open"}));
    credit(&mut first).await;
    let cursor = frame(&mut first).await.sequence;
    send_network(
        &mut first,
        json!({"type":"credit","bytes":FRAME_WINDOW + 1}),
    )
    .await;
    network_problem(&mut first, ErrorCode::CapabilityLimitExceeded, 4400).await;
    let mut resumed = open_stream(&h, view.view, cursor).await;
    assert_eq!(event(&mut resumed).await, json!({"type":"open"}));
    credit(&mut resumed).await;
    assert!(frame(&mut resumed).await.sequence > cursor);
    send_network(&mut resumed, json!({"type":"close"})).await;
    assert!(matches!(
        next_network(&mut resumed).await,
        Message::Close(_)
    ));
    d.server.stop().await;
    assert!(timeout(WAIT, child.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
}

async fn serial_output(
    child: &mut tokio::process::Child,
    path: &Path,
    phase: &str,
    expected: &[u8],
    budget: Duration,
) {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        let bytes = std::fs::read(path).unwrap_or_default();
        if bytes.starts_with(expected) {
            eprintln!("QEMU {phase}: {:?}", String::from_utf8_lossy(&bytes));
            return;
        }
        let exited = child.try_wait().unwrap();
        assert!(
            exited.is_none()
                && expected.starts_with(&bytes)
                && tokio::time::Instant::now() < deadline,
            "QEMU {phase}: expected {:?}, got {:?}, child status {exited:?}",
            String::from_utf8_lossy(expected),
            String::from_utf8_lossy(&bytes),
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn keyboard_boot_disk(root: &Path) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rfb-keyboard.S");
    let object = root.join("keyboard.o");
    let image = root.join("keyboard.img");
    let as_args = [
        "--32",
        "-o",
        object.to_str().unwrap(),
        source.to_str().unwrap(),
    ];
    let ld_args = [
        "-m",
        "elf_i386",
        "-Ttext",
        "0x7c00",
        "--oformat",
        "binary",
        "-o",
        image.to_str().unwrap(),
        object.to_str().unwrap(),
    ];
    for (tool, args) in [("as", as_args.as_slice()), ("ld", ld_args.as_slice())] {
        let status = timeout(
            WAIT,
            tokio::process::Command::new(tool)
                .args(args)
                .kill_on_drop(true)
                .status(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(status.success(), "guest boot fixture {tool} failed");
    }
    let bytes = std::fs::read(&image).unwrap();
    assert_eq!(&bytes[510..], &[0x55, 0xaa]);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&image)
        .unwrap()
        .set_len(1_474_560)
        .unwrap();
    image
}

#[tokio::test]
async fn display_qemu_software_smoke() {
    if !cfg!(target_os = "linux") {
        eprintln!("RFB QEMU smoke: skipped, required on Linux only");
        return;
    }
    let mut probe = tokio::process::Command::new("qemu-system-x86_64");
    let probe = probe
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();
    if !matches!(timeout(WAIT, probe).await, Ok(Ok(status)) if status.success()) {
        eprintln!("RFB QEMU smoke: skipped, qemu-system-x86_64 probe failed");
        assert!(std::env::var_os("CANAVERAL_RFB_QEMU_REQUIRED").is_none());
        return;
    }
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), PermissionsExt::from_mode(0o700)).unwrap();
    let path = root.path().join("vnc");
    let address = format!("unix:{}", path.display());
    let disk = keyboard_boot_disk(root.path()).await;
    let drive = format!("file={},format=raw,if=floppy,readonly=on", disk.display());
    let serial = root.path().join("serial");
    let serial_device = format!("file:{}", serial.display());
    let mut qemu = tokio::process::Command::new("qemu-system-x86_64")
        .args([
            "-machine",
            "pc,accel=tcg",
            "-nodefaults",
            "-boot",
            "order=a,strict=on",
            "-no-reboot",
            "-drive",
            &drive,
            "-serial",
            &serial_device,
            "-k",
            "en-us",
            "-device",
            "VGA",
            "-m",
            "64M",
            "-display",
            "none",
            "-vnc",
            &address,
        ])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_for_rfb_socket(&mut qemu, &path).await;
    serial_output(
        &mut qemu,
        &serial,
        "boot READY",
        b"READY\n",
        Duration::from_secs(30),
    )
    .await;
    let d = Desktop::new(vec![path], false, false).await;
    let mut h = d.display().await;
    let view = open_view(&h, 1).await;
    let mut socket = open_stream(&h, view.view, 0).await;
    assert_eq!(event(&mut socket).await, json!({"type":"open"}));
    credit(&mut socket).await;
    let image = frame(&mut socket).await;
    assert!(image.width > 0 && image.height > 0);
    h.invoke::<cap::Empty>(
        cap::Operation::InputText,
        Some(2),
        cap::Text { text: "A!".into() },
    )
    .await
    .unwrap();
    serial_output(&mut qemu, &serial, "keyboard A!", b"READY\nA!\n", WAIT).await;
    eprintln!(
        "RFB QEMU smoke: ran against TCG over a private Unix socket, {}x{}, guest BIOS returned A!",
        image.width, image.height
    );
    drop(socket);
    d.server.stop().await;
    timeout(WAIT, qemu.kill()).await.unwrap().unwrap();
}

#[path = "mcp.rs"]
pub(super) mod mcp;
