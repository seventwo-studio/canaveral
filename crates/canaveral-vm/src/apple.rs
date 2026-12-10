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
    /// Request termination of the identified helper and check for exit within
    /// the supplied budget.
    fn terminate(&mut self, limit: Duration) -> io::Result<bool>;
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
    fn probe(&self) -> Result<Probe>;
    fn validate_macos_restore(&self, _spec: &VmSpec) -> Result<()> {
        Err(DriverError::Refused(ErrorCode::MacOsRestoreUnsupported))
    }
    fn now(&self) -> Result<ContinuousInstant>;
    fn launch(&self, run: &RunRef, directory: &Path) -> Result<Box<dyn Channel>>;
    fn recover(
        &self,
        run: &RunRef,
        directory: &Path,
        owner: Option<SupervisorToken>,
    ) -> Result<Recovery>;
    fn stopped_proof(&self, _run: &RunRef, _directory: &Path) -> Result<bool> {
        Ok(false)
    }
    fn recover_unstarted_macos(&self, _run: &RunRef, _directory: &Path) -> Result<()> {
        Err(unknown())
    }
    fn reconcile_macos_slot(&self, _run: &RunRef, _directory: &Path) -> Result<()> {
        Ok(())
    }
}

/// Durable result of an explicit install request, independent of VM power state.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MacOsInstallation {
    pub generation: Uuid,
    pub state: VmState,
    pub reason: Option<ErrorCode>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    supervisor_verifier: Option<[u8; 32]>,
    instance: InstanceHandle,
    spec: VmSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    macos_generation: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    macos_session: Option<MacOsBootSession>,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    macos: bool,
}

