use super::*;
use crate::{apple_protocol, Architecture, Limits};
use std::{
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Instant,
};

type Work = (Frame<Request>, mpsc::SyncSender<io::Result<Frame<Reply>>>);
const FIFO_NAMES: [&str; 2] = ["attach.in", "attach.out"];

#[derive(Clone)]
struct ProcessChannel {
    child: Arc<Mutex<Child>>,
    sender: mpsc::SyncSender<Work>,
}

impl Channel for ProcessChannel {
    fn exchange(&mut self, frame: Frame<Request>, limit: Duration) -> io::Result<Frame<Reply>> {
        let (send, receive) = mpsc::sync_channel(1);
        self.sender
            .try_send((frame, send))
            .map_err(io::Error::other)?;
        receive.recv_timeout(limit).map_err(io::Error::other)?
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
    #[cfg(any(test, feature = "testing"))]
    test_boot_session: Option<Uuid>,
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
            grace: Duration::ZERO,
            live: Arc::default(),
            attached: Arc::default(),
            #[cfg(any(test, feature = "testing"))]
            test_boot_session: None,
            #[cfg(test)]
            test_host_identity: None,
        })
    }

    #[cfg(feature = "testing")]
    pub fn with_test_boot_session(mut self, boot: Uuid) -> Self {
        self.test_boot_session = Some(boot);
        self
    }

    fn boot_session(&self) -> Result<Uuid> {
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
                        _ => Err(refuse(ErrorCode::MacOsRestoreUnsupported)),
                    };
                }
                if Instant::now() >= deadline {
                    return Err(refuse(ErrorCode::MacOsRestoreUnsupported));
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
        let boot = self.boot_session()?;
        let host = self.record_macos_session(run, directory, boot)?;
        let mut fifos = Vec::new();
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
        save(
            &directory.join("attach.json"),
            &Rendezvous {
                generation: run.generation,
                boot,
                host,
                ticket: Uuid::new_v4(),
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
            // No request has been sent to this child.
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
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
            let _ = child.kill();
            let _ = child.wait();
            return Err(unknown());
        }
        let channel = ProcessChannel {
            child: Arc::new(Mutex::new(child)),
            sender,
        };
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
                } else {
                    Recovery::Connected(Box::new(channel))
                }
            }
            None => return self.attach(run, directory, owner),
        })
    }
    fn release(&self, run: &RunRef) {
        if let Ok(mut attached) = self.attached.lock() {
            attached.remove(&run.generation);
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
            sync_directory(directory)?;
            return Ok(true);
        }
        if let Some(owner) = load_owner(directory)?.filter(|owner| owner.spec.boot.is_macos()) {
            if owner.instance != run.instance || owner.macos_generation != Some(run.generation) {
                return Ok(false);
            }
            #[derive(Deserialize)]
            struct Session {
                host: Uuid,
                boot: Uuid,
            }
            #[derive(Deserialize)]
            struct Attestation {
                run: RunRef,
                session: Session,
                reason: String,
            }
            if load::<Attestation>(&directory.join("macos-operator-stop.json"))?.is_some_and(
                |receipt| {
                    receipt.run == *run
                        && !receipt.reason.trim().is_empty()
                        && receipt.reason.len() <= 4096
                        && !receipt.session.boot.is_nil()
                        && self.host_identity().ok() == Some(receipt.session.host)
                },
            ) {
                sync_directory(directory)?;
                return Ok(true);
            }
            let Some(session) = owner.macos_session else {
                return Ok(false);
            };
            let host = self.host_identity()?;
            let boot = self.boot_session()?;
            return Ok(!host.is_nil()
                && !boot.is_nil()
                && session.host == host
                && !session.boot.is_nil()
                && session.boot != boot
                && self
                    .run_slot_tool("--macos-verify-reboot", run, directory)
                    .is_ok());
        }
        let Some(record) = load::<Rendezvous>(&directory.join("attach.json"))? else {
            return Ok(false);
        };
        Ok(record.generation == run.generation
            && !record.boot.is_nil()
            && record.boot != self.boot_session()?)
    }

    fn recover_unstarted_macos(&self, run: &RunRef, directory: &Path) -> Result<()> {
        self.run_slot_tool("--macos-recover-unstarted", run, directory)
    }

    fn reconcile_macos_slot(&self, run: &RunRef, directory: &Path) -> Result<()> {
        self.run_slot_tool("--macos-reconcile-slot", run, directory)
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

    fn run_slot_tool(&self, mode: &str, run: &RunRef, directory: &Path) -> Result<()> {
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
            let deadline = Instant::now() + Duration::from_millis(2500);
            while Instant::now() < deadline {
                if let Some(status) = helper.try_wait().map_err(|_| unknown())? {
                    return if status.success() {
                        Ok(())
                    } else {
                        Err(unknown())
                    };
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(unknown())
        })();
        if result.is_err() {
            let _ = helper.kill();
            let _ = helper.wait();
        }
        result
    }
}

