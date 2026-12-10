use super::*;
use canaveral_domain::{
    Batch, Command, CredentialKind, Cursor, Outcome, ProjectScope, ReadResult, Scope,
    StorageResult, Versioned,
};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::DuplexStream;
use tokio::sync::Notify;
use tokio::time::advance;

pub(super) struct Fixture {
    pub(super) caller: CapabilityCaller,
    pub(super) logical: AtomicU64,
    incarnation: AtomicU64,
    expired: std::sync::atomic::AtomicBool,
    gate: AtomicU64,
    checking: Notify,
    allow: Notify,
}

impl Fixture {
    pub(super) fn new() -> Arc<Self> {
        let kind = CredentialKind::LeaseKey;
        Arc::new(Self {
            caller: CapabilityCaller {
                target: LeaseTarget {
                    scope: LeaseScope {
                        project: ProjectScope {
                            organisation_id: Uuid::from_u128(1),
                            project_id: Uuid::from_u128(2),
                        },
                        request_id: Uuid::from_u128(3),
                        lease_id: Uuid::from_u128(4),
                    },
                    node: NodeActor {
                        node_id: Uuid::from_u128(5),
                        incarnation: 1,
                    },
                },
                verifier: kind.verifier(&kind.generate().unwrap()).unwrap(),
            },
            logical: AtomicU64::new(1),
            incarnation: AtomicU64::new(1),
            expired: false.into(),
            gate: AtomicU64::new(0),
            checking: Notify::new(),
            allow: Notify::new(),
        })
    }
}

impl Store for Fixture {
    async fn ephemeral_clock_available(&self) -> StorageResult<bool> {
        Ok(true)
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        let value = match query.kind {
            QueryKind::Clock => View::Clock(self.logical.load(Ordering::SeqCst)),
            QueryKind::LeaseTarget { .. } | QueryKind::LifecycleLeaseTarget { .. } => {
                if self.gate.load(Ordering::SeqCst) != 0 {
                    self.checking.notify_one();
                    self.allow.notified().await;
                }
                if self.expired.load(Ordering::SeqCst) {
                    return Ok(Err(ErrorCode::NotFound));
                }
                let mut target = self.caller.target;
                target.node.incarnation = self.incarnation.load(Ordering::SeqCst);
                View::LeaseTarget(target)
            }
            _ => panic!("unexpected fixture query"),
        };
        Ok(Ok(Versioned {
            cursor: Cursor(0),
            value,
        }))
    }

    async fn propose(&self, _: Command) -> StorageResult<Outcome> {
        unreachable!()
    }

    async fn changes(&self, _: Scope, _: Cursor) -> ReadResult<Batch> {
        unreachable!()
    }
}

struct Connector(Mutex<Option<DuplexStream>>);

impl TargetConnector for Connector {
    fn connect(&self, _: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        Box::pin(async {
            let (reader, writer) = tokio::io::split(self.0.lock().unwrap().take().unwrap());
            Ok(AgentConnection {
                generation: NonZeroU64::MIN,
                reader: Box::new(reader),
                writer: Box::new(writer),
            })
        })
    }
}

type Worker = (
    mpsc::Sender<Pending>,
    DuplexStream,
    tokio::task::JoinHandle<ErrorCode>,
    Arc<ClockProgress>,
    Arc<Notify>,
);

async fn worker(store: Arc<Fixture>) -> Worker {
    let started = start_session(
        store,
        Advertisement {
            managed_staging: false,
            version: contract::VERSION,
            operations: vec![contract::Operation::FilesStat],
            limits: contract::Limits::default(),
        },
    )
    .await;
    (
        started.calls,
        started.peer,
        started.task,
        started.clock,
        started.progress,
    )
}

/// A guest session driven by `run`, with the agent's end of the wire.
pub(super) struct Started {
    pub(super) calls: mpsc::Sender<Pending>,
    pub(super) peer: DuplexStream,
    pub(super) task: tokio::task::JoinHandle<ErrorCode>,
    pub(super) clock: Arc<ClockProgress>,
    pub(super) progress: Arc<Notify>,
    pub(super) network: network::Outbound,
}

