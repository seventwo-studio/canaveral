use super::*;
use canaverald::ingress::{
    bind_public, same_backend, BoundAddress, BoundPort, Connector, GateWindow, Horizon, Platform,
    PreparedPorts, MAX_SNAPSHOT_AGE,
};
use rustix::thread::{move_into_link_name_space, LinkNameSpaceType};
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::{SocketAddr, SocketAddrV4, TcpStream};
use std::os::fd::AsFd;
use tokio::sync::{mpsc, oneshot};

pub(super) struct Task {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<Option<()>>>,
}

impl Drop for Task {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) fn start(host: &Host) -> Result<Option<Task>, Failure> {
    if !host.settings.ingress {
        return Ok(None);
    }
    let settings = host
        .settings
        .routed_network
        .as_ref()
        .ok_or_else(|| local("ingress_requires_routed_network"))?;
    let runtime_dir = settings.mesh_runtime.clone();
    let host = host.clone();
    let subject = host.queue.subject;
    let (stop, closed) = oneshot::channel();
    let thread = threads::spawn("host-ingress", move || {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                tracing::error!(kind = ?error.kind(), "ingress runtime unavailable");
                return;
            }
        };
        runtime.block_on(async {
            tokio::select! {
                _ = closed => {},
                _ = async {
                    let platform = retry_start(|| LinuxPlatform::open(Arc::new(host.clone()))).await;
                    crate::node_enrolment::ingress::drive(
                    &host.queue.root,
                    subject,
                    Some(Arc::new(platform)),
                    |controller| std::future::ready(mesh::runtime_grant(&runtime_dir, &host.state_dir, subject, controller)),
                    |request| async {
                        let state = host.member()?;
                        let (identity, key) = state.local_identity()?;
                        if identity != subject {
                            return Err(local("host_executor_enrolment_changed"));
                        }
                        member::contact_ingress(&state, &key, request).await
                    },
                ).await
                } => {},
            }
        });
    })
    .map_err(engine_unavailable)?;
    Ok(Some(Task {
        stop: Some(stop),
        thread: Some(thread),
    }))
}

