use super::*;
use crate::{
    apple_protocol::{self, FIFO_FRAME_LIMIT},
    Architecture, Limits,
};
use std::{
    os::unix::process::CommandExt,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Weak,
    },
    thread,
    time::Instant,
};

const FIFO_NAMES: [&str; 2] = ["attach.in", "attach.out"];
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const KEEPALIVE_BOUND: Duration = Duration::from_millis(500);
/// How long an unconfigured helper may take to exit on its own, and then to
/// be reaped after it is killed. A new launch also waits this long for the
/// previous helper of its instance to be gone.
const END_BOUND: Duration = Duration::from_secs(1);
const REAP_INTERVAL: Duration = Duration::from_millis(20);
/// The shared name earlier helper builds wrote a bare generation to. This
/// build never accepts it as stop proof; see `legacy_stop_proof`.
const LEGACY_STOP_PROOF: &str = "framework-stopped.json";

fn macos_recovery_proof_path(directory: &Path, generation: Uuid) -> PathBuf {
    directory.join(format!("macos-recovered-stop-{generation}.json"))
}

/// Each helper publishes stop proof under a name for its own launch
/// generation, so a helper of one generation can never replace another
/// generation's proof.
fn stop_proof_path(directory: &Path, generation: Uuid) -> PathBuf {
    directory.join(format!("framework-stopped-{generation}.json"))
}

/// Serialize the FIFO byte streams within this process. Mark the previous
/// channel superseded only after the helper acknowledges an attach.
type Gate = Mutex<Option<Weak<AtomicBool>>>;
static CONTROLLERS: LazyLock<Mutex<HashMap<Uuid, Weak<Gate>>>> = LazyLock::new(Mutex::default);

fn gate(generation: Uuid) -> Result<Arc<Gate>> {
    let mut gates = CONTROLLERS.lock().map_err(|_| unknown())?;
    gates.retain(|_, gate| gate.strong_count() > 0);
    if let Some(gate) = gates.get(&generation).and_then(Weak::upgrade) {
        return Ok(gate);
    }
    let gate = Arc::new(Gate::default());
    gates.insert(generation, Arc::downgrade(&gate));
    Ok(gate)
}

enum Wire {
    Stdio {
        input: ChildStdin,
        output: ChildStdout,
    },
    Fifo(FifoChannel),
}

enum Process {
    /// A helper this process launched for the instance in `directory`. The
    /// handle is kept until the child is reaped, so its PID cannot be reused
    /// while this process may still signal it.
    Child {
        child: Mutex<Child>,
        directory: PathBuf,
    },
    Watched(HelperIdentity, ProcessProbe),
}

impl Process {
    /// True only once an owned child is definitely reaped. A poisoned lock
    /// or a failed wait counts as still running, so a helper whose exit
    /// cannot be confirmed keeps blocking its instance's next launch. A
    /// watched helper is never reaped by this process.
    fn reaped(&self) -> bool {
        match self {
            Process::Child { child, .. } => child
                .lock()
                .is_ok_and(|mut child| child_reaped(&mut child).unwrap_or(false)),
            Process::Watched(..) => false,
        }
    }
}

/// Whether an owned child has been reaped. `ECHILD` means it is no longer a
/// child of this process, which only a completed wait can cause.
fn child_reaped(child: &mut Child) -> io::Result<bool> {
    match child.try_wait() {
        Ok(status) => Ok(status.is_some()),
        Err(error) if error.raw_os_error() == Some(libc::ECHILD) => Ok(true),
        Err(error) => Err(error),
    }
}

struct ControlChannel {
    wire: Mutex<Option<Wire>>,
    gate: Arc<Gate>,
    process: Arc<Process>,
    broken: Arc<AtomicBool>,
}

impl ControlChannel {
    fn new(wire: Wire, gate: Arc<Gate>, process: Process) -> Self {
        Self {
            wire: Mutex::new(Some(wire)),
            gate,
            process: Arc::new(process),
            broken: Arc::new(AtomicBool::new(false)),
        }
    }

    fn keepalive(channel: &Arc<Self>) -> io::Result<()> {
        let channel = Arc::downgrade(channel);
        thread::Builder::new().spawn(move || loop {
            thread::sleep(KEEPALIVE_INTERVAL);
            let Some(channel) = channel.upgrade() else {
                break;
            };
            if channel.broken.load(Ordering::Acquire) {
                break;
            }
            // The helper measures idleness after an operation completes.
            // A busy gate therefore needs no concurrent keepalive.
            let Ok(_gate) = channel.gate.try_lock() else {
                continue;
            };
            let result = channel.exchange_locked(
                Frame {
                    id: Uuid::new_v4().as_u64_pair().0,
                    session: None,
                    owner: None,
                    message: Request::Hello {
                        versions: vec![VERSION, LEGACY_VERSION],
                    },
                },
                KEEPALIVE_BOUND,
            );
            // The helper's supported versions are fixed for a run, so this
            // renegotiates the version the session already uses.
            if !matches!(
                result,
                Ok(Frame {
                    message: Reply::Hello {
                        version: VERSION | LEGACY_VERSION
                    },
                    ..
                })
            ) {
                channel.close();
                break;
            }
        })?;
        Ok(())
    }

    fn exchange_locked(&self, frame: Frame<Request>, limit: Duration) -> io::Result<Frame<Reply>> {
        let mut wire = self.wire.lock().map_err(|_| io::ErrorKind::Other)?;
        if self.broken.load(Ordering::Acquire) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let deadline = Instant::now() + limit;
        let id = frame.id;
        let result = match wire.as_mut().ok_or(io::ErrorKind::NotConnected)? {
            Wire::Stdio { input, output } => apple_protocol::write(
                Budgeted {
                    file: input,
                    deadline,
                },
                &frame,
            )
            .and_then(|_| {
                apple_protocol::read(Budgeted {
                    file: output,
                    deadline,
                })
            }),
            Wire::Fifo(fifo) => fifo.exchange(frame, limit),
        };
        let result = result.and_then(|reply| {
            if reply.id == id {
                Ok(reply)
            } else {
                Err(io::ErrorKind::InvalidData.into())
            }
        });
        if result.as_ref().is_err()
            || result.as_ref().is_ok_and(|reply| {
                reply.message == Reply::Error(DriverError::Refused(ErrorCode::InstanceNotOwned))
            })
        {
            self.broken.store(true, Ordering::Release);
            wire.take();
        }
        result
    }

    fn close(&self) {
        self.broken.store(true, Ordering::Release);
        if let Ok(mut wire) = self.wire.lock() {
            wire.take();
        }
    }
}

impl Drop for ControlChannel {
    fn drop(&mut self) {
        reap_in_background(self.process.clone());
    }
}

impl Channel for Arc<ControlChannel> {
    fn exchange(&mut self, frame: Frame<Request>, limit: Duration) -> io::Result<Frame<Reply>> {
        let started = Instant::now();
        let _gate = self.gate.lock().map_err(|_| io::ErrorKind::Other)?;
        self.exchange_locked(frame, limit.saturating_sub(started.elapsed()))
    }

    fn broken(&self) -> bool {
        self.broken.load(Ordering::Acquire)
    }

    fn reaped(&mut self) -> io::Result<bool> {
        match &*self.process {
            Process::Child { child, .. } => {
                child_reaped(&mut *child.lock().map_err(|_| io::ErrorKind::Other)?)
            }
            Process::Watched(helper, probe) => probe.running(helper).map(|running| !running),
        }
    }
}

