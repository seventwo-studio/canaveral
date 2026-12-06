use crate::{now, ChangeSignal};
use canaveral_agent_protocol::{
    self as wire, Binding, Deadlines, DriverEvent, Message, NodeDriver, StreamBinding,
};
use canaveral_capability::{self as contract, Advertisement, Reply, Request};
use canaveral_domain::{
    Actor, ErrorCode, LeaseScope, LeaseTarget, Query, QueryKind, Store, Verifier, View,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::future::{pending, Future};
use std::num::NonZeroU64;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{interval, sleep_until, timeout, Instant, MissedTickBehavior};
use uuid::Uuid;

pub const MAX_CAPABILITY_SESSIONS: usize = 32;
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
    fn advertisement(&self, caller: CapabilityCaller) -> CapabilityFuture<'_, TargetAdvertisement>;
    fn invoke(&self, caller: CapabilityCaller, call: CapabilityCall)
        -> CapabilityFuture<'_, Reply>;
}

pub(crate) async fn authorise(
    store: &impl Store,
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
        if !store
            .ephemeral_clock_available()
            .await
            .map_err(|_| ErrorCode::Unavailable)?
        {
            return Err(ErrorCode::EphemeralClockUnavailable);
        }
        let View::LeaseTarget(target) = view.value else {
            return Err(ErrorCode::Internal);
        };
        Ok(target)
    })
    .await;
    result.unwrap_or(Err(ErrorCode::Unavailable))
}

async fn revalidate(store: &impl Store, caller: CapabilityCaller) -> CapabilityResult<()> {
    match authorise(store, caller.target.scope, caller.verifier).await {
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
    calls: mpsc::Sender<Pending>,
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

pub(crate) struct LocalCapabilityHop<S> {
    pub store: Arc<S>,
    pub node_id: Option<Uuid>,
    pub connector: Arc<dyn TargetConnector>,
    pub changes: ChangeSignal,
    pub shutdown: Option<watch::Receiver<()>>,
    sessions: Sessions,
}

impl<S: Store + 'static> LocalCapabilityHop<S> {
    pub(crate) fn new(
        store: Arc<S>,
        node_id: Option<Uuid>,
        connector: Arc<dyn TargetConnector>,
        changes: ChangeSignal,
        shutdown: Option<watch::Receiver<()>>,
    ) -> Self {
        Self {
            store,
            node_id,
            connector,
            changes,
            shutdown,
            sessions: Arc::default(),
        }
    }

    async fn check(&self, caller: CapabilityCaller) -> CapabilityResult<()> {
        revalidate(&*self.store, caller).await?;
        match self.node_id {
            Some(id) if id == caller.target.node.node_id => Ok(()),
            Some(_) => Err(ErrorCode::CapabilityRemote),
            None => Err(ErrorCode::CapabilityUnavailable),
        }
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
                return Ok(session.clone());
            }
        }
        if channel.is_some() {
            return Err(ErrorCode::CapabilityChannelLost);
        }
        if sessions.len() >= MAX_CAPABILITY_SESSIONS {
            return Err(ErrorCode::CapabilityBusy);
        }

        let channel = Uuid::new_v4();
        let (calls, inbound) = mpsc::channel(CAPABILITY_QUEUE_DEPTH);
        let (status, state) = watch::channel(SessionState::Connecting);
        let session = Session {
            channel,
            calls,
            state,
        };
        sessions.insert(scope, session.clone());
        let registry = self.sessions.clone();
        let store = self.store.clone();
        let connector = self.connector.clone();
        let changes = self.changes.subscribe();
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            let error = tokio::select! {
                biased;
                error = monitor(&*store, caller, changes, shutdown) => error,
                error = run(&*store, caller, channel, &*connector, &status, inbound) => error,
            };
            status.send_replace(SessionState::Closed(error));
            if let Ok(mut sessions) = registry.lock() {
                sessions.remove(&scope);
            }
            tracing::info!(lease_id = %scope.lease_id, %channel, code = error.code(), "capability session closed");
        });
        Ok(session)
    }
}

impl<S: Store + 'static> CapabilityHop for LocalCapabilityHop<S> {
    fn advertisement(&self, caller: CapabilityCaller) -> CapabilityFuture<'_, TargetAdvertisement> {
        Box::pin(async move {
            self.check(caller).await?;
            let mut session = self.session(caller, None)?;
            let advertisement = session.ready().await?;
            revalidate(&*self.store, caller).await?;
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
            revalidate(&*self.store, caller).await?;
            Ok(reply)
        })
    }
}