async fn retry_start<T>(mut open: impl FnMut() -> Result<T, Failure>) -> T {
    loop {
        match open() {
            Ok(platform) => return platform,
            Err(error) => tracing::warn!(
                condition = "ingress_platform_start_failed", %error, "ingress startup will retry"
            ),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[derive(Default)]
pub(super) struct Supervisor {
    task: Option<Task>,
    retry_at: Option<std::time::Instant>,
}

impl Supervisor {
    pub(super) fn poll(&mut self, host: &Host) {
        let now = std::time::Instant::now();
        if !host.settings.ingress
            || self.task.as_ref().is_some_and(|task| {
                task.thread
                    .as_ref()
                    .is_some_and(|thread| !thread.is_finished())
            })
            || self.retry_at.is_some_and(|retry| retry > now)
        {
            return;
        }
        self.task.take();
        self.retry_at = Some(now + Duration::from_secs(2));
        match start(host) {
            Ok(task) => self.task = task,
            Err(error) => tracing::warn!(
                condition = "ingress_platform_start_failed", %error, "ingress startup will retry"
            ),
        }
    }
}

type Key = (Object, Version);

fn key(retirement: IngressRetirement) -> Key {
    (retirement.route, retirement.generation)
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    retirement: IngressRetirement,
    assignment: network::AssignmentId,
    network: network::Network,
    subnet: network::Subnet,
    source: Ipv4Addr,
}

impl Row {
    fn from(publication: &IngressPublication) -> io::Result<Self> {
        Self::new(
            IngressRetirement {
                route: publication.route,
                generation: publication.generation,
            },
            publication.assignment_id,
            publication.source,
            publication.source_slice_generation,
        )
    }

    fn new(
        retirement: IngressRetirement,
        assignment: Uuid,
        source: Ipv4Addr,
        generation: Version,
    ) -> io::Result<Self> {
        let project = retirement.route.collection.project().ok_or_else(invalid)?;
        let subnet = network::Subnet {
            base: (u32::from(source) & !63).into(),
            prefix: 26,
        };
        if !subnet.routed() || !subnet.usable(source) {
            return Err(invalid());
        }
        Ok(Self {
            retirement,
            assignment: assignment.try_into().map_err(network_error)?,
            network: network::Network {
                project: project.project_id.try_into().map_err(network_error)?,
                generation: NonZeroU64::new(generation).ok_or_else(invalid)?,
            },
            subnet,
            source,
        })
    }
}

fn next_obsolete(rows: impl Iterator<Item = Row>, after: Option<Key>) -> Option<Row> {
    rows.min_by_key(|row| {
        let candidate = key(row.retirement);
        (after.is_some_and(|after| candidate <= after), candidate)
    })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    recipient: SubjectId,
    rows: Vec<Row>,
}

struct Live {
    namespace: Arc<network::NetNamespace>,
    activated: bool,
    gate: Option<InstalledGate>,
}

struct InstalledGate {
    backends: Vec<IngressBackend>,
    window: GateWindow,
}

impl InstalledGate {
    fn retains(&self, backend: &IngressBackend, now: u64) -> bool {
        now < self.window.flow_until && self.backends.iter().any(|old| same_backend(old, backend))
    }
}

struct State {
    path: PathBuf,
    journal: Journal,
    live: BTreeMap<Key, Live>,
    next: usize,
    cleanup_after: Option<Key>,
}

impl State {
    fn remember(&mut self, row: Row) -> io::Result<()> {
        if let Some(previous) = self
            .journal
            .rows
            .iter()
            .find(|row_| row_.retirement == row.retirement)
        {
            return if *previous == row {
                Ok(())
            } else {
                Err(invalid())
            };
        }
        if self.journal.rows.len() >= usize::from(MAX_INGRESS_LISTENERS_PER_NODE) {
            return Err(invalid());
        }
        self.journal.rows.push(row);
        if save(&self.path, &self.journal, true).is_err() {
            self.journal.rows.pop();
            return Err(invalid());
        }
        Ok(())
    }

    fn remove(&mut self, row: Row) -> io::Result<()> {
        let index = self
            .journal
            .rows
            .iter()
            .position(|old| *old == row)
            .ok_or_else(invalid)?;
        self.journal.rows.remove(index);
        if save(&self.path, &self.journal, true).is_err() {
            self.journal.rows.insert(index, row);
            return Err(invalid());
        }
        Ok(())
    }
}

type LocalBackends = BTreeMap<(network::Network, Version), network::AttachmentHandle>;

trait IngressHost: Send + Sync {
    fn queue(&self) -> &Queue;
    fn networks(&self) -> io::Result<std::sync::MutexGuard<'_, Networks>>;
    fn installed_prefixes(&self) -> &routed::Installed;

    fn remote_prefixes(&self) -> routed::Prefixes {
        // Discovery and ingress use the same fail-closed freshness signal.
        self.installed_prefixes()
            .read(std::time::Instant::now(), |installed| {
                installed.cloned().unwrap_or_default()
            })
    }
    fn local_backends(&self, observed_at: Instant) -> io::Result<LocalBackends>;
    fn activate_ingress(&self, row: Row) -> io::Result<()>;
}

impl IngressHost for Host {
    fn queue(&self) -> &Queue {
        &self.queue
    }

    fn networks(&self) -> io::Result<std::sync::MutexGuard<'_, Networks>> {
        Host::networks(self).map_err(|_| unavailable())
    }

    fn installed_prefixes(&self) -> &routed::Installed {
        &self.mesh_prefixes
    }

    fn local_backends(&self, observed_at: Instant) -> io::Result<LocalBackends> {
        Ok(self
            .publications()
            .map_err(|_| unavailable())?
            .values()
            .filter(|entry| {
                !entry.consumer_refused
                    && entry.local_until.is_some_and(|until| observed_at < until)
            })
            .map(|entry| ((entry.network, entry.work.permit.id), entry.handle))
            .collect())
    }

    fn activate_ingress(&self, row: Row) -> io::Result<()> {
        let settings = self.settings.routed_network.as_ref().ok_or_else(invalid)?;
        let (boot, identity) = self
            .networks()
            .map_err(|_| unavailable())?
            .controller
            .routed_boundary(row.subnet)
            .map_err(network_error)?;
        save(
            &settings.project_guard,
            &mesh::ProjectGuard {
                boot,
                device: identity.device,
                inode: identity.inode,
            },
            true,
        )
        .map_err(|_| unavailable())?;
        let project = row
            .retirement
            .route
            .collection
            .project()
            .ok_or_else(invalid)?;
        let generation = row.network.generation.get();
        let (networks, _) = self
            .network_sync(
                Some(placement::NetworkChange::Activate {
                    project,
                    generation,
                    range_base: self.settings.range.base,
                    range_prefix: self.settings.range.prefix,
                }),
                None,
            )
            .map_err(|_| unavailable())?;
        if !networks.iter().any(|entry| {
            entry.project == project
                && entry.slice.routed
                && entry.slice.generation == generation
                && entry.slice.base == row.subnet.base
                && entry.slice.node == self.queue.subject.actor()
        }) {
            return Err(unavailable());
        }
        Ok(())
    }
}

#[derive(Clone)]
struct LinuxPlatform {
    host: Arc<dyn IngressHost>,
    state: Arc<Mutex<State>>,
    dialer: Arc<Dialer>,
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn unavailable() -> io::Error {
    io::ErrorKind::NotConnected.into()
}

fn network_error(_: network::Error) -> io::Error {
    unavailable()
}

impl LinuxPlatform {
    fn open(host: Arc<dyn IngressHost>) -> Result<Self, Failure> {
        let path = host.queue().root.join("ingress-attachments.json");
        let recipient = host.queue().subject;
        let mut journal = load::<Journal>(&path)?.unwrap_or(Journal {
            recipient,
            rows: Vec::new(),
        });
        if journal.recipient.installation_id != recipient.installation_id
            || journal.recipient.node_id != recipient.node_id
            || journal.recipient.incarnation > recipient.incarnation
            || journal.rows.len() > usize::from(MAX_INGRESS_LISTENERS_PER_NODE)
        {
            return Err(local("invalid ingress attachment journal"));
        }
        // Open the file before any namespace or attachment can exist.
        if !path.exists() {
            save(&path, &journal, false)?;
        } else if journal.recipient != recipient {
            journal.recipient = recipient;
            save(&path, &journal, true)?;
        }
        Ok(Self {
            host,
            dialer: Arc::new(Dialer::open().map_err(engine_unavailable)?),
            state: Arc::new(Mutex::new(State {
                path,
                journal,
                live: BTreeMap::new(),
                next: 0,
                cleanup_after: None,
            })),
        })
    }

    fn prepare_blocking(
        &self,
        projection: &IngressProjection,
        horizon: Horizon,
        already_bound: &[BoundAddress],
    ) -> io::Result<PreparedPorts> {
        if projection.node != self.host.queue().subject.actor() {
            return Err(invalid());
        }
        let (attachment_deadline, gate_deadline) =
            deadlines(projection, horizon).ok_or_else(invalid)?;
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        let obsolete = state
            .journal
            .rows
            .iter()
            .filter(|row| {
                !projection
                    .preparations
                    .iter()
                    .any(|preparation| preparation.listener == row.retirement)
                    && !projection.publications.iter().any(|publication| {
                        publication.route == row.retirement.route
                            && publication.generation == row.retirement.generation
                    })
            })
            .copied();
        if let Some(row) = next_obsolete(obsolete, state.cleanup_after) {
            state.cleanup_after = Some(key(row.retirement));
            // The reactor has already restricted its listeners to this projection.
            // Clean one old row per refresh without waiting on other projects.
            let _ = self.remove_attachment(&mut state, row);
        }
        if let Some(preparation) = projection.preparations.first() {
            let row = Row::new(
                preparation.listener,
                preparation.assignment_id,
                preparation.source,
                preparation.source_slice_generation,
            )?;
            if let Err(error) = self.prepare_attachment(&mut state, row, attachment_deadline) {
                tracing::debug!(kind = ?error.kind(), "ingress source slice preparation deferred");
            }
        }
        let count = projection.publications.len();
        let mut ports = Vec::new();
        let mut gates = BTreeMap::new();
        let mut address_in_use = BTreeSet::new();
        let mut targets = BTreeMap::new();
        let remote = self.host.remote_prefixes();
        let observed_at = self.host.queue().sample().ok_or_else(unavailable)?.1;
        let local = self.host.local_backends(observed_at)?;
        // Batch a bounded number of namespace transactions per snapshot. A
        // visit is independent of whether the rest of the batch admits flows.
        let batch = usize::from(projection.limits.node_listeners);
        let mut visited = 0;
        for offset in 0..count {
            let index = (state.next + offset) % count;
            let publication = &projection.publications[index];
            let may_update = offset == visited
                && visited < batch
                && self.host.queue().sample().is_some_and(|(boot, now)| {
                    boot == horizon.boot && now.0 / 1_000_000 + 1_000 < gate_deadline.millis.get()
                });
            if may_update {
                visited += 1;
            }
            let row = Row::from(publication)?;
            let eligible: Vec<_> = publication
                .backends
                .iter()
                .copied()
                .filter(|backend| {
                    let subnet = network::Subnet {
                        base: backend.slice_base,
                        prefix: 26,
                    };
                    backend.port != 0
                        && subnet.routed()
                        && subnet.usable(backend.address)
                        && row.subnet.routed_project_contains(backend.address)
                        && if backend.node == projection.node {
                            subnet == row.subnet
                                && backend.slice_generation == row.network.generation.get()
                                && local.contains_key(&(row.network, backend.permit))
                        } else {
                            canaveral_mesh::ProjectPrefix::try_from(backend.slice_base)
                                .is_ok_and(|prefix| remote.contains(&(backend.node, prefix)))
                        }
                })
                .collect();
            let row_key = key(row.retirement);
            if eligible.is_empty() || publication.project_connections == 0 {
                if let Some(live) = state.live.get_mut(&row_key) {
                    if live
                        .gate
                        .as_ref()
                        .is_some_and(|gate| !gate.backends.is_empty())
                    {
                        match self.gate(row, live, &[], &local, gate_deadline, attachment_deadline)
                        {
                            Ok(_) => live.gate = None,
                            Err(error) => {
                                tracing::debug!(kind = ?error.kind(), "ingress empty gate update deferred")
                            }
                        }
                    }
                }
                continue;
            }
            if may_update {
                // All backend tuples for this namespace are replaced together.
                if let Err(error) = self.refresh_gate(
                    &mut state,
                    row,
                    &eligible,
                    &local,
                    projection.clock,
                    horizon,
                    attachment_deadline,
                    gate_deadline,
                ) {
                    tracing::debug!(kind = ?error.kind(), "ingress packet gate update deferred");
                }
            }
            let Some(live) = state.live.get(&row_key) else {
                continue;
            };
            let Some(installed) = live.gate.as_ref() else {
                continue;
            };
            let Some((boot, now)) = self.host.queue().sample() else {
                continue;
            };
            if boot != horizon.boot || publication.project_connections == 0 {
                continue;
            }
            let mut admitting = false;
            for backend in eligible
                .into_iter()
                .filter(|backend| installed.retains(backend, now.0))
            {
                gates.insert((publication.route, backend.permit), installed.window);
                if now.0 < installed.window.accept_until {
                    admitting = true;
                    targets.insert(
                        (row_key, backend.permit),
                        Target {
                            backend,
                            source: row.source,
                            peer: SocketAddrV4::new(backend.address, backend.port),
                            namespace: live.namespace.clone(),
                        },
                    );
                }
            }
            if !admitting {
                continue;
            }
            for address in &publication.addresses {
                let address = SocketAddr::new(*address, publication.port);
                if already_bound
                    .iter()
                    .any(|bound| bound.listener == row.retirement && bound.address == address)
                {
                    continue;
                }
                match bind_public(address) {
                    Ok(listener) => ports.push(BoundPort {
                        route: publication.route,
                        generation: publication.generation,
                        listener,
                    }),
                    Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                        address_in_use.insert(row_key);
                    }
                    Err(error) => {
                        tracing::debug!(kind = ?error.kind(), "ingress listener bind refused")
                    }
                }
            }
        }
        if count > 0 {
            state.next = (state.next + visited.max(1)) % count;
        }
        *self.dialer.targets.lock().map_err(|_| unavailable())? = targets;
        Ok(PreparedPorts {
            ports,
            gates,
            address_in_use,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn refresh_gate(
        &self,
        state: &mut State,
        row: Row,
        eligible: &[IngressBackend],
        local: &LocalBackends,
        clock: Timestamp,
        horizon: Horizon,
        attachment: network::Deadline,
        admission: network::Deadline,
    ) -> io::Result<()> {
        self.prepare_attachment(state, row, attachment)?;
        let live = state
            .live
            .get_mut(&key(row.retirement))
            .ok_or_else(invalid)?;
        let through = eligible
            .iter()
            .map(|backend| {
                let lifetime = backend.valid_until.saturating_sub(clock);
                (horizon.sent_nanos / 1_000_000).saturating_add(lifetime.saturating_mul(1_000))
            })
            .min()
            .unwrap_or_default()
            .min(attachment.millis.get());
        let through = NonZeroU64::new(through).ok_or_else(invalid)?;
        let deadline = network::Deadline {
            millis: through,
            ..attachment
        };
        let fresh = network::Deadline {
            millis: admission.millis.min(through),
            ..admission
        };
        let started = std::time::Instant::now();
        let backends = self.gate(row, live, eligible, local, fresh, deadline);
        tracing::debug!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            installed = backends.is_ok(),
            "ingress packet gate installation finished"
        );
        let (backends, fresh, deadline) = backends?;
        live.gate = Some(InstalledGate {
            backends,
            window: GateWindow {
                accept_until: fresh.millis.get().saturating_mul(1_000_000),
                flow_until: deadline.millis.get().saturating_mul(1_000_000),
            },
        });
        Ok(())
    }

    fn prepare_attachment(
        &self,
        state: &mut State,
        row: Row,
        deadline: network::Deadline,
    ) -> io::Result<()> {
        let started = std::time::Instant::now();
        state.remember(row)?;
        let row_key = key(row.retirement);
        {
            let mut network = self.host.networks()?;
            let Networks { controller, floors } = &mut *network;
            let endpoint = controller
                .ingress_endpoint(row.network, row.assignment, floors)
                .map_err(network_error)?;
            let live = state.live.contains_key(&row_key);
            let now = controller.clock().map_err(network_error)?;
            let reuse = live
                && endpoint.as_ref().is_some_and(|endpoint| {
                    endpoint.address == row.source
                        && endpoint.state == network::EndpointState::Attached
                        && endpoint.spec.deadline.is_some_and(|previous| {
                            previous.clock == deadline.clock
                                && previous.clock == now.clock
                                && previous.millis > now.millis
                        })
                });
            if reuse {
                let endpoint = endpoint.expect("ingress endpoint checked");
                let previous = endpoint.spec.deadline.expect("ingress deadline checked");
                if deadline.millis > previous.millis
                    && controller
                        .renew_deadline(endpoint.handle, previous, deadline, floors)
                        .map_err(network_error)?
                        != network::Outcome::Updated
                {
                    return Err(unavailable());
                }
            } else {
                state.live.remove(&row_key);
                if endpoint.is_some()
                    && !controller
                        .detach_ingress(row.network, row.subnet, row.assignment, row.source, floors)
                        .map_err(network_error)?
                {
                    return Err(unavailable());
                }
                controller
                    .ensure_ingress(row.network, row.subnet, floors)
                    .map_err(network_error)?;
                let namespace = Arc::new(network::NetNamespace::ingress().map_err(network_error)?);
                let attachment = Uuid::new_v4();
                let service = "canaveral-ingress"
                    .to_owned()
                    .try_into()
                    .map_err(network_error)?;
                let replica = format!("ingress-{}", attachment.simple())
                    .try_into()
                    .map_err(network_error)?;
                let spec = network::AttachmentSpec {
                    network: row.network,
                    attachment: attachment.try_into().map_err(network_error)?,
                    assignment: row.assignment,
                    service,
                    replica,
                    egress: network::Egress::None,
                    deadline: Some(deadline),
                };
                controller
                    .attach_ingress(spec, row.source, &namespace, floors)
                    .map_err(network_error)?;
                state.live.insert(
                    row_key,
                    Live {
                        namespace,
                        activated: false,
                        gate: None,
                    },
                );
            }
        }
        let live = state.live.get_mut(&row_key).ok_or_else(unavailable)?;
        if !live.activated {
            self.host.activate_ingress(row)?;
            live.activated = true;
        }
        tracing::debug!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            "ingress attachment preparation finished"
        );
        Ok(())
    }

    fn gate(
        &self,
        row: Row,
        live: &Live,
        eligible: &[IngressBackend],
        local: &LocalBackends,
        fresh: network::Deadline,
        deadline: network::Deadline,
    ) -> io::Result<(Vec<IngressBackend>, network::Deadline, network::Deadline)> {
        let mut network = self.host.networks()?;
        let Networks { controller, floors } = &mut *network;
        let endpoint = controller
            .ingress_endpoint(row.network, row.assignment, floors)
            .map_err(network_error)?
            .ok_or_else(unavailable)?;
        let mut admitted = Vec::new();
        let mut destinations = BTreeSet::new();
        for backend in eligible {
            if backend.node == self.host.queue().subject.actor()
                && !controller
                    .ingress_local_backend(
                        row.network,
                        local[&(row.network, backend.permit)],
                        backend.address,
                        floors,
                    )
                    .map_err(network_error)?
            {
                continue;
            }
            admitted.push(*backend);
            destinations.insert(SocketAddrV4::new(backend.address, backend.port));
        }
        let deadline = if destinations.is_empty() {
            endpoint.spec.deadline.ok_or_else(unavailable)?
        } else {
            deadline
        };
        let (fresh, deadline) = controller
            .gate_ingress(
                &endpoint,
                &live.namespace,
                &destinations,
                fresh,
                deadline,
                floors,
            )
            .map_err(network_error)?;
        Ok((admitted, fresh, deadline))
    }

    fn retire_blocking(&self, retirement: IngressRetirement) -> io::Result<()> {
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        let Some(row) = state
            .journal
            .rows
            .iter()
            .find(|row| row.retirement == retirement)
            .copied()
        else {
            // The journal is written before the first kernel mutation.
            return Ok(());
        };
        self.remove_attachment(&mut state, row)
    }

    fn remove_attachment(&self, state: &mut State, row: Row) -> io::Result<()> {
        let row_key = key(row.retirement);
        self.dialer
            .targets
            .lock()
            .map_err(|_| unavailable())?
            .retain(|(candidate, _), _| *candidate != row_key);
        state.live.remove(&row_key);
        {
            let mut network = self.host.networks()?;
            let Networks { controller, floors } = &mut *network;
            if !controller
                .detach_ingress(row.network, row.subnet, row.assignment, row.source, floors)
                .map_err(network_error)?
            {
                return Err(unavailable());
            }
        }
        state.remove(row)
    }
}

fn deadlines(
    projection: &IngressProjection,
    horizon: Horizon,
) -> Option<(network::Deadline, network::Deadline)> {
    let lifetime = projection
        .grant_deadline
        .checked_sub(projection.clock)?
        .checked_sub(INGRESS_ACTIVATION_MARGIN_SECONDS)?;
    let duration = Duration::from_secs(lifetime);
    let cutoff = |duration: Duration| {
        Some(network::Deadline {
            clock: horizon.boot,
            millis: NonZeroU64::new(
                horizon
                    .sent_nanos
                    .checked_add(duration.as_nanos().try_into().ok()?)?
                    .min(horizon.lease_deadline_nanos)
                    / 1_000_000,
            )?,
        })
    };
    Some((cutoff(duration)?, cutoff(duration.min(MAX_SNAPSHOT_AGE))?))
}

impl Platform for LinuxPlatform {
    fn connector(&self) -> Arc<dyn Connector> {
        self.dialer.clone()
    }

    fn prepare<'a>(
        &'a self,
        projection: &'a IngressProjection,
        horizon: Horizon,
        already_bound: &'a [BoundAddress],
    ) -> Pin<Box<dyn Future<Output = io::Result<PreparedPorts>> + Send + 'a>> {
        let (platform, projection, bound) =
            (self.clone(), projection.clone(), already_bound.to_vec());
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                platform.prepare_blocking(&projection, horizon, &bound)
            })
            .await
            .map_err(|_| unavailable())?
        })
    }

    fn withdrawn(
        &self,
        retirement: IngressRetirement,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        let platform = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || platform.retire_blocking(retirement))
                .await
                .map_err(|_| unavailable())?
        })
    }
}