fn name_controller(current: &mut Option<Weak<AtomicBool>>, channel: &ControlChannel) {
    if let Some(previous) = current
        .replace(Arc::downgrade(&channel.broken))
        .and_then(|previous| previous.upgrade())
    {
        previous.store(true, Ordering::Release);
    }
}

/// Keeps control of owned child pipes if the driver object is reconstructed
/// within the host process. After process loss, an unproved run stays unknown.
#[derive(Clone)]
pub struct NativeBackend {
    helper: PathBuf,
    live: Arc<Mutex<HashMap<Uuid, Arc<ControlChannel>>>>,
    attached: Arc<Mutex<HashMap<Uuid, Arc<ControlChannel>>>>,
    #[cfg(any(test, feature = "testing"))]
    test_boot_session: Option<Uuid>,
    #[cfg(feature = "testing")]
    test_boot_session_unreadable: bool,
    #[cfg(feature = "testing")]
    test_signal_fails: bool,
    #[cfg(feature = "testing")]
    test_process_error: Option<i32>,
    #[cfg(test)]
    test_host_identity: Option<Uuid>,
}

impl NativeBackend {
    pub fn new(helper: PathBuf) -> Result<Self> {
        if !helper.is_absolute() {
            return Err(DriverError::Refused(ErrorCode::InvalidHostPath));
        }
        Ok(Self {
            helper,
            live: Arc::default(),
            attached: Arc::default(),
            #[cfg(any(test, feature = "testing"))]
            test_boot_session: None,
            #[cfg(feature = "testing")]
            test_boot_session_unreadable: false,
            #[cfg(feature = "testing")]
            test_signal_fails: false,
            #[cfg(feature = "testing")]
            test_process_error: None,
            #[cfg(test)]
            test_host_identity: None,
        })
    }

    #[cfg(feature = "testing")]
    pub fn with_test_boot_session(mut self, boot: Uuid) -> Self {
        self.test_boot_session = Some(boot);
        self
    }

    /// Behave as if reading the current boot session failed.
    #[cfg(feature = "testing")]
    pub fn with_test_boot_session_unreadable(mut self) -> Self {
        self.test_boot_session_unreadable = true;
        self
    }

    /// Behave as if signalling an unconfigured helper failed, so it outlives
    /// the foreground cleanup and is left to the background reaper.
    #[cfg(feature = "testing")]
    pub fn with_test_signal_failure(mut self) -> Self {
        self.test_signal_fails = true;
        self
    }

    /// Behave as if every kernel process-information query about a recorded
    /// helper failed with `errno`, as it does for another user's process.
    #[cfg(feature = "testing")]
    pub fn with_test_process_error(mut self, errno: i32) -> Self {
        self.test_process_error = Some(errno);
        self
    }

    fn probe(&self) -> ProcessProbe {
        ProcessProbe {
            #[cfg(feature = "testing")]
            fail_with: self.test_process_error,
        }
    }

    fn signals(&self) -> bool {
        #[cfg(feature = "testing")]
        if self.test_signal_fails {
            return false;
        }
        true
    }

    /// Whether a helper launched for an earlier generation of the instance in
    /// `directory` may still run: a child of this process that is not yet
    /// reaped, or the recorded helper identity of the last launch.
    fn previous_helper_alive(&self, directory: &Path) -> io::Result<bool> {
        let owned = |process: &Process| {
            matches!(process, Process::Child { directory: owner, .. } if owner == directory)
                && !process.reaped()
        };
        // Take the locks one at a time: dropping a channel under the `live`
        // lock registers its child with the reaper.
        let pending = REAPER
            .lock()
            .map_err(|_| io::ErrorKind::Other)?
            .children
            .iter()
            .any(|process| owned(process));
        let live = || -> io::Result<bool> {
            Ok(self
                .live
                .lock()
                .map_err(|_| io::ErrorKind::Other)?
                .values()
                .any(|channel| owned(&channel.process)))
        };
        if pending || live()? {
            return Ok(true);
        }
        // The earlier-boot rule comes first, from the evidence observation
        // uses. Every launch rewrites `attach.json` before it spawns a
        // helper, so a rendezvous from an earlier host boot means no helper
        // for this instance has been spawned in this boot, whatever
        // `helper-process.json` holds. Unreadable boot evidence establishes
        // nothing and leaves the identity rules below.
        let owner = load_owner(directory).map_err(|_| io::ErrorKind::InvalidData)?;
        let earlier_boot = if let Some(owner) = owner.filter(|owner| owner.spec.boot.is_macos()) {
            owner
                .macos_session
                .zip(owner.macos_generation)
                .is_some_and(|(session, generation)| {
                    self.host_identity().ok() == Some(session.host)
                        && self
                            .boot_session()
                            .is_ok_and(|boot| !boot.is_nil() && boot != session.boot)
                        && self.stop_evidence(
                            &RunRef {
                                instance: owner.instance.clone(),
                                generation,
                            },
                            directory,
                        ) == Ok(true)
                })
        } else {
            self.earlier_boot(directory, None) == Ok(true)
        };
        if earlier_boot {
            return Ok(false);
        }
        let (_, helper) =
            match load::<(Uuid, HelperIdentity)>(&directory.join("helper-process.json")) {
                Ok(None) => return Ok(false),
                Ok(Some(recorded)) => recorded,
                Err(_) => return Err(io::ErrorKind::InvalidData.into()),
            };
        // Any doubt, including a refused query, is an error and refuses
        // the launch: see `ProcessProbe::running`.
        self.probe().running(&helper)
    }

    /// The earlier-boot rule shared by observation and relaunch admission:
    /// true only when `attach.json` is readable and valid, names
    /// `generation` (any generation when `None`), and records a boot
    /// session other than the current one, which must also be readable.
    fn earlier_boot(
        &self,
        directory: &Path,
        generation: Option<Uuid>,
    ) -> std::result::Result<bool, UnreadableEvidence> {
        let Some(record) = load_rendezvous(directory)
            .map_err(|fault| evidence(EvidenceFile::Rendezvous, fault))?
        else {
            return Ok(false);
        };
        if generation.is_some_and(|generation| generation != record.generation) {
            return Ok(false);
        }
        let boot = self
            .boot_session()
            .map_err(|_| evidence(EvidenceFile::BootSession, EvidenceFault::Unreadable))?;
        Ok(record.boot != boot)
    }

    /// Whether this build's stop evidence establishes the run stopped, or
    /// which evidence could not be used. The earlier-boot rule comes first,
    /// as in relaunch admission, so an earlier-boot rendezvous establishes
    /// the stop whatever the proof and identity files hold.
    fn stop_evidence(
        &self,
        run: &RunRef,
        directory: &Path,
    ) -> std::result::Result<bool, UnreadableEvidence> {
        let unreadable = |file| evidence(file, EvidenceFault::Unreadable);
        let owner = load_owner(directory).map_err(|_| unreadable(EvidenceFile::Owner))?;
        let macos_owner = owner.filter(|owner| owner.spec.boot.is_macos());
        let earlier = if let Some(owner) = &macos_owner {
            if owner.instance != run.instance || owner.macos_generation != Some(run.generation) {
                return Ok(false);
            }
            self.macos_stop_evidence(run, directory, owner)
        } else {
            self.earlier_boot(directory, Some(run.generation))
        };
        if earlier == Ok(true) {
            return Ok(true);
        }
        let proof = read_evidence::<serde_json::Value>(&stop_proof_path(directory, run.generation))
            .map_err(|fault| evidence(EvidenceFile::StopProof, fault))?
            .and_then(|value| serde_json::from_value::<StopProof>(value).ok());
        if let Some(proof) = proof.filter(|proof| proof.generation == run.generation) {
            if read_evidence::<(Uuid, HelperIdentity)>(&directory.join("helper-process.json"))
                .map_err(|fault| evidence(EvidenceFile::HelperProcess, fault))?
                .is_some_and(|(generation, helper)| {
                    generation == run.generation && helper.pid == proof.helper_pid
                })
            {
                if macos_owner.is_some() {
                    sync_directory(directory).map_err(|_| unreadable(EvidenceFile::StopProof))?;
                }
                return Ok(true);
            }
        }
        earlier
    }