pub(super) async fn start_session(store: Arc<Fixture>, advertisement: Advertisement) -> Started {
    let (a, mut peer) = tokio::io::duplex(8192);
    let (send, receive) = mpsc::channel(8);
    let (status, mut state) = watch::channel(SessionState::Connecting);
    let clock = Arc::new(ClockProgress::default());
    let _ = clock.sample(&*store).await;
    let progress = Arc::new(Notify::new());
    let (network, opens, lane) = network::channels();
    let task = tokio::spawn({
        let clock = clock.clone();
        let progress = progress.clone();
        async move {
            run(
                &LeaseAuthority {
                    store: &*store,
                    clock: &clock,
                    caller: store.caller,
                },
                Uuid::from_u128(6),
                &Connector(Mutex::new(Some(a))),
                &ProviderBindings::guest(),
                None,
                &status,
                Inputs {
                    calls: receive,
                    opens,
                    network: lane,
                    display_progress: progress,
                },
            )
            .await
        }
    });
    let Message::Hello { binding, .. } = wire::receive(&mut peer, wire::IO_TIMEOUT).await.unwrap()
    else {
        panic!("expected hello")
    };
    wire::send(
        &mut peer,
        &Message::Ready {
            version: wire::VERSION,
            binding,
            advertisement,
        },
        wire::IO_TIMEOUT,
    )
    .await
    .unwrap();
    state
        .wait_for(|s| matches!(s, SessionState::Open(_)))
        .await
        .unwrap();
    Started {
        calls: send,
        peer,
        task,
        clock,
        progress,
        network,
    }
}

async fn pong(peer: &mut DuplexStream) {
    let Message::Ping { nonce } = wire::receive(peer, wire::IO_TIMEOUT).await.unwrap() else {
        panic!("expected keepalive")
    };
    wire::send(peer, &Message::Pong { nonce }, wire::IO_TIMEOUT)
        .await
        .unwrap();
}

fn call(send: &mpsc::Sender<Pending>) -> oneshot::Receiver<CapabilityResult<Reply>> {
    let (reply, result) = oneshot::channel();
    assert!(send
        .try_send(Pending {
            dispatched: None,
            managed_generation: None,
            request: Request::new(
                contract::Operation::FilesStat,
                None,
                contract::Path {
                    path: "file".into()
                }
            )
            .unwrap(),
            reply,
            queue_slot: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
        })
        .is_ok());
    result
}

