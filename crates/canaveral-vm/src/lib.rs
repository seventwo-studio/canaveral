//! Local VM lifecycle and ownership contract.

use serde::{Deserialize, Serialize};
use std::{fmt, path::PathBuf, time::Duration};
use uuid::Uuid;

#[cfg(target_os = "linux")]
pub mod qemu;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Architecture {
    X86_64,
    Aarch64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BootDisk {
    pub base: PathBuf,
    pub sha256: [u8; 32],
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Boot {
    Kernel {
        kernel: PathBuf,
        initrd: Option<PathBuf>,
        command_line: String,
    },
    Firmware {
        code: PathBuf,
        variables_template: PathBuf,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Network {
    None,
    NamedAttachment(String),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VmSpec {
    pub architecture: Architecture,
    pub vcpus: u16,
    pub memory_mib: u64,
    pub disk: BootDisk,
    pub boot: Boot,
    pub network: Network,
    pub serial_log: PathBuf,
    pub agent_socket: PathBuf,
}

#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
pub struct InstanceHandle {
    pub id: Uuid,
    pub installation: Uuid,
    ownership: Uuid,
}

impl InstanceHandle {
    /// Driver implementations issue and persist this handle before launching.
    /// Callers must store serialised handles as private local state.
    pub fn issue(installation: Uuid, id: Uuid) -> Self {
        Self {
            id,
            installation,
            ownership: Uuid::new_v4(),
        }
    }
}

impl fmt::Debug for InstanceHandle {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("InstanceHandle")
            .field("id", &self.id)
            .field("installation", &self.installation)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub vcpus: u16,
    pub memory_mib: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Probe {
    pub architectures: Vec<Architecture>,
    pub accelerator_present: bool,
    pub limits: Limits,
    pub driver_version: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Observation {
    /// No workload process remains and the driver has its stop proof.
    Stopped,
    Running,
    Paused,
    /// The launch intent exists but the driver cannot yet establish its outcome.
    LaunchUnknown,
    /// The owned process is gone without a recorded hypervisor halt confirmation.
    ExitedUnverified,
    NotOwned,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DriverError {
    Refused(&'static str),
    Failed(&'static str),
    OutcomeUnknown(&'static str),
}

impl fmt::Display for DriverError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => write!(out, "refused: {reason}"),
            Self::Failed(reason) => write!(out, "failed: {reason}"),
            Self::OutcomeUnknown(reason) => write!(out, "outcome unknown: {reason}"),
        }
    }
}

impl std::error::Error for DriverError {}

pub type Result<T> = std::result::Result<T, DriverError>;

/// Synchronous local operations. Call from a blocking executor if necessary.
/// On OutcomeUnknown, the caller must observe before deciding what to do next.
pub trait Driver: Send + Sync {
    fn probe(&self) -> Result<Probe>;
    fn prepare(&self, id: Uuid, spec: &VmSpec) -> Result<InstanceHandle>;
    fn start(&self, instance: &InstanceHandle) -> Result<()>;
    fn pause(&self, instance: &InstanceHandle) -> Result<()>;
    fn resume(&self, instance: &InstanceHandle) -> Result<()>;
    fn force_stop(&self, instance: &InstanceHandle) -> Result<()>;
    fn observe(&self, instance: &InstanceHandle) -> Result<Observation>;
    fn destroy(&self, instance: &InstanceHandle) -> Result<()>;
    fn stop_bound(&self) -> Duration;
}
