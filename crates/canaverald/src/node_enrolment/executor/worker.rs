use super::{liveness, project_endpoints, recovery, *};
use canaveral_container::{self as containers, registry, ContainerRuntime};
use canaveral_network as network;
use canaveral_supervisor::{self as ss, renewal as wire};
use canaveral_vm::{InstanceHandle, SupervisorToken, VmState};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    net::Ipv4Addr,
    num::NonZeroU64,
    os::unix::fs::PermissionsExt,
    sync::Mutex,
};

mod driver;
mod ingress;
mod routed;
use driver::{ContainerDriver, Phase};
use recovery::{ArmedDeadline, NaturalExit};

/// A launch milestone: `taken` when the worker takes a queued intent (with
/// how long it was queued), then `authorized`, `images_pulled`,
/// `images_ready`, `created`, `network_attached` and `task_started`, each
/// with the milliseconds since it was taken.
const LAUNCH_PHASE: &str = "host_executor_launch_phase";
/// How an execution's end was reported: `exited` for a natural exit, which
/// control counts toward the restart back-off, `absent` for a proven stop
/// such as containment after an executor restart, which it does not, or
/// `refused` when nothing started.
const EXIT_CLASSIFIED: &str = "host_executor_exit_classified";

/// The milestones of one launch.
struct LaunchClock {
    permit: u64,
    taken: std::time::Instant,
}

impl LaunchClock {
    fn take(queue: &Queue, work: PermanentWork) -> Self {
        let queued_ms = fs::metadata(queue.path(work, "intent"))
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|queued| queued.elapsed().ok())
            .map(|queued| u64::try_from(queued.as_millis()).unwrap_or(u64::MAX));
        tracing::info!(
            condition = LAUNCH_PHASE,
            permit = work.permit.id,
            phase = "taken",
            queued_ms,
            "container launch milestone"
        );
        Self {
            permit: work.permit.id,
            taken: std::time::Instant::now(),
        }
    }

    fn reached(&self, phase: &'static str) {
        tracing::info!(
            condition = LAUNCH_PHASE,
            permit = self.permit,
            phase,
            since_taken_ms = u64::try_from(self.taken.elapsed().as_millis()).unwrap_or(u64::MAX),
            "container launch milestone"
        );
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Settings {
    organisation: Uuid,
    runtime_root: PathBuf,
    network_root: PathBuf,
    registry_staging: PathBuf,
    containerd_socket: PathBuf,
    containerd_version: String,
    cgroup_parent: PathBuf,
    cpu_millis: u32,
    memory_bytes: u64,
    process_limit: u32,
    image_root: PathBuf,
    image_cache_bytes: u64,
    image_bytes: u64,
    range: network::Range,
    routed_network: Option<routed::Settings>,
    #[serde(default)]
    ingress: bool,
    ctr: Tool,
    shim: Tool,
    runc: Tool,
    ip: Tool,
    nsenter: Tool,
    nft: Tool,
    conntrack: Tool,
    #[serde(default, rename = "unshare")]
    _legacy_unshare: Option<Tool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tool {
    path: PathBuf,
    sha256: String,
}

impl Settings {
    fn cgroups(&self) -> containers::CgroupBudget {
        containers::CgroupBudget {
            parent: self.cgroup_parent.clone(),
            limits: containers::Limits {
                cpu_millis: self.cpu_millis,
                memory_bytes: self.memory_bytes,
                processes: self.process_limit,
            },
        }
    }

    fn container_config(&self) -> Result<containers::ContainerdConfig, Failure> {
        let organisation =
            containers::Id::try_from(self.organisation).map_err(engine_unavailable)?;
        Ok(containers::ContainerdConfig {
            organisation,
            supervisor_key: None,
            cgroups: self.cgroups(),
            image_disk: containers::ImageDiskBudget {
                root: self.image_root.clone(),
                max_cache_bytes: self.image_cache_bytes,
                max_image_bytes: self.image_bytes,
            },
            socket: self.containerd_socket.clone(),
            version: self.containerd_version.clone(),
            ctr: self.ctr.container()?,
            shim: self.shim.container()?,
            runc: self.runc.container()?,
        })
    }

    fn container_runtime(&self) -> Result<containers::Runtime, Failure> {
        containers::Runtime::open(
            &self.runtime_root,
            self.container_config()?,
            &container_floors(),
        )
        .map_err(|_| local("host_executor_containerd_unavailable"))
    }
}

impl ClearNamespace {
    pub(crate) fn run(self) -> Result<serde_json::Value, Failure> {
        let settings: Settings =
            load(&self.config)?.ok_or_else(|| local("host_executor_configuration_missing"))?;
        let _owner = own_queue(&self.queue)?;
        let mut runtime = settings.container_runtime()?;
        let previous = self.previous_journal;
        match runtime
            .clear_foreign_namespace(previous)
            .map_err(engine_unavailable)?
        {
            Ok(images) => {
                tracing::info!(
                    condition = "host_executor_namespace_cleared",
                    %previous,
                    images,
                    "removed the container namespace a previous executor journal left behind"
                );
                Ok(serde_json::json!({"previousJournal": previous, "imagesRemoved": images}))
            }
            Err(refusal) => {
                let condition = clear_refusal_condition(&refusal);
                tracing::warn!(
                    condition,
                    %previous,
                    ?refusal,
                    "refused to clear the container namespace; nothing was deleted"
                );
                Err(local(condition))
            }
        }
    }
}

impl Tool {
    fn container(&self) -> Result<containers::VerifiedTool, Failure> {
        containers::VerifiedTool::new(self.path.clone(), self.sha256.clone())
            .map_err(|_| local("host_executor_container_tool_unverified"))
    }

    fn network(&self) -> Result<network::Tool, Failure> {
        let bytes = self.sha256.as_bytes();
        let digit = |byte: u8| (byte as char).to_digit(16).map(|digit| digit as u8);
        let mut digest = [0; 32];
        if bytes.len() != 64 {
            return Err(local("host_executor_network_tool_unverified"));
        }
        for (pair, output) in bytes.as_chunks::<2>().0.iter().zip(&mut digest) {
            let high =
                digit(pair[0]).ok_or_else(|| local("host_executor_network_tool_unverified"))?;
            let low =
                digit(pair[1]).ok_or_else(|| local("host_executor_network_tool_unverified"))?;
            *output = high << 4 | low;
        }
        network::Tool::new(self.path.clone(), digest)
            .map_err(|_| local("host_executor_network_tool_unverified"))
    }
}

struct Anonymous;
impl registry::RegistryCredentials for Anonymous {
    fn bearer_login(
        &self,
        _: registry::RegistryProject,
        _: &str,
        _: &str,
        _: &reqwest::Url,
    ) -> Result<Option<registry::RegistryLogin>, registry::PullError> {
        Ok(None)
    }
}

type Cut = recovery::Cut<network::AttachmentHandle>;

/// A renewal submitted off the supervision loop: the reply, if any, and the
/// heartbeat worker handed back for the next one.
type RenewalThread =
    std::thread::JoinHandle<Option<(Option<wire::VerifiedEnvelope>, member::HeartbeatWorker)>>;

/// A fence-floor read on a thread of its own; `None` if it panicked.
type FloorRead = std::thread::JoinHandle<Option<Result<Vec<Uuid>, Failure>>>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FenceFloor {
    subject: SubjectId,
    fenced: BTreeSet<network::AssignmentId>,
}

#[derive(Clone)]
struct Host {
    state_dir: PathBuf,
    queue: Queue,
    runtime: Arc<Mutex<containers::Runtime>>,
    output: Arc<super::output::HostOutput>,
    restart_cutoffs: Arc<containers::ExitCutoffs>,
    restart_contained_at: Option<(Uuid, Instant)>,
    network: Arc<Mutex<Networks>>,
    /// Serves project DNS on a thread of its own; it never takes `network`.
    dns: network::DnsServer,
    publications: Arc<Mutex<BTreeMap<Uuid, Publication>>>,
    project_reads: Arc<Mutex<project_endpoints::Projects>>,
    mesh_prefixes: routed::Installed,
    settings: Arc<Settings>,
    io: Arc<tokio::runtime::Runtime>,
    #[cfg(all(test, feature = "native-host-fixture"))]
    registry_ca: Option<Vec<u8>>,
    #[cfg(all(test, feature = "native-host-fixture"))]
    fixture_control: Option<Arc<FixtureControl>>,
}

struct Networks {
    controller: network::ProjectNetworks<network::Linux>,
    floors: network::AuthorityFloors,
}

struct Publication {
    network: network::Network,
    work: PermanentWork,
    handle: network::AttachmentHandle,
    local_until: Option<Instant>,
    consumer_refused: bool,
    /// Whether the resolver has answered for this replica yet, and why it
    /// stopped if it has, so each change is logged once.
    local_name: Option<Result<(), project_endpoints::Lapse>>,
    /// The attachment's kernel deadline the loop last installed.
    deadline: Option<Instant>,
}

const LOCAL_NAME_WITHDRAWN: &str = "host_executor_local_name_withdrawn";
const LOCAL_NAME_RESTORED: &str = "host_executor_local_name_restored";

impl Publication {
    /// Logs when the resolver stops or resumes answering for this replica
    /// while its own task still runs. Nothing is logged before the first
    /// answer.
    fn record_local_name(&mut self, now: Result<(), project_endpoints::Lapse>) {
        let permit = self.work.permit.id;
        match (self.local_name, now) {
            (Some(Err(_)), Ok(())) => {
                tracing::info!(
                    condition = LOCAL_NAME_RESTORED,
                    permit,
                    "local name answered again"
                );
            }
            (Some(Ok(())), Err(lapse)) => tracing::warn!(
                condition = LOCAL_NAME_WITHDRAWN,
                cause = lapse.cause(),
                permit,
                "local name withdrawn while the task runs"
            ),
            (Some(Err(before)), Err(lapse)) if before != lapse => tracing::warn!(
                condition = LOCAL_NAME_WITHDRAWN,
                cause = lapse.cause(),
                permit,
                "local name still withdrawn for another cause"
            ),
            _ => {}
        }
        if self.local_name.is_some() || now.is_ok() {
            self.local_name = Some(now);
        }
    }

    /// Names the end of the hold once the attachment's kernel deadline has
    /// passed. Nothing else in the loop runs after it.
    fn record_deadline(&mut self, now: Instant) {
        if let Some(lapse) = project_endpoints::past_deadline(self.deadline, now) {
            self.record_local_name(Err(lapse));
        }
    }
}

/// The local fence floor, persisted beside the queue and held in the
/// controller.
struct LocalFloor<'a> {
    network: std::sync::MutexGuard<'a, Networks>,
    path: PathBuf,
    subject: SubjectId,
}

impl fence_floor::Floor for LocalFloor<'_> {
    fn fenced(&self) -> &BTreeSet<network::AssignmentId> {
        &self.network.floors.fenced_assignments
    }

    fn commit(&mut self, next: BTreeSet<network::AssignmentId>) -> Result<(), Failure> {
        save(
            &self.path,
            &FenceFloor {
                subject: self.subject,
                fenced: next.clone(),
            },
            true,
        )?;
        let mut floors = self.network.floors.clone();
        floors.fenced_assignments = next;
        self.network.set_floors(floors);
        Ok(())
    }
}

