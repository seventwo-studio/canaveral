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
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, watch, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::{interval, timeout, Instant, MissedTickBehavior};

mod lifecycle;
mod network;
mod rfb;
mod ssh;
pub(crate) use rfb::MAX_FRAME_BYTES as DISPLAY_FRAME_BYTES;
pub use rfb::{DisplayStream, Frame as DisplayImage, RfbEndpoint, RfbProvider, RfbSocket};
pub use ssh::{
    SshBinding, SshCredential, SshEndpoint, SshHostKey, SshKey, SshProjectSecret, SshProvider,
    SshSecretResolver, SshSocket, SshTransports, SshUnresolved,
};
mod providers;
pub mod remote;
pub use lifecycle::{
    LifecycleAttempt, LifecycleAuthority, LifecycleDriver, LifecycleObservation,
    LifecycleOperation, LifecyclePower, LifecycleProvider, LifecycleSequence, LifecycleStatus,
};
pub use network::{NetworkEvent, NetworkHandle, NetworkOperation};
use providers::{ActiveProviders, Receipts};
pub use providers::{CapabilityProvider, HostCapabilityProvider, ProviderBindings};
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

    /// The live private agent attachment for a platform-managed execution.
    /// The supervisor must provide an execution-private staging parent on
    /// the workspace filesystem before exposing this attachment.
    fn managed_agent_generation(&self, _target: LeaseTarget) -> Option<NonZeroU64> {
        None
    }

    fn providers(&self, _target: LeaseTarget) -> ProviderBindings {
        ProviderBindings::guest()
    }

    fn lifecycle(&self, _target: LeaseTarget) -> Option<Arc<LifecycleProvider>> {
        None
    }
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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileTransferRoute {
    ManagedAgent,
    Ssh,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetAdvertisement {
    pub channel: Uuid,
    pub advertisement: Advertisement,
    #[serde(
        default,
        rename = "fileTransferRoute",
        skip_serializing_if = "Option::is_none"
    )]
    pub file_transfer_route: Option<FileTransferRoute>,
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
    fn open_display(
        &self,
        _caller: CapabilityCaller,
        _channel: Uuid,
        _args: contract::DisplayFrames,
    ) -> CapabilityFuture<'_, DisplayStream> {
        Box::pin(async { Err(ErrorCode::CapabilityUnsupported) })
    }

    fn advertisement(&self, caller: CapabilityCaller) -> CapabilityFuture<'_, TargetAdvertisement>;
    fn invoke(&self, caller: CapabilityCaller, call: CapabilityCall)
        -> CapabilityFuture<'_, Reply>;
    fn channel_end(&self, _caller: CapabilityCaller, _channel: Uuid) -> CapabilityFuture<'_, ()> {
        Box::pin(pending())
    }

    fn invoke_lifecycle(
        &self,
        _caller: CapabilityCaller,
        _channel: Uuid,
        _operation_id: Option<Uuid>,
        _operation: LifecycleOperation,
    ) -> CapabilityFuture<'_, ()> {
        Box::pin(async { Err(ErrorCode::CapabilityUnsupported) })
    }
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
    authorise_target(store, clock, QueryKind::LeaseTarget { scope, verifier }).await
}

