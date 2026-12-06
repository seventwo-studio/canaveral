use canaveral_domain::PermanentSpec;
use serde::{Deserialize, Serialize};
use std::future::Future;
use uuid::Uuid;

pub use canaveral_domain::PermanentWork as Execution;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverStep {
    Create,
    Start,
    Stop,
    Destroy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DriverOperation {
    pub execution: Execution,
    pub step: DriverStep,
    pub id: Uuid,
    /// An observed service exit restarts just this container in the immutable
    /// spec. Initial starts and VM restarts have no component index.
    pub restart_container: Option<u16>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum DriverState {
    /// Positive proof that this execution owns no remaining engine objects.
    Absent,
    /// Owned engine objects exist and are positively known to be stopped.
    Stopped,
    Running {
        ready: bool,
    },
    /// The named component has exited. Other service containers can still run.
    Exited {
        container: Option<String>,
        failed: bool,
    },
    /// The engine cannot establish its state or ownership.
    Indeterminate,
    /// No authoritative record for this execution identity. A committed
    /// first-dispatch marker makes this state uncertain on recovery.
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OperationStatus {
    Applied,
    /// This operation did not apply and is sealed against later execution.
    NotApplied,
    Indeterminate,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverObservation {
    /// The identity established by the adapter, which must match the request.
    pub execution: Execution,
    pub state: DriverState,
    /// A strictly increasing sample number for this execution.
    pub sequence: u64,
    pub pending: OperationStatus,
    pub exits: u32,
    pub restarts: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DriverFault;

/// Bind every effect and observation to the full execution identity. The
/// engine must deduplicate repeated operation IDs across daemon restarts.
/// The driver observes a pending ID before any retry. Once it reports
/// `NotApplied`, it refuses that ID permanently, including delayed calls.
/// The reconciler can then issue a new attempt if intent still requires it.
/// Assign the sequence at sampling time and retain it across adapter restarts.
/// Unknown ownership, a missing PID, a timeout and a lost reply provide no
/// stop or cleanup proof. The engine never restarts workloads on its own.
/// `start` returns after dispatch, before boot or readiness. A service adapter
/// owns the whole replica and names the exited container in its observation.
pub trait WorkloadDriver: Send + Sync {
    fn observe(
        &mut self,
        execution: Execution,
        pending: Option<DriverOperation>,
    ) -> impl Future<Output = Result<DriverObservation, DriverFault>> + Send;

    fn create(
        &mut self,
        operation: DriverOperation,
        spec: &PermanentSpec,
    ) -> impl Future<Output = Result<(), DriverFault>> + Send;

    fn start(
        &mut self,
        operation: DriverOperation,
    ) -> impl Future<Output = Result<(), DriverFault>> + Send;

    fn stop(
        &mut self,
        operation: DriverOperation,
    ) -> impl Future<Output = Result<(), DriverFault>> + Send;

    fn destroy(
        &mut self,
        operation: DriverOperation,
    ) -> impl Future<Output = Result<(), DriverFault>> + Send;
}