impl Networks {
    fn execute(
        &mut self,
        id: NonZeroU64,
        command: network::Command,
        target: Option<&network::NetNamespace>,
    ) -> Result<network::Outcome, Failure> {
        self.controller
            .execute(id, command, target, &self.floors)
            .map_err(|error| match error {
                network::Error::InvalidRange => {
                    local("host_executor_project_network_range_conflict")
                }
                other => engine_unavailable(other),
            })
    }

    /// Hand the controller a changed floor, so the view DNS answers from is
    /// republished with it.
    fn set_floors(&mut self, floors: network::AuthorityFloors) {
        self.floors = floors;
        if let Err(error) = self.controller.refresh_floors(&self.floors) {
            tracing::debug!(%error, "project network authority held");
        }
    }
}

/// Local results also require a live observation of their own task.
fn published_dns(
    publications: &BTreeMap<Uuid, Publication>,
    projects: &project_endpoints::Projects,
    installed: &BTreeSet<(NodeActor, canaveral_mesh::ProjectPrefix)>,
    node: NodeActor,
    network: network::Network,
    name: &network::EndpointName,
    clock: network::Deadline,
) -> Option<(Vec<network::AttachmentHandle>, Vec<Ipv4Addr>)> {
    let now = Instant(clock.millis.get().saturating_mul(1_000_000));
    let name = name.as_str().strip_prefix("svc-")?;
    let (service, suffix) = name.split_at_checked(36)?;
    let service = Uuid::parse_str(service).ok()?;
    let replica = if suffix.is_empty() {
        None
    } else {
        let ordinal = suffix.strip_prefix('-')?;
        let replica: u16 = ordinal.parse().ok()?;
        if ordinal != replica.to_string() {
            return None;
        }
        Some(replica)
    };
    let project = publications
        .values()
        .find(|entry| entry.network == network)?
        .work
        .object
        .collection
        .project()?;
    let evidence = projects.by_project.get(&project)?;
    project_endpoints::resolve(
        evidence,
        now,
        node,
        service,
        replica,
        |row| {
            publications
                .values()
                .find(|entry| {
                    entry.network == network
                        && entry.work.object.id == service
                        && entry.work.replica == row.replica
                        && entry.work.permit.id == row.permit
                        && entry.local_until.is_some_and(|until| now < until)
                })
                .map(|entry| entry.handle)
        },
        |slice| {
            slice.routed
                && canaveral_mesh::ProjectPrefix::try_from(slice.base)
                    .is_ok_and(|prefix| installed.contains(&(slice.node, prefix)))
        },
    )
}

/// Project DNS on a thread of its own. It reads the view the network
/// controller publishes and the publications, never the controller, so an
/// operation in flight there does not delay it. On a routed host it reads
/// the mesh prefixes another thread keeps current, and none once that read
/// is stale.
fn start_dns(
    dns: network::DnsServer,
    publications: Arc<Mutex<BTreeMap<Uuid, Publication>>>,
    project_reads: Arc<Mutex<project_endpoints::Projects>>,
    mesh_prefixes: routed::Installed,
    node: NodeActor,
) -> Result<threads::Polling, Failure> {
    let failing = std::sync::atomic::AtomicBool::new(false);
    threads::Polling::start(&threads::DNS, move || {
        use std::sync::atomic::Ordering;
        let served = dns.poll_project(|network, name, clock| {
            let publications = publications.lock().ok()?;
            let project_reads = project_reads.lock().ok()?;
            let none = routed::Prefixes::new();
            mesh_prefixes.read(std::time::Instant::now(), |installed| {
                published_dns(
                    &publications,
                    &project_reads,
                    installed.unwrap_or(&none),
                    node,
                    network,
                    name,
                    clock,
                )
            })
        });
        match served {
            // Warn once when polling starts failing, and once when it recovers.
            Err(error) if !failing.swap(true, Ordering::AcqRel) => tracing::warn!(
                condition = "host_executor_dns_unavailable",
                %error,
                "project DNS unavailable"
            ),
            Err(error) => tracing::debug!(%error, "project DNS unavailable"),
            Ok(_) if failing.swap(false, Ordering::AcqRel) => {
                tracing::warn!("project DNS available again")
            }
            Ok(_) => {}
        }
    })
    .map_err(engine_unavailable)
}

pub(super) fn container_floors() -> containers::AuthorityFloors {
    containers::AuthorityFloors::new(
        None,
        Default::default(),
        Default::default(),
        Default::default(),
    )
}

fn network_floors() -> network::AuthorityFloors {
    network::AuthorityFloors::new(
        None,
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
    )
}

fn engine_unavailable(_: impl std::fmt::Debug) -> Failure {
    local("host_executor_engine_unavailable")
}

#[cfg(all(test, feature = "native-host-fixture"))]
#[derive(Default)]
pub(crate) struct FixtureControl {
    pub(crate) opened: std::sync::atomic::AtomicBool,
    pub(crate) stop: std::sync::atomic::AtomicBool,
    pub(crate) park: std::sync::atomic::AtomicBool,
    pub(crate) parked: std::sync::atomic::AtomicBool,
    pub(crate) first_cutoff_ms: std::sync::atomic::AtomicU64,
    pub(crate) extended_leases: Mutex<BTreeMap<u64, u64>>,
}

impl Worker {
    pub(crate) async fn run(self) -> Result<(), Failure> {
        tokio::task::spawn_blocking(move || self.run_separately())
            .await
            .map_err(engine_unavailable)?
    }

    fn run_separately(self) -> Result<(), Failure> {
        let (host, _owner) = self.build_host()?;
        host.run_loop(|| false)
    }

    #[cfg(all(test, feature = "native-host-fixture"))]
    pub(crate) fn run_fixture(
        state_dir: PathBuf,
        queue: PathBuf,
        config: PathBuf,
        ca: Vec<u8>,
        control: Arc<FixtureControl>,
    ) -> Result<(), Failure> {
        let (mut host, _owner) = Self {
            state_dir,
            queue,
            config,
        }
        .build_host()?;
        host.registry_ca = Some(ca);
        host.fixture_control = Some(control.clone());
        control
            .opened
            .store(true, std::sync::atomic::Ordering::Release);
        host.run_loop(|| control.stop.load(std::sync::atomic::Ordering::Acquire))
    }

    fn build_host(self) -> Result<(Host, File), Failure> {
        let settings: Settings =
            load(&self.config)?.ok_or_else(|| local("host_executor_configuration_missing"))?;
        let owner = own_queue(&self.queue)?;
        let restart_cutoffs = settings
            .cgroups()
            .contain_on_restart()
            .map_err(|_| local("host_executor_restart_containment_unconfirmed"))?;
        let restart_contained_at =
            BootClock::open().and_then(|clock| clock.sample_non_decreasing());

        let (subject, _) = member::MemberState::read(&self.state_dir)?
            .ok_or_else(|| local("host_executor_enrolment_missing"))?
            .local_identity()?;
        let queue = Queue::open(self.queue, subject)?;
        let mut network_floors = network_floors();
        if let Some(record) = load::<FenceFloor>(&queue.root.join("fence-floor.json"))? {
            if record.subject != subject || record.fenced.len() > fence_floor::MAX_FENCED {
                return Err(local("host_executor_fence_floor_invalid"));
            }
            network_floors.fenced_assignments = record.fenced;
        }
        for dir in [
            &settings.runtime_root,
            &settings.network_root,
            &settings.registry_staging,
        ] {
            private_file::private_state_dir(dir).map_err(engine_unavailable)?;
        }
        let (runtime, output_reader) = containers::Runtime::open_with_output(
            &settings.runtime_root,
            settings.container_config()?,
            &container_floors(),
            |execution| {
                tracing::warn!(
                    condition = "host_executor_output_capture_unavailable",
                    permit = %Uuid::from(execution.permit),
                    "container output capture unavailable"
                );
            },
        )
        .map_err(|_error| {
            #[cfg(all(test, feature = "native-host-fixture"))]
            eprintln!("fixture runtime open failed: {_error:?}");
            local("host_executor_containerd_unavailable")
        })?;
        if !disjoint_workload_range(settings.range.base, settings.range.prefix) {
            return Err(local("host_executor_project_network_range_conflict"));
        }
        let network_config = network::LinuxConfig {
            ip: settings.ip.network()?,
            nsenter: settings.nsenter.network()?,
            nft: settings.nft.network()?,
            conntrack: settings.conntrack.network()?,
            uplink: None,
            denied: Vec::new(),
            upstream: None,
            dns_port: 53,
        };
        let engine = match &settings.routed_network {
            Some(routed) => network::Linux::new_routed(
                network_config,
                routed.namespace()?,
                routed.interface.clone(),
            ),
            None => network::Linux::new(network_config),
        }
        .map_err(|_| local("host_executor_network_engine_unavailable"))?;
        let network = network::ProjectNetworks::open(
            &settings.network_root,
            settings.range,
            &network_floors,
            engine,
        )
        .map_err(|error| match error {
            network::Error::ModeChanged(networks) => {
                let projects: Vec<_> = networks
                    .iter()
                    .map(|network| format!("{}/{}", Uuid::from(network.project), network.generation))
                    .collect();
                tracing::error!(
                    condition = "host_executor_network_mode_change_requires_drain",
                    routed = settings.routed_network.is_some(),
                    ?projects,
                    "project networks of the other mode remain; drain the host before changing routedNetwork"
                );
                local("host_executor_network_mode_change_requires_drain")
            }
            _ => local("host_executor_network_journal_unavailable"),
        })?;
        let host = Host {
            state_dir: self.state_dir,
            queue,
            settings: Arc::new(settings),
            io: Arc::new(threads::io_runtime().map_err(engine_unavailable)?),
            runtime: Arc::new(Mutex::new(runtime)),
            output: Arc::new(super::output::HostOutput::new(output_reader)),
            restart_cutoffs: Arc::new(restart_cutoffs),
            restart_contained_at,
            dns: network.dns_server(),
            publications: Arc::default(),
            project_reads: Arc::default(),
            mesh_prefixes: Arc::new(threads::Fresh::new(threads::MESH_PREFIX_FRESHNESS)),
            network: Arc::new(Mutex::new(Networks {
                controller: network,
                floors: network_floors,
            })),
            #[cfg(all(test, feature = "native-host-fixture"))]
            registry_ca: None,
            #[cfg(all(test, feature = "native-host-fixture"))]
            fixture_control: None,
        };
        Ok((host, owner))
    }
}