#[derive(Clone)]
struct Target {
    backend: IngressBackend,
    source: Ipv4Addr,
    peer: SocketAddrV4,
    namespace: Arc<network::NetNamespace>,
}

struct Dialer {
    targets: Mutex<BTreeMap<(Key, Version), Target>>,
    sockets: mpsc::Sender<(Target, oneshot::Sender<io::Result<TcpStream>>)>,
}

impl Dialer {
    fn open() -> io::Result<Self> {
        let (sockets, mut requests) =
            mpsc::channel::<(Target, oneshot::Sender<io::Result<TcpStream>>)>(64);
        std::thread::Builder::new()
            .name("ingress-socket".into())
            .spawn(move || {
                // Only this thread creates sockets in the private attachment
                // namespaces. The reactor only polls sockets returned to it.
                let Ok(home) = File::open("/proc/thread-self/ns/net") else {
                    return;
                };
                while let Some((target, reply)) = requests.blocking_recv() {
                    if !reply.is_closed() {
                        let socket = open_socket(&target);
                        if let Err(error) = move_into_link_name_space(
                            home.as_fd(),
                            Some(LinkNameSpaceType::Network),
                        ) {
                            let _ = reply.send(Err(error.into()));
                            break;
                        }
                        let _ = reply.send(socket);
                    }
                }
            })?;
        Ok(Self {
            targets: Mutex::default(),
            sockets,
        })
    }
}

