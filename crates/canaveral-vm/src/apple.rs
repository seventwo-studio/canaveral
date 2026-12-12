//! Apple VM lifecycle adapter. Native process plumbing is available on macOS.
//! The lifecycle and wire layer can be exercised with a portable backend.

use crate::{
    apple_protocol::{Frame, Reply, Request, LEGACY_VERSION, VERSION},
    Boot, ContinuousInstant, Driver, DriverError, ErrorCode, InstanceHandle, Observation, Prepared,
    Probe, Result, RunRef, StopOutcome, VmSpec, VmState,
};
use crate::{authorize_supervisor, OwnerFile, SupervisorToken};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const RPC_BOUND: Duration = Duration::from_secs(2);
const STOP_BOUND: Duration = Duration::from_secs(3);
const LOCK_BOUND: Duration = Duration::from_millis(250);

pub trait Channel: Send {
    fn exchange(&mut self, frame: Frame<Request>, limit: Duration) -> io::Result<Frame<Reply>>;
    fn broken(&self) -> bool {
        false
    }
    /// True when the identified helper has exited. This says nothing about
    /// the Virtualization service or the guest.
    fn reaped(&mut self) -> io::Result<bool>;
}

pub enum Recovery {
    Connected(Box<dyn Channel>),
    Reaped,
    Unknown,
}

pub trait Backend: Send + Sync + 'static {
    /// Only backends with a process-lifetime guarantee for the workload may
    /// use helper exit as containment evidence. Virtualization has no such proof.
    fn helper_exit_proves_containment(&self) -> bool {
        false
    }
    /// Drop resources once the caller has confirmed a stop or helper exit.
    fn release(&self, _run: &RunRef) {}
    /// The driver never configured this generation, so its helper holds no
    /// guest. End a helper this process launched, reaping it within a short
    /// bound or in the background, and drop the generation's resources. The
    /// driver's stop proof does not depend on the helper exiting.
    fn discard(&self, run: &RunRef) {
        self.release(run);
    }
    /// Called under the instance lock before a new generation's launch
    /// intent is persisted, when an earlier generation exists. A launch
    /// reuses the instance's shared rendezvous names, so refuse it while a
    /// helper launched for an earlier generation may still run. A refusal
    /// changes nothing.
    fn admit_launch(&self, _directory: &Path) -> Result<()> {
        Ok(())
    }
    fn probe(&self) -> Result<Probe>;
    fn validate_macos_restore(&self, _spec: &VmSpec) -> Result<()> {
        Err(DriverError::Refused(ErrorCode::MacOsRestoreUnsupported))
    }
    fn now(&self) -> Result<ContinuousInstant>;
    /// Return `DriverError::Failed` only when no helper process for this
    /// generation can have started, or a child exited before any request
    /// could create a guest. The driver records that as proof that the
    /// generation never ran. Any other doubt must be `OutcomeUnknown`.
    fn launch(&self, run: &RunRef, directory: &Path) -> Result<Box<dyn Channel>>;
    /// Reattach to a surviving helper. A protected run's attach carries the
    /// supervisor token, because an accepted attach revokes the current
    /// controller; ordinary handles pass `None`.
    fn recover(
        &self,
        run: &RunRef,
        directory: &Path,
        owner: Option<SupervisorToken>,
    ) -> Result<Recovery>;
    fn stopped_proof(&self, _run: &RunRef, _directory: &Path) -> Result<bool> {
        Ok(false)
    }
    fn recover_unstarted_macos(
        &self,
        _run: &RunRef,
        _directory: &Path,
        _deadline: Instant,
    ) -> Result<()> {
        Err(unknown())
    }
    fn reconcile_macos_slot(&self, _run: &RunRef, _directory: &Path) -> Result<()> {
        Ok(())
    }
    /// True when stop evidence in a format this build no longer accepts
    /// names the run. It is never stop proof; `upgrade_preflight` reports it.
    fn legacy_stop_proof(&self, _run: &RunRef, _directory: &Path) -> Result<bool> {
        Ok(false)
    }
    /// For the upgrade preflight: true when the backend's stop evidence does
    /// not establish the run stopped and legacy proof names it. Instead of
    /// failing, names the evidence that could not be read or parsed.
    fn legacy_proof_only(
        &self,
        run: &RunRef,
        directory: &Path,
    ) -> std::result::Result<bool, UnreadableEvidence> {
        let unreadable = |file| UnreadableEvidence {
            file,
            fault: EvidenceFault::Unreadable,
        };
        if self
            .stopped_proof(run, directory)
            .map_err(|_| unreadable(EvidenceFile::StopProof))?
        {
            return Ok(false);
        }
        self.legacy_stop_proof(run, directory)
            .map_err(|_| unreadable(EvidenceFile::LegacyStopProof))
    }
}

/// An instance the upgrade preflight reports, with the reason.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpgradeFinding {
    /// The instance ID, which names its directory under the driver root.
    pub instance: Uuid,
    /// The current run, when the run record could be read.
    pub run: Option<RunRef>,
    pub state: UpgradeState,
}

/// Why the upgrade preflight reports an instance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpgradeState {
    /// The run's only stop evidence is a proof written by an earlier helper
    /// build, which this build does not accept because a stale helper could
    /// have written it. On the same host boot the run stays uncertain, and
    /// stop, exit acknowledgement and destroy cannot settle it. After a host
    /// reboot the earlier-boot rule establishes the stop. See the Apple
    /// helper README section on upgrading.
    LegacyStopProofOnly,
    /// Evidence the preflight needs could not be read or parsed, so it
    /// cannot tell whether the run is stopped. The instance is not safe to
    /// treat as stopped; repair or restore the named file.
    UnreadableEvidence(UnreadableEvidence),
}

/// Evidence the upgrade preflight could not use, and why.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnreadableEvidence {
    pub file: EvidenceFile,
    pub fault: EvidenceFault,
}

/// A piece of instance evidence. Each names a file in the instance
/// directory, except the instance lock, which could not be taken, and the
/// host's current boot session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EvidenceFile {
    /// `owner.json`.
    Owner,
    /// `instance.lock`.
    InstanceLock,
    /// `run.json`.
    Run,
    /// `attach.json`.
    Rendezvous,
    /// `helper-process.json`.
    HelperProcess,
    /// `framework-stopped-<generation>.json`.
    StopProof,
    /// `framework-stopped.json`, from an earlier helper build.
    LegacyStopProof,
    /// The host's current boot session (`kern.bootsessionuuid`).
    BootSession,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EvidenceFault {
    /// It exists but could not be opened or read.
    Unreadable,
    /// It was read but is not valid.
    Malformed,
    /// It is not an owner-only regular file of the service user in an
    /// owner-only directory.
    NotPrivate,
}

