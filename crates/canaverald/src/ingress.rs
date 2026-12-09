//! An ingress data plane driven by a complete authenticated projection.
//! The caller prepares packet-gated sockets outside the forwarding reactor.

use canaveral_domain::{
    Collection, IngressBackend, IngressProjection, IngressPublication, IngressRetirement,
    NodeActor, Object, PermanentKind, ProjectScope, INGRESS_ACTIVATION_MARGIN_SECONDS,
    INGRESS_GRANT_SECONDS, INGRESS_PROJECTION_VERSION, MAX_INGRESS_BINDS,
    MAX_INGRESS_LISTENERS_PER_NODE,
};
use canaveral_supervisor::BootClock;
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use uuid::Uuid;

mod challenge;
mod http;
mod https;
mod reactor;
pub use challenge::ChallengeResponder;
pub use https::{AdmittedSocket, HostnameWorker, HttpsHostnameStatus, HttpsRefusal, HttpsStatus};
#[cfg(test)]
mod tests;

pub const MAX_SNAPSHOT_AGE: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const WATCH_INTERVAL: Duration = Duration::from_millis(20);
const BUFFER_BYTES: usize = 16 * 1024;
const ACCEPT_QUEUE: usize = 64;

/// Reserve two descriptors per listener slot for the socket and its namespace.
/// Forwarded connections also use one socket at each end.
pub fn descriptor_budget_allows(limit: Option<u64>, listeners: u16, connections: u16) -> bool {
    const EXECUTOR_RESERVE: u64 = 1_024;
    let demand = EXECUTOR_RESERVE
        + ACCEPT_QUEUE as u64
        + http::ACCEPT_QUEUE as u64
        + 2 * u64::from(listeners)
        + 2 * u64::from(connections);
    limit.is_none_or(|limit| demand <= limit)
}

/// An independent, suspend-counting clock for forwarding and deadline tests.
pub trait Clock: Send + Sync + 'static {
    fn sample(&self) -> Option<(Uuid, u64)>;
}

impl Clock for BootClock {
    fn sample(&self) -> Option<(Uuid, u64)> {
        self.sample_non_decreasing()
            .map(|(boot, now)| (boot, now.0))
    }
}

/// The adapter verifies its guard and local attachment or remote path before
/// handing the reactor a connection. It dials the exact endpoint from the
/// route's source attachment. Use nonblocking operations in this callback.
pub trait Connector: Send + Sync + 'static {
    fn connect<'a>(
        &'a self,
        publication: &'a IngressPublication,
        backend: IngressBackend,
    ) -> Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send + 'a>>;
}

/// Refuse unsafe socket addresses locally even if a projection includes one.
pub fn bind_public(address: SocketAddr) -> io::Result<std::net::TcpListener> {
    let ip = address.ip().to_canonical();
    if ip.is_unspecified() || ip.is_loopback() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(target_os = "linux")]
    {
        let socket = socket2::Socket::new(
            socket2::Domain::for_address(address),
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )?;
        // A listener must be able to return after a grant lapses while
        // previously closed connections still have TCP state.
        socket.set_reuse_address(true)?;
        socket.bind(&address.into())?;
        socket.listen(128)?;
        Ok(socket.into())
    }
    #[cfg(not(target_os = "linux"))]
    std::net::TcpListener::bind(address)
}

/// A listener already installed and read back by the packet gate.
pub struct BoundPort {
    pub route: Object,
    pub generation: u64,
    pub listener: std::net::TcpListener,
}

/// Backend and bind preparation happens outside the forwarding reactor.
pub trait Platform: Send + Sync + 'static {
    fn connector(&self) -> Arc<dyn Connector>;

    fn prepare<'a>(
        &'a self,
        projection: &'a IngressProjection,
        horizon: Horizon,
        already_bound: &'a [BoundAddress],
    ) -> Pin<Box<dyn Future<Output = io::Result<PreparedPorts>> + Send + 'a>>;

    /// Verify that the exact packet gate and attachment for this retirement
    /// are closed, including across restart.
    fn withdrawn(
        &self,
        retirement: IngressRetirement,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>>;
}

pub struct PreparedPorts {
    pub ports: Vec<BoundPort>,
    pub gates: BTreeMap<(Object, u64), GateWindow>,
    pub address_in_use: BTreeSet<(Object, u64)>,
}