impl Connector for Dialer {
    fn connect<'a>(
        &'a self,
        publication: &'a IngressPublication,
        backend: IngressBackend,
    ) -> Pin<Box<dyn Future<Output = io::Result<tokio::net::TcpStream>> + Send + 'a>> {
        Box::pin(async move {
            let target = self
                .targets
                .lock()
                .map_err(|_| unavailable())?
                .get(&((publication.route, publication.generation), backend.permit))
                .cloned()
                .filter(|target| target.backend == backend && target.source == publication.source)
                .ok_or_else(unavailable)?;
            let (reply, result) = oneshot::channel();
            self.sockets
                .try_send((target, reply))
                .map_err(|_| unavailable())?;
            let stream =
                tokio::net::TcpStream::from_std(result.await.map_err(|_| unavailable())??)?;
            stream.writable().await?;
            match stream.take_error()? {
                Some(error) => Err(error),
                None => Ok(stream),
            }
        })
    }
}

fn open_socket(target: &Target) -> io::Result<TcpStream> {
    let namespace = target.namespace.descriptor().map_err(network_error)?;
    move_into_link_name_space(namespace.as_fd(), Some(LinkNameSpaceType::Network))?;
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_nonblocking(true)?;
    // Advertise a receive MSS that fits the mesh MTU over IPv4/TCP.
    socket.set_tcp_mss(u32::from(canaveral_mesh::MESH_MTU) - 40)?;
    socket.bind(&SocketAddr::V4(SocketAddrV4::new(target.source, 0)).into())?;
    match socket.connect(&SocketAddr::V4(target.peer).into()) {
        Ok(()) => {}
        Err(error) if error.raw_os_error() == Some(libc::EINPROGRESS) => {}
        Err(error) => return Err(error),
    }
    Ok(socket.into())
}

