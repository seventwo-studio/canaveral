use crate::{now, ChangeSignal};
use canaveral_agent_protocol::{
    self as wire, Binding, Deadlines, DriverEvent, Message, NodeDriver, StreamBinding,
};
use canaveral_capability::{self as contract, Advertisement, Reply, Request};
use canaveral_domain::{
    Actor, ErrorCode, LeaseScope, LeaseTarget, NodeActor, Query, QueryKind, Store, Timestamp,
    Verifier, View,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::future::{pending, Future};
use std::num::NonZeroU64;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{interval, timeout, Instant, MissedTickBehavior};

mod network;
pub use network::{NetworkEvent, NetworkHandle, NetworkOperation};
use uuid::Uuid;

pub const MAX_CAPABILITY_SESSIONS: usize = 32;
const MAX_CAPABILITY_SESSIONS_PER_ORGANISATION: usize = MAX_CAPABILITY_SESSIONS / 2;
const MAX_CAPABILITY_ADVERTISEMENTS_PER_LEASE: usize = 2;
pub const CAPABILITY_QUEUE_DEPTH: usize = 8;
pub const CAPABILITY_SESSION_IDLE: Duration = Duration::from_secs(300);
pub const CAPABILITY_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const CAPABILITY_REVOCATION_POLL: Duration = Duration::from_secs(1);

pub type CapabilityResult<T> = Result<T, ErrorCode>;
pub type CapabilityFuture<'a, T> = Pin<Box<dyn Future<Output = CapabilityResult<T>> + Send + 'a>>;

/// One ordered connection. The target supervisor vouches for the agent incarnation.
pub struct AgentConnection {
    pub generation: NonZeroU64,
    pub reader: Box<dyn AsyncRead + Unpin + Send>,
    pub writer: Box<dyn AsyncWrite + Unpin + Send>,
}

pub trait TargetConnector: Send + Sync {
    fn connect(&self, target: LeaseTarget) -> CapabilityFuture<'_, AgentConnection>;
}

pub(crate) struct RefusingConnector;

impl TargetConnector for RefusingConnector {
    fn connect(&self, _: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        Box::pin(async { Err(ErrorCode::CapabilityUnavailable) })
    }
}

/// Proof presented by the control role and revalidated against committed state by the host.
#[derive(Clone, Copy, Debug)]
pub struct CapabilityCaller {
    pub target: LeaseTarget,
    pub verifier: Verifier,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityCall {
    pub channel: Uuid,
    pub request: Request,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetAdvertisement {
    pub channel: Uuid,
    pub advertisement: Advertisement,
}

/// The control-to-host seam. Both calls carry a lease proof and the exact host incarnation.
/// Each exchange carries one bounded request and at most one bounded reply.
pub trait CapabilityHop: Send + Sync {
    fn open_network(
        &self,
        caller: CapabilityCaller,
        channel: Uuid,
        operation: NetworkOperation,
    ) -> CapabilityFuture<'_, NetworkHandle>;
    fn advertisement(&self, caller: CapabilityCaller) -> CapabilityFuture<'_, TargetAdvertisement>;
    fn invoke(&self, caller: CapabilityCaller, call: CapabilityCall)
        -> CapabilityFuture<'_, Reply>;
}

const CLOCK_STALE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
struct Observation {
    monotonic: Instant,
    wall: SystemTime,
}

impl Observation {
    fn now() -> Self {
        Self {
            monotonic: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    fn recent(self, previous: Self) -> bool {
        self.monotonic
            .checked_duration_since(previous.monotonic)
            .is_some_and(|age| age < CLOCK_STALE)
            && self
                .wall
                .duration_since(previous.wall)
                .is_ok_and(|age| age < CLOCK_STALE)
    }
}

#[derive(Default)]
pub(crate) struct ClockProgress(Mutex<Option<(Timestamp, Observation, Option<Observation>)>>);

impl ClockProgress {
    pub(crate) async fn sample(&self, store: &impl Store) -> CapabilityResult<()> {
        let start = Observation::now();
        let value = timeout(CAPABILITY_CONNECT_TIMEOUT, async {
            if !store
                .ephemeral_clock_available()
                .await
                .map_err(|_| ErrorCode::Unavailable)?
            {
                return Err(ErrorCode::EphemeralClockUnavailable);
            }
            store
                .read(Query {
                    actor: Actor::Internal,
                    at: 0,
                    kind: QueryKind::Clock,
                })
                .await
                .map_err(|_| ErrorCode::Unavailable)?
        })
        .await
        .map_err(|_| ErrorCode::Unavailable)??;
        let View::Clock(at) = value.value else {
            return Err(ErrorCode::Internal);
        };
        self.record(at, start, Observation::now())
    }

    fn record(
        &self,
        at: Timestamp,
        start: Observation,
        observed: Observation,
    ) -> CapabilityResult<()> {
        let mut state = self.0.lock().map_err(|_| ErrorCode::Internal)?;
        if state.is_none_or(|(_, previous, _)| start.monotonic >= previous.monotonic) {
            let advanced = state.and_then(|(old, previous, progress)| {
                if !start.recent(previous) || at < old {
                    None
                } else if at > old {
                    Some(start)
                } else {
                    progress
                }
            });
            *state = Some((at, start, advanced));
        }
        if state
            .and_then(|(_, _, progress)| progress)
            .is_some_and(|seen| observed.recent(seen))
        {
            Ok(())
        } else {
            Err(ErrorCode::EphemeralClockUnavailable)
        }
    }

    pub(crate) async fn start<S: Store + 'static>(
        store: &Arc<S>,
        shutdown: Option<watch::Receiver<()>>,
    ) -> Arc<Self> {
        let clock = Arc::new(Self::default());
        let _ = clock.sample(&**store).await;
        let weak_clock = Arc::downgrade(&clock);
        let weak_store = Arc::downgrade(store);
        tokio::spawn(async move {
            let observe = async {
                loop {
                    tokio::time::sleep(CAPABILITY_REVOCATION_POLL).await;
                    let (Some(clock), Some(store)) = (weak_clock.upgrade(), weak_store.upgrade())
                    else {
                        break;
                    };
                    let _ = clock.sample(&*store).await;
                }
            };
            if let Some(mut shutdown) = shutdown {
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => {}
                    () = observe => {}
                }
            } else {
                observe.await;
            }
        });
        clock
    }
}

pub(crate) fn check_local(local: Option<NodeActor>, target: LeaseTarget) -> CapabilityResult<()> {
    match local {
        Some(node) if node == target.node => Ok(()),
        Some(node) if node.node_id != target.node.node_id => Err(ErrorCode::CapabilityRemote),
        Some(_) | None => Err(ErrorCode::CapabilityUnavailable),
    }
}

pub(crate) async fn authorise(
    store: &impl Store,
    clock: &ClockProgress,
    scope: LeaseScope,
    verifier: Verifier,
) -> CapabilityResult<LeaseTarget> {
    let result = timeout(CAPABILITY_CONNECT_TIMEOUT, async {
        let view = store
            .read(Query {
                actor: Actor::Internal,
                at: now(),
                kind: QueryKind::LeaseTarget { scope, verifier },
            })
            .await
            .map_err(|_| ErrorCode::Unavailable)??;
        clock.sample(store).await?;
        let View::LeaseTarget(target) = view.value else {
            return Err(ErrorCode::Internal);
        };
        Ok(target)
    })
    .await;
    result.unwrap_or(Err(ErrorCode::Unavailable))
}

pub(crate) async fn revalidate(
    store: &impl Store,
    clock: &ClockProgress,
    caller: CapabilityCaller,
) -> CapabilityResult<()> {
    match authorise(store, clock, caller.target.scope, caller.verifier).await {
        Ok(target) if target == caller.target => Ok(()),
        Ok(_) | Err(ErrorCode::NotFound) => Err(ErrorCode::CapabilityLeaseEnded),
        Err(error) => Err(error),
    }
}

struct Pending {
    request: Request,
    reply: oneshot::Sender<CapabilityResult<Reply>>,
}

#[derive(Clone)]
enum SessionState {
    Connecting,
    Open(Arc<Advertisement>),
    Closed(ErrorCode),
}

#[derive(Clone)]
struct Session {
    channel: Uuid,
    verifier: Verifier,
    calls: mpsc::Sender<Pending>,
    network: network::Outbound,
    state: watch::Receiver<SessionState>,
}

impl Session {
    async fn ready(&mut self) -> CapabilityResult<Arc<Advertisement>> {
        let state = self
            .state
            .wait_for(|state| !matches!(state, SessionState::Connecting))
            .await
            .map_err(|_| ErrorCode::CapabilityChannelLost)?;
        match &*state {
            SessionState::Open(advertisement) => Ok(advertisement.clone()),
            SessionState::Closed(error) => Err(*error),
            SessionState::Connecting => Err(ErrorCode::Internal),
        }
    }

    async fn failure(&mut self) -> ErrorCode {
        let state = self
            .state
            .wait_for(|state| matches!(state, SessionState::Closed(_)))
            .await;
        match state.as_deref() {
            Ok(SessionState::Closed(error)) => *error,
            _ => ErrorCode::CapabilityChannelLost,
        }
    }
}

type Sessions = Arc<Mutex<BTreeMap<LeaseScope, Session>>>;

#[derive(Default)]
struct AdvertisementAdmission(Mutex<BTreeMap<LeaseScope, usize>>);

impl AdvertisementAdmission {
    fn take(&self, scope: LeaseScope) -> CapabilityResult<AdvertisementPermit<'_>> {
        let mut pending = self.0.lock().map_err(|_| ErrorCode::Internal)?;
        let count = pending.entry(scope).or_default();
        if *count >= MAX_CAPABILITY_ADVERTISEMENTS_PER_LEASE {
            return Err(ErrorCode::CapabilityBusy);
        }
        *count += 1;
        Ok(AdvertisementPermit {
            admission: self,
            scope,
        })
    }
}

struct AdvertisementPermit<'a> {
    admission: &'a AdvertisementAdmission,
    scope: LeaseScope,
}

impl Drop for AdvertisementPermit<'_> {
    fn drop(&mut self) {
        use std::collections::btree_map::Entry;
        if let Ok(mut pending) = self.admission.0.lock() {
            if let Entry::Occupied(mut count) = pending.entry(self.scope) {
                if *count.get() == 1 {
                    count.remove();
                } else {
                    *count.get_mut() -= 1;
                }
            }
        }
    }
}