    fn macos_stop_evidence(
        &self,
        run: &RunRef,
        directory: &Path,
        owner: &Record,
    ) -> std::result::Result<bool, UnreadableEvidence> {
        #[derive(Deserialize)]
        struct Attestation {
            run: RunRef,
            session: MacOsBootSession,
            reason: String,
        }
        let unreadable = || evidence(EvidenceFile::StopProof, EvidenceFault::Unreadable);
        let recovered =
            read_evidence::<RunRef>(&macos_recovery_proof_path(directory, run.generation))
                .map_err(|fault| evidence(EvidenceFile::StopProof, fault))?;
        let attestation = read_evidence::<Attestation>(&directory.join("macos-operator-stop.json"))
            .map_err(|fault| evidence(EvidenceFile::StopProof, fault))?;
        if recovered.as_ref() == Some(run)
            || attestation.is_some_and(|receipt| {
                receipt.run == *run
                    && !receipt.reason.trim().is_empty()
                    && receipt.reason.len() <= 4096
                    && !receipt.session.boot.is_nil()
                    && self.host_identity().ok() == Some(receipt.session.host)
            })
        {
            sync_directory(directory).map_err(|_| unreadable())?;
            return Ok(true);
        }
        let Some(session) = &owner.macos_session else {
            return Ok(false);
        };
        let host = self.host_identity().map_err(|_| unreadable())?;
        let boot = self
            .boot_session()
            .map_err(|_| evidence(EvidenceFile::BootSession, EvidenceFault::Unreadable))?;
        Ok(!host.is_nil()
            && !boot.is_nil()
            && session.host == host
            && !session.boot.is_nil()
            && session.boot != boot
            && self
                .run_slot_tool(
                    "--macos-verify-reboot",
                    run,
                    directory,
                    Self::slot_tool_deadline(),
                )
                .is_ok())
    }

    fn boot_session(&self) -> Result<Uuid> {
        #[cfg(feature = "testing")]
        if self.test_boot_session_unreadable {
            return Err(DriverError::OutcomeUnknown(ErrorCode::CannotReadBootId));
        }
        #[cfg(any(test, feature = "testing"))]
        if let Some(boot) = self.test_boot_session {
            return Ok(boot);
        }
        boot_session()
    }

    fn host_identity(&self) -> Result<Uuid> {
        #[cfg(test)]
        if let Some(host) = self.test_host_identity {
            return Ok(host);
        }
        host_identity()
    }
}