/// Local boot-clock cutoffs of a successfully installed packet gate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GateWindow {
    pub accept_until: u64,
    pub flow_until: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BoundAddress {
    pub listener: IngressRetirement,
    pub address: SocketAddr,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Horizon {
    pub boot: Uuid,
    /// Sampled immediately before dispatching the authenticated request.
    pub sent_nanos: u64,
    /// The exact independent node-lease cutoff on this boot clock.
    pub lease_deadline_nanos: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    ProjectConnectionShareExhausted,
    NodeConnectionLimitExhausted,
}

/// Closed listener and stream evidence. The caller must persist a retirement
/// floor before sending acknowledgements to control.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Report {
    pub closed: Vec<IngressRetirement>,
    pub listening: Vec<IngressRetirement>,
    pub bound: Vec<BoundAddress>,
    pub refused: Vec<(IngressRetirement, Refusal)>,
}

pub struct Engine {
    commands: Option<mpsc::Sender<Update>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Engine {
    pub fn spawn(
        node: NodeActor,
        clock: Arc<dyn Clock>,
        connector: Arc<dyn Connector>,
    ) -> io::Result<Self> {
        Self::spawn_inner(
            node,
            clock,
            connector,
            Box::new(http::bind),
            #[cfg(test)]
            false,
        )
    }

    /// Enable the port 443 front using an authenticated local certificate
    /// delivery and worker adapter. The ordinary engine leaves HTTPS dormant.
    pub fn spawn_with_https(
        node: NodeActor,
        clock: Arc<dyn Clock>,
        connector: Arc<dyn Connector>,
        worker: Box<dyn HostnameWorker>,
    ) -> io::Result<Self> {
        Self::spawn_configured(
            node,
            clock,
            connector,
            Box::new(http::bind),
            Some((Box::new(https::bind), worker)),
            #[cfg(test)]
            false,
        )
    }

    fn spawn_inner(
        node: NodeActor,
        clock: Arc<dyn Clock>,
        connector: Arc<dyn Connector>,
        http_bind: http::Binder,
        #[cfg(test)] fail_first_accept: bool,
    ) -> io::Result<Self> {
        Self::spawn_configured(
            node,
            clock,
            connector,
            http_bind,
            None,
            #[cfg(test)]
            fail_first_accept,
        )
    }

    fn spawn_configured(
        node: NodeActor,
        clock: Arc<dyn Clock>,
        connector: Arc<dyn Connector>,
        http_bind: http::Binder,
        https: Option<https::Configuration>,
        #[cfg(test)] fail_first_accept: bool,
    ) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (sender, receiver) = mpsc::channel(1);
        let thread = std::thread::Builder::new()
            .name("canaveral-ingress".into())
            .spawn(move || {
                runtime.block_on(reactor::run(
                    node,
                    clock,
                    connector,
                    (http_bind, https),
                    receiver,
                    #[cfg(test)]
                    fail_first_accept,
                ))
            })?;
        Ok(Self {
            commands: Some(sender),
            thread: Some(thread),
        })
    }

    /// The reactor owns accepted streams and sockets from this point. A
    /// failed or stalled caller cannot extend the current forwarding horizon.
    pub async fn reconcile(
        &self,
        horizon: Horizon,
        projection: IngressProjection,
        ports: Vec<BoundPort>,
    ) -> io::Result<Report> {
        self.apply(horizon, projection, ports, None).await
    }

    pub async fn reconcile_prepared(
        &self,
        horizon: Horizon,
        projection: IngressProjection,
        prepared: PreparedPorts,
    ) -> io::Result<Report> {
        self.apply(horizon, projection, prepared.ports, Some(prepared.gates))
            .await
    }

    async fn apply(
        &self,
        horizon: Horizon,
        projection: IngressProjection,
        ports: Vec<BoundPort>,
        gates: Option<BTreeMap<(Object, u64), GateWindow>>,
    ) -> io::Result<Report> {
        let (result, reply) = oneshot::channel();
        self.commands
            .as_ref()
            .ok_or_else(closed)?
            .send(Update::Apply {
                projection,
                horizon,
                ports,
                gates,
                result,
            })
            .await
            .map_err(|_| closed())?;
        reply.await.map_err(|_| closed())?
    }

    /// Close every socket when the authenticated controller explicitly
    /// rejects this node's authority.
    pub async fn suspend(&self) -> io::Result<()> {
        let (result, reply) = oneshot::channel();
        self.commands
            .as_ref()
            .ok_or_else(closed)?
            .send(Update::Suspend { result })
            .await
            .map_err(|_| closed())?;
        reply.await.map_err(|_| closed())
    }

