//! An owned, journaled Linux container replica. Portable fixtures exercise
//! the same lifecycle controller as the containerd adapter.

#![cfg(any(target_os = "linux", target_os = "macos"))]

#[cfg(any(target_os = "linux", test))]
mod attached_network;
#[cfg(any(target_os = "linux", test))]
mod journal;
#[cfg(target_os = "linux")]
mod native;
#[cfg(any(target_os = "linux", test))]
#[path = "native/oci.rs"]
mod oci;
mod output;
pub mod registry;
#[cfg(any(target_os = "linux", test))]
mod runtime;
mod spec;
mod stop_proof;
#[cfg(any(target_os = "linux", test))]
mod stop_task;
mod unpack;

#[cfg(target_os = "linux")]
pub use attached_network::AttachedNetwork;
#[cfg(all(test, not(target_os = "linux")))]
use attached_network::AttachedNetwork;
#[cfg(target_os = "linux")]
pub use native::OutputReader;
#[cfg(target_os = "linux")]
pub use native::{
    CgroupBudget, Containerd, ContainerdConfig, ExitCutoffs, ImageDiskBudget, StopWatchdog,
    VerifiedTool,
};
pub use output::{MemberOutput, StreamTail, STREAM_TAIL_BYTES};
#[cfg(any(target_os = "linux", test))]
pub use runtime::{ImagePreparer, Runtime};
pub use spec::*;
pub use stop_proof::{StopChallenge, SupervisorStopProof};

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::num::NonZeroU64;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Lifecycle {
    Running,
    Degraded,
    Exited { status: u32, sequence: u64 },
    Absent { sequence: u64 },
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Readiness {
    Ready,
    Unready,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MemberObservation {
    pub member: MemberName,
    pub lifecycle: Lifecycle,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Observation {
    pub execution: Execution,
    pub replica: Lifecycle,
    pub members: Vec<MemberObservation>,
    pub readiness: Readiness,
    pub held: bool,
    pub foreign: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Effect {
    Create,
    Start,
    Stop,
    Destroy,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Outcome {
    Applied(Effect),
    Failed(Effect),
    Superseded,
    ExclusionRecorded,
    CachePruned,
    PruneFailed(PruneFailure),
    Observed(Observation),
    Held,
    Refused(Refusal),
}

/// Which journal the organisation's engine namespace names, read without any
/// effect to explain an [`Refusal::Ownership`] refusal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NamespaceClaim {
    /// The organisation has no engine namespace.
    Absent,
    /// The namespace names this journal.
    ThisJournal,
    /// The namespace names another journal, such as one a previous
    /// incarnation of this host left behind. Every create is refused until
    /// an operator clears it.
    OtherJournal(uuid::Uuid),
    /// The namespace exists without a readable journal label.
    Unlabelled,
}

/// Why a namespace was not removed. Nothing is deleted when any applies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClearRefusal {
    /// The named journal is the one this runtime has open; clearing it
    /// would remove live state.
    LiveJournal,
    /// The organisation has no container namespace.
    Absent,
    /// The namespace names another journal, or none.
    OtherLabel(Option<uuid::Uuid>),
    /// Objects remain that removal must not touch: containers, tasks,
    /// active snapshots, leases, or images the named journal did not label.
    Present(Vec<String>),
    /// This journal still accounts for a replica that is not destroyed, or
    /// for an operation that is still pending.
    ReplicasRemain,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum PruneFailure {
    ImageReferenced,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Refusal {
    InvalidSpec,
    UnsupportedInput,
    OperationConflict,
    OperationSealed,
    StaleExecution,
    WrongPhase,
    InvalidProof,
    Ownership,
    Capacity,
    PruneInFlight,
    ExclusionVisible,
    ImageNotPrepared,
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Journal,
    PrivateDirectory,
    EngineUnavailable,
    EngineRejected,
    ImageUnpackBudget,
    NoEffect,
    ReceiptCapacity,
    AuthorityFloor,
    DestroyFloorConflict(Execution),
    UncommittedSeal,
    UnacknowledgedOperation,
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
impl From<rustix::io::Errno> for Error {
    fn from(error: rustix::io::Errno) -> Self {
        Self::Io(error.into())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => error.fmt(out),
            error => write!(out, "{error:?}"),
        }
    }
}

impl std::error::Error for Error {}

/// Authority read from committed state independently of the runtime's disk.
#[derive(Clone, Debug)]
pub struct AuthorityFloors {
    pub sealed_through: Option<OperationId>,
    pub sealed: BTreeMap<Execution, OperationId>,
    pub destroyed: BTreeSet<Execution>,
    pub slot_floors: BTreeMap<ExecutionSlot, SlotFloor>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ExecutionSlot {
    pub organisation: Id,
    pub workload: Id,
    pub slot: u16,
}

#[derive(Clone, Copy, Debug)]
pub struct SlotFloor {
    pub minimum_generation: NonZeroU64,
    pub minimum_node_incarnation: NonZeroU64,
}

impl AuthorityFloors {
    pub fn new(
        sealed_through: Option<OperationId>,
        sealed: BTreeMap<Execution, OperationId>,
        destroyed: BTreeSet<Execution>,
        slot_floors: BTreeMap<ExecutionSlot, SlotFloor>,
    ) -> Self {
        Self {
            sealed_through,
            sealed,
            destroyed,
            slot_floors,
        }
    }

    #[cfg(any(target_os = "linux", test))]
    fn retired(&self, execution: Execution) -> bool {
        let slot = ExecutionSlot {
            organisation: execution.organisation,
            workload: execution.workload,
            slot: execution.slot,
        };
        self.destroyed.contains(&execution)
            || self.slot_floors.get(&slot).is_some_and(|floor| {
                execution.generation < floor.minimum_generation
                    || execution.node_incarnation < floor.minimum_node_incarnation
            })
    }

    #[cfg(test)]
    fn empty() -> Self {
        Self::new(None, BTreeMap::new(), BTreeSet::new(), BTreeMap::new())
    }
}

/// Only a trusted local reconciler may invoke this interface. A readiness
/// sample is carried in the response and supplies no lifecycle authority.
pub trait ContainerRuntime {
    fn create(
        &mut self,
        request: Request,
        spec: ReplicaSpec,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error>;
    fn start(&mut self, request: Request, floors: &AuthorityFloors) -> Result<Outcome, Error>;
    fn stop(&mut self, request: Request, floors: &AuthorityFloors) -> Result<Outcome, Error>;
    fn destroy(&mut self, request: Request, floors: &AuthorityFloors) -> Result<Outcome, Error>;
    fn observe(
        &mut self,
        request: Request,
        readiness: Readiness,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error>;
    fn record_attested_exclusion(
        &mut self,
        request: Request,
        proof: Option<SupervisorStopProof>,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error>;
    fn exclusion_challenge(
        &mut self,
        execution: Execution,
        floors: &AuthorityFloors,
    ) -> Result<Option<StopChallenge>, Error>;
    fn prune_cached_image(
        &mut self,
        request: Request,
        image: ImageDigest,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error>;
    /// Retire an acknowledged prefix permanently. The reconciler must keep
    /// operation IDs monotonically assigned within this journal.
    fn seal_operations_through(
        &mut self,
        through: OperationId,
        floors: &AuthorityFloors,
    ) -> Result<(), Error>;
}