impl Backend for NativeBackend {
    fn validate_macos_restore(&self, spec: &VmSpec) -> Result<()> {
        if let Boot::MacOsRestore { restore } = &spec.boot {
            self.verify_restore_policy(restore)?;
        }
        let refuse = |code| DriverError::Refused(code);
        let mut child = Command::new(&self.helper)
            .arg("--macos-preflight")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| refuse(ErrorCode::MacOsRestoreUnsupported))?;
        let validation = (|| {
            serde_json::to_writer(child.stdin.take().ok_or_else(unknown)?, spec)
                .map_err(|_| refuse(ErrorCode::MacOsRestoreUnsupported))?;
            let deadline = Instant::now() + Duration::from_secs(300);
            loop {
                if let Some(status) = child.try_wait().map_err(|_| unknown())? {
                    return match status.code() {
                        Some(0) => Ok(()),
                        Some(3) => Err(refuse(ErrorCode::WrongGuestOs)),
                        Some(4) => Err(refuse(ErrorCode::MacOsRestoreUnverified)),
                        Some(6) => Err(refuse(ErrorCode::MacOsRestoreCloneUnavailable)),
                        Some(7) => Err(refuse(ErrorCode::MacOsRestoreTimedOut)),
                        _ => Err(refuse(ErrorCode::MacOsRestoreUnsupported)),
                    };
                }
                if Instant::now() >= deadline {
                    return Err(refuse(ErrorCode::MacOsRestoreTimedOut));
                }
                thread::sleep(Duration::from_millis(20));
            }
        })();
        if validation.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        validation
    }
    fn probe(&self) -> Result<Probe> {
        let mut supported: libc::c_int = 0;
        let mut size = std::mem::size_of_val(&supported);
        // SAFETY: sysctl receives writable storage of exactly the supplied size.
        let ok = unsafe {
            libc::sysctlbyname(
                c"kern.hv_support".as_ptr(),
                (&mut supported as *mut libc::c_int).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } == 0
            && supported != 0;
        Ok(Probe {
            architectures: if ok {
                vec![if cfg!(target_arch = "aarch64") {
                    Architecture::Aarch64
                } else {
                    Architecture::X86_64
                }]
            } else {
                vec![]
            },
            accelerator_present: ok,
            limits: Limits {
                vcpus: 64,
                memory_mib: 1 << 20,
            },
            supervised_deadlines: true,
            driver_version: env!("CARGO_PKG_VERSION").into(),
        })
    }

    fn now(&self) -> Result<ContinuousInstant> {
        #[repr(C)]
        struct Timebase {
            numer: u32,
            denom: u32,
        }
        unsafe extern "C" {
            fn mach_continuous_time() -> u64;
            fn mach_timebase_info(info: *mut Timebase) -> i32;
        }
        let mut scale = Timebase { numer: 0, denom: 0 };
        // SAFETY: the OS writes a timebase into valid storage and returns a clock count.
        let ticks = unsafe {
            if mach_timebase_info(&mut scale) != 0 || scale.denom == 0 {
                return Err(DriverError::Failed(ErrorCode::DeadlineUnsupported));
            }
            mach_continuous_time()
        };
        let nanos =
            u64::try_from(u128::from(ticks) * u128::from(scale.numer) / u128::from(scale.denom))
                .map_err(|_| DriverError::Failed(ErrorCode::DeadlineIsOutOfRange))?;
        Ok(ContinuousInstant::from_elapsed(Duration::from_nanos(nanos)))
    }

    fn launch(&self, run: &RunRef, directory: &Path) -> Result<Box<dyn Channel>> {
        // Nothing has been spawned yet, so refusing here proves the
        // generation never ran.
        private_directory(directory)
            .map_err(|_| DriverError::Failed(ErrorCode::StateDirectoryMustBeOwnerOnly))?;
        let boot = self
            .boot_session()
            .map_err(|_| DriverError::Failed(ErrorCode::CannotLaunchWatchdog))?;
        let host = self.record_macos_session(run, directory, boot)?;
        let rendezvous = || -> Result<Arc<Gate>> {
            let mut fifos = Vec::new();
            for name in FIFO_NAMES {
                let path = directory.join(name);
                if let Err(error) = fs::remove_file(&path) {
                    if error.kind() != io::ErrorKind::NotFound {
                        return Err(unknown());
                    }
                }
                let file = private_fifo(&path, true).map_err(|_| unknown())?;
                fifos.push(FifoIdentity::of(&file.metadata().map_err(|_| unknown())?));
            }
            remove_stale_proofs(directory, run.generation);
            let gate = gate(run.generation)?;
            save(
                &directory.join("attach.json"),
                &Rendezvous {
                    generation: run.generation,
                    boot,
                    host,
                    ticket: Uuid::new_v4(),
                    fifos,
                },
            )?;
            Ok(gate)
        };
        let gate =
            rendezvous().map_err(|_| DriverError::Failed(ErrorCode::CannotLaunchWatchdog))?;
        let mut command = Command::new(&self.helper);
        // The generation is the helper's immutable launch binding: it accepts
        // only a rendezvous for this generation and publishes stop proof only
        // for it, whatever a later launch writes to the shared names.
        command
            .arg(std::process::id().to_string())
            .arg(run.generation.to_string())
            .current_dir(directory)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // SAFETY: Darwin's fd-table limit query and fcntl require no heap or
        // inherited runtime locks. Preserve stdio and mark all higher fds.
        unsafe {
            command.pre_exec(|| {
                let limit = libc::getdtablesize();
                for fd in 3..limit {
                    if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                        let error = io::Error::last_os_error();
                        if error.raw_os_error() != Some(libc::EBADF) {
                            return Err(error);
                        }
                    }
                }
                Ok(())
            });
        }
        // std reaps a child whose exec failed before spawn returns an error,
        // so an error here means no helper process exists for this generation.
        let mut child = command
            .spawn()
            .map_err(|_| DriverError::Failed(ErrorCode::CannotLaunchWatchdog))?;
        let record_identity = ProcessProbe::default()
            .identity(child.id())
            .ok()
            .flatten()
            .ok_or_else(unknown)
            .and_then(|helper| {
                save(
                    &directory.join("helper-process.json"),
                    &(run.generation, helper),
                )
            });
        let wire = record_identity.and_then(|_| {
            let input = child.stdin.take().ok_or_else(unknown)?;
            let output = child.stdout.take().ok_or_else(unknown)?;
            use std::os::fd::AsRawFd;
            for fd in [input.as_raw_fd(), output.as_raw_fd()] {
                // SAFETY: fd is an open, owned pipe endpoint.
                if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
                    return Err(unknown());
                }
            }
            Ok(Wire::Stdio { input, output })
        });
        let process = |child| Process::Child {
            child: Mutex::new(child),
            directory: directory.to_owned(),
        };
        let wire = match wire {
            Ok(wire) => wire,
            // No request reached the helper, so it holds no guest. A helper
            // that cannot be reaped leaves the launch uncertain.
            Err(error) => {
                drop(child.stdin.take());
                drop(child.stdout.take());
                return Err(if end_child(Arc::new(process(child)), self.signals()) {
                    DriverError::Failed(ErrorCode::CannotLaunchWatchdog)
                } else {
                    error
                });
            }
        };
        let channel = Arc::new(ControlChannel::new(wire, gate, process(child)));
        {
            let mut current = channel.gate.lock().map_err(|_| unknown())?;
            name_controller(&mut current, &channel);
        }
        if ControlChannel::keepalive(&channel).is_err() {
            // No request has reached the helper yet.
            channel.close();
            return Err(if end_child(channel.process.clone(), self.signals()) {
                DriverError::Failed(ErrorCode::CannotLaunchWatchdog)
            } else {
                unknown()
            });
        }
        self.live
            .lock()
            .map_err(|_| unknown())?
            .insert(run.generation, channel.clone());
        Ok(Box::new(channel))
    }

    fn recover(
        &self,
        run: &RunRef,
        directory: &Path,
        owner: Option<SupervisorToken>,
    ) -> Result<Recovery> {
        {
            let mut attached = self.attached.lock().map_err(|_| unknown())?;
            if let Some(channel) = attached.get(&run.generation) {
                if !channel.broken() {
                    return Ok(Recovery::Connected(Box::new(channel.clone())));
                }
                attached.remove(&run.generation);
            }
        }
        let owned = self
            .live
            .lock()
            .map_err(|_| unknown())?
            .get(&run.generation)
            .cloned();
        Ok(match owned {
            Some(mut channel) => {
                if channel.reaped().map_err(|_| unknown())? {
                    Recovery::Reaped
                } else if channel.broken() {
                    return self.attach(run, directory, owner);
                } else {
                    Recovery::Connected(Box::new(channel))
                }
            }
            None => return self.attach(run, directory, owner),
        })
    }
    fn release(&self, run: &RunRef) {
        if let Ok(mut attached) = self.attached.lock() {
            if let Some(channel) = attached.remove(&run.generation) {
                channel.close();
            }
        }
        if let Ok(mut live) = self.live.lock() {
            if let Some(channel) = live.remove(&run.generation) {
                channel.close();
            }
        }
    }

    /// An attached helper is not this process's child, so it is only
    /// disconnected; it holds no guest.
    fn discard(&self, run: &RunRef) {
        if let Some(channel) = self
            .attached
            .lock()
            .ok()
            .and_then(|mut attached| attached.remove(&run.generation))
        {
            channel.close();
        }
        if let Some(channel) = self
            .live
            .lock()
            .ok()
            .and_then(|mut live| live.remove(&run.generation))
        {
            channel.close();
            end_child(channel.process.clone(), self.signals());
        }
    }

    /// Called under the instance lock before a new generation's intent is
    /// persisted. Every launch rewrites the shared rendezvous names, so wait
    /// briefly for the previous helper to be gone and otherwise refuse.
    fn admit_launch(&self, directory: &Path) -> Result<()> {
        let deadline = Instant::now() + END_BOUND;
        loop {
            match self.previous_helper_alive(directory) {
                Ok(false) => return Ok(()),
                Ok(true) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Ok(true) => {
                    return Err(DriverError::Refused(
                        ErrorCode::InstanceStillHasALiveProcess,
                    ))
                }
                Err(_) => return Err(DriverError::Refused(ErrorCode::CannotVerifyProcessIdentity)),
            }
        }
    }

    /// Framework stop proof counts only from the file for this generation,
    /// only for the generation it names, and only when it names the helper
    /// process recorded for that generation.
    fn stopped_proof(&self, run: &RunRef, directory: &Path) -> Result<bool> {
        self.stop_evidence(run, directory).map_err(driver_error)
    }

    fn recover_unstarted_macos(
        &self,
        run: &RunRef,
        directory: &Path,
        deadline: Instant,
    ) -> Result<()> {
        self.run_slot_tool(
            "--macos-recover-unstarted",
            run,
            directory,
            deadline.min(Self::slot_tool_deadline()),
        )
    }

    fn reconcile_macos_slot(&self, run: &RunRef, directory: &Path) -> Result<()> {
        self.run_slot_tool(
            "--macos-reconcile-slot",
            run,
            directory,
            Self::slot_tool_deadline(),
        )
    }

    /// Earlier helper builds wrote only the bare generation to the shared
    /// `framework-stopped.json`. A stale helper could have written it, so
    /// it is never stop proof; the upgrade preflight reports it.
    fn legacy_stop_proof(&self, run: &RunRef, directory: &Path) -> Result<bool> {
        self.legacy_evidence(run, directory).map_err(driver_error)
    }

    fn legacy_proof_only(
        &self,
        run: &RunRef,
        directory: &Path,
    ) -> std::result::Result<bool, UnreadableEvidence> {
        Ok(!self.stop_evidence(run, directory)? && self.legacy_evidence(run, directory)?)
    }
}

