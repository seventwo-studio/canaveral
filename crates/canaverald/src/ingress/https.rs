use super::*;
use canaveral_domain::{canonical_hostname, HostnameCertificate, HostnameHttpsGrant};
use std::net::{IpAddr, Shutdown};
use tokio::task::JoinSet;

mod hello;
use hello::read_hello;

#[cfg(test)]
mod tests;

pub(super) const ACCEPT_QUEUE: usize = 16;
const PORT: u16 = 443;
const MAX_PENDING: usize = 64;
const BIND_RETRY: Duration = Duration::from_secs(1);

/// One admitted socket, including the original TLS bytes already consumed.
/// The worker must feed the prefix to its TLS implementation before reading
/// from the socket. Admission has not terminated or authenticated TLS.
pub struct AdmittedSocket {
    pub stream: TcpStream,
    pub prefix: Vec<u8>,
}

/// Adapter for independently supervised, per-hostname workers. Lifecycle
/// methods must be nonblocking. Start and reload succeed only after the exact
/// tagged certificate and private key have been delivered, verified and
/// installed locally. Reload must preserve established connections and return
/// an error with the previous worker and certificate intact if it cannot apply.
///
/// Workers enforce HTTP authority equal to the admitted SNI on every request
/// and dial only the authenticated project attachment permits. They own no
/// public listening sockets and must enforce their memory and descriptor
/// bounds. The hand-off future represents the entire socket lifetime, including
/// across a process hand-off. Cancellation, socket shutdown, and name-specific
/// closure must release the corresponding resources.
pub trait HostnameWorker: Send + 'static {
    fn start(&mut self, grant: &HostnameHttpsGrant) -> io::Result<()>;
    fn reload(&mut self, grant: &HostnameHttpsGrant) -> io::Result<()>;
    fn handoff(
        &mut self,
        grant: &HostnameHttpsGrant,
        socket: AdmittedSocket,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;
    fn close_connections(&mut self, listener: IngressRetirement);
    fn stop(&mut self, listener: IngressRetirement);
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum HttpsRefusal {
    InvalidClientHello,
    ClientHelloTimeout,
    UnservedName,
    AdmissionUnavailable,
    CertificateUnavailable,
    ListenerUnavailable,
    HostnameConnectionLimitExhausted,
    ProjectConnectionShareExhausted,
    NodeConnectionLimitExhausted,
    ClientHelloLimitExhausted,
    HandoffFailed,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct HttpsHostnameStatus {
    pub listening: bool,
    pub admitted: usize,
    pub refusals: BTreeMap<HttpsRefusal, u64>,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct HttpsStatus {
    pub hostnames: BTreeMap<String, HttpsHostnameStatus>,
    /// Refusals before a name can be attributed to an installed hostname.
    pub unattributed: BTreeMap<HttpsRefusal, u64>,
}

fn count(refusals: &mut BTreeMap<HttpsRefusal, u64>, reason: HttpsRefusal) {
    let count = refusals.entry(reason).or_default();
    *count = count.saturating_add(1);
}

pub(super) type Configuration = (http::Binder, Box<dyn HostnameWorker>);

pub(super) fn bind(ip: IpAddr) -> io::Result<std::net::TcpListener> {
    bind_public(SocketAddr::new(ip, PORT))
}

#[derive(Clone)]
struct Grant {
    projected: HostnameHttpsGrant,
    project: ProjectScope,
    flow_until: u64,
    certificate_until: u64,
}

pub(super) struct Table {
    boot: Uuid,
    sent: u64,
    fresh_until: u64,
    grants: BTreeMap<String, Grant>,
}

impl Table {
    pub(super) fn new(
        horizon: Horizon,
        projection: &IngressProjection,
        policy: &Policy,
    ) -> io::Result<Self> {
        let mut grants = BTreeMap::new();
        let mut shares: BTreeMap<_, _> = policy
            .publications
            .values()
            .filter_map(|publication| {
                Some((project(publication.route)?, publication.project_connections))
            })
            .collect();
        let addresses: BTreeSet<_> = policy
            .publications
            .values()
            .filter(|publication| publication.port == PORT)
            .flat_map(|publication| publication.addresses.iter().copied())
            .collect();
        let mut routes = BTreeSet::new();
        for row in &projection.hostname_https {
            let project = project(row.listener.route).ok_or_else(invalid)?;
            let expiry = row
                .certificate
                .lifetime
                .expires_at
                .checked_sub(projection.clock)
                .filter(|seconds| *seconds != 0)
                .ok_or_else(invalid)?;
            let certificate_until = horizon.sent_nanos.saturating_add(nanos(Duration::from_secs(
                expiry.saturating_sub(INGRESS_ACTIVATION_MARGIN_SECONDS),
            )));
            if canonical_hostname(&row.hostname).as_deref() != Ok(&row.hostname)
                || row.listener.generation == 0
                || !routes.insert(row.listener.route)
                || projection.withdrawals.contains(&row.listener)
                || row.certificate.attempt_id.is_nil()
                || row.certificate.lifetime.not_before > projection.clock
                || row.addresses.is_empty()
                || row.addresses.len() > MAX_INGRESS_BINDS
                || row.addresses.iter().any(|ip| addresses.contains(ip))
                || row.hostname_connections == 0
                || row.project_connections == 0
                || row.project_connections > projection.limits.project_connections
                || shares
                    .insert(project, row.project_connections)
                    .is_some_and(|share| share != row.project_connections)
            {
                return Err(invalid());
            }
            if grants
                .insert(
                    row.hostname.clone(),
                    Grant {
                        projected: row.clone(),
                        project,
                        flow_until: policy.deadline.min(certificate_until),
                        certificate_until,
                    },
                )
                .is_some()
            {
                return Err(invalid());
            }
        }
        Ok(Self {
            boot: horizon.boot,
            sent: horizon.sent_nanos,
            fresh_until: policy.fresh_until,
            grants,
        })
    }

    fn now(&self, clock: &dyn Clock) -> Option<u64> {
        clock
            .sample()
            .and_then(|(boot, now)| (boot == self.boot && now >= self.sent).then_some(now))
    }
}

type Accepted = (IpAddr, u64, TcpStream);
type Hello = (
    IpAddr,
    u64,
    u64,
    TcpStream,
    Result<(String, Vec<u8>), HttpsRefusal>,
);

struct Host {
    grant: Grant,
    installed: Option<Installed>,
    refusals: BTreeMap<HttpsRefusal, u64>,
}

struct Installed {
    certificate: HostnameCertificate,
    until: u64,
}

impl Host {
    fn accepts(&self, now: u64) -> bool {
        now < self.grant.flow_until
            && self.installed.as_ref().is_some_and(|installed| {
                now < installed.until && installed.certificate == self.grant.projected.certificate
            })
    }
}

struct Flow {
    address: IpAddr,
    listener: IngressRetirement,
    name: String,
    project: ProjectScope,
    certificate_until: u64,
    socket: std::net::TcpStream,
    task: JoinHandle<io::Result<()>>,
}

impl Flow {
    fn permitted(&self, host: &Host, now: Option<u64>) -> bool {
        let grant = &host.grant;
        grant.projected.listener == self.listener
            && grant.projected.addresses.contains(&self.address)
            && now.is_some_and(|now| {
                now < grant.flow_until.min(self.certificate_until)
                    && host
                        .installed
                        .as_ref()
                        .is_some_and(|installed| now < installed.until)
            })
    }

    async fn close(self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        self.task.abort();
        let _ = self.task.await;
    }
}

pub(super) struct Front {
    clock: Arc<dyn Clock>,
    bind: http::Binder,
    worker: Option<Box<dyn HostnameWorker>>,
    table: Option<Table>,
    hosts: BTreeMap<String, Host>,
    listeners: BTreeMap<IpAddr, (u64, JoinHandle<()>)>,
    retry: BTreeMap<IpAddr, u64>,
    next_listener: u64,
    accepted: mpsc::Sender<Accepted>,
    receiver: mpsc::Receiver<Accepted>,
    pending: JoinSet<Hello>,
    flows: Vec<Flow>,
    unattributed: BTreeMap<HttpsRefusal, u64>,
}

pub(super) enum Event {
    Socket(Accepted),
    Hello(Hello),
}

impl Front {
    pub(super) fn new(clock: Arc<dyn Clock>, config: Option<Configuration>) -> Self {
        let (bind, worker) = match config {
            Some((bind, worker)) => (bind, Some(worker)),
            None => (Box::new(bind) as http::Binder, None),
        };
        let (accepted, receiver) = mpsc::channel(ACCEPT_QUEUE);
        Self {
            clock,
            bind,
            worker,
            table: None,
            hosts: BTreeMap::new(),
            listeners: BTreeMap::new(),
            retry: BTreeMap::new(),
            next_listener: 0,
            accepted,
            receiver,
            pending: JoinSet::new(),
            flows: Vec::new(),
            unattributed: BTreeMap::new(),
        }
    }

    pub(super) async fn next(&mut self) -> Event {
        loop {
            tokio::select! {
                Some(socket) = self.receiver.recv() => return Event::Socket(socket),
                Some(hello) = self.pending.join_next() => {
                    if let Ok(hello) = hello {
                        return Event::Hello(hello);
                    }
                }
            }
        }
    }

    fn current(&self) -> Option<(u64, bool)> {
        let table = self.table.as_ref()?;
        let now = table.now(self.clock.as_ref())?;
        Some((now, now < table.fresh_until))
    }

    fn live_listener(&self, address: IpAddr, id: u64) -> bool {
        self.current().is_some_and(|(_, fresh)| fresh)
            && self
                .listeners
                .get(&address)
                .is_some_and(|(current, task)| *current == id && !task.is_finished())
    }

    pub(super) fn read(&mut self, (address, id, mut stream): Accepted, budget: usize) {
        if !self.live_listener(address, id) {
            return;
        }
        let refusal = if self.connections() >= budget {
            Some(HttpsRefusal::NodeConnectionLimitExhausted)
        } else if self.pending.len() >= MAX_PENDING {
            Some(HttpsRefusal::ClientHelloLimitExhausted)
        } else {
            None
        };
        if let Some(reason) = refusal {
            count(&mut self.unattributed, reason);
            return;
        }
        let until = self
            .table
            .as_ref()
            .expect("live listener has a table")
            .fresh_until;
        self.pending.spawn(async move {
            let hello = read_hello(&mut stream).await;
            (address, id, until, stream, hello)
        });
    }

    pub(super) fn admit(
        &mut self,
        (address, id, until, stream, hello): Hello,
        node_budget: usize,
        tcp_projects: &BTreeMap<ProjectScope, usize>,
    ) {
        let (name, prefix) = match hello {
            Ok(hello) => hello,
            Err(reason) => {
                count(&mut self.unattributed, reason);
                return;
            }
        };
        let Some(host) = self.hosts.get(&name) else {
            count(&mut self.unattributed, HttpsRefusal::UnservedName);
            return;
        };
        let grant = &host.grant;
        let refusal = if !self.live_listener(address, id)
            || !self
                .current()
                .is_some_and(|(now, _)| now < grant.flow_until.min(until))
            || !grant.projected.addresses.contains(&address)
        {
            Some(HttpsRefusal::AdmissionUnavailable)
        } else if !self.current().is_some_and(|(now, _)| host.accepts(now)) {
            Some(HttpsRefusal::CertificateUnavailable)
        } else if self.connections() >= node_budget {
            Some(HttpsRefusal::NodeConnectionLimitExhausted)
        } else if self.project_connections(grant.project)
            + tcp_projects
                .get(&grant.project)
                .copied()
                .unwrap_or_default()
            >= usize::from(grant.projected.project_connections)
        {
            Some(HttpsRefusal::ProjectConnectionShareExhausted)
        } else if self.flows.iter().filter(|flow| flow.name == name).count()
            >= usize::from(grant.projected.hostname_connections)
        {
            Some(HttpsRefusal::HostnameConnectionLimitExhausted)
        } else {
            None
        };
        if let Some(reason) = refusal {
            count(
                &mut self.hosts.get_mut(&name).expect("known host").refusals,
                reason,
            );
            return;
        }

        let socket = (|| {
            let original = stream.into_std()?;
            let shutdown = original.try_clone()?;
            Ok::<_, io::Error>((TcpStream::from_std(original)?, shutdown))
        })();
        let Ok((stream, socket)) = socket else {
            count(
                &mut self.hosts.get_mut(&name).expect("known host").refusals,
                HttpsRefusal::HandoffFailed,
            );
            return;
        };
        let worker = self.worker.as_mut().expect("ready host has a worker");
        let task =
            tokio::spawn(worker.handoff(&grant.projected, AdmittedSocket { stream, prefix }));
        self.flows.push(Flow {
            address,
            listener: grant.projected.listener,
            name,
            project: grant.project,
            certificate_until: grant.certificate_until,
            socket,
            task,
        });
    }

    pub(super) fn connections(&self) -> usize {
        // Count completed hand-offs until their retained shutdown descriptors
        // are reaped. Burst traffic cannot grow the descriptor count past the cap.
        self.pending.len() + self.flows.len()
    }

    pub(super) fn project_connections(&self, project: ProjectScope) -> usize {
        self.flows
            .iter()
            .filter(|flow| flow.project == project)
            .count()
    }

    pub(super) fn status(&self) -> HttpsStatus {
        let now = self.current();
        HttpsStatus {
            hostnames: self
                .hosts
                .iter()
                .map(|(name, host)| {
                    let listening = now.is_some_and(|(now, fresh)| fresh && host.accepts(now))
                        && host.grant.projected.addresses.iter().any(|address| {
                            self.listeners
                                .get(address)
                                .is_some_and(|(_, task)| !task.is_finished())
                        });
                    let admitted = self.flows.iter().filter(|flow| flow.name == *name).count();
                    (
                        name.clone(),
                        HttpsHostnameStatus {
                            listening,
                            admitted,
                            refusals: host.refusals.clone(),
                        },
                    )
                })
                .collect(),
            unattributed: self.unattributed.clone(),
        }
    }

    pub(super) async fn install(&mut self, mut table: Table) {
        let mut old = std::mem::take(&mut self.hosts);
        for (name, grant) in std::mem::take(&mut table.grants) {
            let mut host = old.remove(&name).unwrap_or_else(|| Host {
                grant: grant.clone(),
                installed: None,
                refusals: BTreeMap::new(),
            });
            if host.grant.projected.listener != grant.projected.listener {
                self.retire(host);
                host = Host {
                    grant: grant.clone(),
                    installed: None,
                    refusals: BTreeMap::new(),
                };
            }
            let now = table.now(self.clock.as_ref());
            if let Some(worker) = self.worker.as_mut() {
                if let Some(now) =
                    now.filter(|now| *now < table.fresh_until && *now < grant.flow_until)
                {
                    if host
                        .installed
                        .as_ref()
                        .is_some_and(|installed| now >= installed.until)
                    {
                        worker.close_connections(host.grant.projected.listener);
                        worker.stop(host.grant.projected.listener);
                        host.installed = None;
                    }
                    match &host.installed {
                        Some(installed) if installed.certificate == grant.projected.certificate => {
                        }
                        installed => {
                            let result = if installed.is_some() {
                                worker.reload(&grant.projected)
                            } else {
                                worker.start(&grant.projected)
                            };
                            if result.is_ok() {
                                host.installed = Some(Installed {
                                    certificate: grant.projected.certificate,
                                    until: grant.certificate_until,
                                });
                            } else {
                                count(&mut host.refusals, HttpsRefusal::CertificateUnavailable);
                            }
                        }
                    }
                }
            }
            host.grant = grant;
            self.hosts.insert(name, host);
        }
        for host in old.into_values() {
            self.retire(host);
        }
        self.table = Some(table);
        self.sweep().await;
        self.bind_listeners();
    }

    pub(super) async fn restrict(&mut self, table: &Table) {
        let Some(current) = &mut self.table else {
            return;
        };
        // A restriction may remove authority. Only an installation extends it.
        current.fresh_until = current.fresh_until.min(table.fresh_until);
        let old = std::mem::take(&mut self.hosts);
        for (name, mut host) in old {
            let Some(grant) = table
                .grants
                .get(&name)
                .filter(|grant| grant.projected.listener == host.grant.projected.listener)
            else {
                self.retire(host);
                continue;
            };
            host.grant.flow_until = host.grant.flow_until.min(grant.flow_until);
            host.grant
                .projected
                .addresses
                .retain(|address| grant.projected.addresses.contains(address));
            host.grant.projected.project_connections = host
                .grant
                .projected
                .project_connections
                .min(grant.projected.project_connections);
            host.grant.projected.hostname_connections = host
                .grant
                .projected
                .hostname_connections
                .min(grant.projected.hostname_connections);
            if host.grant.projected.addresses.is_empty() {
                self.retire(host);
            } else {
                self.hosts.insert(name, host);
            }
        }
        self.sweep().await;
    }

    fn retire(&mut self, host: Host) {
        if host.installed.is_some() {
            if let Some(worker) = self.worker.as_mut() {
                worker.close_connections(host.grant.projected.listener);
                worker.stop(host.grant.projected.listener);
            }
        }
    }

    fn addresses(&self) -> BTreeSet<IpAddr> {
        let Some((now, true)) = self.current() else {
            return BTreeSet::new();
        };
        self.hosts
            .values()
            .filter(|host| host.accepts(now))
            .flat_map(|host| host.grant.projected.addresses.iter().copied())
            .collect()
    }

    fn bind_listeners(&mut self) {
        let Some((now, true)) = self.current() else {
            return;
        };
        for address in self.addresses() {
            if self.listeners.contains_key(&address)
                || self.retry.get(&address).is_some_and(|next| now < *next)
            {
                continue;
            }
            let listener = (self.bind)(address).and_then(|listener| {
                listener.set_nonblocking(true)?;
                TcpListener::from_std(listener)
            });
            let Ok(listener) = listener else {
                self.retry
                    .insert(address, now.saturating_add(nanos(BIND_RETRY)));
                for host in self.hosts.values_mut().filter(|host| {
                    host.accepts(now) && host.grant.projected.addresses.contains(&address)
                }) {
                    count(&mut host.refusals, HttpsRefusal::ListenerUnavailable);
                }
                continue;
            };
            let Some(id) = self.next_listener.checked_add(1) else {
                return;
            };
            self.next_listener = id;
            let accepted = self.accepted.clone();
            let task = tokio::spawn(async move {
                loop {
                    let (stream, _) = reactor::accept_with_backoff(|| listener.accept()).await;
                    if accepted.try_send((address, id, stream)).is_err() {
                        tokio::task::yield_now().await;
                    }
                }
            });
            self.listeners.insert(address, (id, task));
        }
    }

    pub(super) async fn sweep(&mut self) {
        let now = self.current().map(|(now, _)| now);
        let retired: Vec<_> = self
            .hosts
            .iter_mut()
            .filter_map(|(_, host)| {
                if host.installed.as_ref().is_some_and(|installed| {
                    now.is_none_or(|now| now >= host.grant.flow_until.min(installed.until))
                }) {
                    host.installed = None;
                    Some(host.grant.projected.listener)
                } else {
                    None
                }
            })
            .collect();
        if let Some(worker) = self.worker.as_mut() {
            for listener in retired {
                worker.close_connections(listener);
                worker.stop(listener);
            }
        }
        let addresses = self.addresses();
        self.retry.retain(|address, _| addresses.contains(address));
        let retired: Vec<_> = self
            .listeners
            .iter()
            .filter_map(|(address, (_, task))| {
                (!addresses.contains(address) || task.is_finished()).then_some(*address)
            })
            .collect();
        if !retired.is_empty() {
            for address in retired {
                let (_, task) = self.listeners.remove(&address).expect("retired listener");
                reactor::finish(task).await;
            }
            // These sockets have not started admission. Drain them before
            // reporting listener closure. New accepts carry fresh listener IDs.
            while self.receiver.try_recv().is_ok() {}
        }
        if self.listeners.is_empty() {
            self.pending.shutdown().await;
        }
        let flows = self.flows.extract_if(.., |flow| {
            flow.task.is_finished()
                || !self
                    .hosts
                    .get(&flow.name)
                    .is_some_and(|host| flow.permitted(host, now))
        });
        for flow in flows.collect::<Vec<_>>() {
            if flow.task.is_finished() {
                let _ = flow.socket.shutdown(Shutdown::Both);
                if !matches!(flow.task.await, Ok(Ok(()))) {
                    if let Some(host) = self.hosts.get_mut(&flow.name) {
                        count(&mut host.refusals, HttpsRefusal::HandoffFailed);
                    }
                }
            } else {
                flow.close().await;
            }
        }
    }

    pub(super) async fn trim(
        &mut self,
        budget: usize,
        tcp_projects: &BTreeMap<ProjectScope, usize>,
    ) {
        if self.pending.len() + self.flows.len() > budget {
            self.pending.shutdown().await;
        }
        let now = self.current().map(|(now, _)| now);
        let mut hosts = BTreeMap::<Object, usize>::new();
        let mut projects = tcp_projects.clone();
        for flow in std::mem::take(&mut self.flows) {
            let host = self.hosts.get_mut(&flow.name);
            if flow.task.is_finished() {
                let _ = flow.socket.shutdown(Shutdown::Both);
                if !matches!(flow.task.await, Ok(Ok(()))) {
                    if let Some(host) = host {
                        count(&mut host.refusals, HttpsRefusal::HandoffFailed);
                    }
                }
                continue;
            }
            let host_count = hosts.entry(flow.listener.route).or_default();
            let project_count = projects.entry(flow.project).or_default();
            if self.flows.len() + self.pending.len() < budget
                && host.is_some_and(|host| {
                    let grant = &host.grant;
                    flow.permitted(host, now)
                        && *host_count < usize::from(grant.projected.hostname_connections)
                        && *project_count < usize::from(grant.projected.project_connections)
                })
            {
                *host_count += 1;
                *project_count += 1;
                self.flows.push(flow);
            } else {
                flow.close().await;
            }
        }
    }

    pub(super) async fn stop(&mut self) {
        self.table = None;
        for host in std::mem::take(&mut self.hosts).into_values() {
            self.retire(host);
        }
        self.sweep().await;
    }
}
