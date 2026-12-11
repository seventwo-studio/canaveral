//! Local VM lifecycle and ownership contract.

use serde::{Deserialize, Serialize};
use std::{fmt, path::PathBuf, time::Duration};
use uuid::Uuid;

#[cfg(any(target_os = "macos", feature = "testing"))]
pub mod apple;
pub mod apple_protocol;
mod engine_store;
pub mod firecracker;
#[cfg(target_os = "linux")]
pub mod qemu;
#[cfg(any(test, target_os = "linux"))]
mod qemu_owner;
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
pub struct MacOsRestoreImage {
    #[serde(default, skip_serializing_if = "MacOsRestoreStaging::is_default")]
    pub staging_policy: MacOsRestoreStaging,
    pub path: PathBuf,
    pub sha256: [u8; 32],
}

/// Controls whether a restore stage may duplicate the source's disk usage.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MacOsRestoreStaging {
    #[default]
    CopyFallback,
    CloneOnly,
}

impl MacOsRestoreStaging {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PinnedWindowsMedia {
    pub path: PathBuf,
    pub sha256: [u8; 32],
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WindowsFirmware {
    pub code: PinnedWindowsMedia,
    pub variables_template: PinnedWindowsMedia,
    #[serde(default = "secure_boot_default")]
    pub secure_boot: bool,
}

fn secure_boot_default() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WindowsBoot {
    pub firmware: WindowsFirmware,
    pub installer: PinnedWindowsMedia,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drivers: Option<PinnedWindowsMedia>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<PinnedWindowsMedia>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowsPhase {
    Install,
    Run,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Boot {
    Kernel {
        kernel: PathBuf,
        initrd: Option<PathBuf>,
        command_line: String,
    },
    Efi,
    Windows(Box<WindowsBoot>),
    MacOs,
    MacOsRestore {
        restore: MacOsRestoreImage,
    },
}

impl Boot {
    pub fn is_windows(&self) -> bool {
        matches!(self, Self::Windows(_))
    }

    pub fn is_macos(&self) -> bool {
        matches!(self, Self::MacOs | Self::MacOsRestore { .. })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Network {
    None,
    Isolated,
    NamedAttachment(String),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum AdditionalDevice {
    Graphics,
    UsbController,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_devices: Vec<AdditionalDevice>,
}

impl VmSpec {
    /// Platform-neutral Windows shape check. The Linux backend separately
    /// validates local files, installed engines and accelerator availability.
    pub fn validate_windows(&self) -> Result<()> {
        if !self.boot.is_windows() || self.architecture != Architecture::X86_64 {
            return Err(DriverError::Refused(ErrorCode::WrongGuestOs));
        }
        if self.vcpus < 2
            || self.memory_mib < 4096
            || self.agent_channel
            || self.serial_log
            || self.network == Network::Isolated
            || !self.additional_devices.is_empty()
        {
            return Err(DriverError::Refused(ErrorCode::UnsupportedOrInvalidVmSpec));
        }
        Ok(())
    }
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
    Installing,
    Installed,
    InstallFailed,
    InstallCancelled,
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
    /// Scope a new handle to this supervisor. Preparing through it creates
    /// a protected instance. Observation and inventory remain unrestricted.
    fn for_supervisor(&self, owner: &SupervisorToken) -> Box<dyn Driver + '_>;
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

/// Secret capability issued and durably held by the supervisor. Serialize
/// only into the supervisor's private record or its private helper channel.
#[derive(Clone, Copy, Deserialize, Eq, Serialize)]
pub struct SupervisorToken([Uuid; 2]);

impl PartialEq for SupervisorToken {
    fn eq(&self, other: &Self) -> bool {
        use subtle::ConstantTimeEq;
        bool::from(
            self.0[0].as_bytes().ct_eq(other.0[0].as_bytes())
                & self.0[1].as_bytes().ct_eq(other.0[1].as_bytes()),
        )
    }
}

impl SupervisorToken {
    pub fn issue() -> Self {
        Self([Uuid::new_v4(), Uuid::new_v4()])
    }

    fn verifier(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(self.0[0].as_bytes());
        hash.update(self.0[1].as_bytes());
        hash.finalize().into()
    }
}

impl std::fmt::Debug for SupervisorToken {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("SupervisorToken([redacted])")
    }
}

fn authorize_supervisor(expected: Option<[u8; 32]>, owner: Option<SupervisorToken>) -> Result<()> {
    use subtle::ConstantTimeEq;
    match (expected, owner) {
        (None, None) => Ok(()),
        (Some(expected), Some(owner)) if bool::from(expected.ct_eq(&owner.verifier())) => Ok(()),
        (Some(_), None) => Err(DriverError::Refused(ErrorCode::SupervisorTokenRequired)),
        _ => Err(DriverError::Refused(ErrorCode::SupervisorTokenMismatch)),
    }
}

// Protected records use a distinct shape so a pre-ownership driver cannot
// silently interpret them as ordinary records after a downgrade.
#[cfg(any(target_os = "linux", target_os = "macos", feature = "testing"))]
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum OwnerFile<T> {
    Protected { protected_owner_v1: T },
    Ordinary(T),
}

#[cfg(any(target_os = "linux", target_os = "macos", feature = "testing"))]
impl<T> OwnerFile<T> {
    fn new(record: T, protected: bool) -> Self {
        if protected {
            Self::Protected {
                protected_owner_v1: record,
            }
        } else {
            Self::Ordinary(record)
        }
    }

    fn into_record(self, has_verifier: impl FnOnce(&T) -> bool) -> std::io::Result<T> {
        let (record, protected) = match self {
            Self::Protected { protected_owner_v1 } => (protected_owner_v1, true),
            Self::Ordinary(record) => (record, false),
        };
        if has_verifier(&record) == protected {
            Ok(record)
        } else {
            Err(std::io::ErrorKind::InvalidData.into())
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorCode {
    SupervisorTokenRequired,
    SupervisorTokenMismatch,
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
    ProtectedHelperProtocolUnsupported,
    ExitNotAcknowledgeable,
    FirecrackerEngineUnverified,
    FirecrackerIdentityExhausted,
    FirecrackerIdentityRangeInvalid,
    FirecrackerIdentityInUse,
    FirecrackerIdentityLookupFailed,
    LegacyIsolatedAttachment,
    SandboxHostCredentialsNotAccepted,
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
    MacOsGuestLimitReached,
    MacOsSlotJournalUnavailable,
    MacOsInstallRequired,
    MacOsInstallFailed,
    MacOsInstallOutcomeUnavailable,
    MacOsRestoreCloneUnavailable,
    MacOsRestoreRequired,
    MacOsRestoreUnverified,
    MacOsRestoreUnsupported,
    MacOsRestoreTimedOut,
    WrongGuestOs,
    WindowsFirmwareUnavailable,
    WindowsHardwareUnavailable,
    WindowsMediaUnverified,
    SwtpmUnavailable,
    WindowsInstallUnconfirmed,
    WindowsInstallHaltUnverified,
    WindowsTpmStateUnverified,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_token_verifier_matches_shared_apple_golden() {
        let wire: serde_json::Value =
            serde_json::from_str(include_str!("../tests/apple-protocol-v2.json")).unwrap();
        let configure = &wire["requests"][2];
        let token: SupervisorToken = serde_json::from_value(configure["owner"].clone()).unwrap();
        let verifier: [u8; 32] =
            serde_json::from_value(configure["message"]["body"]["supervisor_verifier"].clone())
                .unwrap();
        assert_eq!(token.verifier(), verifier);
    }
}