impl NativeBackend {
    fn record_macos_session(
        &self,
        run: &RunRef,
        directory: &Path,
        boot: Uuid,
    ) -> Result<Option<Uuid>> {
        let Some(mut owner) = load_owner(directory)?.filter(|owner| owner.spec.boot.is_macos())
        else {
            return Ok(None);
        };
        if owner.instance != run.instance
            || owner.macos_generation != Some(run.generation)
            || owner.macos_session.is_some()
            || boot.is_nil()
        {
            return Err(unknown());
        }
        if let Boot::MacOsRestore { restore } = &owner.spec.boot {
            self.verify_restore_policy(restore)?;
        }
        let session = MacOsBootSession {
            host: self.host_identity()?,
            boot,
        };
        owner.macos_session = Some(session);
        save(&directory.join("owner.json"), &OwnerFile::new(&owner, true))?;
        Ok(Some(session.host))
    }

    fn verify_restore_policy(&self, restore: &crate::MacOsRestoreImage) -> Result<()> {
        if restore.staging_policy == crate::MacOsRestoreStaging::CloneOnly {
            let mut child = Command::new(&self.helper)
                .args(["--restore-staging-policy", "clone-only"])
                .env_clear()
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|_| DriverError::Refused(ErrorCode::MacOsRestoreCloneUnavailable))?;
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match child.try_wait() {
                    Ok(Some(status)) if status.success() => return Ok(()),
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(5))
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(DriverError::Refused(
                            ErrorCode::MacOsRestoreCloneUnavailable,
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn slot_tool_deadline() -> Instant {
        Instant::now() + Duration::from_millis(2500)
    }

    fn run_slot_tool(
        &self,
        mode: &str,
        run: &RunRef,
        directory: &Path,
        deadline: Instant,
    ) -> Result<()> {
        if Instant::now() >= deadline {
            return Err(unknown());
        }
        let mut helper = Command::new(&self.helper)
            .arg(mode)
            .current_dir(directory)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| unknown())?;
        let result = (|| {
            serde_json::to_writer(helper.stdin.take().ok_or_else(unknown)?, run)
                .map_err(|_| unknown())?;
            while Instant::now() < deadline {
                if let Some(status) = helper.try_wait().map_err(|_| unknown())? {
                    return if status.success() {
                        Ok(())
                    } else {
                        Err(unknown())
                    };
                }
                thread::sleep(
                    Duration::from_millis(5)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            Err(unknown())
        })();
        if result.is_err() {
            let _ = helper.kill();
            let _ = helper.wait();
        }
        result
    }

    fn legacy_evidence(
        &self,
        run: &RunRef,
        directory: &Path,
    ) -> std::result::Result<bool, UnreadableEvidence> {
        Ok(
            read_evidence::<serde_json::Value>(&directory.join(LEGACY_STOP_PROOF))
                .map_err(|fault| evidence(EvidenceFile::LegacyStopProof, fault))?
                .and_then(|value| serde_json::from_value::<Uuid>(value).ok())
                == Some(run.generation),
        )
    }
}

fn evidence(file: EvidenceFile, fault: EvidenceFault) -> UnreadableEvidence {
    UnreadableEvidence { file, fault }
}

/// The error observation has always reported for evidence it cannot use.
fn driver_error(evidence: UnreadableEvidence) -> DriverError {
    if evidence.file == EvidenceFile::BootSession {
        DriverError::OutcomeUnknown(ErrorCode::CannotReadBootId)
    } else {
        unknown()
    }
}

/// Remove stop proof that names other generations, including the legacy
/// shared name. Called under the instance lock once a new generation's
/// intent is persisted, so the earlier run's proof is no longer read.
fn remove_stale_proofs(directory: &Path, current: Uuid) {
    let keep = stop_proof_path(directory, current);
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let stale = path != keep
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with("framework-stopped") && name.ends_with(".json")
                });
        if stale {
            let _ = fs::remove_file(path);
        }
    }
}

trait Reapable {
    fn reaped(&self) -> bool;
}

impl Reapable for Process {
    fn reaped(&self) -> bool {
        Process::reaped(self)
    }
}

/// Helpers this process gave up controlling before they were reaped. One
/// thread polls all of them and keeps every `Child` until it is reaped. A
/// helper that refuses to die, or whose exit cannot be confirmed, stays
/// registered and blocks a new launch of its instance (`admit_launch`).
struct Reaper<P> {
    children: Vec<Arc<P>>,
    polling: bool,
}

impl<P> Default for Reaper<P> {
    fn default() -> Self {
        Self {
            children: Vec::new(),
            polling: false,
        }
    }
}

impl<P: Reapable> Reaper<P> {
    /// Register a child once. Both cleanup paths that give up a child hold
    /// the same `Arc`, so a child is identified by that allocation, never by
    /// its PID: once `admit_launch` has reaped a child, its PID can name a
    /// new child before the next poll drops the old entry.
    fn register(&mut self, process: Arc<P>) {
        if !self
            .children
            .iter()
            .any(|known| Arc::ptr_eq(known, &process))
        {
            self.children.push(process);
        }
    }

