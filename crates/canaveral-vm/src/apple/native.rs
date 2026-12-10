use super::*;
use crate::{
    apple_protocol::{self, FIFO_FRAME_LIMIT},
    Architecture, Limits,
};
use std::{
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, LazyLock,
    },
    thread,
    time::Instant,
};

type Work = (Frame<Request>, mpsc::SyncSender<io::Result<Frame<Reply>>>);
const FIFO_NAMES: [&str; 2] = ["attach.in", "attach.out"];

/// The FIFO controller this process last attached for each generation. An
/// attach poisons the channel object it supersedes, whichever backend or
/// driver in this process holds it, so at most one is usable here; the
/// helper's session check enforces the same across processes.
static CONTROLLERS: LazyLock<Mutex<HashMap<Uuid, Arc<AtomicBool>>>> = LazyLock::new(Mutex::default);

/// The rendezvous ticket a channel saw right after it took control. Every
/// accepted attach rotates the ticket in `attach.json` before acknowledging,
/// so while the record still carries this ticket no other controller has
/// attached since. Without a readable record there is no evidence.
#[derive(Clone)]
struct ControlEvidence {
    directory: PathBuf,
    generation: Uuid,
    ticket: Option<Uuid>,
}

impl ControlEvidence {
    fn ticket(directory: &Path, generation: Uuid) -> Option<Uuid> {
        load::<Rendezvous>(&directory.join("attach.json"))
            .ok()
            .flatten()
            .filter(|current| current.generation == generation)
            .map(|current| current.ticket)
    }

    fn current(directory: &Path, generation: Uuid) -> Self {
        Self {
            directory: directory.to_owned(),
            generation,
            ticket: Self::ticket(directory, generation),
        }
    }

    fn holds(&self) -> bool {
        self.ticket.is_some() && Self::ticket(&self.directory, self.generation) == self.ticket
    }
}

#[derive(Clone)]
struct ProcessChannel {
    child: Arc<Mutex<Child>>,
    sender: mpsc::SyncSender<Work>,
    control: ControlEvidence,
}

impl Channel for ProcessChannel {
    fn exchange(&mut self, frame: Frame<Request>, limit: Duration) -> io::Result<Frame<Reply>> {
        let (send, receive) = mpsc::sync_channel(1);
        self.sender
            .try_send((frame, send))
            .map_err(io::Error::other)?;
        receive.recv_timeout(limit).map_err(io::Error::other)?
    }

    /// The launching parent loses control once any attach over the FIFOs
    /// succeeded, which it can only see as a rotated ticket.
    fn holds_control(&mut self) -> bool {
        self.control.holds()
    }

    fn reaped(&mut self) -> io::Result<bool> {
        Ok(self
            .child
            .lock()
            .map_err(|_| io::ErrorKind::Other)?
            .try_wait()?
            .is_some())
    }

    fn terminate(&mut self, limit: Duration) -> io::Result<bool> {
        let deadline = Instant::now() + limit;
        if self.reaped()? {
            return Ok(true);
        }
        self.child
            .lock()
            .map_err(|_| io::ErrorKind::Other)?
            .kill()?;
        while Instant::now() < deadline {
            if self.reaped()? {
                return Ok(true);
            }
            thread::sleep(Duration::from_millis(5));
        }
        Ok(false)
    }
}

/// Keeps control of owned child pipes if the driver object is reconstructed
/// within the host process. After process loss, an unproved run stays unknown.
#[derive(Clone)]
pub struct NativeBackend {
    helper: PathBuf,
    grace: Duration,
    live: Arc<Mutex<HashMap<Uuid, ProcessChannel>>>,
    attached: Arc<Mutex<HashMap<Uuid, SharedFifo>>>,
    #[cfg(feature = "testing")]
    test_boot_session: Option<Uuid>,
}

impl NativeBackend {
    pub fn new(helper: PathBuf) -> Result<Self> {
        if !helper.is_absolute() {
            return Err(DriverError::Refused(ErrorCode::InvalidHostPath));
        }
        Ok(Self {
            helper,
            grace: Duration::ZERO,
            live: Arc::default(),
            attached: Arc::default(),
            #[cfg(feature = "testing")]
            test_boot_session: None,
        })
    }