#[tokio::test(start_paused = true)]
async fn keepalives_preserve_idle_call_and_revalidation() {
    let store = Fixture::new();
    let (send, mut peer, worker, clock, _) = worker(store.clone()).await;
    pong(&mut peer).await;
    pong(&mut peer).await;

    tokio::task::yield_now().await;
    advance(Duration::from_secs(9)).await;
    let _ = clock.sample(&*store).await;
    store.logical.store(2, Ordering::SeqCst);
    // Block the authorization read after the mailbox hands over its call.
    store.gate.store(1, Ordering::SeqCst);
    let reply = call(&send);
    store.checking.notified().await;
    pong(&mut peer).await;
    timeout(Duration::from_secs(1), store.checking.notified())
        .await
        .unwrap();
    store.gate.store(0, Ordering::SeqCst);
    store.logical.store(3, Ordering::SeqCst);
    store.allow.notify_one();

    let message = wire::receive(&mut peer, wire::IO_TIMEOUT).await.unwrap();
    let Message::Request { id, .. } = message else {
        panic!("expected request, got {message:?}")
    };
    pong(&mut peer).await;
    wire::send(
        &mut peer,
        &Message::Reply {
            id,
            reply: Reply::Error(contract::Error::NotFound),
        },
        wire::IO_TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(
        reply.await.unwrap(),
        Ok(Reply::Error(contract::Error::NotFound))
    );
    drop(peer);
    assert_eq!(worker.await.unwrap(), ErrorCode::CapabilityChannelLost);
}

#[tokio::test(start_paused = true)]
async fn clock_progress_expires_even_when_store_reports_availability() {
    let store = Fixture::new();
    let clock = ClockProgress::default();
    assert_eq!(
        clock.sample(&*store).await,
        Err(ErrorCode::EphemeralClockUnavailable)
    );
    store.logical.store(2, Ordering::SeqCst);
    assert_eq!(clock.sample(&*store).await, Ok(()));
    advance(CLOCK_STALE / 2).await;
    assert_eq!(clock.sample(&*store).await, Ok(()));
    advance(CLOCK_STALE / 2).await;
    assert_eq!(
        revalidate(&*store, &clock, store.caller).await,
        Err(ErrorCode::EphemeralClockUnavailable)
    );
}

#[tokio::test(start_paused = true)]
async fn idle_channel_expires_even_when_peer_answers_keepalives() {
    let store = Fixture::new();
    let (_send, mut peer, worker, _, _) = worker(store).await;
    for _ in 1..30 {
        pong(&mut peer).await;
    }
    advance(Duration::from_secs(10)).await;
    assert_eq!(
        timeout(Duration::from_millis(1), worker)
            .await
            .unwrap()
            .unwrap(),
        ErrorCode::CapabilityChannelLost,
    );
}

#[tokio::test(start_paused = true)]
async fn display_delivery_refreshes_the_mixed_channel_idle_deadline() {
    let store = Fixture::new();
    let (_send, mut peer, worker, _, progress) = worker(store).await;
    for _ in 1..29 {
        pong(&mut peer).await;
    }
    progress.notify_one();
    for _ in 29..34 {
        pong(&mut peer).await;
    }
    drop(peer);
    assert_eq!(worker.await.unwrap(), ErrorCode::CapabilityChannelLost);
}

#[tokio::test(start_paused = true)]
async fn poll_revalidates_exact_incarnation_without_a_change_notification() {
    let store = Fixture::new();
    let clock = ClockProgress::default();
    let _ = clock.sample(&*store).await;
    store.logical.store(2, Ordering::SeqCst);
    assert_eq!(clock.sample(&*store).await, Ok(()));
    let (_changes, rx) = watch::channel(());
    let mut observer = Box::pin(monitor(&*store, &clock, store.caller, rx, None));
    tokio::select! {
        error = &mut observer => panic!("unexpected initial error {error:?}"),
        () = tokio::time::sleep(Duration::from_millis(1)) => {}
    }
    store.incarnation.store(2, Ordering::SeqCst);
    assert_eq!(
        timeout(Duration::from_secs(2), &mut observer)
            .await
            .unwrap(),
        ErrorCode::CapabilityLeaseEnded,
    );
    let mut wrong = store.caller.target.node;
    wrong.incarnation += 1;
    assert_eq!(
        check_local(Some(wrong), store.caller.target),
        Err(ErrorCode::CapabilityUnavailable)
    );
    wrong.node_id = Uuid::from_u128(77);
    assert_eq!(
        check_local(Some(wrong), store.caller.target),
        Err(ErrorCode::CapabilityRemote)
    );
}

#[test]
fn clock_requires_two_samples_after_monotonic_or_wall_gap() {
    let now = Observation::now();
    for (monotonic_gap, wall_gap) in [(CLOCK_STALE, Duration::ZERO), (Duration::ZERO, CLOCK_STALE)]
    {
        let clock = ClockProgress::default();
        assert_eq!(
            clock.record(1, now, now),
            Err(ErrorCode::EphemeralClockUnavailable)
        );
        assert_eq!(clock.record(2, now, now), Ok(()));
        let resumed = Observation {
            monotonic: now.monotonic + monotonic_gap,
            wall: now.wall + wall_gap,
        };
        assert_eq!(
            clock.record(3, resumed, resumed),
            Err(ErrorCode::EphemeralClockUnavailable),
            "monotonic gap {monotonic_gap:?}, wall gap {wall_gap:?}"
        );
        assert_eq!(
            clock.record(3, resumed, resumed),
            Err(ErrorCode::EphemeralClockUnavailable)
        );
        assert_eq!(clock.record(4, resumed, resumed), Ok(()));
    }
}

#[tokio::test]
async fn advertisement_admission_releases_a_cancelled_request() {
    use std::task::Poll;

    struct WaitingConnector;

    impl TargetConnector for WaitingConnector {
        fn connect(&self, _: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
            Box::pin(pending())
        }
    }

    let store = Fixture::new();
    let clock = Arc::new(ClockProgress::default());
    let _ = clock.sample(&*store).await;
    store.logical.store(2, Ordering::SeqCst);
    assert_eq!(clock.sample(&*store).await, Ok(()));
    let caller = store.caller;
    let hop = LocalCapabilityHop::new(
        store,
        Some(caller.target.node),
        clock,
        Arc::new(WaitingConnector),
        ChangeSignal::default(),
        None,
    );
    let mut first = hop.advertisement(caller);
    let mut second = hop.advertisement(caller);
    std::future::poll_fn(|cx| {
        assert!(first.as_mut().poll(cx).is_pending());
        assert!(second.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert!(matches!(
        hop.advertisement(caller).await,
        Err(ErrorCode::CapabilityBusy)
    ));

    drop(first);
    let mut replacement = hop.advertisement(caller);
    std::future::poll_fn(|cx| {
        assert!(replacement.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert!(matches!(
        hop.advertisement(caller).await,
        Err(ErrorCode::CapabilityBusy)
    ));
}

#[derive(Default)]
struct QueuedHost {
    entered: Notify,
    release: Notify,
    calls: AtomicU64,
}

impl HostCapabilityProvider for QueuedHost {
    fn advertisement(&self, _: LeaseTarget) -> Advertisement {
        Advertisement {
            managed_staging: false,
            version: contract::VERSION,
            operations: vec![contract::Operation::FilesStat],
            limits: contract::Limits::default(),
        }
    }

    fn invoke(&self, _: LeaseTarget, _: Uuid, _: Request) -> CapabilityFuture<'_, Reply> {
        Box::pin(async {
            let count = self.calls.fetch_add(1, Ordering::SeqCst);
            if count == 0 {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(Reply::Error(contract::Error::NotFound))
        })
    }
}

#[tokio::test(start_paused = true)]
async fn host_call_queued_before_revocation_never_reaches_the_provider() {
    let store = Fixture::new();
    let host = Arc::<QueuedHost>::default();
    let (send, receive) = mpsc::channel(8);
    let (status, mut state) = watch::channel(SessionState::Connecting);
    let mut bindings = ProviderBindings::default();
    bindings.bind(
        contract::Operation::FilesStat,
        Some(CapabilityProvider::Host(host.clone())),
    );
    let clock = ClockProgress::default();
    let _ = clock.sample(&*store).await;
    store.logical.store(2, Ordering::SeqCst);
    clock.sample(&*store).await.unwrap();
    let fixture = store.clone();
    let worker = tokio::spawn(async move {
        let (_network, opens, lane) = network::channels();
        run(
            &LeaseAuthority {
                store: &*store,
                clock: &clock,
                caller: store.caller,
            },
            Uuid::from_u128(6),
            &Connector(Mutex::new(None)),
            &bindings,
            None,
            &status,
            Inputs {
                calls: receive,
                opens,
                network: lane,
                display_progress: Arc::default(),
            },
        )
        .await
    });
    state
        .wait_for(|state| matches!(state, SessionState::Open(_)))
        .await
        .unwrap();
    let first = call(&send);
    host.entered.notified().await;
    let queued = call(&send);
    // The full session has another independent monitor. Run the actual
    // actor here without it so only the admission check can stop dispatch.
    // The in-flight first call pins the second one in its queue.
    fixture.expired.store(true, Ordering::SeqCst);
    host.release.notify_one();
    assert_eq!(
        first.await.unwrap(),
        Ok(Reply::Error(contract::Error::NotFound))
    );
    assert_eq!(queued.await.unwrap(), Err(ErrorCode::CapabilityLeaseEnded));
    assert_eq!(host.calls.load(Ordering::SeqCst), 1);
    drop(send);
    assert_eq!(worker.await.unwrap(), ErrorCode::CapabilityChannelLost);
}

#[tokio::test(start_paused = true)]
async fn abandoned_host_call_requires_channel_retirement() {
    let store = Fixture::new();
    let host = Arc::<QueuedHost>::default();
    let target = store.caller.target;
    let mut bindings = ProviderBindings::default();
    bindings.bind(
        contract::Operation::FilesStat,
        Some(CapabilityProvider::Host(host.clone())),
    );
    let active = bindings.negotiate(target, None, false).unwrap();
    let request = Request::new(
        contract::Operation::FilesStat,
        None,
        contract::Path {
            path: "file".into(),
        },
    )
    .unwrap();
    let start = Instant::now();
    assert_eq!(
        invoke_host_with_receipt(
            &active,
            &mut Receipts::default(),
            target,
            Uuid::from_u128(6),
            request
        )
        .await,
        Err(ErrorCode::CapabilityChannelLost)
    );
    assert_eq!(start.elapsed(), Deadlines::default().request);
    assert_eq!(host.calls.load(Ordering::SeqCst), 1);
}