    /// Drop reaped children. True while any remain.
    fn sweep(&mut self) -> bool {
        self.children.retain(|process| !process.reaped());
        !self.children.is_empty()
    }
}

static REAPER: LazyLock<Mutex<Reaper<Process>>> = LazyLock::new(Mutex::default);

fn reap_in_background(process: Arc<Process>) {
    if !matches!(&*process, Process::Child { .. }) || process.reaped() {
        return;
    }
    let Ok(mut reaper) = REAPER.lock() else {
        return;
    };
    reaper.register(process);
    if !reaper.polling {
        // A failed spawn keeps the handles; the next registration retries.
        reaper.polling = thread::Builder::new()
            .name("canaveral-helper-reaper".into())
            .spawn(poll_reaper)
            .is_ok();
    }
}

fn poll_reaper() {
    loop {
        thread::sleep(REAP_INTERVAL);
        let Ok(mut reaper) = REAPER.lock() else {
            return;
        };
        if !reaper.sweep() {
            reaper.polling = false;
            return;
        }
    }
}

/// End a launched helper whose input is already closed and which holds no
/// guest: wait briefly for it to exit on its own, then kill it. The signal
/// targets the owned `Child` under the same lock as `try_wait`, so it cannot
/// reach a reused PID. True once it is reaped; otherwise the shared reaper
/// keeps it.
fn end_child(process: Arc<Process>, signal: bool) -> bool {
    let Process::Child { child, .. } = &*process else {
        return false;
    };
    let reaped_by = |deadline: Instant| loop {
        if child
            .lock()
            .is_ok_and(|mut child| matches!(child_reaped(&mut child), Ok(true)))
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    };
    if reaped_by(Instant::now() + END_BOUND) {
        return true;
    }
    if signal {
        if let Ok(mut child) = child.lock() {
            let _ = child.kill();
        }
    }
    if reaped_by(Instant::now() + END_BOUND) {
        return true;
    }
    reap_in_background(process);
    false
}

/// Written by the helper launched for `generation` once the framework
/// confirms its guest stopped or no guest was created.
#[derive(Deserialize)]
struct StopProof {
    generation: Uuid,
    helper_pid: u32,
}

#[derive(Deserialize, Serialize)]
struct Rendezvous {
    generation: Uuid,
    boot: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host: Option<Uuid>,
    ticket: Uuid,
    #[serde(default)]
    fifos: Vec<FifoIdentity>,
}

fn load_rendezvous(directory: &Path) -> std::result::Result<Option<Rendezvous>, EvidenceFault> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    private_directory(directory).map_err(|_| EvidenceFault::NotPrivate)?;
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(directory.join("attach.json"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(EvidenceFault::Unreadable),
    };
    let info = file.metadata().map_err(|_| EvidenceFault::Unreadable)?;
    // SAFETY: geteuid has no arguments or preconditions.
    if !info.is_file() || info.mode() & 0o077 != 0 || info.uid() != unsafe { libc::geteuid() } {
        return Err(EvidenceFault::NotPrivate);
    }
    serde_json::from_reader(file).map(Some).map_err(json_fault)
}

#[derive(Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
struct FifoIdentity {
    device: u64,
    inode: u64,
}

impl FifoIdentity {
    fn of(info: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: info.dev(),
            inode: info.ino(),
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
struct HelperIdentity {
    pid: u32,
    start_seconds: u64,
    start_micros: u64,
    /// The kernel's `p_uniqueid`: assigned at fork from a per-boot counter,
    /// never reused within a boot, and readable whatever the process's user.
    /// Records from earlier builds lack it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unique_id: Option<u64>,
}

/// Darwin `SZOMB` from sys/proc.h. A zombie can no longer execute.
const ZOMBIE: u32 = 5;
/// `PROC_PIDUNIQIDENTIFIERINFO` from sys/proc_info.h. Unlike
/// `PROC_PIDTBSDINFO`, the kernel answers it for any user's process.
const PROC_PIDUNIQIDENTIFIERINFO: libc::c_int = 17;

/// `struct proc_uniqidentifierinfo` from sys/proc_info.h.
#[repr(C)]
#[derive(Clone, Copy)]
struct UniqueIdentifierInfo {
    executable_uuid: [u8; 16],
    unique_id: u64,
    parent_unique_id: u64,
    id_version: i32,
    reserved: [u32; 1],
    reserved_more: [u64; 2],
}

const _: () = assert!(std::mem::size_of::<UniqueIdentifierInfo>() == 56);

/// Kernel process-information queries. Tests inject a failure through
/// `NativeBackend::with_test_process_error`.
#[derive(Clone, Copy, Default)]
struct ProcessProbe {
    #[cfg(feature = "testing")]
    fail_with: Option<i32>,
}

impl ProcessProbe {
    /// `Ok(None)` only when the kernel reports no such process (`ESRCH`,
    /// which Darwin also returns for a zombie).
    fn pidinfo<T: Copy>(self, pid: u32, flavor: libc::c_int) -> io::Result<Option<T>> {
        let pid = i32::try_from(pid)
            .ok()
            .filter(|pid| *pid > 0)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let mut buffer = std::mem::MaybeUninit::<T>::uninit();
        let size =
            i32::try_from(std::mem::size_of::<T>()).map_err(|_| io::ErrorKind::InvalidInput)?;
        let result = self.query(pid, flavor, buffer.as_mut_ptr().cast(), size);
        match result {
            // SAFETY: the query delivered a full record of the requested size.
            Ok(()) => Ok(Some(unsafe { buffer.assume_init() })),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn query(
        self,
        pid: i32,
        flavor: libc::c_int,
        buffer: *mut libc::c_void,
        size: i32,
    ) -> io::Result<()> {
        #[cfg(feature = "testing")]
        if let Some(errno) = self.fail_with {
            return Err(io::Error::from_raw_os_error(errno));
        }
        // SAFETY: proc_pidinfo writes at most size bytes into the caller's
        // storage of exactly that size.
        let count = unsafe { libc::proc_pidinfo(pid, flavor, 0, buffer, size) };
        if count == size {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        // A short record is never a definite answer.
        Err(if count > 0 || error.raw_os_error() == Some(0) {
            io::ErrorKind::InvalidData.into()
        } else {
            error
        })
    }

    fn unique_id(self, pid: u32) -> io::Result<Option<u64>> {
        Ok(self
            .pidinfo::<UniqueIdentifierInfo>(pid, PROC_PIDUNIQIDENTIFIERINFO)?
            .map(|info| info.unique_id))
    }

    /// The identity of a live helper this process just spawned. It is an
    /// unreaped child, so its PID cannot change between the two queries.
    fn identity(self, pid: u32) -> io::Result<Option<HelperIdentity>> {
        if pid <= 1 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let Some(info) = self.pidinfo::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO)? else {
            return Ok(None);
        };
        if info.pbi_status == ZOMBIE {
            return Ok(None);
        }
        Ok(self.unique_id(pid)?.map(|unique_id| HelperIdentity {
            pid,
            start_seconds: info.pbi_start_tvsec,
            start_micros: info.pbi_start_tvusec,
            unique_id: Some(unique_id),
        }))
    }

    /// Whether the recorded helper still runs. Only a definite kernel answer
    /// counts as gone: no such process, a zombie, or a different process at
    /// the PID. A different process is identified by its unique ID, which
    /// the kernel reports for any user's process; a record from an earlier
    /// build has only the start time, which it reports only for this
    /// user's. Every other failure, including `EPERM`, is an error.
    fn running(self, recorded: &HelperIdentity) -> io::Result<bool> {
        let pid = recorded.pid;
        if pid <= 1 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let Some(unique) = recorded.unique_id else {
            return Ok(self
                .pidinfo::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO)?
                .is_some_and(|info| {
                    info.pbi_status != ZOMBIE
                        && (info.pbi_start_tvsec, info.pbi_start_tvusec)
                            == (recorded.start_seconds, recorded.start_micros)
                }));
        };
        if self.unique_id(pid)? != Some(unique) {
            return Ok(false);
        }
        let status = self
            .pidinfo::<libc::proc_bsdshortinfo>(pid, libc::PROC_PIDT_SHORTBSDINFO)?
            .map(|info| info.pbsi_status);
        if status.is_none_or(|status| status == ZOMBIE) {
            return Ok(false);
        }
        // The status belongs to the recorded helper only if the PID still
        // names it; if not, the helper is gone.
        Ok(self.unique_id(pid)? == Some(unique))
    }
}

fn host_identity() -> Result<Uuid> {
    let mut buffer = [0; 16];
    let timeout = libc::timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    // SAFETY: Darwin writes exactly one 16-byte UUID into the buffer.
    let status = unsafe { libc::gethostuuid(buffer.as_mut_ptr(), &timeout) };
    let identity = Uuid::from_bytes(buffer);
    if status != 0 || identity.is_nil() {
        return Err(unknown());
    }
    Ok(identity)
}

fn boot_session() -> Result<Uuid> {
    let mut buffer = [0u8; 64];
    let mut size = buffer.len();
    // SAFETY: sysctl receives writable storage of exactly the supplied size.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || size == 0 || size > buffer.len() {
        return Err(DriverError::OutcomeUnknown(ErrorCode::CannotReadBootId));
    }
    std::str::from_utf8(&buffer[..size])
        .ok()
        .and_then(|value| value.trim_end_matches('\0').parse().ok())
        .filter(|value: &Uuid| !value.is_nil())
        .ok_or(DriverError::OutcomeUnknown(ErrorCode::CannotReadBootId))
}

/// FIFOs carry no peer credentials. The attach capability is the ticket in
/// `attach.json` together with owner-only permissions on the instance
/// directory and both FIFOs, so refuse any wider mode or another owner.
fn private_directory(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let info = fs::symlink_metadata(path)?;
    // SAFETY: geteuid has no arguments or preconditions.
    if !info.is_dir() || info.mode() & 0o077 != 0 || info.uid() != unsafe { libc::geteuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn private_fifo_metadata(info: &fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    // SAFETY: geteuid has no arguments or preconditions.
    if !info.file_type().is_fifo()
        || info.mode() & 0o077 != 0
        || info.uid() != unsafe { libc::geteuid() }
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn private_fifo(path: &Path, create: bool) -> io::Result<File> {
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
    private_directory(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    if create {
        let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: name is a valid NUL-terminated path in the private instance directory.
        if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    private_fifo_metadata(&file.metadata()?)?;
    Ok(file)
}

struct FifoChannel {
    directory: PathBuf,
    request: File,
    reply: File,
    identities: [FifoIdentity; 2],
    /// Issued by the helper's attach acknowledgement and sent on every
    /// later request over these FIFOs.
    session: Option<Uuid>,
}

impl FifoChannel {
    /// Checked before every write and read: the directory and both FIFOs are
    /// still owner-only and owned by this user, and the names still refer to
    /// the FIFOs that were opened and recorded at launch.
    fn verify(&self) -> io::Result<()> {
        private_directory(&self.directory)?;
        for ((file, name), identity) in [&self.request, &self.reply]
            .into_iter()
            .zip(FIFO_NAMES)
            .zip(self.identities)
        {
            let opened = file.metadata()?;
            private_fifo_metadata(&opened)?;
            if FifoIdentity::of(&opened) != identity
                || FifoIdentity::of(&fs::symlink_metadata(self.directory.join(name))?) != identity
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        Ok(())
    }
}

struct Budgeted<'a, T> {
    file: &'a mut T,
    deadline: Instant,
}

impl<T> Budgeted<'_, T> {
    fn retry<R>(&mut self, mut call: impl FnMut(&mut T) -> io::Result<R>) -> io::Result<R> {
        loop {
            if Instant::now() >= self.deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match call(self.file) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2))
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                result => return result,
            }
        }
    }
}

impl<T: io::Read> io::Read for Budgeted<'_, T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.retry(|file| file.read(bytes))
    }
}
impl<T: io::Write> io::Write for Budgeted<'_, T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.retry(|file| file.write(bytes))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl FifoChannel {
    /// Drop reply bytes left by an exchange an earlier channel abandoned.
    fn discard_stale_replies(&mut self) -> io::Result<()> {
        use io::Read;
        self.verify()?;
        let mut junk = [0u8; 4096];
        for _ in 0..256 {
            match self.reply.read(&mut junk) {
                Ok(0) => return Ok(()),
                Ok(_) => (),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                Err(error) => return Err(error),
            }
        }
        Err(io::ErrorKind::InvalidData.into())
    }