    /// Acknowledge only a fresh challenge table with all of its sockets bound.
    pub async fn challenge_acknowledgement(&self) -> io::Result<Option<u64>> {
        let (result, reply) = oneshot::channel();
        self.commands
            .as_ref()
            .ok_or_else(closed)?
            .send(Update::ChallengeAcknowledgement { result })
            .await
            .map_err(|_| closed())?;
        reply.await.map_err(|_| closed())
    }

    /// Read local HTTPS admission state and refusal counts.
    pub async fn https_status(&self) -> io::Result<HttpsStatus> {
        let (result, reply) = oneshot::channel();
        self.commands
            .as_ref()
            .ok_or_else(closed)?
            .send(Update::HttpsStatus { result })
            .await
            .map_err(|_| closed())?;
        reply.await.map_err(|_| closed())
    }

    /// Withdraw missing routes and exact backend permits before preparing any
    /// new sockets. This call can only remove authority.
    pub async fn restrict(
        &self,
        boot: Uuid,
        sent_nanos: u64,
        projection: IngressProjection,
    ) -> io::Result<Report> {
        let (result, reply) = oneshot::channel();
        self.commands
            .as_ref()
            .ok_or_else(closed)?
            .send(Update::Restrict {
                boot,
                sent_nanos,
                projection,
                result,
            })
            .await
            .map_err(|_| closed())?;
        reply.await.map_err(|_| closed())?
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.commands.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

enum Update {
    HttpsStatus {
        result: oneshot::Sender<HttpsStatus>,
    },
    ChallengeAcknowledgement {
        result: oneshot::Sender<Option<u64>>,
    },
    Suspend {
        result: oneshot::Sender<()>,
    },
    Apply {
        projection: IngressProjection,
        horizon: Horizon,
        ports: Vec<BoundPort>,
        gates: Option<BTreeMap<(Object, u64), GateWindow>>,
        result: oneshot::Sender<io::Result<Report>>,
    },
    Restrict {
        projection: IngressProjection,
        boot: Uuid,
        sent_nanos: u64,
        result: oneshot::Sender<io::Result<Report>>,
    },
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ListenerKey {
    route: Object,
    generation: u64,
    address: SocketAddr,
}

#[derive(Clone, Copy, Debug)]
struct StreamKey {
    route: Object,
    generation: u64,
    backend: IngressBackend,
}

#[derive(Clone)]
struct Policy {
    boot: Uuid,
    deadline: u64,
    fresh_until: u64,
    sent: u64,
    control_clock: u64,
    node_limit: u16,
    idle_timeout: u64,
    publications: BTreeMap<Object, IngressPublication>,
    gates: Option<BTreeMap<(Object, u64), GateWindow>>,
}

impl Policy {
    fn validated(
        node: NodeActor,
        clock: &dyn Clock,
        horizon: Horizon,
        projection: &IngressProjection,
    ) -> io::Result<Self> {
        let (boot, now) = clock.sample().ok_or_else(invalid)?;
        let headroom = projection
            .grant_deadline
            .checked_sub(projection.clock)
            .ok_or_else(invalid)?;
        let lifetime = headroom
            .checked_sub(INGRESS_ACTIVATION_MARGIN_SECONDS)
            .ok_or_else(invalid)?;
        let deadline = horizon
            .sent_nanos
            .checked_add(nanos(Duration::from_secs(lifetime)))
            .ok_or_else(invalid)?
            .min(horizon.lease_deadline_nanos);
        let fresh_until = horizon
            .sent_nanos
            .checked_add(nanos(MAX_SNAPSHOT_AGE))
            .ok_or_else(invalid)?
            .min(deadline);
        if boot != horizon.boot
            || now < horizon.sent_nanos
            || now >= fresh_until
            || projection.version != INGRESS_PROJECTION_VERSION
            || projection.node != node
            || projection.revision == 0
            || headroom > INGRESS_GRANT_SECONDS + 10
            || projection.withdrawals.len() > usize::from(MAX_INGRESS_LISTENERS_PER_NODE)
            || projection.preparations.len() > usize::from(MAX_INGRESS_LISTENERS_PER_NODE)
            || projection.publications.len() > usize::from(MAX_INGRESS_LISTENERS_PER_NODE)
        {
            return Err(invalid());
        }
        let mut publications = BTreeMap::new();
        let mut scopes = BTreeMap::new();
        let mut binds = BTreeSet::new();
        for publication in &projection.publications {
            let project = project(publication.route).ok_or_else(invalid)?;
            if publication.generation == 0
                || publication.source_slice_generation == 0
                || publication.port == 0
                || publication.addresses.is_empty()
                || publication.addresses.len() > MAX_INGRESS_BINDS
                || publication.backends.len() > 32
                || publication.project_connections > projection.limits.project_connections
                || scopes
                    .insert(project, publication.project_connections)
                    .is_some_and(|share| share != publication.project_connections)
                || publication
                    .addresses
                    .iter()
                    .any(|ip| !binds.insert(SocketAddr::new(*ip, publication.port)))
                || publication.backends.iter().any(|backend| {
                    backend.permit == 0
                        || backend.port == 0
                        || backend.slice_generation == 0
                        || backend.valid_until <= projection.clock
                })
                || publications
                    .insert(publication.route, publication.clone())
                    .is_some()
            {
                return Err(invalid());
            }
        }
        if scopes.len() > 8
            || binds.len() > usize::from(projection.limits.node_listeners)
            || projection.withdrawals.iter().any(|row| {
                row.generation == 0
                    || project(row.route).is_none()
                    || publications
                        .get(&row.route)
                        .is_some_and(|active| active.generation == row.generation)
            })
        {
            return Err(invalid());
        }
        Ok(Self {
            boot,
            deadline,
            fresh_until,
            sent: horizon.sent_nanos,
            control_clock: projection.clock,
            node_limit: projection.limits.node_connections,
            idle_timeout: nanos(Duration::from_secs(u64::from(
                projection.limits.connection_idle_seconds,
            ))),
            publications,
            gates: None,
        })
    }

    fn live(&self, clock: &dyn Clock) -> bool {
        clock
            .sample()
            .is_some_and(|(boot, now)| self.boot == boot && self.sent <= now && now < self.deadline)
    }

    fn fresh(&self, clock: &dyn Clock) -> bool {
        clock.sample().is_some_and(|(boot, now)| {
            self.boot == boot && self.sent <= now && now < self.fresh_until
        })
    }

    fn permits(&self, clock: &dyn Clock, key: StreamKey) -> bool {
        self.live(clock)
            && self.publications.get(&key.route).is_some_and(|plan| {
                plan.generation == key.generation
                    && plan.backends.iter().any(|backend| {
                        same_backend(backend, &key.backend)
                            && self.gate_live(clock, key.route, backend.permit, false)
                            && clock.sample().is_some_and(|(_, now)| {
                                now.saturating_sub(self.sent)
                                    < nanos(Duration::from_secs(
                                        backend.valid_until.saturating_sub(self.control_clock),
                                    ))
                            })
                    })
            })
    }

    fn gate_live(&self, clock: &dyn Clock, route: Object, permit: u64, accepting: bool) -> bool {
        self.gates.as_ref().is_none_or(|gates| {
            gates.get(&(route, permit)).is_some_and(|gate| {
                let until = if accepting {
                    gate.accept_until
                } else {
                    gate.flow_until
                };
                clock
                    .sample()
                    .is_some_and(|(boot, now)| boot == self.boot && now < until)
            })
        })
    }

    fn listener(&self, clock: &dyn Clock, key: ListenerKey) -> bool {
        self.publications.get(&key.route).is_some_and(|plan| {
            plan.generation == key.generation
                && plan.port == key.address.port()
                && plan.addresses.contains(&key.address.ip())
                && plan
                    .backends
                    .iter()
                    .any(|backend| self.gate_live(clock, key.route, backend.permit, true))
                && plan.project_connections != 0
                && self.node_limit != 0
        })
    }
}

fn project(route: Object) -> Option<ProjectScope> {
    match route.collection {
        Collection::Permanent {
            project,
            resource_kind: PermanentKind::Route,
        } => Some(project),
        _ => None,
    }
}

fn nanos(duration: Duration) -> u64 {
    duration.as_nanos().min(u128::from(u64::MAX)) as u64
}

fn invalid() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidData)
}

fn closed() -> io::Error {
    io::Error::from(io::ErrorKind::BrokenPipe)
}

pub fn same_backend(left: &IngressBackend, right: &IngressBackend) -> bool {
    left.permit == right.permit
        && left.node == right.node
        && left.slice_generation == right.slice_generation
        && left.slice_base == right.slice_base
        && left.address == right.address
        && left.port == right.port
}