/// Durable result of an explicit install request, independent of VM power state.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MacOsInstallation {
    pub generation: Uuid,
    pub state: VmState,
    pub reason: Option<ErrorCode>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    supervisor_verifier: Option<[u8; 32]>,
    instance: InstanceHandle,
    spec: VmSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    macos_generation: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    macos_session: Option<MacOsBootSession>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    macos_launch: Option<MacOsLaunch>,
}

#[derive(Clone, Deserialize, Serialize)]
struct MacOsLaunch {
    previous_generation: Option<Uuid>,
    #[serde(default)]
    committed: bool,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct MacOsBootSession {
    host: Uuid,
    boot: Uuid,
}

impl Record {
    fn prepared(&self, directory: &Path) -> Prepared {
        Prepared {
            instance: self.instance.clone(),
            serial_log: self.spec.serial_log.then(|| directory.join("serial.log")),
            agent_socket: self
                .spec
                .agent_channel
                .then(|| directory.join("agent.sock")),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Run {
    reference: RunRef,
    supervised: bool,
    state: VmState,
    #[serde(default)]
    framework_stop_confirmed: bool,
    /// No guest exists for this generation: the backend refused the launch
    /// before any helper could run, or the driver released the helper without
    /// configuring it.
    #[serde(default)]
    never_launched: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    macos: bool,
}

impl Run {
    fn recorded_stop(&self) -> bool {
        self.state == VmState::Stopped && (self.framework_stop_confirmed || self.never_launched)
    }

    fn incomplete_launch(&self) -> bool {
        !self.framework_stop_confirmed
            && ((!self.never_launched && self.state == VmState::LaunchUnknown)
                || (self.never_launched && self.state == VmState::Stopped))
    }

    fn unconfigured(reference: &RunRef, supervised: bool, macos: bool) -> Self {
        Self {
            reference: reference.clone(),
            supervised,
            state: VmState::Stopped,
            framework_stop_confirmed: false,
            never_launched: true,
            macos,
        }
    }
}

fn load_run(directory: &Path, owner: &Record) -> Result<Option<Run>> {
    let path = directory.join("run.json");
    let run = load::<Run>(&path)?;
    if !owner.spec.boot.is_macos() {
        return Ok(run);
    }
    if owner.supervisor_verifier.is_none()
        || run.as_ref().is_some_and(|run| {
            !run.macos || !run.supervised || run.reference.instance != owner.instance
        })
    {
        return Err(unknown());
    }
    let run_generation = run.as_ref().map(|run| run.reference.generation);
    let matching = owner.macos_generation == run_generation;
    if let Some(launch) = owner
        .macos_launch
        .as_ref()
        .filter(|launch| !launch.committed)
    {
        // The helper cannot launch until both records are committed. If the
        // predecessor is still present, its stop must already be recorded.
        let generation = owner.macos_generation.ok_or_else(unknown)?;
        let safe = if matching {
            run.as_ref().is_some_and(Run::incomplete_launch)
        } else {
            launch.previous_generation == run_generation
                && run.as_ref().is_none_or(Run::recorded_stop)
        };
        if owner.macos_session.is_some() || !safe {
            return Err(unknown());
        }
        let reference = RunRef {
            instance: owner.instance.clone(),
            generation,
        };
        let settled = Run::unconfigured(&reference, true, true);
        save(&path, &settled)?;
        return Ok(Some(settled));
    }
    if matching {
        return Ok(run);
    }

    // Older drivers advanced run.json first, after admitting the launch
    // and before starting any helper. The stopped shape also covers a
    // second interruption during this repair, before the owner is saved.
    if owner.macos_launch.is_some() {
        return Err(unknown());
    }
    let run = run.filter(Run::incomplete_launch).ok_or_else(unknown)?;
    let settled = Run::unconfigured(&run.reference, true, true);
    save(&path, &settled)?;
    let mut repaired = owner.clone();
    repaired.macos_generation = Some(run.reference.generation);
    repaired.macos_session = None;
    save(
        &directory.join("owner.json"),
        &OwnerFile::new(&repaired, true),
    )?;
    Ok(Some(settled))
}

fn verify_restore_media(restore: &crate::MacOsRestoreImage) -> Result<()> {
    let refuse = || DriverError::Refused(ErrorCode::MacOsRestoreUnverified);
    if !restore.path.is_absolute() {
        return Err(refuse());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(&restore.path).map_err(|_| refuse())?;
    if !file.metadata().map_err(|_| refuse())?.is_file() {
        return Err(refuse());
    }
    let expected: String = restore
        .sha256
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    crate::engine_store::verify_digest(file, &expected).map_err(|_| refuse())
}

struct Session {
    channel: Box<dyn Channel>,
    sequence: u64,
    version: u16,
}

impl Session {
    fn open(channel: Box<dyn Channel>) -> Result<Self> {
        let mut session = Self {
            channel,
            sequence: Uuid::new_v4().as_u64_pair().0 >> 1,
            version: LEGACY_VERSION,
        };
        match session.call(Request::Hello {
            versions: vec![VERSION, LEGACY_VERSION],
        })? {
            Reply::Hello {
                version: version @ (VERSION | LEGACY_VERSION),
            } => {
                session.version = version;
                Ok(session)
            }
            _ => Err(unknown()),
        }
    }

    fn call(&mut self, message: Request) -> Result<Reply> {
        self.call_with_bound(message, RPC_BOUND, None)
    }

    fn start(&mut self, run: &RunRef) -> Result<()> {
        if self.call(Request::Start { run: run.clone() })? != Reply::Ack {
            return Err(unknown());
        }
        match self.call(Request::Observe { run: run.clone() })? {
            Reply::Observed(state)
                if state.generation == Some(run.generation) && state.state == VmState::Running =>
            {
                Ok(())
            }
            _ => Err(unknown()),
        }
    }

    fn call_with_bound(
        &mut self,
        message: Request,
        bound: Duration,
        owner: Option<SupervisorToken>,
    ) -> Result<Reply> {
        if owner.is_some() && self.version != VERSION {
            return Err(DriverError::Refused(
                ErrorCode::ProtectedHelperProtocolUnsupported,
            ));
        }
        self.sequence = self.sequence.checked_add(1).ok_or_else(unknown)?;
        let macos_configure =
            matches!(&message, Request::Configure { spec, .. } if spec.boot.is_macos());
        let frame = self
            .channel
            .exchange(
                Frame {
                    id: self.sequence,
                    session: None,
                    owner,
                    message,
                },
                bound,
            )
            .map_err(|error| {
                if macos_configure && error.kind() == io::ErrorKind::TimedOut {
                    DriverError::OutcomeUnknown(ErrorCode::MacOsRestoreTimedOut)
                } else {
                    unknown()
                }
            })?;
        if frame.id != self.sequence {
            return Err(unknown());
        }
        match frame.message {
            Reply::Error(error) => Err(error),
            Reply::Unknown => Err(unknown()),
            reply => Ok(reply),
        }
    }
}

type Sessions = Arc<Mutex<HashMap<Uuid, Session>>>;

enum Attached<'a> {
    Live(&'a mut Session),
    Reaped,
    /// The helper speaks only v1 to a protected run, which the driver never
    /// configures; the run is now durably stopped.
    NeverConfigured,
}

/// A held namespace or instance lock, released on drop.
struct FileLock(File);

impl Drop for FileLock {
    fn drop(&mut self) {
        // A helper spawn holds a copy of the open file description between fork and
        // exec. Closing only this descriptor would leave the flock held.
        let _ = self.0.unlock();
    }
}

pub struct AppleDriver<B> {
    supervisor: Option<SupervisorToken>,
    root: PathBuf,
    installation: Uuid,
    backend: Arc<B>,
    sessions: Arc<Mutex<HashMap<Uuid, Sessions>>>,
}

impl<B> Clone for AppleDriver<B> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            installation: self.installation,
            backend: self.backend.clone(),
            sessions: self.sessions.clone(),
            supervisor: self.supervisor,
        }
    }
}

fn unknown() -> DriverError {
    DriverError::OutcomeUnknown(ErrorCode::CannotObserveHypervisorState)
}

fn load<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    read_evidence(path).map_err(|_| unknown())
}

/// Like `load`, but says why a present file could not be used.
fn read_evidence<T: DeserializeOwned>(
    path: &Path,
) -> std::result::Result<Option<T>, EvidenceFault> {
    match File::open(path) {
        Ok(file) => serde_json::from_reader(file).map(Some).map_err(json_fault),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(EvidenceFault::Unreadable),
    }
}

fn json_fault(error: serde_json::Error) -> EvidenceFault {
    if error.is_io() {
        EvidenceFault::Unreadable
    } else {
        EvidenceFault::Malformed
    }
}

fn load_owner(directory: &Path) -> Result<Option<Record>> {
    let owner = read_owner(directory).map_err(|_| unknown())?;
    if owner.is_none() && load::<Run>(&directory.join("run.json"))?.is_some_and(|run| run.macos) {
        return Err(unknown());
    }
    Ok(owner)
}

fn read_owner(directory: &Path) -> std::result::Result<Option<Record>, EvidenceFault> {
    read_evidence::<OwnerFile<Record>>(&directory.join("owner.json"))?
        .map(|file| file.into_record(|record| record.supervisor_verifier.is_some()))
        .transpose()
        .map_err(|_| EvidenceFault::Malformed)
}

fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let dir = path.parent().ok_or_else(unknown)?;
    let mut temporary = tempfile::NamedTempFile::new_in(dir).map_err(|_| unknown())?;
    serde_json::to_writer(&mut temporary, value).map_err(|_| unknown())?;
    temporary.as_file().sync_all().map_err(|_| unknown())?;
    temporary.persist(path).map_err(|_| unknown())?;
    sync_directory(dir)
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|_| unknown())?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn install_outcome_unavailable() -> DriverError {
    DriverError::OutcomeUnknown(ErrorCode::MacOsInstallOutcomeUnavailable)
}