    /// Like `exchange`, but skips whole replies to abandoned requests that the
    /// helper wrote after the discard. Frames are written in one write each.
    fn exchange_fresh(
        &mut self,
        frame: Frame<Request>,
        limit: Duration,
    ) -> io::Result<Frame<Reply>> {
        let deadline = Instant::now() + limit;
        self.discard_stale_replies()?;
        let id = frame.id;
        let mut reply = self.exchange(frame, deadline.saturating_duration_since(Instant::now()))?;
        while reply.id != id {
            self.verify()?;
            reply = apple_protocol::read_limited(
                Budgeted {
                    file: &mut self.reply,
                    deadline,
                },
                FIFO_FRAME_LIMIT,
            )?;
        }
        Ok(reply)
    }
}

impl FifoChannel {
    fn exchange(&mut self, frame: Frame<Request>, limit: Duration) -> io::Result<Frame<Reply>> {
        self.verify()?;
        let deadline = Instant::now() + limit;
        let frame = Frame {
            session: self.session,
            ..frame
        };
        apple_protocol::write_limited(
            Budgeted {
                file: &mut self.request,
                deadline,
            },
            &frame,
            FIFO_FRAME_LIMIT,
        )?;
        self.verify()?;
        apple_protocol::read_limited(
            Budgeted {
                file: &mut self.reply,
                deadline,
            },
            FIFO_FRAME_LIMIT,
        )
    }
}

impl NativeBackend {
    fn attach(
        &self,
        run: &RunRef,
        directory: &Path,
        owner: Option<SupervisorToken>,
    ) -> Result<Recovery> {
        let gate = gate(run.generation)?;
        let mut current = gate.try_lock().map_err(|_| unknown())?;
        let Some(record) = load_rendezvous(directory).map_err(|_| unknown())? else {
            return Ok(Recovery::Unknown);
        };
        if record.generation != run.generation || record.boot != self.boot_session()? {
            return Ok(Recovery::Unknown);
        }
        let Some((generation, helper)) =
            load::<(Uuid, HelperIdentity)>(&directory.join("helper-process.json"))?
        else {
            return Ok(Recovery::Unknown);
        };
        if generation != run.generation {
            return Ok(Recovery::Unknown);
        }
        if !self.probe().running(&helper).map_err(|_| unknown())? {
            return Ok(Recovery::Reaped);
        }
        let Ok(identities) = record.fifos.try_into() else {
            return Ok(Recovery::Unknown);
        };
        let mut channel = FifoChannel {
            directory: directory.to_owned(),
            request: private_fifo(&directory.join("attach.in"), false).map_err(|_| unknown())?,
            reply: private_fifo(&directory.join("attach.out"), false).map_err(|_| unknown())?,
            identities,
            session: None,
        };
        let request = Request::Attach {
            run: run.clone(),
            ticket: record.ticket,
            parent_pid: std::process::id(),
        };
        // A leftover reply from an earlier owner or an abandoned exchange
        // cannot complete a new attachment: the ID is fresh and stale frames
        // are skipped. The helper admits this attach either after it lost its
        // parent or, while attached over the FIFO, when the presented parent
        // PID matches the one it watches. The PID is unauthenticated and only
        // keeps honest callers apart; the capability is the current ticket.
        // A protected run also requires the supervisor token here, because an
        // accepted attach revokes the supervisor's current channel.
        let id = Uuid::new_v4().as_u64_pair().0;
        match channel.exchange_fresh(
            Frame {
                id,
                session: None,
                owner,
                message: request,
            },
            RPC_BOUND,
        ) {
            Ok(Frame {
                id: reply_id,
                message: Reply::Attached { session },
                ..
            }) if reply_id == id => {
                channel.session = Some(session);
                let shared = Arc::new(ControlChannel::new(
                    Wire::Fifo(channel),
                    gate.clone(),
                    Process::Watched(helper, self.probe()),
                ));
                name_controller(&mut current, &shared);
                ControlChannel::keepalive(&shared).map_err(|_| unknown())?;
                self.attached
                    .lock()
                    .map_err(|_| unknown())?
                    .insert(run.generation, shared.clone());
                Ok(Recovery::Connected(Box::new(shared)))
            }
            _ => Ok(Recovery::Unknown),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A child as the reaper sees it: a PID and whether it has been reaped.
    struct FakeChild {
        _pid: u32,
        reaped: AtomicBool,
    }

    impl Reapable for FakeChild {
        fn reaped(&self) -> bool {
            self.reaped.load(Ordering::Acquire)
        }
    }

    #[test]
    fn macos_requires_verification_of_the_slot_anchor_after_reboot() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        let host = Uuid::new_v4();
        let mut backend = NativeBackend::new(std::env::current_exe().unwrap()).unwrap();
        backend.test_host_identity = Some(host);
        backend.test_boot_session = Some(Uuid::new_v4());
        let run = RunRef {
            instance: InstanceHandle::issue(Uuid::new_v4(), Uuid::new_v4()),
            generation: Uuid::new_v4(),
        };
        let owner = Record {
            supervisor_verifier: Some([1; 32]),
            instance: run.instance.clone(),
            spec: serde_json::from_str(include_str!("../../tests/macos-restore-spec.json"))
                .unwrap(),
            macos_generation: Some(run.generation),
            macos_session: None,
            macos_launch: None,
        };
        save(&path.join("owner.json"), &OwnerFile::new(&owner, true)).unwrap();
        let mut rendezvous = Rendezvous {
            generation: run.generation,
            boot: Uuid::new_v4(),
            host: None,
            ticket: Uuid::new_v4(),
            fifos: vec![],
        };
        save(&path.join("attach.json"), &rendezvous).unwrap();
        assert!(!backend.stopped_proof(&run, path).unwrap());
        rendezvous.host = Some(Uuid::new_v4());
        save(&path.join("attach.json"), &rendezvous).unwrap();
        assert!(!backend.stopped_proof(&run, path).unwrap());
        rendezvous.host = Some(host);
        save(&path.join("attach.json"), &rendezvous).unwrap();
        assert!(
            !backend.stopped_proof(&run, path).unwrap(),
            "replaceable rendezvous is never proof"
        );

        let original_boot = backend.boot_session().unwrap();
        assert_eq!(
            backend
                .record_macos_session(&run, path, original_boot)
                .unwrap(),
            Some(host)
        );
        assert!(!backend.stopped_proof(&run, path).unwrap());
        backend.test_boot_session = Some(Uuid::new_v4());
        assert!(
            !backend.stopped_proof(&run, path).unwrap(),
            "owner alone cannot prove reboot"
        );
        backend.test_host_identity = Some(Uuid::new_v4());
        assert!(!backend.stopped_proof(&run, path).unwrap());
        backend.test_host_identity = Some(host);
        backend.test_boot_session = Some(Uuid::nil());
        assert!(!backend.stopped_proof(&run, path).unwrap());
        let stale = RunRef {
            generation: Uuid::new_v4(),
            ..run.clone()
        };
        backend.test_boot_session = Some(Uuid::new_v4());
        assert!(!backend.stopped_proof(&stale, path).unwrap());
        backend.test_boot_session = Some(original_boot);
        save(&path.join("framework-stopped.json"), &Uuid::new_v4()).unwrap();
        assert!(!backend.stopped_proof(&run, path).unwrap());
        save(&path.join("framework-stopped.json"), &run.generation).unwrap();
        assert!(
            !backend.stopped_proof(&run, path).unwrap(),
            "legacy proof is not accepted"
        );
        save(&macos_recovery_proof_path(path, run.generation), &run).unwrap();
        assert!(backend.stopped_proof(&run, path).unwrap());
    }

    /// `admit_launch` can reap helper A while A's entry is still registered.
    /// If the kernel hands A's PID to helper B and B is registered before the
    /// next poll, B must still be kept: entries are distinct `Arc`s, and only
    /// a second registration of the same `Arc` is a duplicate.
    #[test]
    fn reaper_keeps_a_child_that_reuses_a_registered_pid() {
        let mut reaper = Reaper::default();
        let first = Arc::new(FakeChild {
            _pid: 4242,
            reaped: AtomicBool::new(false),
        });
        // Both cleanup paths give up the same child.
        reaper.register(first.clone());
        reaper.register(first.clone());
        assert_eq!(reaper.children.len(), 1);
        first.reaped.store(true, Ordering::Release);
        let second = Arc::new(FakeChild {
            _pid: 4242,
            reaped: AtomicBool::new(false),
        });
        reaper.register(second.clone());
        assert!(reaper.sweep(), "the second child was dropped");
        assert_eq!(reaper.children.len(), 1);
        assert!(Arc::ptr_eq(&reaper.children[0], &second));
        second.reaped.store(true, Ordering::Release);
        assert!(!reaper.sweep());
    }

    /// The unique ID query answers for another user's process where the BSD
    /// information query is refused, so a reused PID can be told apart from
    /// the recorded helper without the start time.
    #[test]
    fn unique_process_id_is_readable_for_another_users_process() {
        let probe = ProcessProbe::default();
        // launchd is PID 1 and runs as root.
        assert_eq!(probe.unique_id(1).unwrap(), Some(1));
        // SAFETY: geteuid has no arguments or preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let refused = probe.pidinfo::<libc::proc_bsdinfo>(1, libc::PROC_PIDTBSDINFO);
            assert_eq!(refused.unwrap_err().raw_os_error(), Some(libc::EPERM));
        }
        let own = probe.identity(std::process::id()).unwrap().unwrap();
        assert!(probe.running(&own).unwrap());
        let reused = HelperIdentity {
            unique_id: own.unique_id.map(|id| id + 1),
            ..own
        };
        assert!(!probe.running(&reused).unwrap());
        let legacy = HelperIdentity {
            unique_id: None,
            ..own
        };
        assert!(probe.running(&legacy).unwrap());
        assert!(!probe
            .running(&HelperIdentity {
                start_micros: own.start_micros ^ 1,
                ..legacy
            })
            .unwrap());
    }

