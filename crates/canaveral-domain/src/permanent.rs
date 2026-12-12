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

#[derive(Clone, Debug, Eq, PartialEq)]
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
            Self::ReferenceUnresolved => "resolver_pending",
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
                        hostname.len() <= 253
                            && hostname.contains('.')
                            && hostname.split('.').all(label)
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
