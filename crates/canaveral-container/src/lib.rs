//! An owned, journaled Linux container replica. Portable fixtures exercise
//! the same lifecycle controller as the containerd adapter.

#![cfg(any(target_os = "linux", target_os = "macos"))]

#[cfg(any(target_os = "linux", test))]
mod journal;
#[cfg(target_os = "linux")]
mod native;
#[cfg(any(target_os = "linux", test))]
mod runtime;
mod spec;

#[cfg(target_os = "linux")]
pub use native::{Containerd, ContainerdConfig, VerifiedTool};
#[cfg(any(target_os = "linux", test))]
pub use runtime::Runtime;
pub use spec::*;

use serde::{Deserialize, Serialize};
use std::io;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Lifecycle {
    Running,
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
    Observed(Observation),
    Held,
    Refused(Refusal),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Refusal {
    InvalidSpec,
    UnsupportedInput,
    OperationConflict,
    OperationSealed,
    StaleExecution,
    WrongPhase,
    Ownership,
    Capacity,
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Journal,
    PrivateDirectory,
    EngineUnavailable,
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

/// Only a trusted local reconciler may invoke this interface. A readiness
/// sample is carried in the response and supplies no lifecycle authority.
pub trait ContainerRuntime {
    fn create(&mut self, request: Request, spec: ReplicaSpec) -> Result<Outcome, Error>;
    fn start(&mut self, request: Request) -> Result<Outcome, Error>;
    fn stop(&mut self, request: Request) -> Result<Outcome, Error>;
    fn destroy(&mut self, request: Request) -> Result<Outcome, Error>;
    fn observe(&mut self, request: Request, readiness: Readiness) -> Result<Outcome, Error>;
    /// Retire an acknowledged prefix permanently. The reconciler must keep
    /// operation IDs monotonically assigned within this journal.
    fn seal_operations_through(&mut self, through: OperationId) -> Result<(), Error>;
}