    /// A child that exited and was reaped is gone; one that is a zombie, not
    /// yet reaped, is gone too.
    #[test]
    fn exited_helpers_are_gone() {
        let probe = ProcessProbe::default();
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let identity = probe.identity(child.id()).unwrap().unwrap();
        assert!(probe.running(&identity).unwrap());
        child.kill().unwrap();
        // Unreaped, the child is a zombie and keeps its PID.
        let limit = Instant::now() + Duration::from_secs(5);
        while probe.running(&identity).unwrap() {
            assert!(Instant::now() < limit, "the killed child still runs");
            thread::sleep(Duration::from_millis(5));
        }
        // macOS can report that the process is gone before waitpid can reap it.
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < limit, "the killed child was not reapable");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!probe.running(&identity).unwrap());
    }

    /// FIFOs give no peer credentials, so the attach capability depends on
    /// owner-only permissions. They are checked when the FIFOs are created
    /// and opened and again before every use.
    #[test]
    fn fifo_permissions_are_owner_only_at_creation_and_before_use() {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let directory = root.path();
        let set = |path: &Path, mode: u32| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap()
        };
        let (input, output) = (directory.join("attach.in"), directory.join("attach.out"));

        // Creation refuses a directory that others can enter.
        set(directory, 0o710);
        assert!(private_fifo(&input, true).is_err());
        assert!(!input.exists());
        let backend = NativeBackend::new(directory.join("unused-helper")).unwrap();
        let run = RunRef {
            instance: InstanceHandle::issue(Uuid::new_v4(), Uuid::new_v4()),
            generation: Uuid::new_v4(),
        };
        assert!(matches!(
            backend.launch(&run, directory),
            Err(DriverError::Failed(
                ErrorCode::StateDirectoryMustBeOwnerOnly
            ))
        ));
        assert!(!directory.join("attach.json").exists());
        set(directory, 0o700);

        let request = private_fifo(&input, true).unwrap();
        let reply = private_fifo(&output, true).unwrap();
        let identities = [
            FifoIdentity::of(&request.metadata().unwrap()),
            FifoIdentity::of(&reply.metadata().unwrap()),
        ];
        let channel = FifoChannel {
            directory: directory.to_owned(),
            request,
            reply,
            identities,
            session: None,
        };
        channel.verify().unwrap();

        // A FIFO that the group may write is refused at open and before use.
        set(&output, 0o620);
        assert!(private_fifo(&output, false).is_err());
        assert!(channel.verify().is_err());
        set(&output, 0o600);
        channel.verify().unwrap();

        // So is a directory that others may search.
        set(directory, 0o701);
        assert!(private_fifo(&input, false).is_err());
        assert!(channel.verify().is_err());
        set(directory, 0o700);
        channel.verify().unwrap();
        private_fifo(&input, false).unwrap();
    }
}