fn load_run(directory: &Path, owner: &Record) -> Result<Option<Run>> {
    let run = load::<Run>(&directory.join("run.json"))?;
    if owner.spec.boot.is_macos()
        && (owner.macos_generation != run.as_ref().map(|run| run.reference.generation)
            || run
                .as_ref()
                .is_some_and(|run| !run.macos || run.reference.instance != owner.instance))
    {
        return Err(unknown());
    }
    Ok(run)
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
        let frame = self
            .channel
            .exchange(
                Frame {
                    id: self.sequence,
                    owner,
                    message,
                },
                bound,
            )
            .map_err(|_| unknown())?;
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
    match File::open(path) {
        Ok(file) => serde_json::from_reader(file)
            .map(Some)
            .map_err(|_| unknown()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(unknown()),
    }
}

fn load_owner(directory: &Path) -> Result<Option<Record>> {
    let owner = load::<OwnerFile<Record>>(&directory.join("owner.json"))?
        .map(|file| file.into_record(|record| record.supervisor_verifier.is_some()))
        .transpose()
        .map_err(|_| unknown())?;
    if owner.is_none()
        && (directory
            .join("mac-platform.json")
            .try_exists()
            .map_err(|_| unknown())?
            || load::<Run>(&directory.join("run.json"))?.is_some_and(|run| run.macos))
    {
        return Err(unknown());
    }
    Ok(owner)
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

    fn lock_namespace(&self, limit: std::time::Instant) -> Result<File> {
        let lock = Self::open_lock(&self.root.join(".instance-namespace.lock"))?;
        while !Self::try_lock_file(&lock)? {
            Self::wait_for_lock(limit)?;
        }
        Ok(lock)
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

    fn lock_owned(&self, instance: &InstanceHandle) -> Result<(File, PathBuf, Record)> {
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
                let (directory, owner) = self.owned(instance)?;
                let lock = Self::open_lock(&directory.join("instance.lock"))?;
                if Self::try_lock_file(&lock)? {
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
        // Legacy records used Stopped for both confirmed and acknowledged exits.
        if run.state == VmState::Stopped
            && (run.framework_stop_confirmed
                || (!run.macos && self.backend.helper_exit_proves_containment()))
        {
            return Ok(true);
        }
        self.backend.stopped_proof(&run.reference, directory)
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

    fn lock_matching(&self, reference: &RunRef) -> Result<(File, PathBuf, Run)> {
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
    ) -> Result<Option<&'a mut Session>> {
        use std::collections::hash_map::Entry;
        if sessions
            .get(&run.reference.generation)
            .is_some_and(|session| session.channel.broken())
        {
            sessions.remove(&run.reference.generation);
        }
        let entry = match sessions.entry(run.reference.generation) {
            Entry::Occupied(entry) => return Ok(Some(entry.into_mut())),
            Entry::Vacant(entry) => entry,
        };
        match self
            .backend
            .recover(&run.reference, directory, self.supervisor)?
        {
            Recovery::Connected(channel) => Ok(Some(entry.insert(Session::open(channel)?))),
            Recovery::Reaped => Ok(None),
            Recovery::Unknown => Err(unknown()),
        }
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
            let Some(session) = self.session(sessions, directory, run)? else {
                self.backend.release(&run.reference);
                return self.helper_exit(run).map(|_| VmState::ExitedUnverified);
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
        // A terminal helper can publish its proof while a pipe or attach closes.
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
        if self.supervisor.is_some() && !supervised {
            return Err(DriverError::Refused(ErrorCode::DeadlineRequired));
        }
        let cache = self.instance_sessions(instance.id)?;
        let mut sessions = cache.lock().map_err(|_| unknown())?;
        if let Some(run) = load_run(&directory, &owner)? {
            match self.observe_run(&mut sessions, &directory, &run)? {
                VmState::Stopped => {
                    if run.macos {
                        self.backend
                            .reconcile_macos_slot(&run.reference, &directory)?;
                    }
                    sessions.remove(&run.reference.generation);
                    self.backend.release(&run.reference);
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
                    let session = self
                        .session(&mut sessions, &directory, &run)?
                        .ok_or_else(unknown)?;
                    if session.call(Request::Start {
                        run: run.reference.clone(),
                    })? != Reply::Ack
                    {
                        return Err(unknown());
                    }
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
        let mut run = Run {
            reference: reference.clone(),
            supervised,
            state: VmState::LaunchUnknown,
            framework_stop_confirmed: false,
            macos: owner.spec.boot.is_macos(),
        };
        save(&directory.join("run.json"), &run)?;
        if run.macos {
            owner.macos_generation = Some(reference.generation);
            owner.macos_session = None;
            save(&directory.join("owner.json"), &OwnerFile::new(&owner, true))?;
        }
        let channel = match self.backend.launch(&reference, &directory) {
            Err(error @ DriverError::Failed(_))
            | Err(error @ DriverError::Refused(ErrorCode::MacOsRestoreCloneUnavailable)) => {
                run.state = VmState::Stopped;
                // This backend error guarantees no helper launch occurred.
                run.framework_stop_confirmed = run.macos;
                save(&directory.join("run.json"), &run)?;
                return Err(error);
            }
            result => result?,
        };
        let mut session = Session::open(channel)?;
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
        let result = configured.and_then(|reply| {
            if reply != Reply::Ack {
                return Err(unknown());
            }
            if !supervised
                && session.call(Request::Start {
                    run: reference.clone(),
                })? != Reply::Ack
            {
                return Err(unknown());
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
        if run.macos
            && self
                .backend
                .recover_unstarted_macos(reference, &directory)
                .is_ok()
            && self.has_stop_proof(&directory, &run)?
        {
            sessions.remove(&reference.generation);
            self.backend.release(reference);
            return Ok(StopOutcome::Stopped);
        }
        if run.state == VmState::ExitedUnverified {
            return self.helper_exit(&run);
        }
        let mut reaped = false;
        let result = (|| {
            if let Some(session) = self.session(&mut sessions, &directory, &run)? {
                if session.channel.reaped().map_err(|_| unknown())? {
                    reaped = true;
                    self.helper_exit(&run)
                } else {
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
                        _ if self.has_stop_proof(&directory, &run)? => Ok(StopOutcome::Stopped),
                        _ if !run.macos
                            && session
                                .channel
                                .terminate(
                                    (STOP_BOUND - RPC_BOUND)
                                        .min(deadline.saturating_duration_since(Instant::now())),
                                )
                                .map_err(|_| unknown())? =>
                        {
                            reaped = true;
                            self.helper_exit(&run)
                        }
                        _ => Err(DriverError::OutcomeUnknown(
                            ErrorCode::CannotVerifyWorkloadStop,
                        )),
                    }
                }
            } else {
                reaped = true;
                self.helper_exit(&run)
            }
        })();
        let mut result = result;
        if result.is_err() {
            loop {
                if self.has_stop_proof(&directory, &run)? {
                    result = Ok(StopOutcome::Stopped);
                    break;
                }
                // A macOS helper may still be stopping the installer VM
                // after it replies OutcomeUnknown. Wait only for durable
                // proof of this generation within the original stop budget.
                let remaining = deadline.saturating_duration_since(Instant::now());
                if !run.macos || remaining.is_zero() {
                    break;
                }
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
        }
        if reaped || result.is_ok() {
            sessions.remove(&reference.generation);
            self.backend.release(reference);
        }
        let result = result?;
        run.framework_stop_confirmed = result == StopOutcome::Stopped;
        run.state = if result == StopOutcome::Stopped {
            VmState::Stopped
        } else {
            VmState::ExitedUnverified
        };
        save(&directory.join("run.json"), &run)?;
        Ok(result)
    }
    fn mutate(&self, reference: &RunRef, command: Request) -> Result<()> {
        let (_lock, directory, run) = self.lock_matching(reference)?;
        let cache = self.instance_sessions(reference.instance.id)?;
        let mut sessions = cache.lock().map_err(|_| unknown())?;
        let session = self
            .session(&mut sessions, &directory, &run)?
            .ok_or(DriverError::Refused(ErrorCode::InstanceIsStopped))?;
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
        for entry in fs::read_dir(&self.root).map_err(|_| unknown())? {
            let path = entry.map_err(|_| unknown())?.path();
            if !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.parse::<Uuid>().is_ok())
            {
                continue;
            }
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
                let state = if owner.supervisor_verifier.is_some()
                    && authorize_supervisor(owner.supervisor_verifier, self.supervisor).is_err()
                {
                    if self.has_stop_proof(&directory, &run)? {
                        VmState::Stopped
                    } else {
                        VmState::Unknown
                    }
                } else {
                    let cache = self.instance_sessions(instance.id)?;
                    let mut sessions = cache.lock().map_err(|_| unknown())?;
                    self.observe_run(&mut sessions, &directory, &run)?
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