#[derive(Default)]
struct Reaper {
    next: Option<std::time::Instant>,
    after: u64,
    query: Option<FloorRead>,
    recovery_after: u64,
    recovery: Option<std::thread::JoinHandle<()>>,
    network_sweep: routed::Sweep,
    namespace: NamespaceRetirement,
}

struct OutputPoll(tokio::task::JoinHandle<()>);

impl Drop for OutputPoll {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Host {
    fn run_loop(&self, finished: impl Fn() -> bool) -> Result<(), Failure> {
        let mut ingress = ingress::Supervisor::default();
        // Stopped when the loop returns, on every path.
        let mut dns = start_dns(
            self.dns.clone(),
            self.publications.clone(),
            self.project_reads.clone(),
            self.mesh_prefixes.clone(),
            self.queue.subject.actor(),
        )?;
        let mut prefixes = routed::prefix_refresh(self)?;
        let output = Arc::clone(&self.output);
        let state_dir = self.state_dir.clone();
        let subject = self.queue.subject;
        let _poll = OutputPoll(self.io.spawn(async move {
            let mut sweep = super::output::Sweep::default();
            loop {
                let retained =
                    sweep.retained(tokio::time::Instant::now(), || output.retained_slots());
                let result = tokio::time::timeout(
                    DEADLINE,
                    member::poll_output(
                        &state_dir,
                        subject,
                        retained,
                        |read| output.read(read),
                        |expired| output.expire(expired),
                    ),
                )
                .await;
                let delay = if matches!(result, Ok(Ok(()))) {
                    Duration::from_millis(250)
                } else {
                    Duration::from_secs(2)
                };
                tokio::time::sleep(delay).await;
            }
        }));
        let mut jobs = BTreeMap::new();
        let mut next_scan = std::time::Instant::now();
        let mut reaper = Reaper::default();
        loop {
            let stopping = finished();
            if !stopping {
                ingress.poll(self);
            }
            if std::time::Instant::now() >= next_scan {
                if let Err(error) = self.pass(&mut jobs, stopping, &mut reaper) {
                    tracing::warn!(condition = "host_executor_queue_scan_failed", %error, "container queue held");
                }
                next_scan = std::time::Instant::now() + Duration::from_millis(250);
            }
            reaper.network_sweep.poll(self, stopping)?;
            if stopping
                && jobs.is_empty()
                && reaper.query.is_none()
                && reaper.recovery.is_none()
                && reaper.network_sweep.idle()
            {
                // A host that stops idle, such as one drained before its
                // removal, does not wait out the settle period.
                if self
                    .queue
                    .queued_intents()
                    .is_ok_and(|intents| intents.is_empty())
                {
                    self.retire_namespace(&mut reaper.namespace);
                }
                return Ok(());
            }
            dns.check();
            if let Some(prefixes) = &mut prefixes {
                prefixes.check();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn retire_namespace(&self, retirement: &mut NamespaceRetirement) {
        let outcome = self
            .runtime
            .lock()
            .map_err(|_| ())
            .and_then(|mut runtime| runtime.retire_empty_namespace().map_err(|_| ()));
        retirement.record(std::time::Instant::now(), outcome);
    }

    fn pass(
        &self,
        jobs: &mut BTreeMap<u64, std::thread::JoinHandle<()>>,
        stopping: bool,
        reaper: &mut Reaper,
    ) -> Result<(), Failure> {
        let finished: Vec<_> = jobs
            .iter()
            .filter(|(_, job)| job.is_finished())
            .map(|(id, _)| *id)
            .collect();
        for id in finished {
            if jobs.remove(&id).expect("finished job").join().is_err() {
                tracing::error!(thread = "host-execution", "host executor thread failed");
            }
        }
        if reaper
            .recovery
            .as_ref()
            .is_some_and(|job| job.is_finished())
            && reaper
                .recovery
                .take()
                .expect("finished recovery")
                .join()
                .is_err()
        {
            tracing::error!(
                thread = "host-executor-recovery",
                "host executor recovery thread failed"
            );
        }
        let retired = if reaper
            .query
            .as_ref()
            .is_some_and(|query| query.is_finished())
        {
            match reaper.query.take().expect("finished query").join() {
                Ok(Some(Ok(retired))) => retired,
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        if stopping {
            return Ok(());
        }
        let mut queued = Vec::new();
        let mut held = BTreeSet::new();
        let mut done = Vec::new();
        let mut recovery = Vec::new();
        let intents = self.queue.queued_intents()?;
        // With no execution queued or running, nothing can be unpacking
        // images into the namespace, so this journal's emptied one can go
        // once the host has stayed idle long enough that no replacement is
        // on its way.
        if !intents.is_empty() || !jobs.is_empty() || reaper.recovery.is_some() {
            reaper.namespace.busy();
        } else if reaper.namespace.due(std::time::Instant::now()) {
            self.retire_namespace(&mut reaper.namespace);
        }
        for intent in intents {
            let permit = intent.dispatch.work.permit.id;
            let work = intent.dispatch.work;
            if jobs.contains_key(&permit) {
                held.insert(intent.dispatch.assignment_id);
                continue;
            }
            let cut_file = self.queue.path(work, "execution");
            let cut = match load::<Cut>(&cut_file) {
                Ok(Some(cut)) if cut.generation == intent.generation => cut,
                Ok(None) => {
                    queued.push((intent, cut_file));
                    continue;
                }
                _ => {
                    held.insert(intent.dispatch.assignment_id);
                    tracing::debug!(
                        condition = "host_executor_queue_row_invalid",
                        permit,
                        "invalid execution cut"
                    );
                    continue;
                }
            };
            if cut.done {
                if cut.uncertain_start() && !retired.contains(&intent.generation) {
                    let assignment = intent.generation.try_into().map_err(engine_unavailable)?;
                    if !self.network.try_lock().is_ok_and(|network| {
                        network.floors.fenced_assignments.contains(&assignment)
                    }) {
                        held.insert(intent.dispatch.assignment_id);
                    }
                }
                done.push(intent);
                continue;
            }
            held.insert(intent.dispatch.assignment_id);
            if reaper.recovery.is_none() {
                recovery.push((intent, cut_file, cut));
            }
        }
        if !done.is_empty() {
            if let Err(error) = self.reap_finished(&done, &retired) {
                tracing::debug!(condition = "host_executor_prune_deferred", %error, "finished execution pruning deferred");
            }
        }
        let now = std::time::Instant::now();
        if reaper.query.is_none() && !done.is_empty() && reaper.next.is_none_or(|next| now >= next)
        {
            let first =
                done.partition_point(|intent| intent.dispatch.work.permit.id <= reaper.after);
            let batch: Vec<_> = done[first..]
                .iter()
                .chain(&done[..first])
                .take(32)
                .collect();
            reaper.after = batch
                .last()
                .expect("nonempty reap batch")
                .dispatch
                .work
                .permit
                .id;
            reaper.next = Some(now + Duration::from_secs(10));
            let host = self.clone();
            let ids = batch.into_iter().map(|intent| intent.generation).collect();
            reaper.query = Some(
                threads::spawn("host-executor-retirement", move || {
                    host.read_fence_floor(ids)
                })
                .map_err(engine_unavailable)?,
            );
        }
        // A held execution prevents another start of its slot.
        for (intent, cut_file) in queued {
            if let Some(condition) =
                recovery::dispatch_refusal(jobs.len(), &held, intent.dispatch.assignment_id)
            {
                let mut cut = Cut::new(intent.generation);
                cut.refusal = Some(condition.to_owned());
                save(&cut_file, &cut, false)?;
                self.queue.refuse(&intent, condition)?;
                cut.done = true;
                save(&cut_file, &cut, true)?;
                continue;
            }
            let mut host = self.clone();
            let id = intent.dispatch.work.permit.id;
            held.insert(intent.dispatch.assignment_id);
            let job = std::thread::Builder::new().name("host-execution".into()).spawn(move || {
                if let Err(error) = host.run_intent(intent.clone(), cut_file.clone(), None) {
                    if cut_file.symlink_metadata().is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound) {
                        let condition = refusal_condition(&error);
                        let mut cut = Cut::new(intent.generation);
                        cut.refusal = Some(condition.to_owned());
                        if save(&cut_file, &cut, false).is_ok() && host.queue.refuse(&intent, condition).is_ok() {
                            cut.done = true;
                            let _ = save(&cut_file, &cut, true);
                        }
                    }
                    tracing::warn!(condition = "host_executor_execution_held", %error, "container execution held");
                }
            }).map_err(engine_unavailable)?;
            jobs.insert(id, job);
        }
        if !recovery.is_empty() {
            let index = recovery.partition_point(|(intent, _, _)| {
                intent.dispatch.work.permit.id <= reaper.recovery_after
            });
            let (intent, cut_file, cut) = recovery.swap_remove(index % recovery.len());
            let permit = intent.dispatch.work.permit.id;
            reaper.recovery_after = permit;
            let mut host = self.clone();
            reaper.recovery = Some(std::thread::Builder::new()
                .name("host-executor-recovery".into())
                .spawn(move || {
                    if let Err(error) = host.run_intent(intent, cut_file, Some(cut)) {
                        tracing::warn!(condition = "host_executor_execution_held", permit, %error, "container recovery held");
                    }
                }).map_err(engine_unavailable)?);
        }
        Ok(())
    }

    fn networks(&self) -> Result<std::sync::MutexGuard<'_, Networks>, Failure> {
        self.network.lock().map_err(engine_unavailable)
    }

    fn publications(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, BTreeMap<Uuid, Publication>>, Failure> {
        self.publications.lock().map_err(engine_unavailable)
    }

    /// Each execution keeps its own polling thread so a blocked runtime
    /// operation leaves discovery responsive. A shared schedule admits
    /// only one read per project each period, including during handover.
    fn spawn_endpoint_reads(
        &self,
        generation: Uuid,
        work: PermanentWork,
    ) -> Result<std::thread::JoinHandle<Option<()>>, Failure> {
        let (reader, host) = (self.clone(), self.clone());
        let project = work.object.collection.project().ok_or_else(crypto_error)?;
        let mut condition = None;
        threads::spawn_reads(
            self.io.clone(),
            project_endpoints::READ_BOUND,
            project_endpoints::READ_PERIOD,
            move || {
                let reader = reader.clone();
                let (boot, sent) = reader.queue.sample().ok_or_else(crypto_error)?;
                let eligible = reader
                    .publications()?
                    .get(&generation)
                    .is_some_and(|publication| !publication.consumer_refused);
                let begin = eligible
                    && reader
                        .project_reads
                        .lock()
                        .map_err(engine_unavailable)?
                        .begin(project, boot, sent);
                // A read past its bound reaches `apply` with this context, so
                // it counts as failed in transit rather than vanishing.
                let context = begin.then_some((boot, sent));
                Ok((context, async move {
                    if !begin {
                        return Ok(None);
                    }
                    reader.endpoint_request(work).await.map(Some)
                }))
            },
            move |result| {
                let Ok(mut publications) = host.publications.lock() else {
                    return false;
                };
                if !publications.contains_key(&generation) {
                    return false;
                }
                let Ok((Some((boot, sent)), result)) = result else {
                    return true;
                };
                let Some(result) = result.transpose() else {
                    return true;
                };
                let Some((_, received)) =
                    host.queue.sample().filter(|(current, _)| *current == boot)
                else {
                    return true;
                };
                if result
                    .as_ref()
                    .is_err_and(project_endpoints::consumer_refused)
                {
                    if let Some(publication) = publications.get_mut(&generation) {
                        publication.consumer_refused = true;
                        publication.local_until = None;
                    }
                    if let Ok(assignment) = network::AssignmentId::try_from(generation) {
                        host.dns
                            .snapshot()
                            .fence_more(&BTreeSet::from([assignment]));
                    }
                    return true;
                }
                let degraded = match &result {
                    Err(Failure::Api(ErrorCode::RateLimited)) => {
                        Some("host_executor_endpoint_reads_rate_limited")
                    }
                    _ => None,
                };
                if degraded.is_some() && degraded != condition {
                    tracing::warn!(condition = degraded, project_id = %project.project_id,
                        "project endpoint reads rate limited");
                }
                condition = degraded;
                let Ok(mut projects) = host.project_reads.lock() else {
                    return false;
                };
                projects.by_project.retain(|scope, _| {
                    publications
                        .values()
                        .any(|entry| entry.work.object.collection.project() == Some(*scope))
                });
                let evidence = projects.by_project.entry(project).or_default();
                match result {
                    Ok(snapshot) => evidence.set(snapshot, sent, received),
                    Err(error) => evidence.failed(sent, &error),
                }
                true
            },
        )
        .map_err(engine_unavailable)
    }

    async fn endpoint_request(
        &self,
        work: PermanentWork,
    ) -> Result<ProjectEndpointSnapshot, Failure> {
        let member = self.member()?;
        let (subject, key) = member.local_identity()?;
        if subject != self.queue.subject {
            return Err(local("host_executor_enrolment_changed"));
        }
        let request = placement::Request::ProjectEndpoints {
            nonce: Uuid::new_v4(),
            consumer: work,
        };
        let (probe, _unused) = mesh::probe_channel();
        let reply = member::contact_placement(&member, &key, request, probe).await?;
        let placement::Reply::ProjectEndpoints { snapshot, .. } = reply else {
            return Err(crypto_error());
        };
        if !project_endpoints::valid(&snapshot) {
            return Err(crypto_error());
        }
        Ok(snapshot)
    }

    fn member(&self) -> Result<member::MemberState, Failure> {
        member::MemberState::read(&self.state_dir)?
            .ok_or_else(|| local("host_executor_enrolment_missing"))
    }

    fn read_fence_floor(&self, executions: Vec<Uuid>) -> Result<Vec<Uuid>, Failure> {
        let member = self.member()?;
        let (subject, key) = member.local_identity()?;
        if subject != self.queue.subject {
            return Err(local("host_executor_enrolment_changed"));
        }
        let (probe, _unused) = mesh::probe_channel();
        let placement::Reply::FenceFloor { fenced, .. } =
            self.io.block_on(member::contact_placement(
                &member,
                &key,
                placement::Request::FenceFloor {
                    nonce: Uuid::new_v4(),
                    executions,
                },
                probe,
            ))?
        else {
            return Err(crypto_error());
        };
        Ok(fenced)
    }

    fn refresh_floor(&self, executions: Vec<Uuid>) -> Result<(), Failure> {
        if executions.is_empty() {
            return Ok(());
        }
        let fenced = self.read_fence_floor(executions)?;
        self.apply_floor(fenced)
    }

    /// Adds the fenced executions control returned to the local floor.
    fn apply_floor(&self, fenced: Vec<Uuid>) -> Result<(), Failure> {
        let fenced = fenced
            .into_iter()
            .map(network::AssignmentId::try_from)
            .collect::<Result<BTreeSet<_>, _>>()
            .map_err(engine_unavailable)?;
        fence_floor::add(
            self.dns.snapshot(),
            || Ok(self.local_floor(self.networks()?)),
            &fenced,
        )
    }

    fn local_floor<'a>(&self, network: std::sync::MutexGuard<'a, Networks>) -> LocalFloor<'a> {
        LocalFloor {
            network,
            path: self.queue.root.join("fence-floor.json"),
            subject: self.queue.subject,
        }
    }

    fn reap_finished(&self, done: &[Intent], fenced: &[Uuid]) -> Result<(), Failure> {
        let mut completed = Vec::new();
        for intent in done {
            if !self.queue.retirement_confirmed(intent, fenced) {
                continue;
            }
            match self.queue.prune_retired_sidecars(intent) {
                Ok(()) => completed.push(intent),
                Err(error) => tracing::debug!(condition = "host_executor_prune_deferred",
                    permit = intent.dispatch.work.permit.id, %error, "finished execution pruning deferred"),
            }
        }
        if completed.is_empty() {
            return Ok(());
        }
        let reaped = completed
            .iter()
            .map(|intent| network::AssignmentId::try_from(intent.generation))
            .collect::<Result<BTreeSet<_>, _>>()
            .map_err(engine_unavailable)?;
        let mut floor = self.local_floor(self.network.try_lock().map_err(engine_unavailable)?);
        fence_floor::remove(self.dns.snapshot(), &mut floor, &reaped)?;
        drop(floor);
        for intent in completed {
            // Preserve the done cut until its launchable queue entry is gone.
            self.queue
                .remove_execution_rows(intent, &["intent", "terminal-ack", "execution"])?;
        }
        Ok(())
    }

    fn run_intent(
        &mut self,
        intent: Intent,
        cut_file: PathBuf,
        old: Option<Cut>,
    ) -> Result<(), Failure> {
        let work = intent.dispatch.work;
        let Collection::Permanent {
            project,
            resource_kind: PermanentKind::Service,
        } = work.object.collection
        else {
            return Err(local("host_executor_workload_unsupported"));
        };
        if project.organisation_id != self.settings.organisation {
            return Err(local("host_executor_organisation_mismatch"));
        }
        let scope = registry::RegistryProject {
            organisation: project
                .organisation_id
                .try_into()
                .map_err(engine_unavailable)?,
            project: project.project_id.try_into().map_err(engine_unavailable)?,
        };
        let execution = containers::Execution {
            organisation: scope.organisation,
            workload: intent
                .dispatch
                .assignment_id
                .try_into()
                .map_err(engine_unavailable)?,
            generation: NonZeroU64::new(work.generation())
                .ok_or_else(|| local("host_executor_invalid_work"))?,
            slot: work.replica,
            node_incarnation: NonZeroU64::new(work.node().incarnation)
                .ok_or_else(|| local("host_executor_invalid_work"))?,
            permit: Uuid::from_u128(work.permit.id.into())
                .try_into()
                .map_err(engine_unavailable)?,
        };
        if work.permit.id > u64::MAX / 32 - 1 {
            return Err(local("host_executor_invalid_permit"));
        }
        let recovering = old.is_some();
        let mut cut = old.unwrap_or_else(|| Cut::new(intent.generation));
        let project_id = project.project_id.try_into().map_err(engine_unavailable)?;
        // Local and routed networks are both named by the committed slice
        // generation. Control allocates a new slice, with a new generation,
        // after the host cleans an old one, so a retired network of either
        // mode never blocks the next placement of the same project.
        let network_binding = if recovering {
            None
        } else {
            let binding = self.routed_binding(work, project_id)?;
            cut.network_generation = Some(binding.network.generation);
            self.settings.routed_network.is_some().then_some(binding)
        };
        let network_id = network::Network {
            project: project_id,
            generation: cut.network_generation.unwrap_or(NonZeroU64::MIN),
        };
        if recovering && cut.attach_issued && cut.network_generation.is_none() {
            return Err(local("host_executor_network_binding_unconfirmed"));
        }
        let assignment = intent.generation.try_into().map_err(engine_unavailable)?;
        let private = self.queue.root.join(intent.generation.to_string());
        let exit_path = private.join("natural-exit.json");
        if recovering {
            if cut.may_have_started
                && !cut.done
                && cut.recover_exits(&exit_path, self.restart_contained_at, || {
                    Ok(self
                        .runtime
                        .try_lock()
                        .map_err(engine_unavailable)?
                        .exits_before_fence(execution, &self.restart_cutoffs)
                        .unwrap_or_default())
                })?
            {
                save(&cut_file, &cut, true)?;
            }
            return self.cleanup(
                &intent, execution, network_id, assignment, &private, &cut_file, &mut cut, true,
            );
        }
        // Once the cut exists, recovery only cleans up or publishes a refusal.
        save(&cut_file, &cut, false)?;
        let launch = LaunchClock::take(&self.queue, work);
        let started = (|| {
            let member = self.member()?;
            let (subject, key) = member.local_identity()?;
            if subject != self.queue.subject {
                return Err(local("host_executor_enrolment_changed"));
            }
            let checkpoint = member.verified_checkpoint()?;
            // Before any control contact, which would only answer unavailable.
            let (control, roster) = sole_control_voter(checkpoint)?;
            self.refresh_floor(vec![intent.generation])?;
            if self
                .networks()?
                .floors
                .fenced_assignments
                .contains(&assignment)
            {
                return Err(local("host_executor_assignment_fenced"));
            }
            let issuer = checkpoint
                .peers
                .get(&control)
                .ok_or_else(crypto_error)?
                .identity;
            let target = ss::Target {
                installation: subject.installation_id,
                host: subject.node_id,
                workload: intent.dispatch.assignment_id,
            };
            let placement = ss::Placement {
                epoch: EPOCH,
                incarnation: subject.incarnation,
                generation: work.generation(),
            };
            let boot = self.queue.sample().ok_or_else(crypto_error)?.0;
            let policy = roster.policy(wire::LeaseDuration(LEASE_DURATION_NS));
            let config = wire::ConfigurationInput {
                roster: &roster,
                duration: policy.duration,
                authenticated_digest: roster.configuration_digest(policy.duration),
            };

            private_file::private_state_dir(&private).map_err(engine_unavailable)?;
            let owner = SupervisorToken::issue();
            let mut store = ss::FileStore::new(private.join("authority"));
            let first = ss::FirstPlacement::from_verified_new_placement(
                ss::AppliedPlacement { target, placement },
                owner,
            )
            .with_renewal_configuration(config)
            .map_err(engine_unavailable)?;
            store.provision(first).map_err(engine_unavailable)?;
            let instance = InstanceHandle::issue(target.installation, target.workload);
            let driver = Arc::new(ContainerDriver {
                instance: instance.clone(),
                generation: intent.generation,
                execution,
                clock: BootClock::open().ok_or_else(crypto_error)?,
                runtime: Arc::clone(&self.runtime),
                owner,
                watchdog: Mutex::new(None),
                phase: Mutex::new(Phase::Empty),
                armed_until: Default::default(),
                forced: Default::default(),
                exit: Mutex::new(None),
                exit_path,
            });
            let mut binding = ss::DriverBinding::recover(
                Arc::clone(&driver),
                &mut store,
                instance,
                ss::Config {
                    target,
                    boot,
                    timing: timing()?,
                    protected: true,
                    has_other_node: true,
                },
                Duration::from_secs(8),
            )
            .map_err(engine_unavailable)?;
            binding
                .apply_renewal_configuration(Some(config))
                .map_err(engine_unavailable)?;
            let request = binding
                .record_placement_request()
                .map_err(engine_unavailable)?;
            let challenge = first_placement::Claim {
                nonce: Uuid::new_v4(),
                work,
                launch: container_launch_digest(&intent.dispatch.spec, &intent.dispatch.images),
                heartbeat: wire::Heartbeat {
                    execution: wire::Execution {
                        target,
                        placement,
                        generation: intent.generation,
                    },
                    request,
                    policy,
                    term_floor: roster.id.term,
                },
                retry: false,
            };
            let (probe, _unused) = mesh::probe_channel();
            let reply = self
                .io
                .block_on(member::contact_placement(
                    &member,
                    &key,
                    placement::Request::Authorize {
                        claim: Box::new(challenge),
                    },
                    probe,
                ))
                .inspect_err(|error| {
                    let field = match error {
                        Failure::Api(ErrorCode::InvalidRequest) => "admission",
                        Failure::Api(ErrorCode::PermanentReportAuthority) => "claim.work",
                        _ => "",
                    };
                    tracing::warn!(
                        condition = "host_executor_execution_held",
                        request = "authorize",
                        path = "placement_v1/authorize",
                        field,
                        %error,
                        "container execution held at first-placement authority"
                    );
                })?;
            let placement::Reply::Authority { grant } = reply else {
                return Err(crypto_error());
            };
            let authority = grant.verify(
                challenge,
                subject,
                NodeActor {
                    node_id: control,
                    incarnation: issuer.incarnation,
                },
                checkpoint,
            )?;
            if !matches!(
                binding.dispatch(ss::Event::Authority(&authority)).outcome,
                Some(ss::Outcome::Accepted(_))
            ) {
                return Err(local("host_executor_first_placement_refused"));
            }
            launch.reached("authorized");

            if !self.output.register(work, execution) {
                tracing::warn!(
                    condition = "host_executor_output_replica_limit",
                    permit = work.permit.id,
                    "container output unavailable"
                );
            }
            let started = self.prepare_and_run(
                &intent,
                scope,
                network_id,
                network_binding.as_ref(),
                assignment,
                &private,
                &cut_file,
                &mut cut,
                &driver,
                &mut binding,
                &launch,
            );
            drop(binding);
            if driver.fence_natural_end().is_err() {
                driver.fence();
            }
            let exit = driver.exit.lock().ok().and_then(|exit| *exit);
            if exit.is_some() {
                cut.natural_exit = exit;
                save(&cut_file, &cut, true)?;
            }
            started
        })();
        if let Err(error) = &started {
            if !cut.may_have_started {
                cut.refusal = Some(refusal_condition(error).to_owned());
                // Before publishing a terminal refusal, make the cause and
                // the no-release cut independently recoverable.
                save(&cut_file, &cut, true)?;
            }
        }
        let cleanup = self.cleanup(
            &intent, execution, network_id, assignment, &private, &cut_file, &mut cut, false,
        );
        started.and(cleanup)
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_and_run(
        &mut self,
        intent: &Intent,
        scope: registry::RegistryProject,
        network_id: network::Network,
        network_binding: Option<&routed::Binding>,
        assignment: network::AssignmentId,
        private: &Path,
        cut_file: &Path,
        cut: &mut Cut,
        driver: &Arc<ContainerDriver>,
        binding: &mut ss::DriverBinding<'_, ContainerDriver, ss::FileStore>,
        launch: &LaunchClock,
    ) -> Result<(), Failure> {
        let (spec, images) = self.io.block_on(self.pull(intent, scope))?;
        launch.reached("images_pulled");
        // Unpack before taking the runtime that every other execution needs
        // to observe its task: create then finds the images ready. The first
        // replica of an organisation on this host still unpacks inside create.
        let preparer = self
            .runtime
            .lock()
            .map_err(engine_unavailable)?
            .image_preparer(driver.execution);
        if let Some(Err(error)) = preparer.map(|preparer| preparer.prepare(&images)) {
            tracing::debug!(
                condition = "host_executor_image_unpack_in_create",
                permit = intent.dispatch.work.permit.id,
                ?error,
                "images unpack inside create instead"
            );
        }
        launch.reached("images_ready");
        let work = intent.dispatch.work;
        let op = |offset| driver.operation(offset).operation;
        let subnet = {
            let mut managed = self.networks()?;
            let Networks {
                controller, floors, ..
            } = &mut *managed;
            if let Some(subnet) = controller
                .active_subnet(network_id, floors)
                .map_err(engine_unavailable)?
            {
                subnet
            } else {
                let command = network_binding
                    .map_or(network::Command::Ensure(network_id), |binding| {
                        network::Command::EnsureRouted(network_id, binding.subnet)
                    });
                let network::Outcome::Ensured(subnet) = managed.execute(op(6), command, None)?
                else {
                    return Err(local("host_executor_network_unavailable"));
                };
                subnet
            }
        };
        let namespace_path = private.join("netns");
        let resolver_path = private.join("resolv.conf");
        self.create_namespace(&namespace_path, &resolver_path, subnet.gateway())?;
        let probe_namespace = File::open(&namespace_path).map_err(engine_unavailable)?;
        let namespace =
            network::NetNamespace::new(probe_namespace.try_clone().map_err(engine_unavailable)?)
                .map_err(engine_unavailable)?;
        let pins = containers::AttachedNetwork::open(
            scope,
            driver.execution,
            &namespace_path,
            &resolver_path,
            subnet.gateway(),
        )
        .map_err(engine_unavailable)?;
        let result = self
            .runtime
            .lock()
            .map_err(engine_unavailable)?
            .create_with_registry_images_and_network(
                scope,
                driver.operation(1),
                spec,
                images,
                pins,
                &container_floors(),
            )
            .map_err(engine_unavailable)?;
        if result != containers::Outcome::Applied(containers::Effect::Create) {
            return Err(local(prepare_refusal(&result, || {
                self.runtime
                    .lock()
                    .map_err(engine_unavailable)?
                    .namespace_claim(driver.execution)
                    .map_err(engine_unavailable)
            })));
        }
        launch.reached("created");
        let deadline = binding
            .report()
            .authority
            .ok_or_else(|| local("host_executor_lease_unavailable"))?;
        let mut installed = attachment_deadline(binding.report().origin.boot, deadline.due)?;
        if network_binding.is_some_and(|binding| binding.subnet != subnet) {
            return Err(local("host_executor_network_binding_unconfirmed"));
        }
        let attachment_spec = network::AttachmentSpec {
            network: network_id,
            assignment,
            attachment: intent.generation.try_into().map_err(engine_unavailable)?,
            service: format!("svc-{}", work.object.id)
                .try_into()
                .map_err(engine_unavailable)?,
            replica: format!("svc-{}-{}", work.object.id, work.replica)
                .try_into()
                .map_err(engine_unavailable)?,
            egress: network::Egress::None,
            deadline: Some(installed),
        };
        let attachment = if let Some(binding) = network_binding {
            network::Command::AttachRouted(attachment_spec, binding.address)
        } else {
            network::Command::Attach(attachment_spec)
        };
        let network::Outcome::Attached(handle, address) = cut.issue(
            recovery::Effect::Attach,
            |cut| save(cut_file, cut, true),
            || {
                self.networks()?
                    .execute(op(7), attachment, Some(&namespace))
            },
        )?
        else {
            return Err(local("host_executor_attachment_unconfirmed"));
        };
        launch.reached("network_attached");
        #[cfg(all(test, feature = "native-host-fixture"))]
        if let Some(control) = &self.fixture_control {
            use std::sync::atomic::Ordering;
            let _ = control.first_cutoff_ms.compare_exchange(
                0,
                installed.millis.get(),
                Ordering::Release,
                Ordering::Relaxed,
            );
        }
        tracing::debug!(
            permit = work.permit.id,
            lease_due_ns = deadline.due.0,
            attachment_due_ms = installed.millis.get(),
            "installed first certified project attachment deadline"
        );
        cut.attachment = Some(handle);
        save(cut_file, cut, true)?;
        if let Some(binding) = network_binding {
            self.activate_routed(work, binding)?;
        }
        self.refresh_floor(vec![intent.generation])?;
        if self
            .networks()?
            .floors
            .fenced_assignments
            .contains(&assignment)
        {
            return Err(local("host_executor_assignment_fenced"));
        }
        let mut probes =
            super::probes::Probes::open(&self.queue, intent, probe_namespace, address)?;
        let started = cut.issue(
            recovery::Effect::Start,
            |cut| save(cut_file, cut, true),
            || {
                driver.set_phase(Phase::Prepared)?;
                Ok(binding.dispatch(ss::Event::Start))
            },
        )?;
        if started.report.inventory.state() != VmState::Running {
            return Err(local("host_executor_start_unconfirmed"));
        }
        launch.reached("task_started");
        cut.start_confirmed = true;
        cut.armed_deadline = started.report.inventory.armed().map(|armed| ArmedDeadline {
            boot: started.report.origin.boot,
            due: armed.deadline.due,
        });
        save(cut_file, cut, true)?;
        self.publications()?.insert(
            intent.generation,
            Publication {
                network: network_id,
                work,
                handle,
                local_until: None,
                consumer_refused: false,
                local_name: None,
                deadline: None,
            },
        );
        let reads = self.spawn_endpoint_reads(intent.generation, work)?;

        // Fence-floor reads and renewals wait for control on threads of
        // their own: the loop keeps observing the task, so its receipt and
        // its local DNS bound stay current while control answers.
        let mut renew = Some(member::HeartbeatWorker::default());
        let mut floor_read: Option<FloorRead> = None;
        let mut renewal: Option<(wire::Heartbeat, RenewalThread)> = None;
        let mut next = std::time::Instant::now();
        // The supervisor boot, lease due and last observation of the task.
        let mut lease: Option<(Uuid, Instant, Instant)> = None;
        let mut last_renewal = None;
        loop {
            #[cfg(all(test, feature = "native-host-fixture"))]
            if let Some(control) = &self.fixture_control {
                use std::sync::atomic::Ordering;
                if control.park.load(Ordering::Acquire) {
                    control.parked.store(true, Ordering::Release);
                    while control.park.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
            if self.runtime.try_lock().is_err() {
                // Another execution's native mutation can hold the runtime.
                // No tick observes the task meanwhile, so the receipt lapses
                // a receipt period after the last observation.
                if let Some((boot, due, observed)) = lease {
                    let cutoff = Instant(installed.millis.get() * 1_000_000);
                    self.keep_started(intent, boot, observed, due, cutoff, Duration::ZERO)?;
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            // A failed sample anchors no extension.
            let before = self.queue.sample().map_or(Instant(0), |(_, now)| now);
            if let Some(publication) = self.publications()?.get_mut(&intent.generation) {
                publication.record_deadline(before);
            }
            let tick = binding.dispatch(ss::Event::Tick);
            let report = tick.report;
            let detail = (
                tick.outcome,
                report.inventory.state(),
                last_renewal,
                installed.millis.get(),
            );
            let due = match liveness::after_observation(
                report.inventory.armed().map(|armed| armed.deadline.due),
                report.inventory.state() == VmState::Running,
                report
                    .protected_lease_expired
                    .is_some_and(|expiry| expiry.execution == intent.generation),
                driver.exit.lock().is_ok_and(|exit| exit.is_some()),
            ) {
                liveness::TickVerdict::Running(due) => due,
                liveness::TickVerdict::Ended(loss) => {
                    if let Some(loss) = loss {
                        self.queue.record_authority_loss(intent, loss, &detail)?;
                    }
                    return Ok(());
                }
            };
            let observed = liveness::observation_anchor(report.inventory.observed_at(), before);
            lease = Some((report.origin.boot, due, observed));
            let certified = attachment_deadline(report.origin.boot, due)?;
            if certified.millis > installed.millis {
                let mut managed = self.networks()?;
                let Networks {
                    controller, floors, ..
                } = &mut *managed;
                let result = controller.renew_deadline(handle, installed, certified, floors);
                drop(managed);
                let after = if matches!(result, Ok(network::Outcome::Updated)) {
                    Some(certified.millis.get())
                } else {
                    None
                };
                tracing::debug!(
                    permit = work.permit.id,
                    lease_due_ns = due.0,
                    previous_attachment_due_ms = installed.millis.get(),
                    requested_attachment_due_ms = certified.millis.get(),
                    installed_attachment_due_ms = after,
                    ?result,
                    "project attachment renewal"
                );
                if after.is_some() {
                    installed = certified;
                } else {
                    // Another execution's fence holds the shared controller
                    // until its own cleanup fences that endpoint locally.
                    let transient = matches!(
                        result,
                        Ok(network::Outcome::Refused(
                            network::Refusal::Held | network::Refusal::Stale
                        ))
                    );
                    let now = self
                        .queue
                        .sample()
                        .map_or(Instant(u64::MAX), |(_, now)| now);
                    let cutoff = Instant(installed.millis.get() * 1_000_000);
                    let fenced_here = self
                        .networks()?
                        .floors
                        .fenced_assignments
                        .contains(&assignment);
                    match liveness::after_unconfirmed_renewal(fenced_here, transient, cutoff, now) {
                        liveness::DeadlineRenewal::Retry => {}
                        liveness::DeadlineRenewal::Fenced => {
                            self.queue.record_authority_loss(
                                intent,
                                liveness::AuthorityLoss::AssignmentFenced,
                                &(result, intent.generation),
                            )?;
                            return Ok(());
                        }
                        liveness::DeadlineRenewal::Lost => {
                            self.queue.record_authority_loss(
                                intent,
                                liveness::AuthorityLoss::AttachmentRenewalUnconfirmed,
                                &(result, installed.millis.get(), now.0),
                            )?;
                            return Err(local("host_executor_attachment_renewal_unconfirmed"));
                        }
                    }
                }
            }
            let cutoff = Instant(installed.millis.get() * 1_000_000);
            let Some((_, now)) = self.queue.sample() else {
                self.queue.record_authority_loss(
                    intent,
                    liveness::AuthorityLoss::ClockUnavailable,
                    &installed.millis.get(),
                )?;
                return Ok(());
            };
            if now >= cutoff {
                self.queue.record_authority_loss(
                    intent,
                    liveness::AuthorityLoss::AttachmentCutoff,
                    &(due.0, installed.millis.get(), now.0),
                )?;
                return Ok(());
            }
            let boot = report.origin.boot;
            self.keep_started(intent, boot, observed, due, cutoff, Duration::ZERO)?;
            // The resolver answers for this replica only while this loop
            // keeps seeing the task, and its probes, pass.
            // ... and never past the attachment's kernel deadline.
            let local_until = match probes.pass(&self.queue, intent) {
                Ok(()) => project_endpoints::local_bound(probes.publication_expiry(now), cutoff),
                Err(error) => {
                    tracing::warn!(condition = "host_executor_probe_unavailable", %error, "service probe unavailable");
                    None
                }
            };
            if let Some(publication) = self.publications()?.get_mut(&intent.generation) {
                publication.local_until = local_until;
                publication.deadline = Some(cutoff);
                let project = publication.work.object.collection.project();
                let projects = self.project_reads.lock().map_err(engine_unavailable)?;
                let evidence = project.and_then(|project| projects.by_project.get(&project));
                publication.record_local_name(project_endpoints::local_name(
                    evidence,
                    now,
                    publication.work,
                    local_until,
                ));
            }
            // The publication outlives this loop, so its reads cannot have ended:
            // without them the replica would serve SERVFAIL until withdrawn.
            if reads.is_finished() {
                tracing::error!(
                    thread = "host-endpoint-reads",
                    condition = "host_executor_endpoint_reads_stopped",
                    permit = work.permit.id,
                    "endpoint reads stopped; ending the execution"
                );
                return Err(local("host_executor_endpoint_reads_stopped"));
            }
            if floor_read.is_none() && renewal.is_none() && std::time::Instant::now() >= next {
                let fenced_here = self
                    .networks()?
                    .floors
                    .fenced_assignments
                    .contains(&assignment);
                if fenced_here {
                    self.queue.record_authority_loss(
                        intent,
                        liveness::AuthorityLoss::AssignmentFenced,
                        &intent.generation,
                    )?;
                    return Ok(());
                }
                let host = self.clone();
                let generation = intent.generation;
                floor_read = Some(
                    threads::spawn("host-executor-fence-floor", move || {
                        host.read_fence_floor(vec![generation])
                    })
                    .map_err(engine_unavailable)?,
                );
            }
            if floor_read.as_ref().is_some_and(|read| read.is_finished()) {
                let read = floor_read.take().expect("finished fence-floor read").join();
                let local = self
                    .networks()?
                    .floors
                    .fenced_assignments
                    .contains(&assignment);
                if liveness::assignment_fenced(local, || {
                    // A panicked read was reported by name; the next period retries.
                    self.apply_floor(read.ok().flatten()?.ok()?).ok()?;
                    let network = self.networks().ok()?;
                    Some(network.floors.fenced_assignments.contains(&assignment))
                }) {
                    self.queue.record_authority_loss(
                        intent,
                        liveness::AuthorityLoss::AssignmentFenced,
                        &intent.generation,
                    )?;
                    return Ok(());
                }
                let request = binding.renewal_client().record_request(None);
                match (
                    self.queue.track_renewal_recording(intent, request)?,
                    renew.take(),
                ) {
                    (Some(heartbeat), Some(mut worker)) => {
                        let member = self.member()?;
                        let (_, key) = member.local_identity()?;
                        let io = Arc::clone(&self.io);
                        let clock = self.queue.clock.clone();
                        let submit = move || {
                            let response = io.block_on(member::submit_heartbeat(
                                &member,
                                &key,
                                heartbeat,
                                clock.as_deref(),
                                &mut worker,
                            ));
                            (response, worker)
                        };
                        renewal = Some((
                            heartbeat,
                            threads::spawn("host-executor-renewal", submit)
                                .map_err(engine_unavailable)?,
                        ));
                    }
                    (_, worker) => {
                        renew = worker;
                        next = std::time::Instant::now() + Duration::from_secs(4);
                    }
                }
            }
            if renewal
                .as_ref()
                .is_some_and(|(_, submit)| submit.is_finished())
            {
                let (heartbeat, submit) = renewal.take().expect("finished renewal");
                let (response, worker) = submit
                    .join()
                    .ok()
                    .flatten()
                    .ok_or_else(|| local("host_executor_renewal_thread_failed"))?;
                renew = Some(worker);
                next = std::time::Instant::now() + Duration::from_secs(4);
                if let Some(response) = response.as_ref() {
                    let renewed = binding.dispatch(ss::Event::Renewal(response));
                    let armed_deadline =
                        renewed.report.inventory.armed().map(|armed| ArmedDeadline {
                            boot: renewed.report.origin.boot,
                            due: armed.deadline.due,
                        });
                    if cut.armed_deadline != armed_deadline {
                        cut.armed_deadline = armed_deadline;
                        save(cut_file, cut, true)?;
                    }
                    // Dispatch checks inventory before applying a grant.
                    // A workload can exit while the reply is in flight.
                    if let liveness::TickVerdict::Ended(loss) = liveness::after_observation(
                        renewed
                            .report
                            .inventory
                            .armed()
                            .map(|armed| armed.deadline.due),
                        renewed.report.inventory.state() == VmState::Running,
                        renewed
                            .report
                            .protected_lease_expired
                            .is_some_and(|expiry| expiry.execution == intent.generation),
                        driver.exit.lock().is_ok_and(|exit| exit.is_some()),
                    ) {
                        if let Some(loss) = loss {
                            self.queue.record_authority_loss(
                                intent,
                                loss,
                                &(renewed.outcome, renewed.report.inventory.state()),
                            )?;
                        }
                        return Ok(());
                    }
                    #[cfg(all(test, feature = "native-host-fixture"))]
                    if let (Some(control), Some(ss::Outcome::Accepted(deadline))) =
                        (&self.fixture_control, renewed.outcome)
                    {
                        if deadline.due > due {
                            *control
                                .extended_leases
                                .lock()
                                .unwrap()
                                .entry(work.permit.id)
                                .or_default() += 1;
                        }
                    }
                    tracing::debug!(
                        permit = work.permit.id,
                        challenge = heartbeat.request.challenge,
                        lease_due_before_ns = due.0,
                        lease_due_after_ns = renewed.report.inventory.armed().map(|lease| lease.deadline.due.0),
                        outcome = ?renewed.outcome,
                        "supervisor processed lease renewal"
                    );
                    if renewed.outcome.is_some_and(|outcome| {
                        !matches!(outcome, ss::Outcome::Accepted(_) | ss::Outcome::Replay(_))
                    }) {
                        tracing::warn!(
                            condition = "host_executor_renewal_refused",
                            permit = work.permit.id,
                            outcome = ?renewed.outcome,
                            lease_due_ns = due.0,
                            "supervisor refused a lease renewal"
                        );
                    }
                    last_renewal = renewed.outcome;
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn create_namespace(
        &self,
        namespace: &Path,
        resolver: &Path,
        gateway: Ipv4Addr,
    ) -> Result<(), Failure> {
        private_file::write_durable(namespace, b"", false).map_err(engine_unavailable)?;
        let target = namespace.to_owned();
        std::thread::Builder::new()
            .name("host-executor-netns".into())
            .spawn(move || {
                // rustix deprecates the safe wrapper for `unshare_unsafe`, whose
                // hazards come from unsharing file tables or credentials. A new
                // network namespace on this dedicated thread has none, so keep
                // the safe call instead of adding `unsafe`.
                #[allow(deprecated)]
                rustix::thread::unshare(rustix::thread::UnshareFlags::NEWNET)?;
                rustix::mount::mount_bind("/proc/thread-self/ns/net", &target)
            })
            .map_err(engine_unavailable)?
            .join()
            .map_err(engine_unavailable)?
            .map_err(|_| local("host_executor_namespace_unavailable"))?;
        let resolver_body = format!("nameserver {gateway}\nsearch cnv\n");
        private_file::write_durable(resolver, resolver_body.as_bytes(), false)
            .map_err(engine_unavailable)?;
        fs::set_permissions(resolver, fs::Permissions::from_mode(0o444))
            .map_err(engine_unavailable)?;
        File::open(resolver)
            .and_then(|file| file.sync_all())
            .map_err(engine_unavailable)?;
        Ok(())
    }

    async fn pull(
        &self,
        intent: &Intent,
        scope: registry::RegistryProject,
    ) -> Result<(containers::ReplicaSpec, Vec<registry::PulledImage>), Failure> {
        let PermanentConfig::Service(service) = &intent.dispatch.spec.workload else {
            return Err(local("host_executor_workload_unsupported"));
        };
        let client = self.registry_client(scope)?;
        let mut pulled = BTreeMap::new();
        let mut containers = Vec::new();
        for member in &service.containers {
            if !member.volumes.is_empty()
                || !member.secrets.is_empty()
                || member.resources.gpu_memory_bytes != 0
            {
                return Err(local("host_executor_attached_inputs_unsupported"));
            }
            if let std::collections::btree_map::Entry::Vacant(slot) = pulled.entry(member.image.id)
            {
                let pin = intent
                    .dispatch
                    .images
                    .get(&member.image.id)
                    .ok_or_else(|| local("host_executor_committed_image_missing"))?;
                let resolved =
                    serde_json::from_value(serde_json::to_value(pin).map_err(engine_unavailable)?)
                        .map_err(engine_unavailable)?;
                slot.insert(
                    client
                        .pull(&resolved)
                        .await
                        .map_err(|_| local("host_executor_registry_pull_refused"))?,
                );
            }
            let image = &pulled[&member.image.id];
            let launch = image.checked_process().map_err(|refusal| {
                tracing::warn!(
                    condition = "host_executor_image_process_unsupported",
                    field = refusal.field(),
                    "image process configuration refused"
                );
                local("host_executor_image_process_unsupported")
            })?;
            // The Kubernetes override rule over the verified image config. The merged vector
            // is checked again with the rule the control API applies.
            let command = member.launch_arguments(&launch.entrypoint, &launch.cmd);
            if !canaveral_domain::process_arguments_valid(&command) {
                return Err(local("host_executor_process_invalid"));
            }
            containers.push(containers::ContainerSpec {
                name: member.name.clone().try_into().map_err(engine_unavailable)?,
                image: image.image_digest().clone(),
                command,
                environment: launch.environment.clone(),
                limits: containers::Limits {
                    cpu_millis: member
                        .resources
                        .cpu_millicores
                        .try_into()
                        .map_err(engine_unavailable)?,
                    memory_bytes: member.resources.memory_bytes,
                    processes: self.settings.process_limit,
                },
                ports: member
                    .ports
                    .iter()
                    .map(|port| containers::Port {
                        number: port.port,
                        protocol: containers::Protocol::Tcp,
                    })
                    .collect(),
                volumes: Vec::new(),
                secrets: Vec::new(),
            });
        }
        Ok((
            containers::ReplicaSpec { containers },
            pulled.into_values().collect(),
        ))
    }

    fn registry_client(
        &self,
        scope: registry::RegistryProject,
    ) -> Result<registry::RegistryClient, Failure> {
        #[cfg(all(test, feature = "native-host-fixture"))]
        if let Some(ca) = self.registry_ca.as_deref() {
            return registry::RegistryClient::native_fixture(
                scope,
                Arc::new(Anonymous),
                self.settings.registry_staging.clone(),
                registry::PullLimits::default(),
                Some(ca),
            )
            .map_err(engine_unavailable);
        }
        registry::RegistryClient::new(
            scope,
            Arc::new(Anonymous),
            self.settings.registry_staging.clone(),
            registry::PullLimits::default(),
        )
        .map_err(engine_unavailable)
    }

    fn write_receipt(
        &self,
        intent: &Intent,
        boot: Uuid,
        valid_through: Instant,
        result: RemoteResult,
    ) -> Result<(), Failure> {
        self.queue.save_receipt(intent, boot, valid_through, result)
    }

    /// Rewrites the `Started` receipt so it stays current across a call that
    /// can block for `blocking`, counted from the tick that last observed the
    /// task running, and never past the lease or the cutoff.
    #[allow(clippy::too_many_arguments)]
    fn keep_started(
        &self,
        intent: &Intent,
        boot: Uuid,
        observed_at: Instant,
        lease_due: Instant,
        cutoff: Instant,
        blocking: Duration,
    ) -> Result<(), Failure> {
        let Some((_, now)) = self.queue.sample() else {
            return Ok(());
        };
        match liveness::started_until(observed_at, now, lease_due, cutoff, blocking) {
            Some(until) => self.write_receipt(intent, boot, until, RemoteResult::Started),
            None => Ok(()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn cleanup(
        &mut self,
        intent: &Intent,
        execution: containers::Execution,
        network_id: network::Network,
        assignment: network::AssignmentId,
        private: &Path,
        cut_file: &Path,
        cut: &mut Cut,
        recovering: bool,
    ) -> Result<(), Failure> {
        cut.clean(&mut Cleanup {
            host: self,
            intent,
            execution,
            network_id,
            assignment,
            private,
            cut_file,
            retain_output: cut.natural_exit.is_some(),
        })?;
        self.output
            .cleanup(intent.dispatch.work, execution, cut.natural_exit.is_some());
        if let Some((result, reported_as_exit)) = cut.end_class() {
            tracing::info!(
                condition = EXIT_CLASSIFIED,
                permit = intent.dispatch.work.permit.id,
                result,
                reported_as_exit,
                recovering,
                natural_exit = ?cut.natural_exit,
                refusal = cut.refusal.as_deref(),
                "execution end classified"
            );
        }
        if let Some((container, exit_status)) = cut.natural_exit {
            self.write_receipt(
                intent,
                Uuid::nil(),
                Instant(0),
                RemoteResult::Exited {
                    container,
                    exit_status,
                },
            )?;
        } else if cut.may_have_started && cut.refusal.is_none() {
            // Every step above returns early unless it is proven: stop and
            // destroy applied, the attachment detached or never present, and
            // the namespace removed. On any early return the receipt written
            // before cleanup keeps this execution unknown and held.
            self.write_receipt(intent, Uuid::nil(), Instant(0), RemoteResult::Absent)?;
        }
        cut.done = true;
        save(cut_file, cut, true)?;
        Ok(())
    }
    fn recover_attachment(
        &self,
        operation: NonZeroU64,
        network_id: network::Network,
        assignment: network::AssignmentId,
    ) -> Result<Option<network::AttachmentHandle>, Failure> {
        let unknown = || local("host_executor_attachment_inventory_unconfirmed");
        let network::Outcome::Observed(inventory) =
            self.networks()?
                .execute(operation, network::Command::Recover, None)?
        else {
            return Err(unknown());
        };
        let project = inventory
            .iter()
            .find(|item| item.network == network_id && !item.held)
            .ok_or_else(unknown)?;
        Ok(project
            .endpoints
            .iter()
            .find(|endpoint| endpoint.spec.assignment == assignment)
            .map(|endpoint| endpoint.handle))
    }
}

struct Cleanup<'a> {
    host: &'a Host,
    intent: &'a Intent,
    execution: containers::Execution,
    network_id: network::Network,
    assignment: network::AssignmentId,
    private: &'a Path,
    cut_file: &'a Path,
    retain_output: bool,
}

impl Cleanup<'_> {
    fn op(&self, offset: u64) -> NonZeroU64 {
        NonZeroU64::new(self.intent.dispatch.work.permit.id * 32 + offset).expect("positive op")
    }
}

impl recovery::Cleanup<network::AttachmentHandle> for Cleanup<'_> {
    fn fence_tasks(&mut self, need_proof: bool) -> Result<bool, Failure> {
        let mut runtime = self.host.runtime.try_lock().map_err(engine_unavailable)?;
        // Stop and destroy receipts allow replay after the cgroup is gone.
        // A refusal still needs fresh positive containment and inventory proof.
        let _ = runtime.fence_execution(self.execution);
        Ok(need_proof && runtime.prove_unreleased(self.execution).unwrap_or(false))
    }

    fn save_cut(&mut self, cut: &Cut) -> Result<(), Failure> {
        save(self.cut_file, cut, true)
    }

    fn withdraw_endpoints(&mut self) -> Result<(), Failure> {
        let removed = self.host.publications()?.remove(&self.intent.generation);
        if let (Some(mut publication), Some((_, now))) = (removed, self.host.queue.sample()) {
            // An exit in the same tick as the deadline still names it.
            publication.record_deadline(now);
        }
        Ok(())
    }

    fn report(&mut self, may_have_started: bool, refusal: Option<&str>) -> Result<(), Failure> {
        if may_have_started && refusal.is_none() {
            self.host
                .write_receipt(self.intent, Uuid::nil(), Instant(0), RemoteResult::Unknown)
        } else {
            self.host.queue.refuse(
                self.intent,
                refusal.unwrap_or("host_executor_interrupted_before_start"),
            )
        }
    }

    fn fence_network(&mut self) -> Result<(), Failure> {
        let fence = self.host.networks()?.execute(
            self.op(8),
            network::Command::Fence(self.network_id, self.assignment),
            None,
        )?;
        if fence != network::Outcome::Fenced {
            return Err(local("host_executor_network_fence_unconfirmed"));
        }
        Ok(())
    }

    fn remove_tasks(&mut self, may_have_started: bool) -> Result<(), Failure> {
        let request = |offset| containers::Request {
            execution: self.execution,
            operation: self.op(offset),
        };
        let mut runtime = self.host.runtime.try_lock().map_err(engine_unavailable)?;
        let stopped = runtime
            .stop(request(3), &container_floors())
            .map_err(engine_unavailable)?;
        match stopped {
            containers::Outcome::Applied(containers::Effect::Stop) => {
                self.host.output.stop(
                    self.intent.dispatch.work,
                    self.execution,
                    self.retain_output,
                );
                let removed = runtime
                    .destroy(request(4), &container_floors())
                    .map_err(engine_unavailable)?;
                if removed != containers::Outcome::Applied(containers::Effect::Destroy) {
                    return Err(local("host_executor_destroy_unconfirmed"));
                }
            }
            containers::Outcome::Refused(containers::Refusal::StaleExecution)
                if !may_have_started => {}
            _ => return Err(local("host_executor_stop_unconfirmed")),
        }
        Ok(())
    }

    fn detach(
        &mut self,
        attach_issued: bool,
        attachment: Option<network::AttachmentHandle>,
    ) -> Result<(), Failure> {
        let attach = match (attach_issued, attachment) {
            (true, None) => {
                self.host
                    .recover_attachment(self.op(9), self.network_id, self.assignment)?
            }
            (_, handle) => handle,
        };
        if let Some(handle) = attach {
            let detached = self.host.networks()?.execute(
                self.op(10),
                network::Command::Detach(
                    handle,
                    network::DetachProof {
                        retired: handle,
                        evidence: self.op(4),
                    },
                ),
                None,
            )?;
            if detached != network::Outcome::Detached {
                return Err(local("host_executor_detach_unconfirmed"));
            }
        }
        Ok(())
    }

    fn unpin(&mut self) -> Result<(), Failure> {
        let namespace = self.private.join("netns");
        if namespace.exists() {
            match rustix::mount::unmount(&namespace, rustix::mount::UnmountFlags::empty()) {
                Ok(()) | Err(rustix::io::Errno::INVAL) => {}
                Err(error) => return Err(engine_unavailable(error)),
            }
            private_file::remove_durable(&namespace).map_err(engine_unavailable)?;
        }
        Ok(())
    }
}

fn refusal_condition(error: &Failure) -> &'static str {
    match error {
        Failure::Local(condition) => condition,
        Failure::Api(code) => code.code(),
        Failure::Network | Failure::ControlLeader(_) => "host_executor_authority_unreachable",
        _ => "host_executor_preparation_refused",
    }
}

fn attachment_deadline(boot: Uuid, deadline: Instant) -> Result<network::Deadline, Failure> {
    Ok(network::Deadline {
        clock: boot,
        millis: NonZeroU64::new(deadline.0 / 1_000_000).ok_or_else(crypto_error)?,
    })
}

fn timing() -> Result<ss::Timing, Failure> {
    ss::Timing::new(ss::TimingLimits {
        fast_rate_ppm: 1_001_000,
        max_duration_ns: LEASE_DURATION_NS,
        initiation_real_ns: 500_000_000,
        completion_host_ns: 8_000_000_000,
        lost_host_ns: 250_000_000,
        timer_quantum_ns: 25_000_000,
    })
    .map_err(engine_unavailable)
}