    #[cfg(feature = "testing")]
    pub fn with_test_boot_session(mut self, boot: Uuid) -> Self {
        self.test_boot_session = Some(boot);
        self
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
        let mut fifos = Vec::new();
        if !self.grace.is_zero() {
            // Nothing has been spawned yet, so refusing here proves the
            // generation never ran.
            private_directory(directory)
                .map_err(|_| DriverError::Failed(ErrorCode::StateDirectoryMustBeOwnerOnly))?;
        }
        for name in FIFO_NAMES {
            let path = directory.join(name);
            if let Err(error) = fs::remove_file(&path) {
                if error.kind() != io::ErrorKind::NotFound {
                    return Err(unknown());
                }
            }
            if !self.grace.is_zero() {
                let file = private_fifo(&path, true).map_err(|_| unknown())?;
                fifos.push(FifoIdentity::of(&file.metadata().map_err(|_| unknown())?));
            }
        }
        // The launching parent controls the helper until an attach over the
        // FIFOs rotates this ticket.
        let ticket = Uuid::new_v4();
        let control = ControlEvidence {
            directory: directory.to_owned(),
            generation: run.generation,
            ticket: Some(ticket),
        };
        save(
            &directory.join("attach.json"),
            &Rendezvous {
                generation: run.generation,
                boot: self.boot_session()?,
                ticket,
                grace_nanos: self.grace.as_nanos() as u64,
                fifos,
            },
        )?;
        let mut command = Command::new(&self.helper);
        command
            .arg(std::process::id().to_string())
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
        if let Err(error) = record_identity {
            return Err(abandon(&mut child, error));
        }
        let mut input = child.stdin.take().ok_or_else(unknown)?;
        let mut output = child.stdout.take().ok_or_else(unknown)?;
        let (sender, receiver) = mpsc::sync_channel::<Work>(1);
        let worker = thread::Builder::new().spawn(move || {
            while let Ok((frame, reply)) = receiver.recv() {
                let result = apple_protocol::write(&mut input, &frame)
                    .and_then(|_| apple_protocol::read(&mut output));
                let failed = result.is_err();
                let _ = reply.send(result);
                if failed {
                    break;
                }
            }
        });
        if worker.is_err() {
            return Err(abandon(&mut child, unknown()));
        }
        let channel = ProcessChannel {
            child: Arc::new(Mutex::new(child)),
            sender,
            control,
        };
        self.live
            .lock()
            .map_err(|_| unknown())?
            .insert(run.generation, channel.clone());
        Ok(Box::new(channel))
    }

    fn recover(&self, run: &RunRef, directory: &Path) -> Result<Recovery> {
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
                } else {
                    Recovery::Connected(Box::new(channel))
                }
            }
            None => return self.attach(run, directory),
        })
    }
    fn release(&self, run: &RunRef) {
        if let Ok(mut attached) = self.attached.lock() {
            if let Some(channel) = attached.remove(&run.generation) {
                channel.broken.store(true, Ordering::Release);
                if let Ok(mut controllers) = CONTROLLERS.lock() {
                    if controllers
                        .get(&run.generation)
                        .is_some_and(|current| Arc::ptr_eq(current, &channel.broken))
                    {
                        controllers.remove(&run.generation);
                    }
                }
            }
        }
        if let Ok(mut live) = self.live.lock() {
            if let Some(channel) = live.remove(&run.generation) {
                let child = channel.child.clone();
                drop(channel);
                // A terminal generation needs no control channel. Kill any
                // remaining directly owned child so a blocked pipe read ends.
                let _ = thread::Builder::new().spawn(move || {
                    if let Ok(mut child) = child.lock() {
                        if matches!(child.try_wait(), Ok(None)) {
                            let _ = child.kill();
                        }
                        let _ = child.wait();
                    }
                });
            }
        }
    }

    fn stopped_proof(&self, run: &RunRef, directory: &Path) -> Result<bool> {
        if load::<Uuid>(&directory.join("framework-stopped.json"))? == Some(run.generation) {
            return Ok(true);
        }
        let Some(record) = load::<Rendezvous>(&directory.join("attach.json"))? else {
            return Ok(false);
        };
        Ok(record.generation == run.generation && record.boot != self.boot_session()?)
    }
}

/// No request has reached the child, so it cannot have configured a guest.
/// Once it is reaped the generation never ran; otherwise keep the uncertainty.
fn abandon(child: &mut Child, uncertain: DriverError) -> DriverError {
    let _ = child.kill();
    match child.wait() {
        Ok(_) => DriverError::Failed(ErrorCode::CannotLaunchWatchdog),
        Err(_) => uncertain,
    }
}

