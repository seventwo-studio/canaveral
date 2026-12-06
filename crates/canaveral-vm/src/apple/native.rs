use super::*;
use crate::{apple_protocol, Architecture, Limits};
use std::{
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::{mpsc, Arc},
    thread,
    time::Instant,
};

type Work = (Frame<Request>, mpsc::SyncSender<io::Result<Frame<Reply>>>);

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
        })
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
        for name in ["attach.in", "attach.out"] {
            let path = directory.join(name);
            if let Err(error) = fs::remove_file(&path) {
                if error.kind() != io::ErrorKind::NotFound {
                    return Err(unknown());
                }
            }
            if !self.grace.is_zero() {
                private_fifo(&path, true).map_err(|_| unknown())?;
            }
        }
        save(
            &directory.join("attach.json"),
            &Rendezvous {
                generation: run.generation,
                boot: boot_session()?,
                ticket: Uuid::new_v4(),
                grace_nanos: self.grace.as_nanos() as u64,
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
        let mut input = child.stdin.take().ok_or_else(unknown)?;
        let mut output = child.stdout.take().ok_or_else(unknown)?;
        let (sender, receiver) = mpsc::sync_channel::<Work>(1);
        thread::Builder::new()
            .spawn(move || {
                while let Ok((frame, reply)) = receiver.recv() {
                    let result = apple_protocol::write(&mut input, &frame)
                        .and_then(|_| apple_protocol::read(&mut output));
                    let failed = result.is_err();
                    let _ = reply.send(result);
                    if failed {
                        break;
                    }
                }
            })
            .map_err(|_| unknown())?;
        let channel = ProcessChannel {
            child: Arc::new(Mutex::new(child)),
            sender,
        };
        let mut live = self.live.lock().map_err(|_| unknown())?;
        live.retain(|_, connected| !connected.clone().reaped().unwrap_or(false));
        live.insert(run.generation, channel.clone());
        Ok(Box::new(channel))
    }

    fn recover(&self, run: &RunRef, directory: &Path) -> Result<Recovery> {
        if let Some(channel) = self
            .attached
            .lock()
            .map_err(|_| unknown())?
            .get(&run.generation)
            .cloned()
        {
            return Ok(Recovery::Connected(Box::new(channel)));
        }
        let live = self.live.lock().map_err(|_| unknown())?;
        Ok(match live.get(&run.generation).cloned() {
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
    fn stopped_proof(&self, run: &RunRef, directory: &Path) -> Result<bool> {
        if load::<Uuid>(&directory.join("framework-stopped.json"))? == Some(run.generation) {
            return Ok(true);
        }
        let Some(record) = load::<Rendezvous>(&directory.join("attach.json"))? else {
            // The launched helper requires a durably published manifest.
            return Ok(true);
        };
        Ok(record.generation != run.generation || record.boot != boot_session()?)
    }
}

#[derive(Deserialize, Serialize)]
struct Rendezvous {
    generation: Uuid,
    boot: Uuid,
    ticket: Uuid,
    grace_nanos: u64,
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
struct SharedFifo(Arc<Mutex<FifoChannel>>);

impl Channel for SharedFifo {
    fn exchange(&mut self, frame: Frame<Request>, limit: Duration) -> io::Result<Frame<Reply>> {
        self.0
            .lock()
            .map_err(|_| io::ErrorKind::Other)?
            .exchange(frame, limit)
    }

    fn reaped(&mut self) -> io::Result<bool> {
        Ok(false)
    }
    fn terminate(&mut self, _: Duration) -> io::Result<bool> {
        Ok(false)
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
    request: File,
    reply: File,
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
        let deadline = Instant::now() + limit;
        apple_protocol::write(
            Budgeted {
                file: &mut self.request,
                deadline,
            },
            &frame,
        )?;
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

    fn attach(&self, run: &RunRef, directory: &Path) -> Result<Recovery> {
        let Some(record) = load::<Rendezvous>(&directory.join("attach.json"))? else {
            return Ok(Recovery::Unknown);
        };
        if record.generation != run.generation
            || record.boot != boot_session()?
            || record.grace_nanos == 0
        {
            return Ok(Recovery::Unknown);
        }
        let mut channel = FifoChannel {
            request: private_fifo(&directory.join("attach.in"), false).map_err(|_| unknown())?,
            reply: private_fifo(&directory.join("attach.out"), false).map_err(|_| unknown())?,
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
            },
            RPC_BOUND,
        ) {
            Ok(Frame {
                id: reply_id,
                message: Reply::Ack,
            }) if reply_id == id => {
                let shared = SharedFifo(Arc::new(Mutex::new(channel)));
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