pub(crate) struct LocalCapabilityHop<S> {
    pub store: Arc<S>,
    pub node: Option<NodeActor>,
    clock: Arc<ClockProgress>,
    pub connector: Arc<dyn TargetConnector>,
    pub changes: ChangeSignal,
    pub shutdown: Option<watch::Receiver<()>>,
    sessions: Sessions,
    advertisements: AdvertisementAdmission,
}

impl<S: Store + 'static> LocalCapabilityHop<S> {
    pub(crate) fn new(
        store: Arc<S>,
        node: Option<NodeActor>,
        clock: Arc<ClockProgress>,
        connector: Arc<dyn TargetConnector>,
        changes: ChangeSignal,
        shutdown: Option<watch::Receiver<()>>,
    ) -> Self {
        Self {
            store,
            node,
            clock,
            connector,
            changes,
            shutdown,
            sessions: Arc::default(),
            advertisements: AdvertisementAdmission::default(),
        }
    }

    async fn check(&self, caller: CapabilityCaller) -> CapabilityResult<()> {
        revalidate(&*self.store, &self.clock, caller).await?;
        check_local(self.node, caller.target)
    }

    fn session(
        &self,
        caller: CapabilityCaller,
        channel: Option<Uuid>,
    ) -> CapabilityResult<Session> {
        let mut sessions = self.sessions.lock().map_err(|_| ErrorCode::Internal)?;
        let scope = caller.target.scope;
        if let Some(session) = sessions.get(&scope) {
            if channel.is_none_or(|id| id == session.channel) {
                if session.verifier.matches(caller.verifier) {
                    return Ok(session.clone());
                }
                return Err(ErrorCode::CapabilityChannelLost);
            }
        }
        if channel.is_some() {
            return Err(ErrorCode::CapabilityChannelLost);
        }
        if sessions.len() >= MAX_CAPABILITY_SESSIONS
            || sessions
                .keys()
                .filter(|active| active.project.organisation_id == scope.project.organisation_id)
                .count()
                >= MAX_CAPABILITY_SESSIONS_PER_ORGANISATION
        {
            return Err(ErrorCode::CapabilityBusy);
        }

        let channel = Uuid::new_v4();
        let (calls, inbound) = mpsc::channel(CAPABILITY_QUEUE_DEPTH);
        let (network, opens, lane) = network::channels();
        let (status, state) = watch::channel(SessionState::Connecting);
        let session = Session {
            channel,
            verifier: caller.verifier,
            calls,
            network,
            state,
        };
        sessions.insert(scope, session.clone());
        let registry = self.sessions.clone();
        let store = self.store.clone();
        let connector = self.connector.clone();
        let clock = self.clock.clone();
        let changes = self.changes.subscribe();
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            // Keep the transport shutdown barrier until this task releases the store.
            let shutdown_guard = shutdown.clone();
            let error = tokio::select! {
                biased;
                error = monitor(&*store, &clock, caller, changes, shutdown) => error,
                error = run(&*store, &clock, caller, channel, &*connector, &status, Inputs { calls: inbound, opens, network: lane }) => error,
            };
            if let Ok(mut sessions) = registry.lock() {
                sessions.remove(&scope);
            }
            drop(store);
            drop(shutdown_guard);
            status.send_replace(SessionState::Closed(error));
            tracing::info!(lease_id = %scope.lease_id, %channel, code = error.code(), "capability session closed");
        });
        Ok(session)
    }
}

