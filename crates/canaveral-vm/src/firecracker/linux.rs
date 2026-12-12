use super::{engine_pin, AGENT_PORT};
use crate::{
    qemu::{self, wire},
    Architecture, ContinuousInstant, Driver, DriverError, ErrorCode, InstanceHandle, Limits,
    Observation, Prepared, Probe, Result, RunRef, StopOutcome, SupervisorToken, VmSpec,
};
use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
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

pub struct FirecrackerDriver(
    qemu::QemuDriver,
    #[cfg(feature = "testing")] std::sync::Mutex<Option<AgentHook>>,
);

#[cfg(feature = "testing")]
type AgentHook = (
    std::sync::mpsc::SyncSender<()>,
    std::sync::mpsc::Receiver<()>,
);

/// An agent connection held after its socket was pinned and connected
/// under the instance lock, before the handshake. Dropping it releases the
/// connection.
#[cfg(feature = "testing")]
pub struct AgentHold {
    reached: std::sync::mpsc::Receiver<()>,
    release: std::sync::mpsc::SyncSender<()>,
}

#[cfg(feature = "testing")]
impl AgentHold {
    /// Wait until the connection is held. Returns false after 30 seconds.
    pub fn reached(&self) -> bool {
        self.reached.recv_timeout(Duration::from_secs(30)).is_ok()
    }

    pub fn release(self) {
        let _ = self.release.send(());
    }
}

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
        Ok(Self(
            driver,
            #[cfg(feature = "testing")]
            Default::default(),
        ))
    }

    /// Connect only to this owned instance's agent socket and jail identity.
    /// Ownership refusals carry the [DriverError] as the error's inner value.
    pub fn connect_agent(
        &self,
        instance: &InstanceHandle,
        timeout: Duration,
    ) -> io::Result<UnixStream> {
        let limit = wire::BootInstant::now()
            .checked_add(timeout)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let stream = self.0.connect_agent_socket(instance, limit)?;
        #[cfg(feature = "testing")]
        {
            let hook = self.1.lock().unwrap().take();
            if let Some((reached, release)) = hook {
                let _ = reached.send(());
                let _ = release.recv();
            }
        }
        handshake(stream, deadline)
    }

    /// Hold the next agent connection after it is connected and its peer
    /// authenticated, with the instance lock released, until the hold is
    /// released.
    #[cfg(feature = "testing")]
    pub fn hold_agent_after_connect(&self) -> AgentHold {
        let (reached_send, reached) = std::sync::mpsc::sync_channel(1);
        let (release, release_receive) = std::sync::mpsc::sync_channel(1);
        *self.1.lock().unwrap() = Some((reached_send, release_receive));
        AgentHold { reached, release }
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
/// The stream is already bound to the authenticated listener.
fn handshake(mut stream: UnixStream, deadline: Instant) -> io::Result<UnixStream> {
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
