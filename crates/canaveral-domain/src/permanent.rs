use crate::{
    Bucket, EphemeralCapacity, ErrorCode, Fingerprint, HostPlatform, HostRole, Node, NodeActor,
    NodeTenancy, Object, PlacementRequest, ProjectScope, Resources, Timestamp, Version,
    WorkloadKind,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

pub const MAX_SERVICE_REPLICAS: u16 = 32;
pub const MAX_SERVICE_CONTAINERS: usize = 8;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermanentKind {
    Vm,
    Service,
    Route,
}

impl PermanentKind {
    pub const fn path(self) -> &'static str {
        match self {
            Self::Vm => "vms",
            Self::Service => "services",
            Self::Route => "routes",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PermanentManager {
    #[default]
    Direct,
    Stack {
        id: Uuid,
    },
    Gitops {
        id: Uuid,
    },
    Terraform {
        id: Uuid,
    },
}

impl PermanentManager {
    pub(crate) fn enabled(self) -> bool {
        matches!(self, Self::Direct) || matches!(self, Self::Stack { id } if !id.is_nil())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageRef {
    pub id: Uuid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeRef {
    pub id: Uuid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretRef {
    pub id: Uuid,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "platform",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum VmBoot {
    Linux {
        image: ImageRef,
    },
    Macos {
        image: ImageRef,
    },
    Windows {
        install_media: ImageRef,
        uefi: bool,
        vtpm: bool,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VmSpec {
    pub architecture: String,
    pub resources: Resources,
    pub boot: VmBoot,
    pub volumes: Vec<VolumeRef>,
    pub secrets: Vec<SecretRef>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartPolicy {
    Always,
    OnFailure,
    Never,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServicePort {
    pub name: String,
    pub port: u16,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthCheck {
    pub port: String,
    pub interval_seconds: u16,
    pub timeout_seconds: u16,
    pub failure_threshold: u8,
    #[serde(default = "probe_success_threshold")]
    pub success_threshold: u8,
}

const fn probe_success_threshold() -> u8 {
    2
}

pub const SERVICE_OBSERVATION_STALE_SECONDS: Timestamp = 15;

/// What a consumer of a service endpoint page subtracts from
/// `valid_until - clock` before it treats the row as current on its own
/// monotonic clock. After the read, the committed clock can still charge one
/// in-flight tick and one accumulated interval, each at most
/// [`crate::CLOCK_TICK_CAP`] seconds, plus under one second that whole-second
/// ticks carry. A consumer that stops this much earlier never outlives the
/// moment control withdraws the row by time.
pub const SERVICE_ENDPOINT_CONSUMER_MARGIN_SECONDS: Timestamp =
    1 + 2 * crate::CLOCK_TICK_CAP as Timestamp;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceProbeReport {
    pub version: u8,
    pub container: u16,
    pub sequence: Version,
    pub passed: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceEndpoint {
    pub service_id: Uuid,
    pub service_name: String,
    pub replica_name: String,
    pub port_name: String,
    pub port: u16,
    pub assignment_id: Uuid,
    pub execution: PermanentWork,
    pub valid_until: Timestamp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceEndpointCursor {
    pub replica: u16,
    pub port: u16,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServiceEndpointPage {
    pub revision: crate::Cursor,
    pub clock: Timestamp,
    pub items: Vec<ServiceEndpoint>,
    pub next_after: Option<ServiceEndpointCursor>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceContainer {
    pub name: String,
    pub image: ImageRef,
    pub resources: Resources,
    pub ports: Vec<ServicePort>,
    pub health_check: Option<HealthCheck>,
    pub restart_policy: RestartPolicy,
    pub volumes: Vec<VolumeRef>,
    pub secrets: Vec<SecretRef>,
    /// Replaces the image's `Entrypoint`. Absent keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    /// Replaces the image's `Cmd`. Absent keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
}

/// Most items in one process argument vector, including the executable.
pub const PROCESS_MAX_ITEMS: usize = 64;
/// Most bytes in one argument.
pub const PROCESS_MAX_ITEM_BYTES: usize = 4096;
/// Most bytes in all arguments of one process together.
pub const PROCESS_MAX_BYTES: usize = 16 * 1024;
/// Most bytes in an absolute executable or guest path.
pub const GUEST_PATH_MAX_BYTES: usize = 256;

/// An absolute, normalized guest path without NUL.
pub fn absolute_guest_path(value: &str) -> bool {
    value.len() <= GUEST_PATH_MAX_BYTES
        && value.strip_prefix('/').is_some_and(|segments| {
            segments.split('/').all(|segment| {
                !segment.is_empty() && segment != "." && segment != ".." && !segment.contains('\0')
            })
        })
}

/// Bounds shared by every list of process arguments: count, each item and
/// the total, with no NUL.
pub fn process_items_valid(items: &[String]) -> bool {
    items.len() <= PROCESS_MAX_ITEMS
        && items
            .iter()
            .all(|item| item.len() <= PROCESS_MAX_ITEM_BYTES && !item.contains('\0'))
        && items.iter().map(String::len).sum::<usize>() <= PROCESS_MAX_BYTES
}

/// The launch rule for a complete argument vector, whether it comes from a
/// verified image config, a declared override or both: an absolute
/// executable followed by bounded arguments.
pub fn process_arguments_valid(argv: &[String]) -> bool {
    argv.first()
        .is_some_and(|executable| absolute_guest_path(executable))
        && process_items_valid(argv)
}

impl ServiceContainer {
    /// The Kubernetes override rule. `command` replaces the image's
    /// `Entrypoint` and drops its `Cmd`; `args` replaces `Cmd`; `args` alone
    /// keeps the image's `Entrypoint`. The process is the resulting
    /// entrypoint followed by its arguments.
    pub fn launch_arguments(&self, entrypoint: &[String], cmd: &[String]) -> Vec<String> {
        match &self.command {
            Some(command) => {
                [command.as_slice(), self.args.as_deref().unwrap_or_default()].concat()
            }
            None => [entrypoint, self.args.as_deref().unwrap_or(cmd)].concat(),
        }
    }

    /// A declared command names the executable. Arguments alone continue
    /// the image's `Entrypoint`, so the host checks the merged vector again.
    fn process_valid(&self) -> bool {
        let args = self.args.as_deref().unwrap_or_default();
        match &self.command {
            Some(command) => {
                !command.is_empty() && process_arguments_valid(&[command.as_slice(), args].concat())
            }
            None => process_items_valid(args),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceSpec {
    pub architecture: String,
    pub containers: Vec<ServiceContainer>,
    pub replicas: u16,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RouteListener {
    Https { hostname: String },
    Tcp { port: u16 },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RouteBackend {
    Service { service_id: Uuid, port: String },
    Environment { request_id: Uuid, port: u16 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteAudience {
    Public,
    ProjectMembers,
    MeshOnly,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteSpec {
    pub listener: RouteListener,
    pub backend: RouteBackend,
    pub audience: RouteAudience,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "config", rename_all = "snake_case")]
pub enum PermanentConfig {
    Vm(VmSpec),
    Service(ServiceSpec),
    Route(RouteSpec),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermanentSpec {
    pub schema_version: u16,
    pub name: String,
    pub workload: PermanentConfig,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermanentState {
    Desired,
    Deleting,
}

#[derive(Clone, Copy, Debug, Ord, PartialOrd, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermanentConditionType {
    ReferenceUnresolved,
    VolumeNotReady,
    VolumeWriterBusy,
    VolumeDetachHeld,
    PublicationPending,
    ReadinessPending,
    NotReady,
    HostUncertain,
    ManagementDrift,
    DeletionPending,
    ScalingDown,
    /// Derived when a service is read; never stored.
    PlacementBlocked,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermanentCondition {
    #[serde(rename = "type")]
    pub kind: PermanentConditionType,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
}

impl PermanentConditionType {
    pub fn condition(self) -> PermanentCondition {
        let reason = match self {
            Self::ReferenceUnresolved => "registry_resolution_unconfirmed",
            Self::VolumeNotReady => "volume_not_ready",
            Self::VolumeWriterBusy => "volume_writer_busy",
            Self::VolumeDetachHeld => "volume_detach_held",
            Self::PublicationPending => "ingress_pending",
            Self::ReadinessPending => "observation_pending",
            Self::NotReady => "replica_unready",
            Self::HostUncertain => "execution_unconfirmed",
            Self::ManagementDrift => "manager_changed",
            Self::DeletionPending => "removal_unconfirmed",
            Self::ScalingDown => "replica_retirement_pending",
            Self::PlacementBlocked => PlacementBlockReason::NoEligibleHost.reason(),
        };
        PermanentCondition {
            kind: self,
            reason: reason.into(),
            message: None,
            choices: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplicaState {
    Starting,
    Ready,
    NotReady,
    Stopped,
    Uncertain,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopEvidence {
    ExitConfirmed,
    AbsenceConfirmed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplicaReport {
    pub permit_id: Version,
    pub replica: u16,
    pub generation: Version,
    pub sequence: Version,
    pub state: ReplicaState,
    pub exits: u32,
    pub restarts: u32,
    pub stop_evidence: Option<StopEvidence>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermanentResource {
    pub id: Uuid,
    pub project: ProjectScope,
    pub spec: PermanentSpec,
    pub version: Version,
    pub generation: Version,
    pub state: PermanentState,
    pub managed_by: PermanentManager,
    pub drift: Option<PermanentManager>,
    pub observed: Vec<ReplicaReport>,
    pub conditions: Vec<PermanentCondition>,
    /// Derived from committed state when a service is read, one entry per
    /// desired replica slot. Never stored: publishing clears it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replica_steps: Vec<ReplicaSteps>,
    /// Derived publication state on single-resource reads only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ingress_routes: Vec<crate::IngressStatus>,
}

/// The public steps of one service replica slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplicaSteps {
    pub replica: u16,
    pub remote_placement: RemotePlacementStep,
}

/// Where control stands in placing one replica slot on a host.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RemotePlacementStep {
    /// No refusal is committed: control has not reserved a host yet.
    Pending,
    /// The slot holds a reservation for the current generation.
    Placed {
        node_id: Uuid,
    },
    Blocked {
        reason: PlacementBlockReason,
    },
}

/// Why no host can take a replica. Host reasons are declared in order of
/// progress towards placement: when hosts refuse for different reasons the
/// status shows the greatest. Service reasons apply before any host is
/// considered.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementBlockReason {
    NoEligibleHost,
    TenancyNotDedicated,
    PlatformUnsupported,
    RoleMissing,
    HostJoining,
    HostRemoved,
    HostFenced,
    HostDraining,
    HostNotEnrolled,
    MeshAdmissionMissing,
    ProjectNetworkPoolExhausted,
    ProjectHostSlicesExhausted,
    ProjectHostAddressesExhausted,
    HostProjectNetworkLimit,
    ProjectNetworkCleanupPending,
    VolumeHostMismatch,
    CapacityHeld,
    ArchitectureMismatch,
    InsufficientBudget,
    ImageSourceNotAllowed,
    ImagesUnresolved,
    VolumeUnavailable,
}

impl PlacementBlockReason {
    pub const ALL: [Self; 22] = [
        Self::NoEligibleHost,
        Self::TenancyNotDedicated,
        Self::PlatformUnsupported,
        Self::RoleMissing,
        Self::HostJoining,
        Self::HostRemoved,
        Self::HostFenced,
        Self::HostDraining,
        Self::HostNotEnrolled,
        Self::MeshAdmissionMissing,
        Self::ProjectNetworkPoolExhausted,
        Self::ProjectHostSlicesExhausted,
        Self::ProjectHostAddressesExhausted,
        Self::HostProjectNetworkLimit,
        Self::ProjectNetworkCleanupPending,
        Self::VolumeHostMismatch,
        Self::CapacityHeld,
        Self::ArchitectureMismatch,
        Self::InsufficientBudget,
        Self::ImageSourceNotAllowed,
        Self::ImagesUnresolved,
        Self::VolumeUnavailable,
    ];

    pub const fn reason(self) -> &'static str {
        match self {
            Self::NoEligibleHost => "no_eligible_host",
            Self::TenancyNotDedicated => "tenancy_not_dedicated",
            Self::PlatformUnsupported => "platform_unsupported",
            Self::RoleMissing => "role_missing",
            Self::HostJoining => "host_joining",
            Self::HostRemoved => "host_removed",
            Self::HostFenced => "host_fenced",
            Self::HostDraining => "host_draining",
            Self::HostNotEnrolled => "host_not_enrolled",
            Self::MeshAdmissionMissing => "mesh_admission_missing",
            Self::VolumeHostMismatch => "volume_host_mismatch",
            Self::CapacityHeld => "capacity_held",
            Self::ProjectNetworkPoolExhausted => "project_network_pool_exhausted",
            Self::ProjectHostSlicesExhausted => "project_host_slices_exhausted",
            Self::ProjectHostAddressesExhausted => "project_host_addresses_exhausted",
            Self::HostProjectNetworkLimit => "host_project_network_limit",
            Self::ProjectNetworkCleanupPending => "project_network_cleanup_pending",
            Self::ArchitectureMismatch => "architecture_mismatch",
            Self::InsufficientBudget => "insufficient_budget",
            Self::ImageSourceNotAllowed => "image_source_not_allowed",
            Self::ImagesUnresolved => "images_unresolved",
            Self::VolumeUnavailable => "volume_unavailable",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermanentProtection {
    #[default]
    Local,
    FailoverProtected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermanentWork {
    pub object: Object,
    pub replica: u16,
    pub permit: ReportPermit,
}

impl PermanentWork {
    pub fn node(self) -> crate::NodeActor {
        self.permit.node
    }
    pub fn generation(self) -> Version {
        self.permit.generation
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermanentHold {
    Create,
    Start,
    Stop,
    Destroy,
    Observe,
}

impl PermanentHold {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Create => "execution_create_indeterminate",
            Self::Start => "execution_start_indeterminate",
            Self::Stop => "execution_stop_indeterminate",
            Self::Destroy => "execution_destroy_indeterminate",
            Self::Observe => "execution_observation_indeterminate",
        }
    }

    /// A remote start hold whose host accepted the launch but never
    /// confirmed a start.
    pub const LAUNCH_UNCONFIRMED: &'static str = "execution_launch_unconfirmed";
    /// A remote start hold whose host reported a start and then stopped
    /// confirming that it still supervises the replica.
    pub const SUPERVISION_LOST: &'static str = "execution_supervision_lost";

    /// Whether a condition reason names a start hold. Remote start holds
    /// stored before the two remote reasons existed carry the generic start
    /// reason, which a local start hold still uses.
    pub fn is_start_reason(reason: &str) -> bool {
        [
            Self::Start.reason(),
            Self::LAUNCH_UNCONFIRMED,
            Self::SUPERVISION_LOST,
        ]
        .contains(&reason)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermanentResolution {
    Running,
    Stopped,
    Absent,
    Operator,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum PermanentRunUpdate {
    Track { retiring: bool },
    MarkDispatched { operation_id: Uuid, unstarted: bool },
    Hold(PermanentHold),
    Resolve(PermanentResolution),
    Observe(PermanentObservation),
    Cleaned,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermanentRun {
    pub work: PermanentWork,
    pub retiring: bool,
    pub first_dispatch: Option<Uuid>,
    pub hold: Option<PermanentHold>,
    pub resolution: Option<PermanentResolution>,
    pub sample: Option<PermanentObservation>,
    pub exit: Option<PermanentExit>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermanentObservation {
    pub sequence: Version,
    pub exits: u32,
    pub restarts: u32,
    pub state: PermanentObservationState,
    /// A known absence or stop outside initial creation is uncertain unless
    /// it matches an accepted exit or a retiring permit.
    pub uncertain_if_live: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum PermanentObservationState {
    Running {
        ready: bool,
    },
    Stopped,
    Absent,
    Exited {
        container: Option<u16>,
        failed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_hold: Option<PermanentHold>,
    },
    Indeterminate {
        reason: PermanentHold,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermanentExit {
    pub count: u32,
    pub observed_at: Timestamp,
    pub restart: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermanentRestart {
    pub generation: Version,
    /// Exit attempts accumulated across permits at this generation.
    #[serde(default)]
    pub attempts: u32,
    /// None means the policy suppresses another execution at this generation.
    pub retry_at: Option<Timestamp>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PermanentReconcileItem {
    pub object: Object,
    pub replicas: u16,
    pub retiring: Option<u16>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportPermit {
    pub id: Version,
    pub reservation_revision: Option<Version>,
    pub protection: PermanentProtection,
    pub node: NodeActor,
    pub generation: Version,
}

/// The permanent replica slot a placement is for. A permanent `Assign` names
/// it so that apply can refuse a placement computed before the resource was
/// edited, deleted or removed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermanentSlot {
    pub object: Object,
    pub replica: u16,
    pub generation: Version,
}

/// Immutable identity of a committed declarative reservation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermanentReservation {
    pub object: Object,
    pub replica: u16,
    pub generation: Version,
    pub node: NodeActor,
}

/// Linearizable view for a scheduler or the node holding this execution grant.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PermanentExecution {
    pub resource: PermanentResource,
    pub permit: Option<ReportPermit>,
    pub runnable: bool,
    pub reservation: Option<PermanentReservation>,
    pub reservation_revision: Option<Version>,
    pub protection: PermanentProtection,
    pub runs: Vec<PermanentRun>,
    pub restart_blocked: bool,
    pub restart_reserved: bool,
    pub refresh_service_readiness: bool,
    pub retiring_replica: Option<u16>,
    pub volumes: crate::VolumeRequirements,
}

impl PermanentSpec {
    pub fn volume_ids(&self) -> BTreeSet<Uuid> {
        match &self.workload {
            PermanentConfig::Vm(vm) => vm.volumes.iter().map(|volume| volume.id).collect(),
            PermanentConfig::Service(service) => service
                .containers
                .iter()
                .flat_map(|container| &container.volumes)
                .map(|volume| volume.id)
                .collect(),
            PermanentConfig::Route(_) => BTreeSet::new(),
        }
    }

    pub fn kind(&self) -> PermanentKind {
        match self.workload {
            PermanentConfig::Vm(_) => PermanentKind::Vm,
            PermanentConfig::Service(_) => PermanentKind::Service,
            PermanentConfig::Route(_) => PermanentKind::Route,
        }
    }

    pub fn replica_count(&self) -> u16 {
        match &self.workload {
            PermanentConfig::Service(service) => service.replicas,
            _ => 1,
        }
    }

    pub(crate) fn with_replica_count(&self, replicas: u16) -> Self {
        let mut spec = self.clone();
        if let PermanentConfig::Service(service) = &mut spec.workload {
            service.replicas = replicas;
        }
        spec
    }

    pub(crate) fn replica_resources(&self) -> Resources {
        match &self.workload {
            PermanentConfig::Vm(vm) => vm.resources,
            PermanentConfig::Service(service) => service
                .containers
                .iter()
                .fold(Resources::default(), |total, container| {
                    total.add(container.resources)
                }),
            PermanentConfig::Route(_) => Resources::default(),
        }
    }

    pub(crate) fn charge(&self) -> EphemeralCapacity {
        let count = u32::from(self.replica_count());
        let resources = (0..count).fold(Resources::default(), |total, _| {
            total.add(self.replica_resources())
        });
        EphemeralCapacity { count, resources }
    }

    pub(crate) fn placement_shape(&self) -> Option<(&str, HostRole, WorkloadKind, Resources)> {
        let (architecture, role, kind) = match &self.workload {
            PermanentConfig::Vm(vm) => (
                vm.architecture.as_str(),
                HostRole::Vm,
                match vm.boot {
                    VmBoot::Linux { .. } => WorkloadKind::General,
                    VmBoot::Macos { .. } => WorkloadKind::MacosGuest,
                    VmBoot::Windows { .. } => WorkloadKind::WindowsGuest,
                },
            ),
            PermanentConfig::Service(service) => (
                service.architecture.as_str(),
                HostRole::Container,
                WorkloadKind::General,
            ),
            PermanentConfig::Route(_) => return None,
        };
        Some((architecture, role, kind, self.replica_resources()))
    }

    /// Reject unknown write fields while allowing response readers to ignore
    /// additive fields. Deserialize validates the types of known fields.
    pub fn decode_write(value: serde_json::Value) -> Result<Self, ErrorCode> {
        fn known_fields(input: &serde_json::Value, typed: &serde_json::Value) -> bool {
            match (input, typed) {
                (serde_json::Value::Object(input), serde_json::Value::Object(typed)) => {
                    input.iter().all(|(key, value)| {
                        typed
                            .get(key)
                            .is_some_and(|typed| known_fields(value, typed))
                    })
                }
                (serde_json::Value::Array(input), serde_json::Value::Array(typed)) => input
                    .iter()
                    .zip(typed)
                    .all(|(value, typed)| known_fields(value, typed)),
                _ => true,
            }
        }
        let spec: Self =
            serde_json::from_value(value.clone()).map_err(|_| ErrorCode::InvalidRequest)?;
        let typed = serde_json::to_value(&spec).map_err(|_| ErrorCode::Internal)?;
        if !known_fields(&value, &typed) {
            return Err(ErrorCode::InvalidRequest);
        }
        Ok(spec)
    }

    /// Build one placement per whole replica for this candidate node.
    /// A Linux runtime VM is needed on Macs and on shared Linux nodes.
    pub fn placement_for(&self, project: ProjectScope, node: &Node) -> Option<PlacementRequest> {
        let mut resources = self.replica_resources();
        let (architecture, role, workload_kind) = match &self.workload {
            PermanentConfig::Vm(vm) => (
                &vm.architecture,
                HostRole::Vm,
                match vm.boot {
                    VmBoot::Linux { .. } => WorkloadKind::General,
                    VmBoot::Macos { .. } => WorkloadKind::MacosGuest,
                    VmBoot::Windows { .. } => WorkloadKind::WindowsGuest,
                },
            ),
            PermanentConfig::Service(service) => {
                if node.inventory.platform == HostPlatform::Macos
                    || node.cluster.tenancy == NodeTenancy::Shared
                {
                    // Provisional node-ledger overhead. Tenant quota uses declared resources.
                    resources = resources.add(Resources {
                        cpu_millicores: 100,
                        memory_bytes: 128 << 20,
                        disk_bytes: 0,
                        gpu_memory_bytes: 0,
                    });
                    (
                        &service.architecture,
                        HostRole::Container,
                        WorkloadKind::IsolatedService,
                    )
                } else {
                    (
                        &service.architecture,
                        HostRole::Container,
                        WorkloadKind::General,
                    )
                }
            }
            PermanentConfig::Route(_) => return None,
        };
        Some(PlacementRequest {
            architecture: architecture.clone(),
            role,
            bucket: Bucket::Permanent,
            resources,
            organisation_id: Some(project.organisation_id),
            workload_kind,
            preemptible: false,
            failover: false,
            required_node: Some(node.id),
            excluded_nodes: BTreeSet::new(),
        })
    }

    pub(crate) fn validate(&self) -> Result<(), ErrorCode> {
        if self.schema_version != 1 || !label(&self.name) {
            return Err(ErrorCode::InvalidRequest);
        }
        let resources = self.replica_resources();
        let valid = match &self.workload {
            PermanentConfig::Vm(vm) => {
                let boot = match vm.boot {
                    VmBoot::Linux { image } => !image.id.is_nil(),
                    VmBoot::Macos { image } => !image.id.is_nil() && vm.architecture == "aarch64",
                    VmBoot::Windows {
                        install_media,
                        uefi,
                        vtpm,
                    } => !install_media.id.is_nil() && uefi && vtpm && vm.architecture == "x86_64",
                };
                boot && architecture(&vm.architecture) && attachments(&vm.volumes, &vm.secrets)
            }
            PermanentConfig::Service(service) => {
                if !architecture(&service.architecture)
                    || !(1..=MAX_SERVICE_REPLICAS).contains(&service.replicas)
                    || !(1..=MAX_SERVICE_CONTAINERS).contains(&service.containers.len())
                {
                    return Err(ErrorCode::InvalidRequest);
                }
                if service.replicas > 1
                    && service
                        .containers
                        .iter()
                        .any(|container| !container.volumes.is_empty())
                {
                    return Err(ErrorCode::VolumeWriterBusy);
                }
                let mut names = BTreeSet::new();
                let mut ports = BTreeSet::new();
                let mut numbers = BTreeSet::new();
                service.containers.iter().all(|container| {
                    label(&container.name)
                        && names.insert(&container.name)
                        && !container.image.id.is_nil()
                        && container.resources != Resources::default()
                        && container.ports.len() <= 8
                        && container.ports.iter().all(|port| {
                            label(&port.name)
                                && port.port != 0
                                && ports.insert(&port.name)
                                && numbers.insert(port.port)
                        })
                        && attachments(&container.volumes, &container.secrets)
                        && container.process_valid()
                        && container.health_check.as_ref().is_none_or(|check| {
                            (1..=3600).contains(&check.interval_seconds)
                                && (1..=check.interval_seconds).contains(&check.timeout_seconds)
                                && (1..=20).contains(&check.failure_threshold)
                                && (1..=20).contains(&check.success_threshold)
                                && container.ports.iter().any(|port| port.name == check.port)
                        })
                })
            }
            PermanentConfig::Route(route) => {
                let listener = match &route.listener {
                    RouteListener::Https { hostname } => {
                        match crate::canonical_hostname(hostname) {
                            Err(ErrorCode::HostnameReserved) => {
                                return Err(ErrorCode::HostnameReserved)
                            }
                            result => result.is_ok(),
                        }
                    }
                    RouteListener::Tcp { port } => *port != 0,
                };
                listener
                    && match &route.backend {
                        RouteBackend::Service { service_id, port } => {
                            !service_id.is_nil() && label(port)
                        }
                        RouteBackend::Environment { request_id, port } => {
                            !request_id.is_nil() && *port != 0
                        }
                    }
            }
        };
        if !valid
            || resources != resources.min_wire_limit()
            || self.charge().resources != self.charge().resources.min_wire_limit()
            || (self.kind() != PermanentKind::Route && resources == Resources::default())
        {
            return Err(ErrorCode::InvalidRequest);
        }
        Ok(())
    }
}

/// Stable reservation identity for one project resource and replica slot.
/// The reconciler reuses the slot across desired generations. The ID is a
/// version 8 UUID, so apply can recognise a slot identity and refuse an
/// `Assign` that reserves one without naming its live slot.
pub fn permanent_assignment(object: Object, replica: u16) -> Uuid {
    // All fields in Object and the slot are infallibly JSON serializable.
    let bytes = serde_json::to_vec(&("permanent-replica-v1", object, replica))
        .expect("reservation identity");
    uuid::Builder::from_custom_bytes(
        Fingerprint::of(&bytes).bytes()[..16]
            .try_into()
            .expect("fixed length"),
    )
    .into_uuid()
}

/// Whether `workload_id` has the shape of a permanent slot identity.
pub(crate) fn is_permanent_slot(workload_id: Uuid) -> bool {
    workload_id.get_version_num() == 8
}

fn attachments(volumes: &[VolumeRef], secrets: &[SecretRef]) -> bool {
    volumes.len() <= 8
        && secrets.len() <= 8
        && volumes.iter().all(|value| !value.id.is_nil())
        && secrets.iter().all(|value| !value.id.is_nil())
}

fn architecture(value: &str) -> bool {
    matches!(value, "aarch64" | "x86_64")
}

fn label(value: &str) -> bool {
    (1..=63).contains(&value.len())
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

#[cfg(test)]
mod process_tests {
    use super::*;
    use serde_json::json;

    fn service(command: Option<Vec<&str>>, args: Option<Vec<&str>>) -> PermanentSpec {
        let owned = |items: Vec<&str>| items.into_iter().map(String::from).collect();
        PermanentSpec {
            schema_version: 1,
            name: "client".into(),
            workload: PermanentConfig::Service(ServiceSpec {
                architecture: "aarch64".into(),
                replicas: 1,
                containers: vec![ServiceContainer {
                    name: "fetch".into(),
                    image: ImageRef {
                        id: Uuid::from_u128(1),
                    },
                    resources: Resources {
                        cpu_millicores: 100,
                        ..Default::default()
                    },
                    ports: Vec::new(),
                    health_check: None,
                    restart_policy: RestartPolicy::OnFailure,
                    volumes: Vec::new(),
                    secrets: Vec::new(),
                    command: command.map(owned),
                    args: args.map(owned),
                }],
            }),
        }
    }

    #[test]
    fn declared_process_bounds_are_enforced_at_the_api() {
        let item = "x".repeat(PROCESS_MAX_ITEM_BYTES);
        let long = "x".repeat(PROCESS_MAX_ITEM_BYTES + 1);
        let path = format!("/{}", "p".repeat(GUEST_PATH_MAX_BYTES - 1));
        let too_long_path = format!("/{}", "p".repeat(GUEST_PATH_MAX_BYTES));
        let full = vec![item.as_str(); PROCESS_MAX_BYTES / PROCESS_MAX_ITEM_BYTES - 1];
        let over = vec![item.as_str(); PROCESS_MAX_BYTES / PROCESS_MAX_ITEM_BYTES];
        // "/bin/sh" and four items total exactly PROCESS_MAX_BYTES, then one more.
        let last = "x".repeat(PROCESS_MAX_ITEM_BYTES - "/bin/sh".len());
        let last_past = format!("{last}x");
        let mut exact = vec![item.as_str(); PROCESS_MAX_BYTES / PROCESS_MAX_ITEM_BYTES - 1];
        let mut past = exact.clone();
        exact.push(last.as_str());
        past.push(last_past.as_str());
        assert_eq!(
            exact.iter().map(|item| item.len()).sum::<usize>() + "/bin/sh".len(),
            PROCESS_MAX_BYTES
        );
        let many = vec!["a"; PROCESS_MAX_ITEMS - 1];
        let too_many = vec!["a"; PROCESS_MAX_ITEMS];
        for (command, args, valid) in [
            (None, None, true),
            (
                Some(vec!["/bin/wget"]),
                Some(vec!["-q", "-O-", "http://a/"]),
                true,
            ),
            (Some(vec!["/bin/wget"]), None, true),
            (Some(vec![path.as_str()]), Some(Vec::new()), true),
            (None, Some(vec!["relative-continues-entrypoint"]), true),
            (None, Some(Vec::new()), true),
            (Some(vec!["/bin/sh"]), Some(many), true),
            (Some(vec!["/bin/sh"]), Some(full), true),
            (Some(vec!["/bin/sh"]), Some(exact.clone()), true),
            (Some(vec!["/bin/sh"]), Some(past), false),
            (Some(Vec::new()), None, false),
            (Some(Vec::new()), Some(vec!["/bin/wget"]), false),
            (Some(vec!["wget"]), None, false),
            (Some(vec!["/bin/../wget"]), None, false),
            (Some(vec!["/bin//wget"]), None, false),
            (Some(vec!["/bin/wget/"]), None, false),
            (Some(vec![too_long_path.as_str()]), None, false),
            (Some(vec!["/bin/wget"]), Some(vec!["nul\0arg"]), false),
            (Some(vec!["/bin/w\0get"]), None, false),
            (Some(vec!["/bin/wget"]), Some(vec![long.as_str()]), false),
            (None, Some(vec![long.as_str()]), false),
            (Some(vec!["/bin/sh"]), Some(too_many.clone()), false),
            (None, Some([too_many, vec!["a"]].concat()), false),
            (Some(vec!["/bin/sh"]), Some(over.clone()), false),
            (None, Some([over, vec!["a"]].concat()), false),
        ] {
            let spec = service(command.clone(), args.clone());
            assert_eq!(spec.validate().is_ok(), valid, "{command:?} {args:?}");
        }
    }

    #[test]
    fn overrides_follow_the_kubernetes_command_and_args_rule() {
        let entrypoint = vec!["/docker-entrypoint.sh".to_owned()];
        let cmd = vec!["nginx".to_owned(), "-g".to_owned()];
        let launch = |command: Option<Vec<&str>>, args: Option<Vec<&str>>| {
            let PermanentConfig::Service(service) = service(command, args).workload else {
                unreachable!()
            };
            service.containers[0].launch_arguments(&entrypoint, &cmd)
        };
        assert_eq!(launch(None, None), ["/docker-entrypoint.sh", "nginx", "-g"]);
        // A declared command drops the image's Cmd.
        assert_eq!(launch(Some(vec!["/bin/wget"]), None), ["/bin/wget"]);
        assert_eq!(
            launch(Some(vec!["/bin/wget"]), Some(vec!["-q"])),
            ["/bin/wget", "-q"]
        );
        assert_eq!(
            launch(None, Some(vec!["-v"])),
            ["/docker-entrypoint.sh", "-v"]
        );
        assert_eq!(
            launch(Some(vec!["/bin/wget"]), Some(Vec::new())),
            ["/bin/wget"]
        );
        assert!(process_arguments_valid(&launch(None, None)));
        assert!(!process_arguments_valid(
            &launch(None, Some(Vec::new()))[1..]
        ));
    }

    #[test]
    fn absent_overrides_are_omitted_and_null_is_not_a_write_value() {
        let spec = service(None, None);
        let encoded = serde_json::to_value(&spec).unwrap();
        let container = &encoded["workload"]["config"]["containers"][0];
        assert!(container.get("command").is_none() && container.get("args").is_none());
        assert_eq!(PermanentSpec::decode_write(encoded.clone()).unwrap(), spec);

        let empty = service(Some(vec!["/bin/true"]), Some(Vec::new()));
        let encoded = serde_json::to_value(&empty).unwrap();
        assert_eq!(
            encoded["workload"]["config"]["containers"][0]["args"],
            json!([])
        );
        assert_eq!(PermanentSpec::decode_write(encoded).unwrap(), empty);

        for field in ["command", "args"] {
            let mut value = serde_json::to_value(&spec).unwrap();
            value["workload"]["config"]["containers"][0][field] = json!(null);
            assert_eq!(
                PermanentSpec::decode_write(value.clone()),
                Err(ErrorCode::InvalidRequest)
            );
            value["workload"]["config"]["containers"][0][field] = json!("/bin/sh");
            assert_eq!(
                PermanentSpec::decode_write(value),
                Err(ErrorCode::InvalidRequest)
            );
        }
    }
}

/// Bounded host discovery view, one row per ready replica regardless of port count.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectEndpointSnapshot {
    pub version: u8,
    pub project: ProjectScope,
    pub revision: crate::Cursor,
    pub clock: Timestamp,
    pub slices: Vec<crate::ProjectNetworkSlice>,
    pub endpoints: Vec<ProjectEndpoint>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectEndpoint {
    pub service_id: Uuid,
    pub replica: u16,
    pub permit: Version,
    pub address: std::net::Ipv4Addr,
    pub valid_until: Timestamp,
}
