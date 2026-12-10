//! Local VM lifecycle and ownership contract.

use serde::{Deserialize, Serialize};
use std::{fmt, path::PathBuf, time::Duration};
use uuid::Uuid;

#[cfg(any(target_os = "macos", feature = "testing"))]
pub mod apple;
pub mod apple_protocol;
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
    Efi,
    MacOs,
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
    pub serial_log: bool,
    pub agent_channel: bool,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct Limits {
    pub vcpus: u16,
    pub memory_mib: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct Probe {
    pub architectures: Vec<Architecture>,
    pub accelerator_present: bool,
    pub limits: Limits,
    pub supervised_deadlines: bool,
    pub driver_version: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct Prepared {
    pub instance: InstanceHandle,
    pub serial_log: Option<PathBuf>,
    pub agent_socket: Option<PathBuf>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct RunRef {
    pub instance: InstanceHandle,
    pub generation: Uuid,
}

/// Duration since a host-local continuous clock origin. Never transfer an
/// instant across boots or machines. A driver obtains it with continuous_now.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
pub struct ContinuousInstant(Duration);

impl ContinuousInstant {
    pub fn from_elapsed(elapsed: Duration) -> Self {
        Self(elapsed)
    }

    pub fn elapsed(self) -> Duration {
        self.0
    }

    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        self.0.checked_add(duration).map(Self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum VmState {
    Stopped,
    Running,
    Paused,
    Suspended,
    LaunchUnknown,
    ExitedUnverified,
    NotOwned,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct Observation {
    pub state: VmState,
    pub generation: Option<Uuid>,
}

impl Observation {
    pub fn new(state: VmState, generation: Option<Uuid>) -> Self {
        Self { state, generation }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum StopOutcome {
    Stopped,
    ExitedUnverified,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub enum DriverError {
    Refused(ErrorCode),
    Failed(ErrorCode),
    OutcomeUnknown(ErrorCode),
}

impl fmt::Display for DriverError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(code) => write!(out, "refused: {code:?}"),
            Self::Failed(code) => write!(out, "failed: {code:?}"),
            Self::OutcomeUnknown(code) => write!(out, "outcome unknown: {code:?}"),
        }
    }
}

impl std::error::Error for DriverError {}

pub type Result<T> = std::result::Result<T, DriverError>;

/// Synchronous local operations. Call from a blocking executor if necessary.
/// On OutcomeUnknown, observe before deciding what to do next.
///
/// A supervised deadline continues while the guest is paused and survives a
/// driver restart. It counts time spent suspended, but enforcement can run
/// only after the host wakes. There is no disarm. A renewal with an equal
/// fencing epoch may extend the deadline, while a lower epoch never does.
/// Use the same host clock origin for the entire run.
pub trait Driver: Send + Sync {
    fn probe(&self) -> Result<Probe>;
    fn list(&self) -> Result<Vec<Prepared>>;
    fn prepare(&self, id: Uuid, spec: &VmSpec) -> Result<Prepared>;
    /// Refuses a run that requires supervised start.
    fn start(&self, instance: &InstanceHandle) -> Result<RunRef>;
    /// Prepare a supervised run without executing guest instructions. Where
    /// the platform has no native paused-start state, configure the guest
    /// and leave it unstarted. The driver's own timer must be armed before
    /// resume can execute the first instruction.
    /// A driver that lacks this capability refuses with DeadlineUnsupported.
    fn start_paused(&self, instance: &InstanceHandle) -> Result<RunRef>;
    fn continuous_now(&self) -> Result<ContinuousInstant>;
    /// Set or renew the run's deadline. A lower epoch must be refused.
    fn arm_deadline(&self, run: &RunRef, instant: ContinuousInstant, epoch: u64) -> Result<()>;
    fn pause(&self, run: &RunRef) -> Result<()>;
    fn resume(&self, run: &RunRef) -> Result<()>;
    fn force_stop(&self, run: &RunRef) -> Result<StopOutcome>;
    fn observe(&self, instance: &InstanceHandle) -> Result<Observation>;
    /// Acknowledge a proven unverified exit so its disk can be used again.
    fn acknowledge_exit(&self, run: &RunRef) -> Result<()>;
    fn destroy(&self, instance: &InstanceHandle) -> Result<()>;
    fn stop_bound(&self) -> Duration;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorCode {
    BaseImageVerificationFailed,
    CgroupDelegationUnavailable,
    CgroupKillUnavailable,
    CloseRangeUnavailable,
    PidNamespaceUnverified,
    CannotConfirmDurableInstanceDeletion,
    CannotConfirmDurableInstanceDirectory,
    CannotConfirmLaunchIntentRemoval,
    CannotDetachInstanceDirectory,
    CannotEmptyInstanceCgroup,
    CannotLaunchWatchdog,
    CannotObserveHypervisorState,
    CannotPersistHaltConfirmation,
    CannotPersistLaunchIntent,
    CannotReadBootId,
    CannotReadHaltConfirmation,
    CannotReadLaunchRecord,
    CannotReadOwnershipRecord,
    CannotRemoveDetachedInstanceFiles,
    CannotRemoveEmptyInstanceCgroup,
    CannotStageInstanceDeletion,
    CannotStageInstanceDiskOrBootFiles,
    CannotVerifyEmptyInstanceCgroup,
    CannotVerifyProcessIdentity,
    CannotVerifyWorkloadStop,
    DeadlineEpochStale,
    DeadlineIsOutOfRange,
    DeadlineOrLaunchGenerationExpired,
    DeadlineRequired,
    DeadlineUnsupported,
    ExitNotAcknowledgeable,
    HypervisorDidNotChangeState,
    InstanceAlreadyRunning,
    InstanceDirectoryIsNotPrivate,
    InstanceIsStopped,
    InstanceListUnavailable,
    InstanceLockUnavailable,
    InstanceNotOwned,
    InstanceOwnershipOrSpecDiffers,
    InstanceStillHasALiveProcess,
    InstanceStopIsInProgress,
    InterruptedLaunch,
    InvalidCgroupV2Subtree,
    InvalidHostPath,
    KvmIsUnavailable,
    KvmRequiresANativeGuestArchitecture,
    LaunchNotConfirmedWithinStartupWindow,
    LaunchPending,
    LaunchWasCancelled,
    NoLiveInstanceToArm,
    PowerdownUnconfirmed,
    ProcessExitedWithoutConfirmedVcpuHalt,
    QmpStateChangeUnconfirmed,
    QmpUnavailable,
    RunContainmentUnverified,
    ScriptedFailure,
    StaleRun,
    StateDirectoryMustBeOwnerOnly,
    StopTimedOut,
    UnsupportedBoot,
    UnsupportedOrInvalidVmSpec,
    WatchdogAcknowledgementUnavailable,
    #[serde(other)]
    Unknown,
}