impl<S: Store + 'static> CapabilityHop for LocalCapabilityHop<S> {
    fn open_network(
        &self,
        caller: CapabilityCaller,
        channel: Uuid,
        operation: NetworkOperation,
    ) -> CapabilityFuture<'_, NetworkHandle> {
        Box::pin(async move {
            self.check(caller).await?;
            let mut session = self.session(caller, Some(channel))?;
            if session.ready().await?.limits.network.is_none() {
                return Err(ErrorCode::CapabilityUnsupported);
            }
            session.network.open(operation)
        })
    }

    fn advertisement(&self, caller: CapabilityCaller) -> CapabilityFuture<'_, TargetAdvertisement> {
        Box::pin(async move {
            let _permit = self.advertisements.take(caller.target.scope)?;
            self.check(caller).await?;
            let mut session = self.session(caller, None)?;
            let advertisement = session.ready().await?;
            revalidate(&*self.store, &self.clock, caller).await?;
            Ok(TargetAdvertisement {
                channel: session.channel,
                advertisement: (*advertisement).clone(),
            })
        })
    }

    fn invoke(
        &self,
        caller: CapabilityCaller,
        call: CapabilityCall,
    ) -> CapabilityFuture<'_, Reply> {
        Box::pin(async move {
            self.check(caller).await?;
            let mut session = self.session(caller, Some(call.channel))?;
            let advertisement = session.ready().await?;
            if !advertisement.supports(call.request.operation) {
                return Ok(Reply::Error(contract::Error::CapabilityUnsupported));
            }
            if call.request.operation.capability() == contract::Capability::Network {
                return Err(ErrorCode::UpgradeRequired);
            }
            call.request.validate_arguments().map_err(contract_error)?;
            let (reply, result) = oneshot::channel();
            match session.calls.try_send(Pending {
                request: call.request,
                reply,
            }) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => return Err(ErrorCode::CapabilityBusy),
                Err(mpsc::error::TrySendError::Closed(_)) => return Err(session.failure().await),
            }
            let reply = match result.await {
                Ok(reply) => reply?,
                Err(_) => return Err(session.failure().await),
            };
            revalidate(&*self.store, &self.clock, caller).await?;
            Ok(reply)
        })
    }
}