fn read_install_outcome(
    directory: &Path,
    generation: Uuid,
    flush: impl FnOnce(&File, &Path) -> Result<()>,
) -> Result<Option<MacOsInstallation>> {
    let path = directory.join(format!("mac-install-{generation}.json"));
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(install_outcome_unavailable()),
    };
    let result: MacOsInstallation =
        serde_json::from_reader(&file).map_err(|_| install_outcome_unavailable())?;
    if result.generation != generation
        || !matches!(
            (result.state, result.reason),
            (
                VmState::Installing | VmState::Installed | VmState::InstallCancelled,
                None
            ) | (VmState::InstallFailed, Some(_))
        )
    {
        return Err(install_outcome_unavailable());
    }
    if result.state != VmState::Installing {
        // A rename can become visible before its publisher can fsync the
        // directory. Complete both flushes before delivering a terminal reply.
        flush(&file, directory).map_err(|_| install_outcome_unavailable())?;
    }
    Ok(Some(result))
}

impl<B: Backend> AppleDriver<B> {
    pub fn observe_macos_install(
        &self,
        run: &RunRef,
        token: &SupervisorToken,
    ) -> Result<Option<MacOsInstallation>> {
        let (_lock, directory, owner) = self.lock_owned(&run.instance)?;
        authorize_supervisor(owner.supervisor_verifier, Some(*token))?;
        if !owner.spec.boot.is_macos() {
            return Err(DriverError::Refused(ErrorCode::WrongGuestOs));
        }
        let read = || {
            read_install_outcome(&directory, run.generation, |file, parent| {
                file.sync_all().map_err(|_| install_outcome_unavailable())?;
                sync_directory(parent)
            })
        };
        let result = read()?;
        if result
            .as_ref()
            .is_some_and(|value| value.state == VmState::Installing)
        {
            let current = load_run(&directory, &owner)?.filter(|current| current.reference == *run);
            let Some(current) = current else {
                return Err(install_outcome_unavailable());
            };
            let mut scoped = self.clone();
            scoped.supervisor = Some(*token);
            let cache = scoped.instance_sessions(run.instance.id)?;
            let mut sessions = cache.lock().map_err(|_| unknown())?;
            if scoped.observe_run(&mut sessions, &directory, &current)? != VmState::Installing {
                // A terminal receipt may have arrived while the IPC was in flight.
                return read()?
                    .filter(|value| value.state != VmState::Installing)
                    .map(Some)
                    .ok_or_else(install_outcome_unavailable);
            }
        }
        Ok(result)
    }
    /// Begin or replay installation for this armed, supervisor-owned run.
    /// A successful call schedules installation. Observe `Installing` and
    /// wait for `Installed` before requesting the first boot with `resume`.
    pub fn install_macos(&self, run: &RunRef, owner: &SupervisorToken) -> Result<()> {
        let mut scoped = self.clone();
        scoped.supervisor = Some(*owner);
        scoped.mutate(run, Request::Install { run: run.clone() })
    }
    pub fn new(root: PathBuf, installation: Uuid, backend: B) -> Result<Self> {
        if !root.is_absolute() || !root.is_dir() {
            return Err(DriverError::Refused(ErrorCode::InvalidHostPath));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let info = fs::symlink_metadata(&root).map_err(|_| unknown())?;
            if !info.is_dir() || info.permissions().mode() & 0o077 != 0 {
                return Err(DriverError::Refused(
                    ErrorCode::StateDirectoryMustBeOwnerOnly,
                ));
            }
        }
        Ok(Self {
            root,
            installation,
            backend: Arc::new(backend),
            sessions: Arc::default(),
            supervisor: None,
        })
    }

