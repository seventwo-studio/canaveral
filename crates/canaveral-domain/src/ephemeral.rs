use crate::{
    ErrorCode, HostRole, NodeActor, PlacementRequest, ProjectScope, Resources, Timestamp, Version,
    WorkloadKind,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

pub const MAX_EPHEMERAL_LIFETIME: u32 = 86_400;
pub const PREEMPTION_NOTICE_SECONDS: Timestamp = 15;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EphemeralKind {
    LinuxSandbox,
    Desktop,
    MobileDevice,
    BrowserSession,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageSource {
    Installation,
    Registry,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkAccess {
    Internet,
    ProjectServices,
    Tunnel,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EphemeralSpec {
    pub kind: EphemeralKind,
    pub image: String,
    pub image_source: ImageSource,
    pub architecture: String,
    /// The caller identifies macOS guests and iOS simulators for placement.
    pub workload_kind: WorkloadKind,
    pub resources: Resources,
    pub duration_seconds: u32,
    pub access: BTreeSet<NetworkAccess>,
    pub priority: u8,
    pub preemptible: bool,
    pub queue_deadline: Timestamp,
}

impl EphemeralSpec {
    pub(crate) fn placement(&self, project: ProjectScope) -> PlacementRequest {
        PlacementRequest {
            architecture: self.architecture.clone(),
            role: match self.kind {
                EphemeralKind::LinuxSandbox | EphemeralKind::Desktop => HostRole::Vm,
                EphemeralKind::MobileDevice => HostRole::MobileDevice,
                EphemeralKind::BrowserSession => HostRole::Browser,
            },
            bucket: crate::Bucket::Ephemeral,
            resources: self.resources,
            organisation_id: Some(project.organisation_id),
            workload_kind: self.workload_kind,
            preemptible: self.preemptible,
            failover: false,
            required_node: None,
            excluded_nodes: BTreeSet::new(),
        }
    }

    pub(crate) fn validate(&self, project: ProjectScope) -> Result<(), ErrorCode> {
        self.placement(project).validate()?;
        if self.image.is_empty()
            || self.image.len() > 512
            || !self
                .image
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/:._@-+".contains(&c))
            || self.duration_seconds == 0
            || self.priority > 7
        {
            return Err(ErrorCode::InvalidRequest);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum EphemeralScope {
    Organisation { organisation_id: Uuid },
    Project { project: ProjectScope },
}

impl EphemeralScope {
    pub(crate) fn for_project(project: ProjectScope) -> [Self; 2] {
        [
            Self::Organisation {
                organisation_id: project.organisation_id,
            },
            Self::Project { project },
        ]
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EphemeralCapacity {
    pub count: u32,
    pub resources: Resources,
}

impl EphemeralCapacity {
    pub(crate) fn add(self, resources: Resources) -> Self {
        Self {
            count: self.count.saturating_add(1),
            resources: self.resources.add(resources),
        }
    }
    pub(crate) fn remove(self, resources: Resources) -> Option<Self> {
        Some(Self {
            count: self.count.checked_sub(1)?,
            resources: self.resources.subtract(resources).ok()?,
        })
    }
    pub(crate) fn fits(self, limit: Self) -> bool {
        self.count <= limit.count && self.resources.shortage(limit.resources).is_none()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EphemeralPolicy {
    pub waiting: EphemeralCapacity,
    pub held: EphemeralCapacity,
    pub max_size: Resources,
    pub max_lifetime_seconds: u32,
    pub max_queue_seconds: u32,
    pub image_sources: BTreeSet<ImageSource>,
    pub network_access: BTreeSet<NetworkAccess>,
}

impl Default for EphemeralPolicy {
    fn default() -> Self {
        let r = Resources {
            cpu_millicores: crate::MAX_API_INTEGER,
            memory_bytes: crate::MAX_API_INTEGER,
            disk_bytes: crate::MAX_API_INTEGER,
            gpu_memory_bytes: crate::MAX_API_INTEGER,
        };
        Self {
            waiting: EphemeralCapacity {
                count: 100_000,
                resources: r,
            },
            held: EphemeralCapacity {
                count: 1_024,
                resources: r,
            },
            max_size: r,
            max_lifetime_seconds: MAX_EPHEMERAL_LIFETIME,
            max_queue_seconds: MAX_EPHEMERAL_LIFETIME,
            image_sources: [ImageSource::Installation, ImageSource::Registry]
                .into_iter()
                .collect(),
            network_access: [
                NetworkAccess::Internet,
                NetworkAccess::ProjectServices,
                NetworkAccess::Tunnel,
            ]
            .into_iter()
            .collect(),
        }
    }
}

impl EphemeralPolicy {
    pub(crate) fn valid(&self) -> bool {
        (1..=MAX_EPHEMERAL_LIFETIME).contains(&self.max_lifetime_seconds)
            && (1..=MAX_EPHEMERAL_LIFETIME).contains(&self.max_queue_seconds)
            && self.waiting.count <= 100_000
            && self.held.count <= 100_000
            && [self.waiting.resources, self.held.resources, self.max_size]
                .into_iter()
                .all(|r| r == r.min_wire_limit())
    }

    pub(crate) fn narrowed(&self, parent: &Self) -> Self {
        let cap = |a: EphemeralCapacity, b: EphemeralCapacity| EphemeralCapacity {
            count: a.count.min(b.count),
            resources: a.resources.component_min(b.resources),
        };
        Self {
            waiting: cap(self.waiting, parent.waiting),
            held: cap(self.held, parent.held),
            max_size: self.max_size.component_min(parent.max_size),
            max_lifetime_seconds: self.max_lifetime_seconds.min(parent.max_lifetime_seconds),
            max_queue_seconds: self.max_queue_seconds.min(parent.max_queue_seconds),
            image_sources: self
                .image_sources
                .intersection(&parent.image_sources)
                .copied()
                .collect(),
            network_access: self
                .network_access
                .intersection(&parent.network_access)
                .copied()
                .collect(),
        }
    }

    pub(crate) fn permits(&self, spec: &EphemeralSpec) -> bool {
        spec.duration_seconds <= self.max_lifetime_seconds
            && spec.resources.shortage(self.max_size).is_none()
            && self.image_sources.contains(&spec.image_source)
            && spec.access.is_subset(&self.network_access)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EphemeralUsage {
    pub waiting: EphemeralCapacity,
    pub held: EphemeralCapacity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EphemeralState {
    Waiting,
    Admitted,
    Ready,
    Released,
    Expired,
    PreemptionNotice,
    Preempted,
    Destroyed,
    /// Terminal reason recorded on destruction after confirmed host failure.
    Failed,
    Cancelled,
    DeadlinePassed,
    Refused,
}

impl EphemeralState {
    pub(crate) fn running(self) -> bool {
        matches!(self, Self::Admitted | Self::Ready | Self::PreemptionNotice)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EphemeralLease {
    pub id: Uuid,
    pub node: NodeActor,
    pub admitted_at: Timestamp,
    pub deadline: Timestamp,
    pub max_deadline: Timestamp,
    pub notice_deadline: Option<Timestamp>,
    pub notice_from: Option<EphemeralState>,
    /// The hold whose notice the lease is under. Holds are never reused, so
    /// a command finishing a notice names this hold and cannot end a later
    /// notice on the same lease.
    pub notice_hold: Option<Uuid>,
    pub ended_as: Option<EphemeralState>,
    pub fenced: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EphemeralRequest {
    pub id: Uuid,
    /// Identifies this request among every request the project has
    /// submitted under any client ID. A project's generations increase from
    /// 1 and are never reused, even after the record is forgotten or the
    /// project is deleted, so a command naming a generation can never act on
    /// a later request that reuses the client's request ID.
    pub generation: u64,
    pub project: ProjectScope,
    pub spec: EphemeralSpec,
    pub created_at: Timestamp,
    pub(crate) sequence: u64,
    pub(crate) submitted_turn: u64,
    pub version: Version,
    pub state: EphemeralState,
    pub refusal: Option<ErrorCode>,
    pub lease: Option<EphemeralLease>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EphemeralAdmission {
    pub project: ProjectScope,
    pub request_id: Uuid,
    pub generation: u64,
    pub node: NodeActor,
    pub expected_revision: Version,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum EphemeralPreemption {
    HigherPriority {
        project: ProjectScope,
        request_id: Uuid,
        generation: u64,
    },
    Failover {
        node: NodeActor,
        workload_id: Uuid,
        expected_revision: Version,
        request: PlacementRequest,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EphemeralNotice {
    pub project: ProjectScope,
    pub request_id: Uuid,
    pub generation: u64,
    pub lease_id: Uuid,
    pub node: NodeActor,
    /// The hold that issued the notice. Finishing the notice must name it.
    pub hold_id: Uuid,
    pub deadline: Timestamp,
}

/// A preemption hold on one node, as control sees it. The hold ID is never
/// reused, so cancelling a failover hold or finishing one of its notices by
/// this ID can never act on a later hold on the same node or for the same
/// trigger.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EphemeralHoldGrant {
    pub node_id: Uuid,
    pub hold_id: Uuid,
    pub expires_at: Timestamp,
    pub notices: Vec<EphemeralNotice>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct EphemeralQueueSummary {
    pub waiting: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EphemeralPlacement {
    pub fits: bool,
    pub reason: Option<ErrorCode>,
}