#[derive(Deserialize, Serialize)]
struct Rendezvous {
    generation: Uuid,
    boot: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host: Option<Uuid>,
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

#[derive(Clone)]
struct SharedFifo {
    wire: Arc<Mutex<FifoChannel>>,
    helper: HelperIdentity,
    broken: Arc<AtomicBool>,
}

impl Channel for SharedFifo {
    fn exchange(&mut self, frame: Frame<Request>, limit: Duration) -> io::Result<Frame<Reply>> {
        let id = frame.id;
        let result = self
            .wire
            .lock()
            .map_err(|_| io::ErrorKind::Other)?
            .exchange(frame, limit);
        if result.as_ref().is_err() || result.as_ref().is_ok_and(|reply| reply.id != id) {
            self.broken.store(true, Ordering::Release);
        }
        result
    }

    fn broken(&self) -> bool {
        self.broken.load(Ordering::Acquire)
    }

    fn reaped(&mut self) -> io::Result<bool> {
        helper_identity(self.helper.pid).map(|current| current != Some(self.helper))
    }
    fn terminate(&mut self, limit: Duration) -> io::Result<bool> {
        terminate_helper(self.helper, limit)
    }
}

fn private_fifo(path: &Path, create: bool) -> io::Result<File> {
    use std::os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    };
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
    let info = file.metadata()?;
    // SAFETY: geteuid has no arguments or preconditions.
    if !info.file_type().is_fifo()
        || info.mode() & 0o077 != 0
        || info.uid() != unsafe { libc::geteuid() }
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

struct FifoChannel {
    directory: PathBuf,
    request: File,
    reply: File,
    identities: [FifoIdentity; 2],
}

impl FifoChannel {
    fn verify(&self) -> io::Result<()> {
        for ((file, name), identity) in [&self.request, &self.reply]
            .into_iter()
            .zip(FIFO_NAMES)
            .zip(self.identities)
        {
            if FifoIdentity::of(&file.metadata()?) != identity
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

impl Channel for FifoChannel {
    fn exchange(&mut self, frame: Frame<Request>, limit: Duration) -> io::Result<Frame<Reply>> {
        self.verify()?;
        let deadline = Instant::now() + limit;
        apple_protocol::write(
            Budgeted {
                file: &mut self.request,
                deadline,
            },
            &frame,
        )?;
        self.verify()?;
        apple_protocol::read(Budgeted {
            file: &mut self.reply,
            deadline,
        })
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

    fn attach(
        &self,
        run: &RunRef,
        directory: &Path,
        owner: Option<SupervisorToken>,
    ) -> Result<Recovery> {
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
        };
        let request = Request::Attach {
            run: run.clone(),
            ticket: record.ticket,
            parent_pid: std::process::id(),
        };
        // A leftover reply from an earlier owner cannot complete a new attachment.
        let id = Uuid::new_v4().as_u64_pair().0;
        match channel.exchange(
            Frame {
                id,
                message: request,
                owner,
            },
            RPC_BOUND,
        ) {
            Ok(Frame {
                id: reply_id,
                message: Reply::Ack,
                ..
            }) if reply_id == id => {
                let shared = SharedFifo {
                    wire: Arc::new(Mutex::new(channel)),
                    helper,
                    broken: Arc::default(),
                };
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

    #[test]
    fn macos_requires_verification_of_the_slot_anchor_after_reboot() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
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
        };
        save(&path.join("owner.json"), &OwnerFile::new(&owner, true)).unwrap();
        let mut rendezvous = Rendezvous {
            generation: run.generation,
            boot: Uuid::new_v4(),
            host: None,
            ticket: Uuid::new_v4(),
            grace_nanos: 0,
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
        assert!(backend.stopped_proof(&run, path).unwrap());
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