    fn open_lock(path: &Path) -> Result<File> {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|_| unknown())
    }

    fn lock_namespace(&self, limit: std::time::Instant) -> Result<FileLock> {
        let lock = Self::open_lock(&self.root.join(".instance-namespace.lock"))?;
        while !Self::try_lock_file(&lock)? {
            Self::wait_for_lock(limit)?;
        }
        Ok(FileLock(lock))
    }

    fn try_lock_file(lock: &File) -> Result<bool> {
        match lock.try_lock() {
            Ok(()) => Ok(true),
            Err(fs::TryLockError::WouldBlock) => Ok(false),
            Err(fs::TryLockError::Error(_)) => Err(unknown()),
        }
    }

    fn wait_for_lock(limit: std::time::Instant) -> Result<()> {
        let remaining = limit.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(DriverError::OutcomeUnknown(
                ErrorCode::InstanceLockUnavailable,
            ));
        }
        std::thread::sleep(remaining.min(Duration::from_millis(5)));
        Ok(())
    }

    fn lock_owned(&self, instance: &InstanceHandle) -> Result<(FileLock, PathBuf, Record)> {
        if instance.installation != self.installation
            || !self
                .directory(instance.id)
                .try_exists()
                .map_err(|_| unknown())?
        {
            return Err(DriverError::Refused(ErrorCode::InstanceNotOwned));
        }
        let limit = std::time::Instant::now() + LOCK_BOUND;
        loop {
            {
                let _namespace = self.lock_namespace(limit)?;
                let (directory, _) = self.owned(instance)?;
                let lock = Self::open_lock(&directory.join("instance.lock"))?;
                if Self::try_lock_file(&lock)? {
                    let lock = FileLock(lock);
                    // The lock holder can replace owner.json between the
                    // initial ownership check and acquiring the instance lock.
                    let (_, owner) = self.owned(instance)?;
                    return Ok((lock, directory, owner));
                }
                // Close failed contenders before releasing the namespace lock.
            }
            Self::wait_for_lock(limit)?;
        }
    }

    fn instance_sessions(&self, id: Uuid) -> Result<Sessions> {
        let mut instances = self.sessions.lock().map_err(|_| unknown())?;
        Ok(instances.entry(id).or_default().clone())
    }

    fn helper_exit(&self, run: &Run) -> Result<StopOutcome> {
        if !run.macos && self.backend.helper_exit_proves_containment() {
            Ok(StopOutcome::ExitedUnverified)
        } else {
            Err(DriverError::OutcomeUnknown(
                ErrorCode::RunContainmentUnverified,
            ))
        }
    }

    fn has_stop_proof(&self, directory: &Path, run: &Run) -> Result<bool> {
        if self.recorded_stop(run) {
            return Ok(true);
        }
        self.backend.stopped_proof(&run.reference, directory)
    }

    /// The run record alone establishes the stop.
    fn recorded_stop(&self, run: &Run) -> bool {
        // Legacy records used Stopped for both confirmed and acknowledged exits.
        run.recorded_stop()
            || (run.state == VmState::Stopped
                && !run.macos
                && self.backend.helper_exit_proves_containment())
    }

    /// Every exit between persisting a launch intent and sending
    /// configuration ends here. No configuration reached the helper, so no
    /// guest exists for the generation: record that durably, then release the
    /// helper. Callers drop the session first and never cache it.
    fn settle_unconfigured(&self, directory: &Path, run: &Run) -> Result<()> {
        let saved = save(
            &directory.join("run.json"),
            &Run::unconfigured(&run.reference, run.supervised, run.macos),
        );
        self.backend.discard(&run.reference);
        saved
    }

    fn directory(&self, id: Uuid) -> PathBuf {
        self.root.join(id.to_string())
    }

    fn owned(&self, instance: &InstanceHandle) -> Result<(PathBuf, Record)> {
        let directory = self.directory(instance.id);
        let record = load_owner(&directory)?
            .filter(|record| {
                record.instance == *instance && instance.installation == self.installation
            })
            .ok_or(DriverError::Refused(ErrorCode::InstanceNotOwned))?;
        Ok((directory, record))
    }

    fn lock_matching(&self, reference: &RunRef) -> Result<(FileLock, PathBuf, Run)> {
        let (lock, directory, owner) = self.lock_owned(&reference.instance)?;
        authorize_supervisor(owner.supervisor_verifier, self.supervisor)?;
        let run = load_run(&directory, &owner)?
            .filter(|run| run.reference == *reference)
            .ok_or(DriverError::Refused(ErrorCode::StaleRun))?;
        Ok((lock, directory, run))
    }

    fn session<'a>(
        &self,
        sessions: &'a mut HashMap<Uuid, Session>,
        directory: &Path,
        run: &Run,
    ) -> Result<Attached<'a>> {
        use std::collections::hash_map::Entry;
        if sessions
            .get(&run.reference.generation)
            .is_some_and(|session| session.channel.broken())
        {
            sessions.remove(&run.reference.generation);
        }
        let entry = match sessions.entry(run.reference.generation) {
            Entry::Occupied(entry) => return Ok(Attached::Live(entry.into_mut())),
            Entry::Vacant(entry) => entry,
        };
        let session = match self
            .backend
            .recover(&run.reference, directory, self.supervisor)?
        {
            Recovery::Connected(channel) => Session::open(channel)?,
            Recovery::Reaped => return Ok(Attached::Reaped),
            Recovery::Unknown => return Err(unknown()),
        };
        // A protected run's configuration is only ever sent over v2, so a
        // helper reached over v1 was never configured. This closes a launch
        // interrupted between negotiation and recording that refusal.
        if self.supervisor.is_some() && session.version != VERSION {
            drop(session);
            self.settle_unconfigured(directory, run)?;
            return Ok(Attached::NeverConfigured);
        }
        Ok(Attached::Live(entry.insert(session)))
    }

    fn observe_run(
        &self,
        sessions: &mut HashMap<Uuid, Session>,
        directory: &Path,
        run: &Run,
    ) -> Result<VmState> {
        if self.has_stop_proof(directory, run)? {
            sessions.remove(&run.reference.generation);
            self.backend.release(&run.reference);
            return Ok(VmState::Stopped);
        }
        let observed = (|| {
            if run.state == VmState::ExitedUnverified {
                return self.helper_exit(run).map(|_| VmState::ExitedUnverified);
            }
            let session = match self.session(sessions, directory, run)? {
                Attached::Live(session) => session,
                Attached::Reaped => {
                    self.backend.release(&run.reference);
                    return self.helper_exit(run).map(|_| VmState::ExitedUnverified);
                }
                Attached::NeverConfigured => return Ok(VmState::Stopped),
            };
            if session.channel.reaped().map_err(|_| unknown())? {
                sessions.remove(&run.reference.generation);
                self.backend.release(&run.reference);
                return self.helper_exit(run).map(|_| VmState::ExitedUnverified);
            }
            match session.call(Request::Observe {
                run: run.reference.clone(),
            })? {
                Reply::Observed(state)
                    if state.generation == Some(run.reference.generation)
                        && state.state != VmState::Unknown =>
                {
                    if state.state == VmState::ExitedUnverified {
                        self.helper_exit(run)?;
                    }
                    Ok(state.state)
                }
                _ => Err(unknown()),
            }
        })();
        if observed.is_err() && self.has_stop_proof(directory, run)? {
            sessions.remove(&run.reference.generation);
            self.backend.release(&run.reference);
            return Ok(VmState::Stopped);
        }
        if run.macos && observed.is_err() {
            return Ok(VmState::Unknown);
        }
        observed
    }

    fn start_inner(&self, instance: &InstanceHandle, supervised: bool) -> Result<RunRef> {
        let (_lock, directory, mut owner) = self.lock_owned(instance)?;
        authorize_supervisor(owner.supervisor_verifier, self.supervisor)?;
        if owner.spec.boot == Boot::MacOs {
            return Err(DriverError::Refused(ErrorCode::MacOsRestoreRequired));
        }
        if owner.spec.boot.is_macos() && owner.supervisor_verifier.is_none() {
            return Err(DriverError::Refused(ErrorCode::SupervisorTokenRequired));
        }
        // A protected instance runs only through paused start, arm and resume.
        if owner.supervisor_verifier.is_some() && !supervised {
            return Err(DriverError::Refused(ErrorCode::DeadlineRequired));
        }
        let cache = self.instance_sessions(instance.id)?;
        let mut sessions = cache.lock().map_err(|_| unknown())?;
        let prior = load_run(&directory, &owner)?;
        if let Some(mut run) = prior {
            match self.observe_run(&mut sessions, &directory, &run)? {
                VmState::Stopped => {
                    if run.macos {
                        self.backend
                            .reconcile_macos_slot(&run.reference, &directory)?;
                        if !run.recorded_stop() {
                            // Preserve the confirmed stop before the owner
                            // advances, even if it came from external proof.
                            run.state = VmState::Stopped;
                            run.framework_stop_confirmed = true;
                            save(&directory.join("run.json"), &run)?;
                        }
                        owner.macos_launch = Some(MacOsLaunch {
                            previous_generation: Some(run.reference.generation),
                            committed: false,
                        });
                    }
                    sessions.remove(&run.reference.generation);
                    self.backend.release(&run.reference);
                    // The stop proof stands; only the relaunch waits.
                    self.backend.admit_launch(&directory)?;
                }
                VmState::ExitedUnverified => {
                    return Err(DriverError::Refused(
                        ErrorCode::ProcessExitedWithoutConfirmedVcpuHalt,
                    ))
                }
                VmState::Running | VmState::Paused | VmState::Installing | VmState::Installed
                    if run.supervised != supervised =>
                {
                    return Err(DriverError::Refused(ErrorCode::DeadlineRequired));
                }
                VmState::Paused if !supervised => {
                    let Attached::Live(session) = self.session(&mut sessions, &directory, &run)?
                    else {
                        return Err(unknown());
                    };
                    session.start(&run.reference)?;
                    return Ok(run.reference);
                }
                VmState::Running | VmState::Paused | VmState::Installing | VmState::Installed => {
                    return Ok(run.reference)
                }
                _ => return Err(unknown()),
            }
        }
        let reference = RunRef {
            instance: instance.clone(),
            generation: Uuid::new_v4(),
        };
        let run = Run {
            reference: reference.clone(),
            supervised,
            state: VmState::LaunchUnknown,
            framework_stop_confirmed: false,
            never_launched: false,
            macos: owner.spec.boot.is_macos(),
        };
        if run.macos {
            owner.macos_launch.get_or_insert(MacOsLaunch {
                previous_generation: None,
                committed: false,
            });
            owner.macos_generation = Some(reference.generation);
            owner.macos_session = None;
            save(&directory.join("owner.json"), &OwnerFile::new(&owner, true))?;
        }
        save(&directory.join("run.json"), &run)?;
        if let Some(launch) = owner.macos_launch.as_mut().filter(|_| run.macos) {
            // From here on, losing a record is missing evidence, not an
            // interrupted write. Publish that distinction before spawning.
            launch.committed = true;
            save(&directory.join("owner.json"), &OwnerFile::new(&owner, true))?;
        }
        let channel = match self.backend.launch(&reference, &directory) {
            Err(
                error @ (DriverError::Failed(_)
                | DriverError::Refused(ErrorCode::MacOsRestoreCloneUnavailable)),
            ) => {
                // Backend contract: Failed means no helper ran for this
                // generation, so retry and destroy need no helper identity.
                save(
                    &directory.join("run.json"),
                    &Run::unconfigured(&reference, supervised, run.macos),
                )?;
                return Err(error);
            }
            result => result?,
        };
        // Until configuration is sent, every exit releases the helper and
        // leaves durable proof that the generation never held a guest.
        let mut session = match Session::open(channel) {
            Ok(session) => session,
            Err(_) => {
                self.settle_unconfigured(&directory, &run)?;
                return Err(DriverError::Failed(ErrorCode::CannotLaunchWatchdog));
            }
        };
        if self.supervisor.is_some() && session.version != VERSION {
            drop(session);
            self.settle_unconfigured(&directory, &run)?;
            return Err(DriverError::Refused(
                ErrorCode::ProtectedHelperProtocolUnsupported,
            ));
        }
        let configured = session.call_with_bound(
            Request::Configure {
                run: reference.clone(),
                spec: Box::new(owner.spec),
                supervised,
                supervisor_verifier: owner.supervisor_verifier,
            },
            Duration::from_secs(120),
            self.supervisor,
        );
        // A refused or failed configuration created no guest; only an
        // uncertain one keeps the session for observation and stop.
        let configured = match configured {
            Err(error @ (DriverError::Refused(_) | DriverError::Failed(_))) => {
                drop(session);
                self.settle_unconfigured(&directory, &run)?;
                return Err(error);
            }
            configured => configured,
        };
        let result = configured.and_then(|reply| {
            if reply != Reply::Ack {
                return Err(unknown());
            }
            if !supervised {
                session.start(&reference)?;
            }
            Ok(reference.clone())
        });
        sessions.insert(reference.generation, session);
        result
    }

    fn stop_inner(&self, reference: &RunRef, deadline: Instant) -> Result<StopOutcome> {
        let (_lock, directory, mut run) = self.lock_matching(reference)?;
        let cache = self.instance_sessions(reference.instance.id)?;
        let mut sessions = cache.lock().map_err(|_| unknown())?;
        if self.has_stop_proof(&directory, &run)? {
            sessions.remove(&reference.generation);
            self.backend.release(reference);
            return Ok(StopOutcome::Stopped);
        }
        if run.state == VmState::ExitedUnverified {
            return self.helper_exit(&run);
        }
        let result = (|| {
            let session = match self.session(&mut sessions, &directory, &run)? {
                Attached::Live(session) => session,
                Attached::NeverConfigured => return Ok(StopOutcome::Stopped),
                Attached::Reaped => return self.helper_exit(&run),
            };
            if session.channel.reaped().map_err(|_| unknown())? {
                return self.helper_exit(&run);
            }
            match session.call_with_bound(
                Request::Stop {
                    run: reference.clone(),
                },
                RPC_BOUND.min(deadline.saturating_duration_since(Instant::now())),
                self.supervisor,
            ) {
                Ok(Reply::Stopped {
                    generation,
                    outcome: StopOutcome::Stopped,
                }) if generation == reference.generation => Ok(StopOutcome::Stopped),
                Ok(Reply::Stopped {
                    generation,
                    outcome: StopOutcome::ExitedUnverified,
                }) if generation == reference.generation
                    && session.channel.reaped().map_err(|_| unknown())? =>
                {
                    self.helper_exit(&run)
                }
                Err(error @ DriverError::Refused(ErrorCode::InstanceNotOwned)) => {
                    sessions.remove(&reference.generation);
                    Err(error)
                }
                _ => Err(DriverError::OutcomeUnknown(
                    ErrorCode::CannotVerifyWorkloadStop,
                )),
            }
        })();
        let mut result = result;
        if result.is_err() && self.has_stop_proof(&directory, &run)? {
            result = Ok(StopOutcome::Stopped);
        }
        if run.macos && result.is_err() {
            if Instant::now() < deadline {
                // Try recovery after giving the live helper its stop RPC.
                // Recovery itself requires an exclusive helper lease.
                let _ = self
                    .backend
                    .recover_unstarted_macos(reference, &directory, deadline);
            }
            loop {
                if self.has_stop_proof(&directory, &run)? {
                    result = Ok(StopOutcome::Stopped);
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
        }
        let result = result?;
        sessions.remove(&reference.generation);
        self.backend.release(reference);
        run.framework_stop_confirmed = result == StopOutcome::Stopped;
        run.state = if result == StopOutcome::Stopped {
            VmState::Stopped
        } else {
            VmState::ExitedUnverified
        };
        save(&directory.join("run.json"), &run)?;
        Ok(result)
    }
    /// Run once after upgrading the driver, and again after any helper
    /// launched by an earlier build exits. Reports every instance whose
    /// current run has no stop evidence this build accepts and whose only
    /// stop evidence is an earlier helper build's proof. A stop already
    /// confirmed in the run record, a never-launched record and an earlier
    /// boot each still count, so such runs are not reported. Every instance
    /// is scanned: one whose evidence cannot be read or parsed is reported
    /// as `UpgradeState::UnreadableEvidence`, never as stopped. Only failing
    /// to list the instances or to take the root namespace lock fails the
    /// call. Changes nothing.
    pub fn upgrade_preflight(&self) -> Result<Vec<UpgradeFinding>> {
        let mut findings = Vec::new();
        for (id, directory) in self.instance_directories()? {
            findings.extend(self.preflight_instance(id, &directory)?);
        }
        Ok(findings)
    }

    /// One instance of the preflight. Only a failure to take the namespace
    /// lock, which every instance needs, is an error.
    fn preflight_instance(&self, id: Uuid, directory: &Path) -> Result<Option<UpgradeFinding>> {
        let finding = |run, state| {
            Ok(Some(UpgradeFinding {
                instance: id,
                run,
                state,
            }))
        };
        let unreadable = |run, file, fault| {
            finding(
                run,
                UpgradeState::UnreadableEvidence(UnreadableEvidence { file, fault }),
            )
        };
        let owner = {
            let _namespace = self.lock_namespace(std::time::Instant::now() + LOCK_BOUND)?;
            read_owner(directory)
        };
        let owner = match owner {
            Ok(Some(owner)) if owner.instance.installation == self.installation => owner,
            Ok(_) => return Ok(None),
            Err(fault) => return unreadable(None, EvidenceFile::Owner, fault),
        };
        let _lock = match self.lock_owned(&owner.instance) {
            Ok((lock, _, _)) => lock,
            // Destroyed since it was listed.
            Err(DriverError::Refused(ErrorCode::InstanceNotOwned)) => return Ok(None),
            Err(_) => {
                return unreadable(None, EvidenceFile::InstanceLock, EvidenceFault::Unreadable)
            }
        };
        let run = match read_evidence::<Run>(&directory.join("run.json")) {
            Ok(Some(run)) => run,
            Ok(None) => return Ok(None),
            Err(fault) => return unreadable(None, EvidenceFile::Run, fault),
        };
        if self.recorded_stop(&run) {
            return Ok(None);
        }
        match self.backend.legacy_proof_only(&run.reference, directory) {
            Ok(true) => finding(Some(run.reference), UpgradeState::LegacyStopProofOnly),
            Ok(false) => Ok(None),
            Err(evidence) => finding(
                Some(run.reference),
                UpgradeState::UnreadableEvidence(evidence),
            ),
        }
    }

    /// Every directory under the root named by an instance ID. Failing to
    /// read the root fails the listing.
    fn instance_directories(&self) -> Result<Vec<(Uuid, PathBuf)>> {
        let mut directories = Vec::new();
        for entry in fs::read_dir(&self.root).map_err(|_| unknown())? {
            let path = entry.map_err(|_| unknown())?.path();
            if let Some(id) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.parse::<Uuid>().ok())
            {
                directories.push((id, path));
            }
        }
        directories.sort_by_key(|(id, _)| *id);
        Ok(directories)
    }

    fn mutate(&self, reference: &RunRef, command: Request) -> Result<()> {
        let (_lock, directory, run) = self.lock_matching(reference)?;
        let cache = self.instance_sessions(reference.instance.id)?;
        let mut sessions = cache.lock().map_err(|_| unknown())?;
        let Attached::Live(session) = self.session(&mut sessions, &directory, &run)? else {
            return Err(DriverError::Refused(ErrorCode::InstanceIsStopped));
        };
        match session.call_with_bound(command, RPC_BOUND, self.supervisor)? {
            Reply::Ack => Ok(()),
            _ => Err(unknown()),
        }
    }
}