pub(crate) async fn monitor(
    store: &impl Store,
    clock: &ClockProgress,
    caller: CapabilityCaller,
    mut changes: watch::Receiver<()>,
    mut shutdown: Option<watch::Receiver<()>>,
) -> ErrorCode {
    let mut tick = interval(CAPABILITY_REVOCATION_POLL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = async {
                if let Some(shutdown) = &mut shutdown {
                    let _ = shutdown.changed().await;
                } else {
                    pending::<()>().await;
                }
            } => return ErrorCode::CapabilityChannelLost,
            _ = changes.changed() => {}
            _ = tick.tick() => {}
        }
        if let Err(error) = revalidate(store, clock, caller).await {
            return error;
        }
    }
}

struct Inputs {
    calls: mpsc::Receiver<Pending>,
    opens: mpsc::Receiver<network::Open>,
    network: network::Lane,
}

enum Work {
    Call(Pending),
    Network(network::Open),
}

impl Work {
    fn abandoned(&self) -> bool {
        match self {
            Self::Call(call) => call.reply.is_closed(),
            Self::Network(open) => open.abandoned(),
        }
    }

    fn fail(self, error: ErrorCode) {
        match self {
            Self::Call(call) => {
                let _ = call.reply.send(Err(error));
            }
            Self::Network(open) => open.fail(error),
        }
    }
}

