use canaveral_domain::{NodeActor, Object, PermanentSpec, ReportPermit, Version};
use serde::{Deserialize, Serialize};
use std::future::Future;
use uuid::Uuid;

/// The engine must label all effects with this identity before exposing
/// them. An adapter may use a supervisor and persistent engine metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Execution {
    pub object: Object,
    pub replica: u16,
    pub permit: ReportPermit,
}

impl Execution {
    pub fn node(self) -> NodeActor {
        self.permit.node
    }

    pub fn generation(self) -> Version {
        self.permit.generation
    }
}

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
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OperationStatus {
    Applied,
    NotApplied,
    Indeterminate,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverObservation {
    pub state: DriverState,
    pub pending: OperationStatus,
    pub exits: u32,
    pub restarts: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DriverFault;

/// An operation ID must be replayable across process restarts. Observe must
/// distinguish positive proof from an unavailable engine, missing PID or lost
/// reply. A service adapter owns the whole replica and names the exited
/// container when reporting an observed exit.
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