impl<B: Backend> Driver for AppleDriver<B> {
    fn for_supervisor(&self, owner: &SupervisorToken) -> Box<dyn Driver + '_> {
        let mut driver = self.clone();
        driver.supervisor = Some(*owner);
        Box::new(driver)
    }
    fn probe(&self) -> Result<Probe> {
        self.backend.probe()
    }
    fn list(&self) -> Result<Vec<Prepared>> {
        let mut owned = Vec::new();
        for (_, path) in self.instance_directories()? {
            let _namespace = self.lock_namespace(std::time::Instant::now() + LOCK_BOUND)?;
            if let Some(record) = load_owner(&path)? {
                if record.instance.installation == self.installation {
                    owned.push(record.prepared(&path));
                }
            }
        }
        owned.sort_by_key(|item| item.instance.id);
        Ok(owned)
    }
    fn prepare(&self, id: Uuid, spec: &VmSpec) -> Result<Prepared> {
        if spec.boot.is_windows() {
            return Err(DriverError::Refused(ErrorCode::WrongGuestOs));
        }
        if spec.network == crate::Network::Isolated || !spec.additional_devices.is_empty() {
            return Err(DriverError::Refused(ErrorCode::UnsupportedOrInvalidVmSpec));
        }
        let directory = self.directory(id);
        let existing = if spec.boot.is_macos() {
            // Read only until the media and host have passed preflight.
            load_owner(&directory)?
        } else {
            let _namespace = self.lock_namespace(std::time::Instant::now() + LOCK_BOUND)?;
            load_owner(&directory)?
        };
        if let Some(record) = existing {
            if record.instance.installation == self.installation && record.spec == *spec {
                authorize_supervisor(record.supervisor_verifier, self.supervisor)?;
                sync_directory(&self.root)?;
                return Ok(record.prepared(&directory));
            }
            return Err(DriverError::Refused(
                ErrorCode::InstanceOwnershipOrSpecDiffers,
            ));
        }
        if spec.boot.is_macos() {
            let Boot::MacOsRestore { restore } = &spec.boot else {
                return Err(DriverError::Refused(ErrorCode::MacOsRestoreRequired));
            };
            if spec.architecture != crate::Architecture::Aarch64 {
                return Err(DriverError::Refused(ErrorCode::WrongGuestOs));
            }
            if spec.network != crate::Network::None
                || spec.serial_log
                || !spec.disk.base.is_absolute()
            {
                return Err(DriverError::Refused(ErrorCode::UnsupportedOrInvalidVmSpec));
            }
            if self.supervisor.is_none() {
                return Err(DriverError::Refused(ErrorCode::SupervisorTokenRequired));
            }
            verify_restore_media(restore)?;
            self.backend.validate_macos_restore(spec)?;
        }
        let probe = self.probe()?;
        if !probe.architectures.contains(&spec.architecture)
            || spec.vcpus == 0
            || spec.vcpus > probe.limits.vcpus
            || spec.memory_mib == 0
            || spec.memory_mib > probe.limits.memory_mib
        {
            return Err(DriverError::Refused(ErrorCode::UnsupportedOrInvalidVmSpec));
        }
        let mut builder = tempfile::Builder::new();
        builder.prefix(".stage-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let stage = builder.tempdir_in(&self.root).map_err(|_| unknown())?;
        let record = Record {
            supervisor_verifier: self.supervisor.as_ref().map(SupervisorToken::verifier),
            instance: InstanceHandle::issue(self.installation, id),
            spec: spec.clone(),
            macos_generation: None,
            macos_session: None,
            macos_launch: None,
        };
        save(
            &stage.path().join("owner.json"),
            &OwnerFile::new(&record, record.supervisor_verifier.is_some()),
        )?;
        // A competing preparer cannot replace an already populated directory.
        let namespace = self.lock_namespace(std::time::Instant::now() + LOCK_BOUND)?;
        if fs::rename(stage.path(), &directory).is_err() {
            let existing = load_owner(&directory)?;
            drop(namespace);
            if let Some(existing) = existing {
                if existing.instance.installation == self.installation && existing.spec == *spec {
                    authorize_supervisor(existing.supervisor_verifier, self.supervisor)?;
                    sync_directory(&self.root)?;
                    return Ok(existing.prepared(&directory));
                }
                return Err(DriverError::Refused(
                    ErrorCode::InstanceOwnershipOrSpecDiffers,
                ));
            }
            return Err(unknown());
        }
        drop(namespace);
        sync_directory(&self.root)?;
        Ok(record.prepared(&directory))
    }
    fn start(&self, instance: &InstanceHandle) -> Result<RunRef> {
        self.start_inner(instance, false)
    }
    fn start_paused(&self, instance: &InstanceHandle) -> Result<RunRef> {
        self.start_inner(instance, true)
    }
    fn continuous_now(&self) -> Result<ContinuousInstant> {
        self.backend.now()
    }
    fn arm_deadline(&self, run: &RunRef, instant: ContinuousInstant, epoch: u64) -> Result<()> {
        self.mutate(
            run,
            Request::Arm {
                run: run.clone(),
                instant,
                epoch,
            },
        )
    }
    fn pause(&self, run: &RunRef) -> Result<()> {
        self.mutate(run, Request::Pause { run: run.clone() })
    }
    fn resume(&self, run: &RunRef) -> Result<()> {
        self.mutate(run, Request::Resume { run: run.clone() })
    }
    fn force_stop(&self, reference: &RunRef) -> Result<StopOutcome> {
        let deadline = Instant::now() + STOP_BOUND;
        let driver = self.clone();
        let reference = reference.clone();
        let (send, receive) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .spawn(move || {
                let _ = send.send(driver.stop_inner(&reference, deadline));
            })
            .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::StopTimedOut))?;
        receive
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::StopTimedOut))?
    }

    fn observe(&self, instance: &InstanceHandle) -> Result<Observation> {
        let (_lock, directory, owner) = match self.lock_owned(instance) {
            Ok(owned) => owned,
            Err(DriverError::Refused(ErrorCode::InstanceNotOwned)) => {
                return Ok(Observation::new(VmState::NotOwned, None))
            }
            Err(error) => return Err(error),
        };
        let run = match load_run(&directory, &owner) {
            Err(_) if owner.spec.boot.is_macos() => {
                return Ok(Observation::new(VmState::Unknown, owner.macos_generation))
            }
            result => result?,
        };
        match run {
            Some(run) => {
                // Reattaching revokes the helper's current controller, so an
                // ordinary handle reads only durable stop proof of a
                // protected run and reports anything else as unknown.
                let state = if owner.supervisor_verifier.is_some()
                    && authorize_supervisor(owner.supervisor_verifier, self.supervisor).is_err()
                {
                    if self.has_stop_proof(&directory, &run)? {
                        VmState::Stopped
                    } else {
                        VmState::Unknown
                    }
                } else {
                    // An unprotected instance's helper accepts no token.
                    let ordinary;
                    let driver = if owner.supervisor_verifier.is_none() && self.supervisor.is_some()
                    {
                        ordinary = Self {
                            supervisor: None,
                            ..self.clone()
                        };
                        &ordinary
                    } else {
                        self
                    };
                    let cache = self.instance_sessions(instance.id)?;
                    let mut sessions = cache.lock().map_err(|_| unknown())?;
                    driver.observe_run(&mut sessions, &directory, &run)?
                };
                Ok(Observation::new(state, Some(run.reference.generation)))
            }
            None => Ok(Observation::new(VmState::Stopped, None)),
        }
    }
    fn acknowledge_exit(&self, reference: &RunRef) -> Result<()> {
        let (_lock, directory, mut run) = self.lock_matching(reference)?;
        let cache = self.instance_sessions(reference.instance.id)?;
        let mut sessions = cache.lock().map_err(|_| unknown())?;
        match self.observe_run(&mut sessions, &directory, &run)? {
            VmState::Stopped => Ok(()),
            VmState::ExitedUnverified => {
                run.state = VmState::Stopped;
                save(&directory.join("run.json"), &run)
            }
            _ => Err(DriverError::Refused(ErrorCode::ExitNotAcknowledgeable)),
        }
    }
    fn destroy(&self, instance: &InstanceHandle) -> Result<()> {
        let (lock, directory, owner) = self.lock_owned(instance)?;
        authorize_supervisor(owner.supervisor_verifier, self.supervisor)?;
        let cache = self.instance_sessions(instance.id)?;
        let mut sessions = cache.lock().map_err(|_| unknown())?;
        if let Some(run) = load_run(&directory, &owner)? {
            if !matches!(
                self.observe_run(&mut sessions, &directory, &run)?,
                VmState::Stopped | VmState::ExitedUnverified
            ) {
                return Err(DriverError::Refused(
                    ErrorCode::InstanceStillHasALiveProcess,
                ));
            }
            if run.macos {
                self.backend
                    .reconcile_macos_slot(&run.reference, &directory)?;
            }
            sessions.remove(&run.reference.generation);
            self.backend.release(&run.reference);
        }
        self.sessions
            .lock()
            .map_err(|_| unknown())?
            .remove(&instance.id);
        let scratch = tempfile::tempdir_in(&self.root).map_err(|_| unknown())?;
        // Windows cannot rename a directory with an open descendant. Keep the
        // namespace locked across closing the instance lock and detaching it.
        let namespace = self.lock_namespace(std::time::Instant::now() + LOCK_BOUND)?;
        drop(lock);
        fs::rename(directory, scratch.path().join("instance")).map_err(|_| unknown())?;
        drop(namespace);
        sync_directory(&self.root)?;
        scratch
            .close()
            .map_err(|_| DriverError::Failed(ErrorCode::CannotRemoveDetachedInstanceFiles))
    }
    fn stop_bound(&self) -> Duration {
        STOP_BOUND
    }
}

