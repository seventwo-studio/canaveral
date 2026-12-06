use crate::{NodeActor, Object, PermanentWork, ProjectScope, Version};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const MAX_VOLUME_BYTES: u64 = 1 << 40;
pub const PROJECT_VOLUME_BYTES: u64 = 4 << 40;
pub const ORGANISATION_VOLUME_BYTES: u64 = 16 << 40;
pub const MAX_NODE_VOLUME_COPIES: usize = 1_024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageKind {
    Volume,
    Bucket,
    Database,
    Share,
    Image,
    Snapshot,
    Backup,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum VolumePlacement {
    Local { node_id: Uuid },
    Scheduled,
    Replicated { copies: u16 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VolumeSpec {
    pub size_bytes: u64,
    pub placement: VolumePlacement,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumeState {
    Desired,
    Deleting,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumeCondition {
    AllocationPending,
    ProvisionPending,
    GrowthPending,
    DeletionPending,
    AttachmentPending,
    DetachUnconfirmed,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeObservation {
    pub copy_id: Uuid,
    pub size_bytes: Option<u64>,
    pub attached: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Volume {
    pub id: Uuid,
    pub project: ProjectScope,
    pub spec: VolumeSpec,
    pub generation: Version,
    pub version: Version,
    pub state: VolumeState,
    pub observed: Option<VolumeObservation>,
    pub conditions: Vec<VolumeCondition>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeAttachment {
    pub work: PermanentWork,
    pub attached: bool,
    pub first_dispatch: Option<Version>,
    pub held: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeCopy {
    pub id: Uuid,
    pub node: NodeActor,
    pub reserved_bytes: u64,
    pub engine_generation: Version,
    pub engine_consumer: Uuid,
    pub provision_started: bool,
    pub provisioned: bool,
    pub ownership_uncertain: bool,
    pub observed_bytes: Option<u64>,
    pub observed_sequence: Version,
    pub epoch: Version,
    pub attachment: Option<VolumeAttachment>,
    pub dispatch: Option<VolumeDispatch>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum VolumeEvent {
    Provisioned {
        size_bytes: u64,
    },
    Grown {
        size_bytes: u64,
    },
    Attached,
    Detached {
        proof_id: Option<Uuid>,
    },
    DetachUnknown,
    Deleted,
    Observed {
        state: VolumeEngineState,
        size_bytes: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeReport {
    pub operation_id: Version,
    pub copy_id: Uuid,
    pub generation: Version,
    pub epoch: Version,
    pub sequence: Version,
    pub consumer: Option<PermanentWork>,
    pub event: VolumeEvent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VolumeAllocation {
    pub node: NodeActor,
    pub ledger_revision: Version,
    pub volume_version: Version,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VolumeAccess {
    Ready,
    RequiresAttachment,
    Blocked(crate::ErrorCode),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VolumeRequirements {
    pub node: Option<NodeActor>,
    pub access: VolumeAccess,
}

pub const fn volume_object(project: ProjectScope, id: Uuid) -> Object {
    Object {
        collection: crate::Collection::Volumes { project },
        id,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumeEngineState {
    Ready,
    AttachedLive,
    AttachedUncertain,
    Missing,
    OwnershipMismatch,
    Unowned,
    Deleted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum VolumeOperation {
    Provision,
    Grow,
    Attach,
    Detach,
    ResolveDetach { proof_id: Uuid },
    Delete,
    Observe,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeDispatch {
    pub engine_generation: Version,
    pub engine_consumer: Uuid,
    pub operation_id: Version,
    pub generation: Version,
    pub epoch: Version,
    pub consumer: Option<PermanentWork>,
    pub operation: VolumeOperation,
}

pub fn volume_consumer_id(work: PermanentWork) -> Uuid {
    let identity = serde_json::to_vec(&work).expect("serializable execution identity");
    let hash = crate::Fingerprint::of(&identity);
    Uuid::from_bytes(hash.bytes()[..16].try_into().expect("fixed length"))
}