async fn authorise_target(
    store: &impl Store,
    clock: &ClockProgress,
    kind: QueryKind,
) -> CapabilityResult<LeaseTarget> {
    let result = timeout(CAPABILITY_CONNECT_TIMEOUT, async {
        let view = store
            .read(Query {
                actor: Actor::Internal,
                at: now(),
                kind,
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
    dispatched: Option<Arc<AtomicBool>>,
    managed_generation: Option<NonZeroU64>,
    request: Request,
    reply: oneshot::Sender<CapabilityResult<Reply>>,
    queue_slot: OwnedSemaphorePermit,
}

struct LifecycleCall {
    operation: LifecycleOperation,
    id: Uuid,
    reply: oneshot::Sender<CapabilityResult<()>>,
    queue_slot: OwnedSemaphorePermit,
}

#[derive(Clone)]
enum SessionState {
    Connecting,
    Open(Arc<ActiveProviders>),
    Closed(ErrorCode),
}

#[derive(Clone)]
struct Session {
    channel: Uuid,
    verifier: Verifier,
    calls: mpsc::Sender<Pending>,
    lifecycle: mpsc::Sender<LifecycleCall>,
    queue_slots: Arc<Semaphore>,
    network: network::Outbound,
    display_progress: Arc<Notify>,
    revoke: Arc<Notify>,
    state: watch::Receiver<SessionState>,
}

impl Session {
    fn reserve_call(&self) -> CapabilityResult<OwnedSemaphorePermit> {
        self.queue_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| ErrorCode::CapabilityBusy)
    }

    async fn ready(&mut self) -> CapabilityResult<Arc<ActiveProviders>> {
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

pub struct LocalCapabilityHop<S> {
    pub(crate) store: Arc<S>,
    pub(crate) node: Option<NodeActor>,
    pub(crate) clock: Arc<ClockProgress>,
    pub(crate) connector: Arc<dyn TargetConnector>,
    pub(crate) changes: ChangeSignal,
    pub(crate) shutdown: Option<watch::Receiver<()>>,
    sessions: Sessions,
    advertisements: AdvertisementAdmission,
}

impl<S: Store + 'static> LocalCapabilityHop<S> {
    /// Start one session registry to share between the API and node listener.
    pub async fn start(
        store: Arc<S>,
        node: NodeActor,
        connector: Arc<dyn TargetConnector>,
        changes: ChangeSignal,
        shutdown: watch::Receiver<()>,
    ) -> Arc<Self> {
        let clock = ClockProgress::start(&store, Some(shutdown.clone())).await;
        Arc::new(Self::new(
            store,
            Some(node),
            clock,
            connector,
            changes,
            Some(shutdown),
        ))
    }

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

    fn invoke_ordered(
        &self,
        caller: CapabilityCaller,
        call: CapabilityCall,
        managed_generation: Option<NonZeroU64>,
        dispatched: Option<Arc<AtomicBool>>,
    ) -> CapabilityFuture<'_, Reply> {
        Box::pin(async move {
            self.check(caller).await?;
            let mut session = self.session(caller, Some(call.channel))?;
            let advertisement = session.ready().await?;
            if let Some(generation) = managed_generation {
                if advertisement.guest_generation != Some(generation)
                    || !advertisement.guest_transfer(call.request.operation)
                {
                    return Err(ErrorCode::CapabilityChannelLost);
                }
            }
            if advertisement.provider(call.request.operation).is_none() {
                return Ok(Reply::Error(contract::Error::CapabilityUnsupported));
            }
            if call.request.operation.capability() == contract::Capability::Network
                || call.request.operation == contract::Operation::DisplayFrames
            {
                return Err(ErrorCode::UpgradeRequired);
            }
            call.request.validate_arguments().map_err(contract_error)?;
            let queue_slot = session.reserve_call()?;
            let (reply, result) = oneshot::channel();
            match session.calls.try_send(Pending {
                dispatched,
                managed_generation,
                request: call.request,
                reply,
                queue_slot,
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
        let (lifecycle, lifecycle_calls) = mpsc::channel(CAPABILITY_QUEUE_DEPTH);
        let (network, opens, lane) = network::channels();
        let (status, state) = watch::channel(SessionState::Connecting);
        let display_progress = Arc::new(Notify::new());
        let revoke = Arc::new(Notify::new());
        let session = Session {
            channel,
            verifier: caller.verifier,
            calls,
            lifecycle,
            queue_slots: Arc::new(Semaphore::new(CAPABILITY_QUEUE_DEPTH)),
            network,
            display_progress: display_progress.clone(),
            revoke: revoke.clone(),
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
            let (error, completed) = {
                let lifecycle = connector.lifecycle(caller.target);
                let bindings = connector.providers(caller.target);
                let fence = LeaseAuthority {
                    store: &*store,
                    clock: &clock,
                    caller,
                };
                let lifecycle_changes = changes.clone();
                let monitor = monitor(&*store, &clock, caller, changes, shutdown);
                tokio::pin!(monitor);
                let exit = tokio::select! {
                    biased;
                    error = &mut monitor => SessionExit::End(error),
                    () = revoke.notified() => SessionExit::End(ErrorCode::CapabilityChannelLost),
                    lifecycle = next_lifecycle(&fence, lifecycle.as_ref(), lifecycle_calls) => lifecycle,
                    error = run(
                        &fence,
                        channel,
                        &*connector,
                        &bindings,
                        lifecycle.as_deref(),
                        &status,
                        Inputs { calls: inbound, opens, network: lane, display_progress },
                    ) => SessionExit::End(error),
                };
                bindings.disconnected(caller.target, channel).await;
                match exit {
                    SessionExit::End(error) => (error, None),
                    SessionExit::Lifecycle(prepared, reply) => {
                        // The ordered agent driver and Network lane were dropped
                        // before any power effect can run.
                        status.send_replace(SessionState::Closed(ErrorCode::CapabilityChannelLost));
                        let result = tokio::select! {
                            biased;
                            error = &mut monitor => Err(error),
                            error = monitor_lifecycle(&fence, lifecycle_changes) => Err(error),
                            result = prepared.execute(&fence) => result,
                        };
                        (ErrorCode::CapabilityChannelLost, Some((reply, result)))
                    }
                }
            };
            if let Ok(mut sessions) = registry.lock() {
                sessions.remove(&scope);
            }
            drop(store);
            drop(shutdown_guard);
            status.send_replace(SessionState::Closed(error));
            if let Some((reply, result)) = completed {
                let _ = reply.send(result);
            }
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
            use contract::Operation::{NetworkForward, NetworkTunnel};
            let providers = session.ready().await?;
            let bound = match operation {
                NetworkOperation::Tunnel { .. } => NetworkTunnel,
                NetworkOperation::Forward { .. } | NetworkOperation::Accept { .. } => {
                    NetworkForward
                }
            };
            match providers.provider(bound) {
                Some(CapabilityProvider::Guest) => session.network.open(operation),
                _ => Err(ErrorCode::CapabilityUnsupported),
            }
        })
    }

    fn open_display(
        &self,
        caller: CapabilityCaller,
        channel: Uuid,
        args: contract::DisplayFrames,
    ) -> CapabilityFuture<'_, DisplayStream> {
        Box::pin(async move {
            self.check(caller).await?;
            let mut session = self.session(caller, Some(channel))?;
            let active = session.ready().await?;
            let Some(CapabilityProvider::Host(provider)) =
                active.provider(contract::Operation::DisplayFrames)
            else {
                return Err(ErrorCode::CapabilityUnsupported);
            };
            let mut stream = provider.open_display(caller.target, channel, args).await?;
            self.check(caller).await?;
            stream.progress = Some(session.display_progress);
            Ok(stream)
        })
    }

    fn advertisement(&self, caller: CapabilityCaller) -> CapabilityFuture<'_, TargetAdvertisement> {
        Box::pin(async move {
            let _permit = self.advertisements.take(caller.target.scope)?;
            self.check(caller).await?;
            let mut session = self.session(caller, None)?;
            let advertisement = session.ready().await?;
            let file_transfer_route =
                remote::local_route(self, caller.target, &advertisement).await;
            revalidate(&*self.store, &self.clock, caller).await?;
            Ok(TargetAdvertisement {
                channel: session.channel,
                advertisement: advertisement.advertisement.clone(),
                file_transfer_route,
            })
        })
    }

    fn invoke(
        &self,
        caller: CapabilityCaller,
        call: CapabilityCall,
    ) -> CapabilityFuture<'_, Reply> {
        self.invoke_ordered(caller, call, None, None)
    }

    fn channel_end(&self, caller: CapabilityCaller, channel: Uuid) -> CapabilityFuture<'_, ()> {
        Box::pin(async move { Err(self.session(caller, Some(channel))?.failure().await) })
    }

    fn invoke_lifecycle(
        &self,
        caller: CapabilityCaller,
        channel: Uuid,
        operation_id: Option<Uuid>,
        operation: LifecycleOperation,
    ) -> CapabilityFuture<'_, ()> {
        Box::pin(async move {
            self.check(caller).await?;
            let mut session = self.session(caller, Some(channel))?;
            if !session.ready().await?.lifecycle {
                return Err(ErrorCode::CapabilityUnsupported);
            }
            let operation_id = operation_id
                .filter(|id| !id.is_nil())
                .ok_or(ErrorCode::InvalidRequest)?;
            let queue_slot = session.reserve_call()?;
            let (reply, result) = oneshot::channel();
            match session.lifecycle.try_send(LifecycleCall {
                operation,
                id: operation_id,
                reply,
                queue_slot,
            }) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => return Err(ErrorCode::CapabilityBusy),
                Err(mpsc::error::TrySendError::Closed(_)) => return Err(session.failure().await),
            }
            let result = match result.await {
                Ok(reply) => reply,
                Err(_) => return Err(session.failure().await),
            };
            self.check(caller).await?;
            result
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

struct LeaseAuthority<'a, S> {
    store: &'a S,
    clock: &'a ClockProgress,
    caller: CapabilityCaller,
}

impl<S: Store> LifecycleAuthority for LeaseAuthority<'_, S> {
    fn check(&self) -> CapabilityFuture<'_, ()> {
        Box::pin(async move {
            let kind = QueryKind::LifecycleLeaseTarget {
                scope: self.caller.target.scope,
                verifier: self.caller.verifier,
            };
            match authorise_target(self.store, self.clock, kind).await {
                Ok(target) if target == self.caller.target => Ok(()),
                Ok(_) | Err(ErrorCode::NotFound) => Err(ErrorCode::CapabilityLeaseEnded),
                Err(error) => Err(error),
            }
        })
    }
}

async fn monitor_lifecycle(
    authority: &dyn LifecycleAuthority,
    mut changes: watch::Receiver<()>,
) -> ErrorCode {
    let mut tick = interval(CAPABILITY_REVOCATION_POLL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = changes.changed() => {}
            _ = tick.tick() => {}
        }
        if let Err(error) = authority.check().await {
            return error;
        }
    }
}