#[cfg(target_os = "macos")]
mod native;
#[cfg(target_os = "macos")]
pub use native::NativeBackend;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_install_outcome_requires_a_durable_rename() {
        let directory = tempfile::tempdir().unwrap();
        let generation = Uuid::new_v4();
        let path = directory
            .path()
            .join(format!("mac-install-{generation}.json"));
        let installed = MacOsInstallation {
            generation,
            state: VmState::Installed,
            reason: None,
        };
        // Model the state after rename with both file data and name visible.
        fs::write(&path, serde_json::to_vec(&installed).unwrap()).unwrap();
        assert_eq!(
            read_install_outcome(directory.path(), generation, |file, _| {
                file.sync_all().unwrap();
                // Inject a failure after the file flush but before directory sync.
                Err(unknown())
            }),
            Err(install_outcome_unavailable())
        );
        assert_eq!(
            read_install_outcome(directory.path(), generation, |file, parent| {
                file.sync_all().map_err(|_| unknown())?;
                sync_directory(parent)
            })
            .unwrap(),
            Some(installed)
        );
    }

    #[test]
    fn apple_owner_record_roundtrips_with_legacy_compatibility() {
        crate::testing::assert_owner_golden::<Record>("apple", |record| {
            record.supervisor_verifier.is_some()
        });
    }

    struct NoHelper;

    impl Backend for NoHelper {
        fn probe(&self) -> Result<Probe> {
            unreachable!()
        }
        fn now(&self) -> Result<ContinuousInstant> {
            unreachable!()
        }
        fn launch(&self, _: &RunRef, _: &Path) -> Result<Box<dyn Channel>> {
            unreachable!()
        }
        fn recover(&self, _: &RunRef, _: &Path, _: Option<SupervisorToken>) -> Result<Recovery> {
            unreachable!()
        }
    }

    #[test]
    fn dropping_a_lock_releases_an_inherited_description() {
        let mut builder = tempfile::Builder::new();
        builder.prefix("apple-lock-test-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let root = builder.tempdir().unwrap();
        let driver = AppleDriver::new(root.path().to_owned(), Uuid::new_v4(), NoHelper).unwrap();
        let now = std::time::Instant::now;
        let namespace = driver.lock_namespace(now()).unwrap();
        assert!(driver.lock_namespace(now()).is_err());
        // Like a helper spawn before exec, a duplicate keeps the same open file
        // description alive after the driver's descriptor is closed.
        let inherited = namespace.0.try_clone().unwrap();
        drop(namespace);
        driver.lock_namespace(now()).unwrap();
        drop(inherited);
    }

    #[test]
    fn unknown_handles_do_not_allocate_locks_or_session_entries() {
        let mut builder = tempfile::Builder::new();
        builder.prefix("apple-lock-test-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let root = builder.tempdir().unwrap();
        let installation = Uuid::new_v4();
        let driver = AppleDriver::new(root.path().to_owned(), installation, NoHelper).unwrap();
        for id in 0..32 {
            let handle = InstanceHandle::issue(installation, Uuid::from_u128(id));
            assert_eq!(driver.observe(&handle).unwrap().state, VmState::NotOwned);
            assert_eq!(
                driver.start(&handle),
                Err(DriverError::Refused(ErrorCode::InstanceNotOwned))
            );
        }
        assert!(driver.sessions.lock().unwrap().is_empty());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }
}
