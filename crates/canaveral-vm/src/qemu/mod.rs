//! Linux QEMU/KVM driver. The caller supplies host-owned paths and a private
//! per-installation state directory on a local filesystem.

mod args;
mod disk;
mod process;
mod watchdog;
mod wire;

use crate::{
    Architecture, Boot, Driver, DriverError, InstanceHandle, Limits, Observation, Probe, Result,
    VmSpec,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::{
        fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::Duration,
};
use uuid::Uuid;

use self::{
    process::{Identity, Process},
    wire::{Qmp, Status},
};
pub use self::{watchdog::run_helper, wire::BootInstant};

const RECORD: &str = "owner.json";
const RUN: &str = "run.json";
const HALT: &str = "halt.json";
const OVERLAY: &str = "boot.qcow2";
const FIRMWARE_VARS: &str = "firmware-vars.fd";
const QMP_SOCKET: &str = "qmp.sock";
const WATCH_SOCKET: &str = "watch.sock";
const AGENT_CHANNEL: &str = "studio.seventwo.canaveral.agent";
const RESERVED_NAMES: &[&str] = &[
    RECORD,
    RUN,
    HALT,
    OVERLAY,
    FIRMWARE_VARS,
    QMP_SOCKET,
    WATCH_SOCKET,
];

const LOCK_TIMEOUT: Duration = Duration::from_millis(250);
const QMP_TIMEOUT: Duration = Duration::from_millis(125);
const START_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_BOUND: Duration = Duration::from_secs(2);
const TOOL_TIMEOUT: Duration = Duration::from_secs(30);

const KVM: &str = "/dev/kvm";
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

#[derive(Clone)]
pub struct Config {
    pub installation: Uuid,
    pub root: PathBuf,
    pub qemu_system: PathBuf,
    pub qemu_img: PathBuf,
    /// Trusted executable with early dispatch to [run_helper].
    pub helper: PathBuf,
    /// Dedicated, writable cgroup v2 subtree. The driver creates one cgroup per launch.
    pub cgroup_subtree: Option<PathBuf>,
    pub limits: Limits,
}

pub struct QemuDriver {
    config: Config,
    boot: Uuid,
    software: bool,
    #[cfg(feature = "testing")]
    cut: std::sync::Mutex<Option<crate::testing::LaunchCut>>,
}

#[derive(Deserialize, Serialize)]
struct Record {
    handle: InstanceHandle,
    spec: VmSpec,
}

#[derive(Deserialize, Serialize)]
struct Run {
    generation: Uuid,
    boot: Uuid,
    helper: PathBuf,
    qemu: PathBuf,
    software: bool,
    cgroup_subtree: Option<PathBuf>,
    identity: Option<Identity>,
    startup_deadline_ns: u64,
    #[cfg(feature = "testing")]
    cut_after_spawn: bool,
}

impl Run {
    fn cgroup(&self, id: Uuid) -> Option<PathBuf> {
        self.cgroup_subtree
            .as_ref()
            .map(|root| root.join(format!("{id}-{}", self.generation)))
    }

    fn process(&self, boot: Uuid) -> io::Result<Option<Process>> {
        if self.boot != boot {
            return Ok(None);
        }
        self.identity.as_ref().map_or(Ok(None), Identity::open)
    }
}

fn current_boot() -> io::Result<Uuid> {
    fs::read_to_string(BOOT_ID)?
        .trim()
        .parse()
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

fn kvm_available() -> bool {
    OpenOptions::new().read(true).write(true).open(KVM).is_ok()
}

fn retryable_lock(root: &Path, id: Uuid) -> Result<File> {
    disk::lock(root, id, BootInstant::after(LOCK_TIMEOUT))
        .map_err(|_| DriverError::OutcomeUnknown("instance lock unavailable"))
}

fn read_optional<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match disk::read(path) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_run(dir: &Path) -> Result<Option<Run>> {
    read_optional(&dir.join(RUN))
        .map_err(|_| DriverError::OutcomeUnknown("cannot read launch record"))
}

fn process_for(run: &Run, boot: Uuid) -> Result<Option<Process>> {
    run.process(boot)
        .map_err(|_| DriverError::OutcomeUnknown("cannot verify process identity"))
}

fn remove_socket(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.file_type().is_socket() => fs::remove_file(path),
        Ok(_) => Err(io::ErrorKind::InvalidData.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn quiet_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn native_architecture() -> Option<Architecture> {
    match std::env::consts::ARCH {
        "x86_64" => Some(Architecture::X86_64),
        "aarch64" => Some(Architecture::Aarch64),
        _ => None,
    }
}

impl QemuDriver {
    pub fn new(config: Config) -> Result<Self> {
        for path in [
            &config.root,
            &config.helper,
            &config.qemu_system,
            &config.qemu_img,
        ]
        .into_iter()
        .chain(config.cgroup_subtree.iter())
        {
            args::clean_path(path).map_err(|_| DriverError::Refused("invalid host path"))?;
        }
        disk::private_directory(&config.root)
            .map_err(|_| DriverError::Refused("state directory must be owner-only"))?;
        if let Some(subtree) = &config.cgroup_subtree {
            watchdog::validate_cgroup(subtree)
                .map_err(|_| DriverError::Refused("invalid cgroup v2 subtree"))?;
        }
        let boot = current_boot().map_err(|_| DriverError::Failed("cannot read boot ID"))?;
        Ok(Self {
            config,
            boot,
            software: false,
            #[cfg(feature = "testing")]
            cut: std::sync::Mutex::new(None),
        })
    }

    #[cfg(feature = "testing")]
    pub fn with_test_emulation(mut self) -> Self {
        self.software = true;
        self
    }

    #[cfg(feature = "testing")]
    pub fn interrupt_next_launch(&self, cut: crate::testing::LaunchCut) {
        *self.cut.lock().unwrap() = Some(cut);
    }

    pub fn instance_directory(&self, id: Uuid) -> PathBuf {
        self.config.root.join(id.to_string())
    }

    fn lock_owned(&self, handle: &InstanceHandle) -> Result<(File, PathBuf, Record)> {
        if handle.installation != self.config.installation {
            return Err(DriverError::Refused("instance not owned"));
        }
        let lock = retryable_lock(&self.config.root, handle.id)?;
        let dir = self.instance_directory(handle.id);
        let record = self
            .record(&dir)?
            .filter(|record| record.handle == *handle)
            .ok_or(DriverError::Refused("instance not owned"))?;
        Ok((lock, dir, record))
    }

    fn record(&self, dir: &Path) -> Result<Option<Record>> {
        match disk::private_directory(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(DriverError::Refused("instance directory is not private")),
        }
        disk::read(&dir.join(RECORD))
            .map(Some)
            .map_err(|_| DriverError::OutcomeUnknown("cannot read ownership record"))
    }

    fn command(&self, handle: &InstanceHandle, name: &'static str) -> Result<()> {
        let (_lock, dir, _) = self.lock_owned(handle)?;
        let run = read_run(&dir)?.ok_or(DriverError::Refused("instance is stopped"))?;
        match process_for(&run, self.boot)? {
            Some(process) => {
                let deadline = BootInstant::after(QMP_TIMEOUT);
                let mut qmp = process
                    .qmp(&dir, deadline)
                    .map_err(|_| DriverError::OutcomeUnknown("QMP unavailable"))?;
                if name == "system_powerdown" {
                    qmp.command(name, deadline)
                        .map_err(|_| DriverError::OutcomeUnknown("powerdown unconfirmed"))?;
                    return Ok(());
                }
                let expected_running = name == "cont";
                if expected_running && halt_recorded(&dir, &run)? {
                    return Err(DriverError::Refused("instance stop is in progress"));
                }
                status_change(&mut qmp, name, expected_running, deadline)
            }
            None if run.boot == self.boot && run.identity.is_none() => {
                Err(DriverError::OutcomeUnknown("launch pending"))
            }
            None => Err(DriverError::Refused("instance is stopped")),
        }
    }

    /// Requests ACPI powerdown. Success acknowledges the request only.
    pub fn system_powerdown(&self, handle: &InstanceHandle) -> Result<()> {
        self.command(handle, "system_powerdown")
    }

    /// Arms or updates the current run's independent watchdog. The daemon must
    /// use a same-boot deadline and observe before acting on an uncertain reply.
    pub fn arm_deadline(&self, handle: &InstanceHandle, instant: BootInstant) -> Result<()> {
        let (_lock, dir, _) = self.lock_owned(handle)?;
        let run = read_run(&dir)?.ok_or(DriverError::Refused("instance is stopped"))?;
        if process_for(&run, self.boot)?.is_none() {
            return Err(DriverError::Refused("no live instance to arm"));
        }
        let instant = instant
            .nanos()
            .ok_or(DriverError::Refused("deadline is out of range"))?;
        watchdog::arm(&dir, run.generation, instant)
    }

    fn launch(&self, dir: &Path) -> Result<()> {
        let deadline = BootInstant::after(START_TIMEOUT);
        let generation = Uuid::new_v4();
        #[cfg(feature = "testing")]
        let cut = self.cut.lock().unwrap().take();
        let run = Run {
            generation,
            boot: self.boot,
            helper: self.config.helper.clone(),
            qemu: self.config.qemu_system.clone(),
            software: self.software,
            cgroup_subtree: self.config.cgroup_subtree.clone(),
            identity: None,
            startup_deadline_ns: deadline.nanos().expect("local timeout is representable"),
            #[cfg(feature = "testing")]
            cut_after_spawn: cut == Some(crate::testing::LaunchCut::AfterSpawnBeforeProcessRecord),
        };
        disk::write(&dir.join(RUN), &run)
            .map_err(|_| DriverError::OutcomeUnknown("cannot persist launch intent"))?;
        #[cfg(feature = "testing")]
        if cut == Some(crate::testing::LaunchCut::AfterIntent) {
            return Err(DriverError::OutcomeUnknown("interrupted launch"));
        }

        let mut command = quiet_command(&self.config.helper);
        command.args([
            watchdog::WATCH,
            dir.to_str().expect("validated path"),
            &generation.to_string(),
        ]);
        command.process_group(0);
        match process::spawn_native(&mut command) {
            Ok(mut child) => {
                thread::spawn(move || {
                    let _ = child.wait();
                });
                Ok(())
            }
            Err(_) => {
                clear_run(dir)?;
                // No child is issued if spawn fails.
                Err(DriverError::Failed("cannot launch watchdog"))
            }
        }
    }

    /// Launch without running vCPUs. A supervisor can then arm the deadline
    /// before its first resume.
    pub fn start_paused(&self, handle: &InstanceHandle) -> Result<()> {
        self.start_inner(handle, true)
    }

    fn start_inner(&self, handle: &InstanceHandle, paused: bool) -> Result<()> {
        let deadline = BootInstant::after(START_TIMEOUT);
        let mut launched = false;
        while !deadline.expired() {
            let (lock, dir, record) = self.lock_owned(handle)?;
            if let Some(run) = read_run(&dir)? {
                let process = match process_for(&run, self.boot) {
                    Ok(process) => process,
                    Err(_) => {
                        drop(lock);
                        deadline.sleep_slice();
                        continue;
                    }
                };
                if let Some(process) = process {
                    if halt_recorded(&dir, &run)? {
                        return Err(DriverError::Refused("instance stop is in progress"));
                    }
                    let qmp_deadline = BootInstant::after(QMP_TIMEOUT).min(deadline);
                    if let Ok(mut qmp) = process.qmp(&dir, qmp_deadline) {
                        match qmp.status(qmp_deadline) {
                            Ok(Status::Prelaunch) if !paused => {
                                return status_change(&mut qmp, "cont", true, qmp_deadline)
                            }
                            Ok(Status::Running) if paused => {
                                return Err(DriverError::Refused("instance already running"));
                            }
                            Ok(_) => return Ok(()),
                            Err(_) => {}
                        }
                    }
                } else if run.boot != self.boot || run.identity.is_some() {
                    if stopped_state(&dir, &run)? != Observation::Stopped {
                        return Err(DriverError::Failed(
                            "process exited without confirmed vCPU halt",
                        ));
                    }
                    watchdog::verify_empty(handle.id, &run)?;
                    watchdog::remove_cgroup(handle.id, &run)?;
                    clear_run(&dir)?;
                    continue;
                } else if BootInstant::from_nanos(run.startup_deadline_ns).expired() {
                    return Err(DriverError::OutcomeUnknown(
                        "launch expired before process record",
                    ));
                }
            } else {
                if launched {
                    return Err(DriverError::Failed("launch was cancelled"));
                }
                if !self.software && !kvm_available() {
                    return Err(DriverError::Refused("KVM is unavailable"));
                }
                if Some(record.spec.architecture) != native_architecture() {
                    return Err(DriverError::Refused(
                        "KVM requires a native guest architecture",
                    ));
                }
                self.launch(&dir)?;
                launched = true;
            }
            drop(lock);
            deadline.sleep_slice();
        }
        Err(DriverError::OutcomeUnknown(
            "launch not confirmed within startup window",
        ))
    }

    fn stage(&self, directory: &Path, spec: &VmSpec, handle: &InstanceHandle) -> Result<()> {
        let create = || -> io::Result<()> {
            let temporary = tempfile::Builder::new()
                .prefix(".stage-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(&self.config.root)?;
            let dir = temporary.path();
            disk::raw_base(&spec.disk.base, &spec.disk.sha256)?;
            let overlay = dir.join(OVERLAY);
            let mut tool = quiet_command(&self.config.qemu_img);
            process::configure_child(&mut tool);
            tool.args(["create", "-f", "qcow2", "-F", "raw", "-b"])
                .arg(&spec.disk.base)
                .arg(&overlay);
            let child = process::spawn_native(&mut tool)?;
            wait_tool(child)?;
            disk::sync(&overlay)?;
            if let Boot::Firmware {
                variables_template, ..
            } = &spec.boot
            {
                let mut source = File::open(variables_template)?;
                let mut vars = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(dir.join(FIRMWARE_VARS))?;
                io::copy(&mut source, &mut vars)?;
                vars.sync_all()?;
            }
            let name = spec
                .serial_log
                .file_name()
                .ok_or(io::ErrorKind::InvalidInput)?;
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.join(name))?
                .sync_all()?;
            disk::write(
                &dir.join(RECORD),
                &Record {
                    spec: spec.clone(),
                    handle: handle.clone(),
                },
            )?;
            fs::rename(dir, directory)
        };
        create().map_err(|_| DriverError::Failed("cannot stage instance disk or boot files"))?;
        disk::sync(&self.config.root)
            .map_err(|_| DriverError::OutcomeUnknown("cannot confirm durable instance directory"))
    }
}

fn wait_tool(mut child: Child) -> io::Result<()> {
    let deadline = BootInstant::after(TOOL_TIMEOUT);
    loop {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(io::Error::other("image tool failed"))
            };
        }
        if deadline.expired() {
            let _ = child.kill();
            thread::spawn(move || {
                let _ = child.wait();
            });
            return Err(io::ErrorKind::TimedOut.into());
        }
        deadline.sleep_slice();
    }
}

fn clear_run(dir: &Path) -> Result<()> {
    fs::remove_file(dir.join(RUN))
        .and_then(|_| disk::sync(dir))
        .map_err(|_| DriverError::OutcomeUnknown("cannot confirm launch intent removal"))
}

fn halt_recorded(dir: &Path, run: &Run) -> Result<bool> {
    let halted = read_optional::<Uuid>(&dir.join(HALT))
        .map_err(|_| DriverError::OutcomeUnknown("cannot read halt confirmation"))?;
    Ok(halted == Some(run.generation))
}

fn stopped_state(dir: &Path, run: &Run) -> Result<Observation> {
    Ok(if halt_recorded(dir, run)? {
        Observation::Stopped
    } else {
        Observation::ExitedUnverified
    })
}

fn status_change(qmp: &mut Qmp, command: &str, running: bool, deadline: BootInstant) -> Result<()> {
    let after = || DriverError::OutcomeUnknown("QMP state change unconfirmed");
    if (qmp.status(deadline).map_err(|_| after())? == Status::Running) == running {
        return Ok(());
    }
    qmp.command(command, deadline).map_err(|_| after())?;
    if (qmp.status(deadline).map_err(|_| after())? == Status::Running) == running {
        Ok(())
    } else {
        Err(DriverError::Failed("hypervisor did not change state"))
    }
}

impl Driver for QemuDriver {
    fn probe(&self) -> Result<Probe> {
        let accelerator_present = kvm_available();
        let available = (accelerator_present || self.software)
            && process::native_available(&self.config.qemu_system);
        Ok(Probe {
            architectures: native_architecture()
                .filter(|_| available)
                .into_iter()
                .collect(),
            accelerator_present,
            limits: self.config.limits,
            driver_version: env!("CARGO_PKG_VERSION"),
        })
    }

    fn prepare(&self, id: Uuid, spec: &VmSpec) -> Result<InstanceHandle> {
        let dir = self.instance_directory(id);
        let _lock = retryable_lock(&self.config.root, id)?;
        if let Some(record) = self.record(&dir)? {
            if record.handle.installation != self.config.installation
                || record.handle.id != id
                || record.spec != *spec
            {
                return Err(DriverError::Refused("instance ownership or spec differs"));
            }
            // Retry also completes a lost directory fsync reply.
            disk::sync(&self.config.root).map_err(|_| {
                DriverError::OutcomeUnknown("cannot confirm durable instance directory")
            })?;
            return Ok(record.handle);
        }
        if spec.vcpus == 0
            || spec.vcpus > self.config.limits.vcpus
            || spec.memory_mib == 0
            || spec.memory_mib > self.config.limits.memory_mib
            || Some(spec.architecture) != native_architecture()
            || args::validate(spec, &dir).is_err()
        {
            return Err(DriverError::Refused("unsupported or invalid VM spec"));
        }
        let handle = InstanceHandle::issue(self.config.installation, id);
        self.stage(&dir, spec, &handle)?;
        Ok(handle)
    }

    fn start(&self, handle: &InstanceHandle) -> Result<()> {
        self.start_inner(handle, false)
    }

    fn pause(&self, handle: &InstanceHandle) -> Result<()> {
        self.command(handle, "stop")
    }

    fn resume(&self, handle: &InstanceHandle) -> Result<()> {
        self.command(handle, "cont")
    }

    fn force_stop(&self, handle: &InstanceHandle) -> Result<()> {
        let (_lock, dir, _) = self.lock_owned(handle)?;
        let Some(run) = read_run(&dir)? else {
            return Ok(());
        };
        if let Some(process) = process_for(&run, self.boot)? {
            return watchdog::stop(&dir, handle.id, &run, &process, true);
        }
        watchdog::empty_cgroup(handle.id, &run)?;
        if run.identity.is_none() {
            // A bootstrap child cannot execute QEMU without its durable PID record.
            return clear_run(&dir);
        }
        if stopped_state(&dir, &run)? == Observation::Stopped {
            Ok(())
        } else {
            Err(DriverError::OutcomeUnknown(
                "process exited without confirmed vCPU halt",
            ))
        }
    }

    fn observe(&self, handle: &InstanceHandle) -> Result<Observation> {
        let (_lock, dir, _) = match self.lock_owned(handle) {
            Ok(owned) => owned,
            Err(DriverError::Refused(_)) => return Ok(Observation::NotOwned),
            Err(error) => return Err(error),
        };
        let Some(run) = read_run(&dir)? else {
            return Ok(Observation::Stopped);
        };
        let Some(process) = process_for(&run, self.boot)? else {
            if run.identity.is_none() {
                return Ok(if run.boot == self.boot {
                    Observation::LaunchUnknown
                } else {
                    Observation::Stopped
                });
            }
            watchdog::verify_empty(handle.id, &run)?;
            return stopped_state(&dir, &run);
        };
        let deadline = BootInstant::after(QMP_TIMEOUT);
        match process
            .qmp(&dir, deadline)
            .and_then(|mut qmp| qmp.status(deadline))
        {
            Ok(Status::Running) => Ok(Observation::Running),
            Ok(Status::Prelaunch | Status::Halted) => Ok(Observation::Paused),
            Err(_) if process.exited().unwrap_or(false) => {
                watchdog::verify_empty(handle.id, &run)?;
                stopped_state(&dir, &run)
            }
            Err(_) => Err(DriverError::OutcomeUnknown(
                "cannot observe hypervisor state",
            )),
        }
    }

    fn destroy(&self, handle: &InstanceHandle) -> Result<()> {
        let (_lock, dir, _) = self.lock_owned(handle)?;
        if let Some(run) = read_run(&dir)? {
            if process_for(&run, self.boot)?.is_some() {
                return Err(DriverError::Refused("instance still has a live process"));
            }
            if run.boot == self.boot && run.identity.is_none() {
                return Err(DriverError::OutcomeUnknown("launch pending"));
            }
            watchdog::verify_empty(handle.id, &run)?;
            watchdog::remove_cgroup(handle.id, &run)?;
        }
        let scratch = tempfile::Builder::new()
            .prefix(".reap-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.config.root)
            .map_err(|_| DriverError::Failed("cannot stage instance deletion"))?;
        fs::rename(&dir, scratch.path().join("instance"))
            .map_err(|_| DriverError::Failed("cannot detach instance directory"))?;
        disk::sync(&self.config.root)
            .map_err(|_| DriverError::OutcomeUnknown("cannot confirm durable instance deletion"))?;
        scratch
            .close()
            .map_err(|_| DriverError::Failed("cannot remove detached instance files"))
    }

    fn stop_bound(&self) -> Duration {
        STOP_BOUND
    }
}