#[derive(Deserialize, Serialize)]
struct Rendezvous {
    generation: Uuid,
    boot: Uuid,
    ticket: Uuid,
    grace_nanos: u64,
    #[serde(default)]
    fifos: Vec<FifoIdentity>,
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

fn terminate_helper(helper: HelperIdentity, limit: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + limit;
    if helper_identity(helper.pid)? != Some(helper) {
        return Ok(true);
    }
    // SAFETY: the PID is the positive PID just checked against the recorded
    // start time. Darwin's kill still has a check-to-signal scheduling window.
    if unsafe { libc::kill(helper.pid as i32, libc::SIGKILL) } != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error);
        }
    }
    loop {
        if helper_identity(helper.pid)? != Some(helper) {
            return Ok(true);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        thread::sleep(remaining.min(Duration::from_millis(5)));
    }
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

#[derive(Clone)]
struct SharedFifo {
    wire: Arc<Mutex<FifoChannel>>,
    helper: HelperIdentity,
    broken: Arc<AtomicBool>,
    control: ControlEvidence,
}

impl Channel for SharedFifo {
    fn exchange(&mut self, frame: Frame<Request>, limit: Duration) -> io::Result<Frame<Reply>> {
        let id = frame.id;
        let mut wire = self.wire.lock().map_err(|_| io::ErrorKind::Other)?;
        // A superseded or failed channel never writes again; the next call
        // attaches afresh with the current ticket.
        if self.broken() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let result = wire.exchange(frame, limit);
        // The helper refuses a revoked session as not owned: another attach
        // took control, so this channel is superseded.
        if result.as_ref().is_err()
            || result.as_ref().is_ok_and(|reply| {
                reply.id != id
                    || reply.message
                        == Reply::Error(DriverError::Refused(ErrorCode::InstanceNotOwned))
            })
        {
            self.broken.store(true, Ordering::Release);
        }
        result
    }

    fn broken(&self) -> bool {
        self.broken.load(Ordering::Acquire)
    }

    /// A broken channel may still hold control: a timeout, an unmatched
    /// reply or an invalid FIFO does not revoke the session. A later attach
    /// does, and it rotated the ticket.
    fn holds_control(&mut self) -> bool {
        self.control.holds()
    }

    fn reaped(&mut self) -> io::Result<bool> {
        helper_identity(self.helper.pid).map(|current| current != Some(self.helper))
    }
    fn terminate(&mut self, limit: Duration) -> io::Result<bool> {
        terminate_helper(self.helper, limit)
    }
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

struct Budgeted<'a> {
    file: &'a mut File,
    deadline: Instant,
}

impl Budgeted<'_> {
    fn retry<T>(&mut self, mut call: impl FnMut(&mut File) -> io::Result<T>) -> io::Result<T> {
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

impl io::Read for Budgeted<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.retry(|file| file.read(bytes))
    }
}
impl io::Write for Budgeted<'_> {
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

impl Channel for FifoChannel {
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

    fn reaped(&mut self) -> io::Result<bool> {
        Ok(false)
    }
    fn terminate(&mut self, _: Duration) -> io::Result<bool> {
        Ok(false)
    }
}

impl NativeBackend {
    pub fn with_reconnect_grace(mut self, grace: Duration) -> Result<Self> {
        if grace > Duration::from_secs(5) {
            return Err(DriverError::Refused(ErrorCode::DeadlineIsOutOfRange));
        }
        self.grace = grace;
        Ok(self)
    }

    fn attach(&self, run: &RunRef, directory: &Path) -> Result<Recovery> {
        let Some(record) = load::<Rendezvous>(&directory.join("attach.json"))? else {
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
        if record.grace_nanos == 0 {
            return Ok(Recovery::Unknown);
        }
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
        // An accepted attach revokes the previous session in the helper, and
        // the channel object it supersedes in this process is poisoned first.
        let broken = Arc::new(AtomicBool::new(false));
        if let Some(previous) = CONTROLLERS
            .lock()
            .map_err(|_| unknown())?
            .remove(&run.generation)
        {
            previous.store(true, Ordering::Release);
        }
        if let Some(previous) = self
            .attached
            .lock()
            .map_err(|_| unknown())?
            .remove(&run.generation)
        {
            previous.broken.store(true, Ordering::Release);
        }
        let id = Uuid::new_v4().as_u64_pair().0;
        match channel.exchange_fresh(
            Frame {
                id,
                session: None,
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
                // The helper published the next ticket before acknowledging.
                // If another attach landed before this read, this session is
                // already revoked and the hello that opens it is refused.
                let control = ControlEvidence::current(directory, run.generation);
                let shared = SharedFifo {
                    wire: Arc::new(Mutex::new(channel)),
                    helper,
                    broken: broken.clone(),
                    control,
                };
                if let Some(previous) = CONTROLLERS
                    .lock()
                    .map_err(|_| unknown())?
                    .insert(run.generation, broken)
                {
                    previous.store(true, Ordering::Release);
                }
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
    use std::io::Read;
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
        let backend = NativeBackend::new(directory.join("unused-helper"))
            .unwrap()
            .with_reconnect_grace(Duration::from_secs(1))
            .unwrap();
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

    #[test]
    fn recovered_termination_does_not_signal_a_reused_pid() {
        const CHILD: &str = "CANAVERAL_APPLE_IDENTITY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let _ = io::stdin().read(&mut [0]);
            return;
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "apple::native::tests::recovered_termination_does_not_signal_a_reused_pid",
            ])
            .env(CHILD, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let actual = helper_identity(child.id());
        let result = actual
            .as_ref()
            .ok()
            .and_then(|identity| *identity)
            .map(|mut older| {
                older.start_micros ^= 1;
                terminate_helper(older, Duration::from_secs(1))
            });
        let still_running = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        child.wait().unwrap();
        assert!(
            matches!(result, Some(Ok(true))),
            "{actual:?}",
            actual = actual.map(|id| id.is_some())
        );
        assert!(
            still_running,
            "the current process with the reused PID was signalled"
        );
    }
}