#[cfg(all(test, feature = "native-host-fixture"))]
mod native;

#[cfg(all(test, feature = "native-host-fixture"))]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    #[ignore = "run by the Linux executor fixture job"]
    async fn ingress_platform_retries_startup_after_a_local_failure() {
        let mut calls = 0;
        let opened = retry_start(|| {
            calls += 1;
            if calls == 1 {
                Err(local("invalid ingress attachment journal"))
            } else {
                Ok(7)
            }
        })
        .await;
        assert_eq!((calls, opened), (2, 7));
    }

    #[test]
    #[ignore = "run by the Linux executor fixture job"]
    fn obsolete_ingress_cleanup_rotates_past_a_held_row() {
        let row = |id| {
            Row::new(
                IngressRetirement {
                    route: Object {
                        id: Uuid::from_u128(id),
                        collection: Collection::Permanent {
                            project: ProjectScope {
                                organisation_id: Uuid::from_u128(1),
                                project_id: Uuid::from_u128(2),
                            },
                            resource_kind: PermanentKind::Route,
                        },
                    },
                    generation: 1,
                },
                Uuid::from_u128(id),
                "10.128.0.2".parse().unwrap(),
                1,
            )
            .unwrap()
        };
        let held = row(10);
        let ready = row(11);
        assert!(next_obsolete([ready, held].into_iter(), None) == Some(held));
        assert!(
            next_obsolete([ready, held].into_iter(), Some(key(held.retirement))) == Some(ready)
        );
        assert!(next_obsolete([held].into_iter(), Some(key(ready.retirement))) == Some(held));
    }
}