pub(crate) async fn monitor(
    store: &impl Store,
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
        if let Err(error) = revalidate(store, caller).await {
            return error;
        }
    }
}

async fn run(
    store: &impl Store,
    caller: CapabilityCaller,
    channel: Uuid,
    connector: &dyn TargetConnector,
    status: &watch::Sender<SessionState>,
    mut inbound: mpsc::Receiver<Pending>,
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
        let mut owner = None;
        let idle = sleep_until(Instant::now() + CAPABILITY_SESSION_IDLE);
        let outbound = async {
            while let Some(call) = inbound.recv().await {
                if call.reply.is_closed() {
                    continue;
                }
                if let Err(error) = revalidate(store, caller).await {
                    let _ = call.reply.send(Err(error));
                    continue;
                }
                if call.request.operation == contract::Operation::TerminalReconnect
                    && call
                        .request
                        .mutation
                        .is_some_and(|mutation| mutation > mutation_high_water)
                {
                    if let Ok(terminal) = call.request.args::<contract::TerminalRead>() {
                        owner = Some((call.reply, Some(call.request), None));
                        return Message::StreamOpen {
                            id: next,
                            binding: StreamBinding::Terminal { terminal },
                        };
                    }
                }
                let mutation = call.request.mutation;
                owner = Some((call.reply, None, mutation));
                return Message::Request {
                    id: next,
                    request: call.request,
                };
            }
            pending().await
        };
        let event = tokio::select! {
            event = driver.next_with(outbound) => event,
            _ = idle => return ErrorCode::CapabilityChannelLost,
        };
        let Some((owner, reconnect, mutation)) = owner else {
            return ErrorCode::CapabilityChannelLost;
        };
        match event {
            Ok(DriverEvent::Sent) => {
                id = next;
                if let Some(request) = reconnect {
                    // The WebSocket may have gone away while the shared agent
                    // channel stayed up. Detach the PTY at its validated cursor.
                    match driver.next().await {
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
                match driver.next().await {
                    Ok(Message::Reply {
                        id: reply_id,
                        reply,
                    }) if id == reply_id => {
                        let _ = owner.send(Ok(reply));
                    }
                    _ => return ErrorCode::CapabilityChannelLost,
                }
            }
            Ok(DriverEvent::Refused(wire::Fault::FrameSize)) => {
                let _ = owner.send(Err(ErrorCode::PayloadTooLarge));
            }
            _ => return ErrorCode::CapabilityChannelLost,
        }
    }
}

pub(crate) fn contract_error(error: contract::Error) -> ErrorCode {
    use contract::Error::*;
    match error {
        CapabilityUnsupported => ErrorCode::CapabilityUnsupported,
        InvalidRequest => ErrorCode::InvalidRequest,
        InvalidPath => ErrorCode::CapabilityInvalidPath,
        NotFound => ErrorCode::NotFound,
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
mod tests {
    use super::*;
    use canaveral_domain::{CredentialKind, MemoryStore, NodeActor, ProjectScope};

    #[tokio::test]
    async fn one_channel_per_lease_and_session_admission_is_bounded() {
        let hop = LocalCapabilityHop::new(
            Arc::new(MemoryStore::default()),
            Some(Uuid::from_u128(1)),
            Arc::new(RefusingConnector),
            ChangeSignal::default(),
            None,
        );
        let kind = CredentialKind::LeaseKey;
        let verifier = kind.verifier(&kind.generate().unwrap()).unwrap();
        let caller = |id| CapabilityCaller {
            target: LeaseTarget {
                scope: LeaseScope {
                    project: ProjectScope {
                        organisation_id: Uuid::from_u128(2),
                        project_id: Uuid::from_u128(3),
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
        let first = hop.session(caller(1), None).unwrap().channel;
        assert_eq!(hop.session(caller(1), None).unwrap().channel, first);
        assert!(matches!(
            hop.session(caller(2), Some(first)),
            Err(ErrorCode::CapabilityChannelLost)
        ));
        for id in 2..=MAX_CAPABILITY_SESSIONS as u128 {
            hop.session(caller(id), None).unwrap();
        }
        assert!(matches!(
            hop.session(caller(50), None),
            Err(ErrorCode::CapabilityBusy)
        ));
    }
}