async fn run(
    store: &impl Store,
    clock: &ClockProgress,
    caller: CapabilityCaller,
    channel: Uuid,
    connector: &dyn TargetConnector,
    status: &watch::Sender<SessionState>,
    Inputs {
        mut calls,
        mut opens,
        mut network,
    }: Inputs,
) -> ErrorCode {
    let connect = async {
        let connection = connector.connect(caller.target).await?;
        let binding = Binding {
            target: caller.target.scope.lease_id,
            generation: connection.generation.get(),
            session: channel,
        };
        NodeDriver::connect(
            connection.reader,
            connection.writer,
            binding,
            vec![contract::VERSION],
            Deadlines::default(),
        )
        .await
        .map_err(|_| ErrorCode::CapabilityChannelLost)
    };
    let mut driver = match timeout(CAPABILITY_CONNECT_TIMEOUT, connect).await {
        Ok(Ok(driver)) => driver,
        Ok(Err(error)) => return error,
        Err(_) => return ErrorCode::CapabilityChannelLost,
    };
    status.send_replace(SessionState::Open(Arc::new(driver.advertisement().clone())));
    tracing::info!(lease_id = %caller.target.scope.lease_id, %channel, "capability session opened");
    let mut id = 0u64;
    let mut mutation_high_water = 0;
    loop {
        let Some(next) = id.checked_add(1) else {
            return ErrorCode::CapabilityChannelLost;
        };
        let mut waiting: Option<Work> = None;
        let idle = Instant::now();
        let event = loop {
            let outbound = async {
                loop {
                    if waiting.is_none() {
                        waiting = Some(tokio::select! {
                            Some(call) = calls.recv() => Work::Call(call),
                            Some(open) = opens.recv() => Work::Network(open),
                            else => pending().await,
                        });
                    }
                    let Some(work) = &waiting else {
                        return pending().await;
                    };
                    if work.abandoned() {
                        waiting = None;
                        continue;
                    }
                    if let Err(error) = revalidate(store, clock, caller).await {
                        if let Some(work) = waiting.take() {
                            work.fail(error);
                        }
                        continue;
                    }
                    if work.abandoned() {
                        waiting = None;
                        continue;
                    }
                    let Work::Call(call) = work else { return None };
                    return Some(
                        match reconnect_binding(&call.request, mutation_high_water) {
                            Some(binding) => Message::StreamOpen { id: next, binding },
                            None => Message::Request {
                                id: next,
                                request: call.request.clone(),
                            },
                        },
                    );
                }
            };
            match network.drive(&mut driver, outbound, Some(idle)).await {
                Ok(Some(DriverEvent::Received(Message::Pong { .. }))) => continue,
                event => break event,
            }
        };
        let Some(work) = waiting else {
            return ErrorCode::CapabilityChannelLost;
        };
        let Pending {
            reply: owner,
            request,
        } = match work {
            Work::Call(call) => call,
            Work::Network(open) => {
                if !matches!(event, Ok(None))
                    || network.open(&mut driver, next, open).await.is_err()
                {
                    return ErrorCode::CapabilityChannelLost;
                }
                id = next;
                continue;
            }
        };
        let reconnect = reconnect_binding(&request, mutation_high_water).is_some();
        let mutation = request.mutation;
        match event {
            Ok(Some(DriverEvent::Sent)) => {
                id = next;
                if reconnect {
                    // The WebSocket may have gone away while the shared agent
                    // channel stayed up. Detach the PTY at its validated cursor.
                    match network.response(&mut driver).await {
                        Ok(Message::StreamReady { id: stream }) if stream == id => {}
                        Ok(Message::StreamAbort { id: stream, error }) if stream == id => {
                            let _ = owner.send(Ok(Reply::Error(error)));
                            continue;
                        }
                        _ => return ErrorCode::CapabilityChannelLost,
                    }
                    if driver
                        .send(Message::StreamAbort {
                            id,
                            error: contract::Error::Cancelled,
                        })
                        .await
                        .is_err()
                    {
                        return ErrorCode::CapabilityChannelLost;
                    }
                    mutation_high_water = mutation_high_water.max(request.mutation.unwrap_or(0));
                    if driver.send(Message::Request { id, request }).await.is_err() {
                        return ErrorCode::CapabilityChannelLost;
                    }
                } else if let Some(mutation) = mutation {
                    mutation_high_water = mutation_high_water.max(mutation);
                }
                match network.response(&mut driver).await {
                    Ok(Message::Reply {
                        id: reply_id,
                        reply,
                    }) if id == reply_id => {
                        let _ = owner.send(Ok(reply));
                    }
                    _ => return ErrorCode::CapabilityChannelLost,
                }
            }
            Ok(Some(DriverEvent::Refused(wire::Fault::FrameSize))) => {
                let _ = owner.send(Err(ErrorCode::PayloadTooLarge));
            }
            _ => return ErrorCode::CapabilityChannelLost,
        }
    }
}

