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
    Watched(HelperIdentity),
}

impl Process {
    /// True once an owned child has been reaped (or can no longer be waited
    /// for). A watched helper is never reaped by this process.
    fn reaped(&self) -> bool {
        match self {
            Process::Child { child, .. } => child
                .lock()
                .map_or(true, |mut child| !matches!(child.try_wait(), Ok(None))),
            Process::Watched(_) => false,
        }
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
            Process::Child { child, .. } => Ok(child
                .lock()
                .map_err(|_| io::ErrorKind::Other)?
                .try_wait()?
                .is_some()),
            Process::Watched(helper) => {
                helper_identity(helper.pid).map(|current| current != Some(*helper))
            }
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
    #[cfg(feature = "testing")]
    test_boot_session: Option<Uuid>,
    #[cfg(feature = "testing")]
    test_signal_fails: bool,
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
            #[cfg(feature = "testing")]
            test_boot_session: None,
            #[cfg(feature = "testing")]
            test_signal_fails: false,
        })
    }

    #[cfg(feature = "testing")]
    pub fn with_test_boot_session(mut self, boot: Uuid) -> Self {
        self.test_boot_session = Some(boot);
        self
    }

    /// Behave as if signalling an unconfigured helper failed, so it outlives
    /// the foreground cleanup and is left to the background reaper.
    #[cfg(feature = "testing")]
    pub fn with_test_signal_failure(mut self) -> Self {
        self.test_signal_fails = true;
        self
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
            .values()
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
        let (generation, helper) =
            match load::<(Uuid, HelperIdentity)>(&directory.join("helper-process.json")) {
                Ok(None) => return Ok(false),
                Ok(Some(recorded)) => recorded,
                Err(_) => return Err(io::ErrorKind::InvalidData.into()),
            };
        // The same launch wrote the rendezvous: a helper from an earlier host
        // boot is gone.
        if load_rendezvous(directory)
            .ok()
            .flatten()
            .is_some_and(|record| {
                record.generation == generation
                    && self.boot_session().is_ok_and(|boot| record.boot != boot)
            })
        {
            return Ok(false);
        }
        match helper_identity(helper.pid) {
            Ok(current) => Ok(current == Some(helper)),
            // Only another user's process refuses this query. The helper runs
            // as this user, so the PID now names a different process.
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn boot_session(&self) -> Result<Uuid> {
        #[cfg(feature = "testing")]
        if let Some(boot) = self.test_boot_session {
            return Ok(boot);
        }
        boot_session()
    }
}

impl Backend for NativeBackend {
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
            let gate = gate(run.generation)?;
            save(
                &directory.join("attach.json"),
                &Rendezvous {
                    generation: run.generation,
                    boot: self.boot_session()?,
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
        let record_identity = helper_identity(child.id())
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

    /// Framework stop proof counts only for the generation it names and only
    /// when it names the helper process recorded for that generation.
    fn stopped_proof(&self, run: &RunRef, directory: &Path) -> Result<bool> {
        let proof = load::<serde_json::Value>(&directory.join("framework-stopped.json"))?
            .and_then(|value| serde_json::from_value::<StopProof>(value).ok());
        if let Some(proof) = proof.filter(|proof| proof.generation == run.generation) {
            if load::<(Uuid, HelperIdentity)>(&directory.join("helper-process.json"))?.is_some_and(
                |(generation, helper)| {
                    generation == run.generation && helper.pid == proof.helper_pid
                },
            ) {
                return Ok(true);
            }
        }
        let Some(record) = load_rendezvous(directory)? else {
            return Ok(false);
        };
        Ok(record.generation == run.generation && record.boot != self.boot_session()?)
    }
}

/// Helpers this process gave up controlling before they were reaped. One
/// thread polls all of them, each registered once by PID, and keeps every
/// `Child` until it is reaped. A helper that refuses to die stays registered
/// and blocks a new launch of its instance (`admit_launch`).
#[derive(Default)]
struct Reaper {
    children: HashMap<u32, Arc<Process>>,
    polling: bool,
}

static REAPER: LazyLock<Mutex<Reaper>> = LazyLock::new(Mutex::default);

fn reap_in_background(process: Arc<Process>) {
    let Process::Child { child, .. } = &*process else {
        return;
    };
    let Ok(pid) = child.lock().map(|child| child.id()) else {
        return;
    };
    if process.reaped() {
        return;
    }
    let Ok(mut reaper) = REAPER.lock() else {
        return;
    };
    // An unreaped child keeps its PID, so the key cannot name another child.
    reaper.children.entry(pid).or_insert(process);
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
        reaper.children.retain(|_, process| !process.reaped());
        if reaper.children.is_empty() {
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
            .is_ok_and(|mut child| matches!(child.try_wait(), Ok(Some(_))))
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
    ticket: Uuid,
    #[serde(default)]
    fifos: Vec<FifoIdentity>,
}

fn load_rendezvous(directory: &Path) -> Result<Option<Rendezvous>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    private_directory(directory).map_err(|_| unknown())?;
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(directory.join("attach.json"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unknown()),
    };
    let info = file.metadata().map_err(|_| unknown())?;
    // SAFETY: geteuid has no arguments or preconditions.
    if !info.is_file() || info.mode() & 0o077 != 0 || info.uid() != unsafe { libc::geteuid() } {
        return Err(unknown());
    }
    serde_json::from_reader(file)
        .map(Some)
        .map_err(|_| unknown())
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
}

fn helper_identity(pid: u32) -> io::Result<Option<HelperIdentity>> {
    let pid_native = i32::try_from(pid).map_err(|_| io::ErrorKind::InvalidInput)?;
    if pid_native <= 1 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut buffer = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: proc_pidinfo writes at most size bytes into our aligned storage.
    let count = unsafe {
        libc::proc_pidinfo(
            pid_native,
            libc::PROC_PIDTBSDINFO,
            0,
            buffer.as_mut_ptr().cast(),
            size,
        )
    };
    if count != size {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(None)
        } else {
            Err(error)
        };
    }
    // SAFETY: a full record was delivered by proc_pidinfo above.
    let record = unsafe { buffer.assume_init() };
    // Darwin sys/proc.h defines SZOMB as 5. A zombie can no longer execute.
    if record.pbi_status == 5 {
        return Ok(None);
    }
    Ok(Some(HelperIdentity {
        pid,
        start_seconds: record.pbi_start_tvsec,
        start_micros: record.pbi_start_tvusec,
    }))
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
        let Some(record) = load_rendezvous(directory)? else {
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
        if helper_identity(helper.pid).map_err(|_| unknown())? != Some(helper) {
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
                    Process::Watched(helper),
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