enum SessionExit {
    End(ErrorCode),
    Lifecycle(lifecycle::Prepared, oneshot::Sender<CapabilityResult<()>>),
}

async fn next_lifecycle(
    authority: &LeaseAuthority<'_, impl Store>,
    provider: Option<&Arc<LifecycleProvider>>,
    mut calls: mpsc::Receiver<LifecycleCall>,
) -> SessionExit {
    let Some(provider) = provider else {
        return pending().await;
    };
    while let Some(call) = calls.recv().await {
        let LifecycleCall {
            operation,
            id,
            reply,
            queue_slot,
        } = call;
        drop(queue_slot);
        if reply.is_closed() {
            continue;
        }
        let prepared = async {
            authority.check().await?;
            provider
                .prepare(authority.caller.target, id, operation)
                .await
        }
        .await;
        let result = match prepared {
            Ok(lifecycle::Admission::Apply(prepared)) => {
                return SessionExit::Lifecycle(prepared, reply);
            }
            Ok(lifecycle::Admission::Replay(result)) => result,
            Err(error) => Err(error),
        };
        let _ = reply.send(result);
    }
    pending().await
}

struct Inputs {
    calls: mpsc::Receiver<Pending>,
    opens: mpsc::Receiver<network::Open>,
    network: network::Lane,
    display_progress: Arc<Notify>,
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
    authority: &LeaseAuthority<'_, impl Store>,
    channel: Uuid,
    connector: &dyn TargetConnector,
    bindings: &ProviderBindings,
    lifecycle: Option<&LifecycleProvider>,
    status: &watch::Sender<SessionState>,
    Inputs {
        mut calls,
        mut opens,
        mut network,
        display_progress,
    }: Inputs,
) -> ErrorCode {
    let caller = authority.caller;
    let store = authority.store;
    let clock = authority.clock;
    let mut host_idle = Instant::now() + CAPABILITY_SESSION_IDLE;
    let mut receipts = Receipts::default();
    let (mut driver, active, expected_generation) = loop {
        let expected = match lifecycle {
            Some(lifecycle) if bindings.uses_guest() => lifecycle.agent(caller.target).await,
            _ => None,
        };
        let connect = async {
            let connection = connector.connect(caller.target).await?;
            if expected.is_some_and(|generation| generation != connection.generation) {
                return Err(ErrorCode::CapabilityChannelLost);
            }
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
            .map(|driver| (driver, connection.generation))
            .map_err(|_| ErrorCode::CapabilityChannelLost)
        };
        let connection = if bindings.uses_guest() && (lifecycle.is_none() || expected.is_some()) {
            timeout(CAPABILITY_CONNECT_TIMEOUT, connect)
                .await
                .unwrap_or(Err(ErrorCode::CapabilityChannelLost))
                .map(Some)
        } else {
            Ok(None)
        };
        let active = match bindings.clone().negotiate(
            caller.target,
            connection
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .map(|(driver, _)| driver.advertisement()),
            lifecycle.is_some(),
        ) {
            Ok(mut active) => {
                active.guest_generation = connection
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .map(|(_, generation)| *generation);
                Arc::new(active)
            }
            Err(error) => return error,
        };
        if active.advertisement.operations.is_empty() {
            if let Err(error) = &connection {
                return *error;
            }
        }
        status.send_replace(SessionState::Open(active.clone()));
        if let Some((driver, _)) = connection.ok().flatten() {
            break (driver, active, expected);
        }
        let poll_guest = lifecycle.is_some() && bindings.uses_guest();
        let now = Instant::now();
        let refresh = now + CAPABILITY_REVOCATION_POLL;
        loop {
            let when = if poll_guest {
                refresh.min(host_idle)
            } else {
                host_idle
            };
            let call = tokio::select! {
                call = tokio::time::timeout_at(when, calls.recv()) => call,
                () = display_progress.notified() => {
                    host_idle = Instant::now() + CAPABILITY_SESSION_IDLE;
                    continue;
                }
            };
            match call {
                Err(_) if poll_guest && refresh < host_idle => break,
                Err(_) | Ok(None) => return ErrorCode::CapabilityChannelLost,
                Ok(Some(call)) => {
                    let Pending {
                        reply: owner,
                        request,
                        queue_slot,
                        ..
                    } = call;
                    drop(queue_slot);
                    if owner.is_closed() {
                        continue;
                    }
                    let reply = match authority.check().await {
                        Ok(()) => {
                            invoke_host_with_receipt(
                                &active,
                                &mut receipts,
                                caller.target,
                                channel,
                                request,
                            )
                            .await
                        }
                        Err(error) => Err(error),
                    };
                    if matches!(reply, Err(ErrorCode::CapabilityChannelLost)) {
                        return ErrorCode::CapabilityChannelLost;
                    }
                    let _ = owner.send(reply);
                    host_idle = Instant::now() + CAPABILITY_SESSION_IDLE;
                }
            }
        }
    };
    tracing::info!(lease_id = %caller.target.scope.lease_id, %channel, "capability session opened");
    let mut id = 0u64;
    let mut mutation_high_water = 0;
    loop {
        let Some(next) = id.checked_add(1) else {
            return ErrorCode::CapabilityChannelLost;
        };
        let mut waiting: Option<Work> = None;
        let idle = Instant::now();
        let mut replay = None;
        let mut guest_drift = false;
        let mut displayed = false;
        let event = loop {
            let outbound = async {
                loop {
                    if waiting.is_none() {
                        waiting = Some(tokio::select! {
                            Some(call) = calls.recv() => Work::Call(call),
                            Some(open) = opens.recv() => Work::Network(open),
                            () = display_progress.notified() => {
                                displayed = true;
                                return None;
                            }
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
                    let is_guest = match work {
                        Work::Network(_) => true,
                        Work::Call(call) => matches!(
                            active.provider(call.request.operation),
                            Some(CapabilityProvider::Guest)
                        ),
                    };
                    if let Some(lifecycle) = lifecycle.filter(|_| is_guest) {
                        guest_drift = lifecycle.agent(caller.target).await != expected_generation;
                        if guest_drift {
                            return None;
                        }
                    }
                    let Work::Call(call) = work else { return None };
                    if call.managed_generation.is_some_and(|generation| {
                        connector.managed_agent_generation(caller.target) != Some(generation)
                    }) {
                        if let Some(work) = waiting.take() {
                            work.fail(ErrorCode::CapabilityChannelLost);
                        }
                        continue;
                    }
                    if active.has_host() {
                        replay = receipts.check(&call.request);
                        if replay.is_some() {
                            return None;
                        }
                    }
                    if matches!(
                        active.provider(call.request.operation),
                        Some(CapabilityProvider::Host(_))
                    ) {
                        return None;
                    }
                    // A partial write may already reach the guest.
                    if let Some(dispatched) = &call.dispatched {
                        dispatched.store(true, Ordering::Release);
                    }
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
        if displayed && matches!(event, Ok(None)) {
            continue;
        }
        if guest_drift {
            return ErrorCode::CapabilityChannelLost;
        }
        let Some(work) = waiting else {
            return ErrorCode::CapabilityChannelLost;
        };
        let Pending {
            reply: owner,
            request,
            queue_slot,
            ..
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
        drop(queue_slot);
        if let Some(replay) = replay {
            if !matches!(event, Ok(None)) {
                return ErrorCode::CapabilityChannelLost;
            }
            let _ = owner.send(replay);
            continue;
        }
        let receipt_request = active.has_host().then(|| request.clone());
        if matches!(
            active.provider(request.operation),
            Some(CapabilityProvider::Host(_))
        ) {
            if !matches!(event, Ok(None)) {
                return ErrorCode::CapabilityChannelLost;
            }
            let host = invoke_host(&active, caller.target, channel, request);
            tokio::pin!(host);
            let mut completed = None;
            let result = loop {
                // Wake the driver normally when a host call finishes. Dropping
                // drive while it owns the reader would disconnect the guest.
                let wake = async {
                    completed = Some((&mut host).await);
                    None
                };
                match network.drive(&mut driver, wake, None).await {
                    Ok(None) => break completed.unwrap_or(Err(ErrorCode::Internal)),
                    Ok(Some(DriverEvent::Received(Message::Pong { .. }))) => {}
                    _ => return ErrorCode::CapabilityChannelLost,
                }
            };
            if matches!(result, Err(ErrorCode::CapabilityChannelLost)) {
                return ErrorCode::CapabilityChannelLost;
            }
            if let Some(request) = receipt_request {
                receipts.record(&request, &result, &active.advertisement.limits);
            }
            let _ = owner.send(result);
            continue;
        }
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
                        let reply = Ok(reply);
                        if let Some(request) = receipt_request {
                            receipts.record(&request, &reply, &active.advertisement.limits);
                        }
                        let _ = owner.send(reply);
                    }
                    _ => return ErrorCode::CapabilityChannelLost,
                }
            }
            Ok(Some(DriverEvent::Refused(fault))) => {
                match refused_call(fault, reconnect.then_some(&request), &driver) {
                    Some(error) => {
                        let _ = owner.send(Err(error));
                    }
                    None => return ErrorCode::CapabilityChannelLost,
                }
            }
            _ => return ErrorCode::CapabilityChannelLost,
        }
    }
}

/// The driver refuses a frame before writing it, leaving the session as it
/// was. Answer the call when the refusal is about this call alone: its size,
/// the stream admission a terminal reconnect needs, or its terminal handle.
/// Any other refusal still ends the channel.
fn refused_call<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    fault: wire::Fault,
    reconnect: Option<&Request>,
    driver: &NodeDriver<R, W>,
) -> Option<ErrorCode> {
    match (fault, reconnect) {
        (wire::Fault::FrameSize, _) => Some(ErrorCode::PayloadTooLarge),
        (wire::Fault::Limit, Some(_)) if !driver.can_reserve_stream() => {
            Some(ErrorCode::CapabilityBusy)
        }
        (wire::Fault::Unexpected, Some(request))
            if request
                .args::<contract::TerminalRead>()
                .is_ok_and(|terminal| terminal.session == 0) =>
        {
            Some(ErrorCode::InvalidRequest)
        }
        _ => None,
    }
}

async fn invoke_host_with_receipt(
    active: &ActiveProviders,
    receipts: &mut Receipts,
    target: LeaseTarget,
    channel: Uuid,
    request: Request,
) -> CapabilityResult<Reply> {
    if let Some(reply) = receipts.check(&request) {
        return reply;
    }
    let reply = invoke_host(active, target, channel, request.clone()).await;
    if !matches!(reply, Err(ErrorCode::CapabilityChannelLost)) {
        receipts.record(&request, &reply, &active.advertisement.limits);
    }
    reply
}

async fn invoke_host(
    active: &ActiveProviders,
    target: LeaseTarget,
    channel: Uuid,
    request: Request,
) -> CapabilityResult<Reply> {
    let Some(CapabilityProvider::Host(provider)) = active.provider(request.operation) else {
        return Err(ErrorCode::CapabilityUnsupported);
    };
    // Host providers answer under the contract version the session advertised.
    let contract = contract::ContractVersion::from_wire(active.advertisement.version)
        .ok_or(ErrorCode::CapabilityChannelLost)?;
    let validator = request.success_validator(contract);
    let reply = timeout(
        Deadlines::default().request,
        provider.invoke(target, channel, request),
    )
    .await
    // The provider future was dropped and may have an in-flight effect or handle.
    .map_err(|_| ErrorCode::CapabilityChannelLost)??;
    if serde_json::to_vec(&reply).map_or(true, |encoded| encoded.len() > wire::MAX_FRAME_BYTES) {
        return Err(ErrorCode::CapabilityChannelLost);
    }
    match &reply {
        Reply::Ok(value) if !validator(value) => Err(ErrorCode::CapabilityChannelLost),
        Reply::Unknown | Reply::Error(contract::Error::Unknown) => {
            Err(ErrorCode::CapabilityChannelLost)
        }
        _ => Ok(reply),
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
#[path = "capability_host/lane_tests.rs"]
mod lane_tests;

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
