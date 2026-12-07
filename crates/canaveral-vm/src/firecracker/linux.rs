use super::{engine_pin, AGENT_PORT};
use crate::{
    qemu::{self, wire},
    Architecture, ContinuousInstant, Driver, DriverError, ErrorCode, InstanceHandle, Limits,
    Observation, Prepared, Probe, Result, RunRef, StopOutcome, SupervisorToken, VmSpec,
};
use std::{
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use uuid::Uuid;

pub struct Config {
    pub installation: Uuid,
    /// Dedicated 0700 Firecracker state root.
    pub root: PathBuf,
    /// Verified releases are installed at <store>/<version>/<architecture>.
    pub engine_store: PathBuf,
    /// Trusted executable with early dispatch to qemu::run_helper.
    pub helper: PathBuf,
    pub cgroup_subtree: PathBuf,
    pub limits: Limits,
    /// IDs reserved exclusively for this installation, used for both UID and GID.
    pub jail_ids: std::ops::RangeInclusive<u32>,
}

pub struct FirecrackerDriver(qemu::QemuDriver);

impl FirecrackerDriver {
    pub fn new(config: Config) -> Result<Self> {
        let architecture = match std::env::consts::ARCH {
            "x86_64" => Architecture::X86_64,
            "aarch64" => Architecture::Aarch64,
            _ => return Err(DriverError::Refused(ErrorCode::UnsupportedOrInvalidVmSpec)),
        };
        let pool = qemu::FirecrackerPool {
            engine_directory: config
                .engine_store
                .join(engine_pin(architecture).version)
                .join(std::env::consts::ARCH),
            ids: config.jail_ids,
        };
        if !config.cgroup_subtree.starts_with("/sys/fs/cgroup") {
            return Err(DriverError::Refused(ErrorCode::InvalidCgroupV2Subtree));
        }
        let driver = qemu::QemuDriver::firecracker(
            qemu::Config {
                installation: config.installation,
                root: config.root,
                qemu_system: config.helper.clone(),
                qemu_img: config.helper.clone(),
                helper: config.helper,
                cgroup_subtree: Some(config.cgroup_subtree),
                limits: config.limits,
                firmware: None,
            },
            pool,
        )?;
        Ok(Self(driver))
    }

    /// Connect only to this owned instance's agent socket and jail identity.
    pub fn connect_agent(
        &self,
        instance: &InstanceHandle,
        timeout: Duration,
    ) -> io::Result<UnixStream> {
        let (endpoint, identity) = self.0.agent_endpoint(instance).map_err(io::Error::other)?;
        connect_agent(&endpoint, identity, timeout)
    }

    #[cfg(feature = "testing")]
    pub fn interrupt_next_launch(&self, cut: crate::testing::LaunchCut) {
        self.0.interrupt_next_launch(cut);
    }
}

impl Driver for FirecrackerDriver {
    fn for_supervisor(&self, owner: &SupervisorToken) -> Box<dyn Driver + '_> {
        self.0.for_supervisor(owner)
    }
    fn probe(&self) -> Result<Probe> {
        self.0.probe()
    }
    fn list(&self) -> Result<Vec<Prepared>> {
        self.0.list()
    }
    fn prepare(&self, id: Uuid, spec: &VmSpec) -> Result<Prepared> {
        self.0.prepare(id, spec)
    }
    fn start(&self, instance: &InstanceHandle) -> Result<RunRef> {
        self.0.start(instance)
    }
    fn start_paused(&self, instance: &InstanceHandle) -> Result<RunRef> {
        self.0.start_paused(instance)
    }
    fn continuous_now(&self) -> Result<ContinuousInstant> {
        self.0.continuous_now()
    }
    fn arm_deadline(&self, reference: &RunRef, due: ContinuousInstant, epoch: u64) -> Result<()> {
        self.0.arm_deadline(reference, due, epoch)
    }
    fn pause(&self, reference: &RunRef) -> Result<()> {
        self.0.pause(reference)
    }
    fn resume(&self, reference: &RunRef) -> Result<()> {
        self.0.resume(reference)
    }
    fn force_stop(&self, reference: &RunRef) -> Result<StopOutcome> {
        self.0.force_stop(reference)
    }
    fn observe(&self, instance: &InstanceHandle) -> Result<Observation> {
        self.0.observe(instance)
    }
    fn acknowledge_exit(&self, reference: &RunRef) -> Result<()> {
        self.0.acknowledge_exit(reference)
    }
    fn destroy(&self, instance: &InstanceHandle) -> Result<()> {
        self.0.destroy(instance)
    }
    fn stop_bound(&self) -> Duration {
        self.0.stop_bound()
    }
}

/// Adapt the Firecracker host-side vsock handshake to an ordered byte stream.
fn connect_agent(endpoint: &Path, identity: u32, timeout: Duration) -> io::Result<UnixStream> {
    use rustix::fs::{fstat, openat2, FileType, Mode, OFlags, ResolveFlags, CWD};
    let limit = wire::BootInstant::now()
        .checked_add(timeout)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let socket = openat2(
        CWD,
        endpoint,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?;
    if FileType::from_raw_mode(fstat(&socket)?.st_mode) != FileType::Socket {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // procfs refers to the pinned socket inode, even if the jail replaces
    // the pathname between validation and connect.
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", socket.as_raw_fd()));
    let mut stream = wire::connect(&pinned, limit)?;
    let peer = rustix::net::sockopt::socket_peercred(&stream)?;
    if peer.uid.as_raw() != identity || peer.gid.as_raw() != identity {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.set_nonblocking(false)?;
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|value| !value.is_zero())
            .ok_or(io::Error::from(io::ErrorKind::TimedOut))
    };
    stream.set_write_timeout(Some(remaining()?))?;
    writeln!(stream, "CONNECT {AGENT_PORT}")?;
    let mut line = Vec::new();
    for _ in 0..32 {
        stream.set_read_timeout(Some(remaining()?))?;
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            let accepted = std::str::from_utf8(&line)
                .ok()
                .and_then(|line| line.strip_prefix("OK "))
                .is_some_and(|port| port.parse::<u32>().is_ok_and(|port| port != 0));
            if !accepted {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            stream.set_write_timeout(None)?;
            stream.set_read_timeout(None)?;
            return Ok(stream);
        }
        line.push(byte[0]);
    }
    Err(io::ErrorKind::InvalidData.into())
}