fn reconnect_binding(request: &Request, high_water: u64) -> Option<StreamBinding> {
    if request.operation != contract::Operation::TerminalReconnect
        || request
            .mutation
            .is_none_or(|mutation| mutation <= high_water)
    {
        return None;
    }
    request
        .args()
        .ok()
        .map(|terminal| StreamBinding::Terminal { terminal })
}

pub(crate) fn contract_error(error: contract::Error) -> ErrorCode {
    use contract::Error::*;
    match error {
        CapabilityUnsupported => ErrorCode::CapabilityUnsupported,
        InvalidRequest => ErrorCode::InvalidRequest,
        InvalidPath => ErrorCode::CapabilityInvalidPath,
        NotFound => ErrorCode::CapabilityNotFound,
        PermissionDenied => ErrorCode::CapabilityPermissionDenied,
        Conflict => ErrorCode::CapabilityConflict,
        LimitExceeded => ErrorCode::CapabilityLimitExceeded,
        IntegrityMismatch => ErrorCode::CapabilityIntegrityMismatch,
        CursorExpired => ErrorCode::CursorExpired,
        Cancelled => ErrorCode::CapabilityCancelled,
        DeadlineExceeded => ErrorCode::CapabilityDeadlineExceeded,
        Io => ErrorCode::CapabilityIo,
        Unknown => ErrorCode::CapabilityChannelLost,
    }
}

#[cfg(test)]
#[path = "capability_host/heartbeat_tests.rs"]
mod heartbeat_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_domain::{CredentialKind, MemoryStore, ProjectScope};

    #[tokio::test]
    async fn one_channel_per_lease_and_session_admission_is_bounded() {
        let hop = LocalCapabilityHop::new(
            Arc::new(MemoryStore::default()),
            Some(NodeActor {
                node_id: Uuid::from_u128(1),
                incarnation: 1,
            }),
            Arc::default(),
            Arc::new(RefusingConnector),
            ChangeSignal::default(),
            None,
        );
        let kind = CredentialKind::LeaseKey;
        let verifier = kind.verifier(&kind.generate().unwrap()).unwrap();
        let caller = |org, id| CapabilityCaller {
            target: LeaseTarget {
                scope: LeaseScope {
                    project: ProjectScope {
                        organisation_id: Uuid::from_u128(org),
                        project_id: Uuid::from_u128(id + 300),
                    },
                    request_id: Uuid::from_u128(id),
                    lease_id: Uuid::from_u128(id + 100),
                },
                node: NodeActor {
                    node_id: Uuid::from_u128(1),
                    incarnation: 1,
                },
            },
            verifier,
        };
        let mut session = hop.session(caller(2, 1), None).unwrap();
        let first = session.channel;
        assert_eq!(hop.session(caller(2, 1), None).unwrap().channel, first);
        assert!(matches!(
            hop.session(caller(2, 2), Some(first)),
            Err(ErrorCode::CapabilityChannelLost)
        ));
        for id in 2..=16 {
            hop.session(caller(2, id), None).unwrap();
        }
        assert!(matches!(
            hop.session(caller(2, 17), None),
            Err(ErrorCode::CapabilityBusy)
        ));
        for id in 1..=16 {
            hop.session(caller(3, id), None).unwrap();
        }
        assert!(matches!(
            hop.session(caller(4, 1), None),
            Err(ErrorCode::CapabilityBusy)
        ));
        // A completed session must leave the registry before its owner is notified.
        timeout(Duration::from_secs(2), session.failure())
            .await
            .unwrap();
        assert!(hop.session(caller(2, 17), None).is_ok());
    }
}
