//! Linux QEMU/KVM driver. The caller supplies host-owned paths and a private
//! per-installation state directory on a local filesystem.
use crate::{authorize_supervisor, qemu_owner::Record, OwnerFile, SupervisorToken};
use crate::{ContinuousInstant, ErrorCode, Prepared, RunRef, StopOutcome, VmState};

mod args;
mod disk;
mod firecracker_adapter;
mod firecracker_ids;
pub(crate) use firecracker_ids::FirecrackerPool;
mod process;
mod serial;
mod watchdog;
mod windows;
pub use windows::probe_swtpm;
pub(crate) mod wire;

use crate::{
    Architecture, Boot, Driver, DriverError, InstanceHandle, Limits, Observation, Probe, Result,
    VmSpec,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::fd::AsRawFd,
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::Duration,
};
use uuid::Uuid;

pub use self::watchdog::run_helper;
use self::wire::BootInstant;
use self::{
    process::{Identity, Process},
    wire::{Qmp, Status},
};

const RECORD: &str = "owner.json";
const RUN: &str = "run.json";
const LAUNCH_FAILURE: &str = "launch-failure.json";
const ENDED: &str = "ended.json";
const HALT: &str = "halt.json";
const OVERLAY: &str = "boot.qcow2";
const FIRMWARE_VARS: &str = "firmware-vars.fd";
const QMP_SOCKET: &str = "qmp.sock";
const WATCH_SOCKET: &str = "watch.sock";
const AGENT_CHANNEL: &str = "studio.seventwo.canaveral.agent";
const SERIAL_LOG: &str = "serial.log";
const AGENT_SOCKET: &str = "agent.sock";
const FIRECRACKER_STAGE: &str = ".fc-stage";
const FIRECRACKER_REAP: &str = ".fc-reap";

const LOCK_TIMEOUT: Duration = Duration::from_millis(250);
const QMP_TIMEOUT: Duration = Duration::from_millis(125);
const START_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_BOUND: Duration = Duration::from_secs(2);
const TOOL_TIMEOUT: Duration = Duration::from_secs(30);

const KVM: &str = "/dev/kvm";
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

#[derive(Clone)]
pub struct Firmware {
    pub code: PathBuf,
    pub variables_template: PathBuf,
}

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
    pub firmware: Option<Firmware>,
}

#[derive(Clone)]
pub struct QemuDriver {
    firecracker: Option<FirecrackerPool>,
    swtpm: Option<PathBuf>,
    supervisor: Option<SupervisorToken>,
    config: Config,
    boot: Uuid,
    software: bool,
    #[cfg(feature = "testing")]
    cut: std::sync::Arc<std::sync::Mutex<Option<crate::testing::LaunchCut>>>,
}

fn read_owner(path: &Path) -> io::Result<Record> {
    let record = disk::read::<OwnerFile<Record>>(path)?
        .into_record(|record| record.supervisor_verifier.is_some())?;
    if (record.firecracker.is_some() && record.supervisor_verifier.is_none())
        || record.windows.is_some() != record.spec.boot.is_windows()
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(record)
}

fn write_owner(path: &Path, record: &Record) -> io::Result<()> {
    disk::write(
        path,
        &OwnerFile::new(record, record.supervisor_verifier.is_some()),
    )
}

impl Record {
    fn prepared(self, dir: &Path) -> Prepared {
        Prepared {
            instance: self.handle,
            serial_log: self.spec.serial_log.then(|| dir.join(SERIAL_LOG)),
            agent_socket: self.spec.agent_channel.then(|| {
                if self.firecracker.is_some() {
                    dir.join(firecracker_adapter::VSOCK)
                } else {
                    dir.join(AGENT_SOCKET)
                }
            }),
        }
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
struct Run {
    generation: Uuid,
    boot: Uuid,
    helper: PathBuf,
    qemu: PathBuf,
    software: bool,
    cgroup_subtree: Option<PathBuf>,
    identity: Option<Identity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tpm: Option<Identity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    swtpm: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    windows: Option<crate::WindowsPhase>,
    namespace: process::PidNamespace,
    base_stamp: disk::BaseStamp,
    supervised: bool,
    startup_deadline_ns: u64,
    #[cfg(feature = "testing")]
    cut: Option<crate::testing::LaunchCut>,
}

impl Run {
    fn cgroup(&self, id: Uuid) -> Option<PathBuf> {
        self.cgroup_subtree
            .as_ref()
            .map(|root| root.join(format!("{id}-{}", self.generation)))
    }

    fn pending(&self, boot: Uuid) -> bool {
        self.boot == boot
            && self.identity.is_none()
            && !BootInstant::from_nanos(self.startup_deadline_ns).expired()
    }

    fn reference(&self, instance: &InstanceHandle) -> RunRef {
        RunRef {
            instance: instance.clone(),
            generation: self.generation,
        }
    }

    fn watch_cgroup(&self, id: Uuid) -> Option<PathBuf> {
        self.cgroup_subtree
            .as_ref()
            .map(|root| root.join(format!("watch-{id}-{}", self.generation)))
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

fn retryable_lock(root: &Path, id: Uuid, deadline: BootInstant) -> Result<File> {
    disk::lock(root, id, deadline)
        .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::InstanceLockUnavailable))
}

fn read_optional<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match disk::read(path) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_run(dir: &Path) -> Result<Option<Run>> {
    let load = || -> io::Result<Option<Run>> {
        let run: Option<Run> = read_optional(&dir.join(RUN))?;
        let owner = read_owner(&dir.join(RECORD))?;
        if owner.windows.is_none() {
            if run.as_ref().is_some_and(|run| run.windows.is_some()) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            return Ok(run);
        }
        let fence: Option<Run> = disk::read(&dir.join(windows::LAUNCH_FENCE))?;
        match (fence, run) {
            (None, None) => Ok(None),
            (Some(fence), None) if fence.windows.is_some() => Ok(Some(fence)),
            (Some(fence), Some(run)) if fence == run && fence.windows.is_some() => Ok(Some(fence)),
            (Some(fence), Some(run))
                if fence.windows.is_some()
                    && fence.identity.is_some()
                    && run.identity.is_none()
                    && run.tpm.is_none() =>
            {
                let mut pending = fence.clone();
                pending.identity = None;
                pending.tpm = None;
                if pending == run {
                    return Ok(Some(fence));
                }
                Err(io::ErrorKind::InvalidData.into())
            }
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    };
    load().map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotReadLaunchRecord))
}

fn write_run(dir: &Path, run: &Run) -> io::Result<()> {
    if run.windows.is_some() {
        // The independent ownership fence precedes the journal at both
        // publication cuts. Neither executable can run before both commits.
        disk::write(&dir.join(windows::LAUNCH_FENCE), &Some(run))?;
        #[cfg(feature = "testing")]
        if run.identity.is_some() && dir.join("fixture-windows-fence-cut").exists() {
            std::process::exit(86);
        }
    }
    disk::write(&dir.join(RUN), run)
}

fn validate_namespace(run: &Run) -> Result<()> {
    if process::PidNamespace::current().ok() != Some(run.namespace) {
        return Err(DriverError::OutcomeUnknown(
            ErrorCode::PidNamespaceUnverified,
        ));
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
struct LaunchFailure {
    generation: Uuid,
    code: ErrorCode,
    detail: String,
}

fn launch_error(
    dir: &Path,
    generation: Uuid,
    code: ErrorCode,
    detail: &'static str,
) -> DriverError {
    let report = LaunchFailure {
        generation,
        code,
        detail: detail.into(),
    };
    let _ = disk::write(&dir.join(LAUNCH_FAILURE), &report);
    DriverError::Failed(code)
}

fn read_launch_error(dir: &Path, run: &Run) -> Result<Option<ErrorCode>> {
    read_optional::<LaunchFailure>(&dir.join(LAUNCH_FAILURE))
        .map(|report| {
            report
                .filter(|report| report.generation == run.generation)
                .map(|report| report.code)
        })
        .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotReadLaunchRecord))
}

fn tpm_process(run: &Run) -> Result<Option<Process>> {
    let unknown = || DriverError::OutcomeUnknown(ErrorCode::CannotVerifyProcessIdentity);
    match &run.tpm {
        Some(identity) if run.windows.is_some() => identity.open().map_err(|_| unknown()),
        None if run.windows.is_none() || run.identity.is_none() => Ok(None),
        _ => Err(unknown()),
    }
}

fn require_live_tpm(run: &Run) -> Result<()> {
    if run.windows.is_some() && tpm_process(run)?.is_none() {
        return Err(DriverError::OutcomeUnknown(
            ErrorCode::CannotVerifyProcessIdentity,
        ));
    }
    Ok(())
}

fn process_for(run: &Run, boot: Uuid) -> Result<Option<Process>> {
    validate_namespace(run)?;
    run.process(boot)
        .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotVerifyProcessIdentity))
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
        .chain(
            config
                .firmware
                .iter()
                .flat_map(|fw| [&fw.code, &fw.variables_template]),
        ) {
            args::clean_path(path).map_err(|_| DriverError::Refused(ErrorCode::InvalidHostPath))?;
        }
        disk::private_directory(&config.root)
            .map_err(|_| DriverError::Refused(ErrorCode::StateDirectoryMustBeOwnerOnly))?;
        if let Some(subtree) = &config.cgroup_subtree {
            watchdog::validate_cgroup(subtree)
                .map_err(|_| DriverError::Refused(ErrorCode::InvalidCgroupV2Subtree))?;
        }
        let boot = current_boot().map_err(|_| DriverError::Failed(ErrorCode::CannotReadBootId))?;
        Ok(Self {
            config,
            boot,
            software: false,
            supervisor: None,
            firecracker: None,
            swtpm: None,
            #[cfg(feature = "testing")]
            cut: Default::default(),
        })
    }

    /// Use a trusted local swtpm executable for Windows guests.
    pub fn with_swtpm(mut self, binary: PathBuf) -> Self {
        self.swtpm = Some(binary);
        self
    }

    fn windows_host(&self, spec: &VmSpec, deadline: BootInstant) -> Result<&Path> {
        spec.validate_windows()?;
        if self.firecracker.is_some()
            || (!self.software && native_architecture() != Some(Architecture::X86_64))
        {
            return Err(DriverError::Refused(ErrorCode::WrongGuestOs));
        }
        if !self.software && !kvm_available() {
            return Err(DriverError::Refused(ErrorCode::KvmIsUnavailable));
        }
        let binary = self
            .swtpm
            .as_deref()
            .ok_or(DriverError::Refused(ErrorCode::SwtpmUnavailable))?;
        windows::probe_swtpm_until(binary, deadline)?;
        let Boot::Windows(boot) = &spec.boot else {
            return Err(DriverError::Refused(ErrorCode::WrongGuestOs));
        };
        windows::probe_qemu(&self.config.qemu_system, boot, deadline)?;
        Ok(binary)
    }

    /// Read the durable installation/media phase for this owned instance.
    pub fn windows_phase(&self, instance: &InstanceHandle) -> Result<crate::WindowsPhase> {
        let (_lock, dir, owner) = self.lock_owned(instance)?;
        if !owner.spec.boot.is_windows() {
            return Err(DriverError::Refused(ErrorCode::WrongGuestOs));
        }
        windows::phase(
            owner.windows.as_ref().expect("Windows owner validated"),
            &dir,
        )
        .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotReadLaunchRecord))
    }

    /// The caller attests that installation completed. Only an executed,
    /// positively stopped install generation can detach the install media.
    pub fn complete_windows_install(
        &self,
        reference: &RunRef,
        token: Option<&SupervisorToken>,
    ) -> Result<()> {
        let (_lock, dir, owner) = self.lock_owned(&reference.instance)?;
        authorize_supervisor(
            owner.supervisor_verifier,
            token.copied().or(self.supervisor),
        )?;
        if !owner.spec.boot.is_windows() {
            return Err(DriverError::Refused(ErrorCode::WrongGuestOs));
        }
        let run = matching_run(&dir, reference)?;
        let mut owner = owner;
        let windows = owner.windows.as_mut().expect("Windows owner validated");
        let unavailable = || DriverError::OutcomeUnknown(ErrorCode::CannotReadLaunchRecord);
        let receipt = windows::completion(&dir).map_err(|_| unavailable())?;
        if windows
            .completed_install
            .is_some_and(|id| id != run.generation)
            || receipt.is_some_and(|id| id != run.generation)
        {
            return Err(unavailable());
        }
        if run.windows != Some(crate::WindowsPhase::Install)
            || process_for(&run, self.boot)?.is_some()
            || !windows::executed(&dir, run.generation).map_err(|_| unavailable())?
        {
            return Err(DriverError::Refused(ErrorCode::WindowsInstallUnconfirmed));
        }
        if !matches!(halt_evidence(&dir, &run)?, Some(HaltEvidence::Confirmed))
            || absent_state(&dir, reference.instance.id, &run, self.boot)? != VmState::Stopped
        {
            return Err(DriverError::Refused(
                ErrorCode::WindowsInstallHaltUnverified,
            ));
        }
        let persist = |_| DriverError::OutcomeUnknown(ErrorCode::CannotPersistLaunchIntent);
        if receipt.is_none() {
            windows::complete(&dir, run.generation).map_err(persist)?;
        }
        if windows.completed_install.is_none() {
            windows.completed_install = Some(run.generation);
            write_owner(&dir.join(RECORD), &owner).map_err(persist)?;
        }
        disk::sync(&dir).map_err(persist)
    }

    pub(crate) fn firecracker(config: Config, pool: FirecrackerPool) -> Result<Self> {
        pool.validate()?;
        firecracker_adapter::validate_config(&pool.runtime(*pool.ids.start()))
            .map_err(|_| DriverError::Refused(ErrorCode::InvalidHostPath))?;
        crate::engine_store::verify_host_directory(&config.root)
            .map_err(|_| DriverError::Refused(ErrorCode::StateDirectoryMustBeOwnerOnly))?;
        let mut driver = Self::new(config)?;
        driver.firecracker = Some(pool);
        Ok(driver)
    }

    fn verify_firecracker_engine(&self) -> Result<()> {
        if let Some(pool) = &self.firecracker {
            firecracker_adapter::validate_runtime(&pool.runtime(*pool.ids.start()))
                .map_err(|_| DriverError::Refused(ErrorCode::FirecrackerEngineUnverified))?;
        }
        Ok(())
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

    pub(crate) fn agent_endpoint(&self, instance: &InstanceHandle) -> Result<(PathBuf, u32)> {
        let (_lock, directory, owner) = self.lock_owned(instance)?;
        let runtime = owner
            .firecracker
            .filter(|_| owner.spec.agent_channel)
            .ok_or(DriverError::Refused(ErrorCode::InstanceNotOwned))?;
        Ok((directory.join(firecracker_adapter::VSOCK), runtime.uid))
    }

    fn lock_owned(&self, handle: &InstanceHandle) -> Result<(File, PathBuf, Record)> {
        self.lock_owned_until(handle, BootInstant::after(LOCK_TIMEOUT))
    }

    fn lock_owned_until(
        &self,
        handle: &InstanceHandle,
        deadline: BootInstant,
    ) -> Result<(File, PathBuf, Record)> {
        if handle.installation != self.config.installation {
            return Err(DriverError::Refused(ErrorCode::InstanceNotOwned));
        }
        let lock = retryable_lock(&self.config.root, handle.id, deadline)?;
        let dir = self.instance_directory(handle.id);
        let record = self
            .record(&dir)?
            .filter(|record| record.handle == *handle && self.runtime_matches(record))
            .ok_or(DriverError::Refused(ErrorCode::InstanceNotOwned))?;
        Ok((lock, dir, record))
    }

    fn record(&self, dir: &Path) -> Result<Option<Record>> {
        match disk::private_directory(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => {
                return Err(DriverError::Refused(
                    ErrorCode::InstanceDirectoryIsNotPrivate,
                ))
            }
        }
        read_owner(&dir.join(RECORD))
            .map(Some)
            .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotReadOwnershipRecord))
    }

    fn command(&self, reference: &RunRef, name: &'static str) -> Result<()> {
        let (lock, dir, owner) = self.lock_owned(&reference.instance)?;
        authorize_supervisor(owner.supervisor_verifier, self.supervisor)?;
        let run = matching_run(&dir, reference)?;
        let process = process_for(&run, self.boot)?
            .ok_or(DriverError::Refused(ErrorCode::InstanceIsStopped))?;
        let running = name == "cont";
        if name == "cont"
            && owner
                .windows
                .as_ref()
                .is_some_and(|windows| windows::phase(windows, &dir).ok() != run.windows)
        {
            return Err(DriverError::OutcomeUnknown(
                ErrorCode::CannotReadLaunchRecord,
            ));
        }
        require_live_tpm(&run)?;
        if running && halt_recorded(&dir, &run)? {
            return Err(DriverError::Refused(ErrorCode::InstanceStopIsInProgress));
        }
        if running && run.supervised {
            watchdog::check_armed(&dir, run.generation)?;
        }
        let deadline = BootInstant::after(QMP_TIMEOUT);
        let mut qmp = process
            .qmp(&dir, deadline)
            .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::QmpUnavailable))?;
        if name == "system_powerdown" {
            qmp.command(name, deadline)
                .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::PowerdownUnconfirmed))?;
            return Ok(());
        }
        status_change(&mut qmp, name, running, deadline)?;
        if running {
            record_install_execution(lock, &dir, &run, deadline)?;
        }
        Ok(())
    }

    pub fn system_powerdown(&self, run: &RunRef) -> Result<()> {
        self.command(run, "system_powerdown")
    }

    fn launch(
        &self,
        dir: &Path,
        supervised: bool,
        base: File,
        base_stamp: disk::BaseStamp,
        deadline: BootInstant,
        windows_launch: Option<(crate::WindowsPhase, PathBuf)>,
    ) -> Result<()> {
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
            tpm: None,
            windows: windows_launch.as_ref().map(|(phase, _)| *phase),
            swtpm: windows_launch.map(|(_, binary)| binary),
            base_stamp,
            namespace: process::PidNamespace::current()
                .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::PidNamespaceUnverified))?,
            supervised,
            startup_deadline_ns: deadline.nanos().expect("local timeout is representable"),
            #[cfg(feature = "testing")]
            cut,
        };
        write_run(dir, &run)
            .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotPersistLaunchIntent))?;
        #[cfg(feature = "testing")]
        if cut == Some(crate::testing::LaunchCut::AfterIntent) {
            return Err(DriverError::OutcomeUnknown(ErrorCode::InterruptedLaunch));
        }

        let mut command = quiet_command(&self.config.helper);
        command.args([
            watchdog::WATCH,
            dir.to_str().expect("validated path"),
            &generation.to_string(),
            &base.as_raw_fd().to_string(),
        ]);
        command.process_group(0);
        let fail_close_range =
            cfg!(feature = "testing") && dir.join("fixture-close-range").exists();
        match process::spawn_with_base(&mut command, Some(base), fail_close_range) {
            Ok(mut child) => {
                let cgroup = dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.parse().ok())
                    .and_then(|id| run.watch_cgroup(id));
                thread::spawn(move || {
                    let _ = child.wait();
                    if let Some(path) = cgroup {
                        let _ = fs::remove_dir(path);
                    }
                });
                Ok(())
            }
            Err(error) if error.raw_os_error() == Some(process::CLOSE_RANGE_FAILURE) => {
                Err(launch_error(
                    dir,
                    generation,
                    ErrorCode::CloseRangeUnavailable,
                    "cannot close inherited descriptors",
                ))
            }
            Err(_) => Err(launch_error(
                dir,
                generation,
                ErrorCode::CannotLaunchWatchdog,
                "cannot start the watchdog",
            )),
        }
    }

    fn start_inner(&self, handle: &InstanceHandle, paused: bool) -> Result<RunRef> {
        let mut deadline = BootInstant::after(START_TIMEOUT);
        let mut launched = false;
        let mut uncertain_cont = false;
        while !deadline.expired() {
            // The watchdog holds the instance lock while it commits process
            // identity. Our launch can wait for that handoff within its own
            // deadline, even when it outlasts the normal lock budget.
            let lock_deadline = if launched {
                deadline
            } else {
                BootInstant::after(LOCK_TIMEOUT).min(deadline)
            };
            let (lock, dir, record) = self.lock_owned_until(handle, lock_deadline)?;
            if self.retiring_identity(handle.id)?
                || windows::reap_pending(&self.config.root, handle.id)?
            {
                return Err(DriverError::Refused(ErrorCode::InstanceStopIsInProgress));
            }
            authorize_supervisor(record.supervisor_verifier, self.supervisor)?;
            if self.supervisor.is_some() && !paused {
                return Err(DriverError::Refused(ErrorCode::DeadlineRequired));
            }
            let phase = record
                .windows
                .as_ref()
                .map(|owner| windows::phase(owner, &dir))
                .transpose()
                .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotReadLaunchRecord))?;
            if let Some(run) = read_run(&dir)? {
                validate_namespace(&run)?;
                if launched {
                    if let Some(code) = read_launch_error(&dir, &run)? {
                        return Err(DriverError::Failed(code));
                    }
                }
                match process_for(&run, self.boot) {
                    Ok(Some(process)) => {
                        if run.windows != phase {
                            return Err(DriverError::OutcomeUnknown(
                                ErrorCode::CannotReadLaunchRecord,
                            ));
                        }
                        require_live_tpm(&run)?;
                        if run.supervised && !paused {
                            return Err(DriverError::Refused(ErrorCode::DeadlineRequired));
                        }
                        if halt_recorded(&dir, &run)? {
                            return Err(DriverError::Refused(ErrorCode::InstanceStopIsInProgress));
                        }
                        let qmp_deadline = BootInstant::after(QMP_TIMEOUT).min(deadline);
                        if let Ok(mut qmp) = process.qmp(&dir, qmp_deadline) {
                            match qmp.status(qmp_deadline) {
                                Ok(status @ (Status::Prelaunch | Status::Running))
                                    if !paused
                                        && (!uncertain_cont || status == Status::Running) =>
                                {
                                    let transition = if status == Status::Prelaunch {
                                        resume_prelaunch(&mut qmp, qmp_deadline)
                                    } else {
                                        Ok(())
                                    };
                                    match transition {
                                        Ok(()) => {
                                            record_install_execution(lock, &dir, &run, deadline)?;
                                            #[cfg(feature = "testing")]
                                            if run.cut == Some(crate::testing::LaunchCut::AfterExecutionBeforeAck)
                                                && launched
                                            {
                                                return Err(DriverError::OutcomeUnknown(ErrorCode::InterruptedLaunch));
                                            }
                                            return Ok(run.reference(handle));
                                        }
                                        Err(DriverError::OutcomeUnknown(
                                            ErrorCode::QmpStateChangeUnconfirmed,
                                        )) if launched => {
                                            // cont may have taken effect. From here only an
                                            // observed Running, within the same startup
                                            // deadline, confirms the start; cont is never
                                            // repeated and any other state stays unknown.
                                            uncertain_cont = true;
                                        }
                                        Err(error) => return Err(error),
                                    }
                                }
                                Ok(Status::Running) if paused => {
                                    return Err(DriverError::Refused(
                                        ErrorCode::InstanceAlreadyRunning,
                                    ));
                                }
                                Ok(_) if paused && !run.supervised => {
                                    return Err(DriverError::Refused(ErrorCode::DeadlineRequired));
                                }
                                Ok(_) if uncertain_cont || (launched && !paused) => {
                                    return Err(DriverError::OutcomeUnknown(
                                        ErrorCode::QmpStateChangeUnconfirmed,
                                    ));
                                }
                                Ok(_) => return Ok(run.reference(handle)),
                                Err(_) => {}
                            }
                        }
                    }
                    Ok(None) => {
                        if uncertain_cont {
                            return Err(DriverError::OutcomeUnknown(
                                ErrorCode::QmpStateChangeUnconfirmed,
                            ));
                        }
                        #[cfg(feature = "testing")]
                        if launched
                            && run.cut
                                == Some(crate::testing::LaunchCut::AfterSpawnBeforeProcessRecord)
                            && read_optional::<Uuid>(&dir.join("fixture-spawn-cut"))
                                .ok()
                                .flatten()
                                == Some(run.generation)
                        {
                            return Err(DriverError::OutcomeUnknown(ErrorCode::InterruptedLaunch));
                        }
                        match absent_state(&dir, handle.id, &run, self.boot)? {
                            VmState::Stopped if !launched => {
                                if run.boot == self.boot {
                                    watchdog::remove_cgroup(handle.id, &run)?;
                                    watchdog::remove_watch_group(handle.id, &run)?;
                                }
                                clear_run(&dir, &run)?;
                                continue;
                            }
                            VmState::Stopped => {
                                return Err(DriverError::Failed(ErrorCode::LaunchWasCancelled))
                            }
                            VmState::ExitedUnverified if launched => {
                                #[cfg(feature = "testing")]
                                if run.cut
                                    == Some(crate::testing::LaunchCut::AfterIdentityBeforeExec)
                                {
                                    return Err(DriverError::OutcomeUnknown(
                                        ErrorCode::InterruptedLaunch,
                                    ));
                                }
                                return Err(DriverError::Failed(
                                    ErrorCode::ProcessExitedWithoutConfirmedVcpuHalt,
                                ));
                            }
                            VmState::ExitedUnverified => {
                                return Err(DriverError::Refused(
                                    ErrorCode::ProcessExitedWithoutConfirmedVcpuHalt,
                                ))
                            }
                            _ => {}
                        }
                    }
                    Err(_) => {}
                }
            } else {
                if launched {
                    return Err(DriverError::Failed(ErrorCode::LaunchWasCancelled));
                }
                crate::firecracker::reject_legacy_isolated_attachment(&record.spec)?;
                if !self.software && !kvm_available() {
                    return Err(DriverError::Refused(ErrorCode::KvmIsUnavailable));
                }
                if Some(record.spec.architecture) != native_architecture()
                    && !(record.spec.boot.is_windows() && self.software)
                {
                    return Err(DriverError::Refused(
                        ErrorCode::KvmRequiresANativeGuestArchitecture,
                    ));
                }
                drop(lock);
                self.verify_firecracker_engine()?;
                let swtpm = if record.spec.boot.is_windows() {
                    Some(self.windows_host(&record.spec, deadline)?.to_owned())
                } else {
                    None
                };
                let (base, stamp) = disk::open_base(
                    &record.spec.disk.base,
                    &record.spec.disk.sha256,
                    record.base_stamp,
                    &dir,
                )
                .map_err(|_| DriverError::Refused(ErrorCode::BaseImageVerificationFailed))?;
                let (_lock, dir, mut current) = if swtpm.is_some() {
                    self.lock_owned_until(handle, deadline)?
                } else {
                    self.lock_owned(handle)?
                };
                authorize_supervisor(current.supervisor_verifier, self.supervisor)?;
                if read_run(&dir)?.is_some() {
                    continue;
                }
                base_stamp_check(stamp, &base)?;
                if current.base_stamp != Some(stamp) {
                    current.base_stamp = Some(stamp);
                    write_owner(&dir.join(RECORD), &current).map_err(|_| {
                        DriverError::OutcomeUnknown(
                            ErrorCode::CannotConfirmDurableInstanceDirectory,
                        )
                    })?;
                }
                let windows_launch = if let (Some(windows), Some(binary)) =
                    (&current.windows, swtpm)
                {
                    windows::verify_assets(windows, &dir)
                        .map_err(|_| DriverError::Refused(ErrorCode::WindowsMediaUnverified))?;
                    let phase = phase.expect("Windows phase checked");
                    let (_, tpm) = windows::verify_tpm(windows, &dir, phase)
                        .map_err(|_| DriverError::Refused(ErrorCode::WindowsTpmStateUnverified))?;
                    Some((phase, binary, tpm))
                } else {
                    None
                };
                if let Some((_, _, tpm)) = windows_launch {
                    windows::record_tpm_state(&dir, &mut current, tpm).map_err(|_| {
                        DriverError::OutcomeUnknown(ErrorCode::CannotPersistLaunchIntent)
                    })?;
                } else {
                    // Other guests keep their stated bound: base re-hashing,
                    // needed only after the base file changed, precedes a
                    // fresh startup window. Windows preflight (tool probes,
                    // media and TPM checks) runs inside the one deadline.
                    deadline = BootInstant::after(START_TIMEOUT);
                }
                if deadline.expired() {
                    // Nothing was launched or recorded as a launch.
                    return Err(DriverError::Failed(
                        ErrorCode::LaunchNotConfirmedWithinStartupWindow,
                    ));
                }
                let windows_launch = windows_launch.map(|(phase, binary, _)| (phase, binary));
                self.launch(&dir, paused, base, stamp, deadline, windows_launch)?;
                launched = true;
                continue;
            }
            drop(lock);
            deadline.sleep_slice();
        }
        Err(DriverError::OutcomeUnknown(
            ErrorCode::LaunchNotConfirmedWithinStartupWindow,
        ))
    }

    fn stop_inner(&self, reference: &RunRef, deadline: BootInstant) -> Result<StopOutcome> {
        let (_lock, dir, owner) = self.lock_owned(&reference.instance)?;
        authorize_supervisor(owner.supervisor_verifier, self.supervisor)?;
        let run = matching_run(&dir, reference)?;
        let id = reference.instance.id;
        let process = process_for(&run, self.boot)?;
        if deadline.expired() {
            return Err(DriverError::OutcomeUnknown(ErrorCode::StopTimedOut));
        }
        if let Some(process) = process {
            return watchdog::stop(&dir, id, &run, &process, true);
        }
        if run.boot == self.boot {
            watchdog::stop_tpm(&run, deadline)?;
            watchdog::empty_cgroup(id, &run)?;
        }
        match absent_state(&dir, id, &run, self.boot)? {
            VmState::LaunchUnknown => {
                persist_halt(&dir, &run, HaltEvidence::CancelledBeforeExec)?;
                Ok(StopOutcome::Stopped)
            }
            VmState::Stopped => Ok(StopOutcome::Stopped),
            VmState::ExitedUnverified => Ok(StopOutcome::ExitedUnverified),
            _ => Err(DriverError::OutcomeUnknown(
                ErrorCode::RunContainmentUnverified,
            )),
        }
    }

    fn firecracker_scratch(&self, prefix: &str, id: Uuid) -> PathBuf {
        self.config.root.join(format!("{prefix}-{id}"))
    }

    fn finish_preparation(&self, id: Uuid, windows: bool) -> Result<()> {
        if self.firecracker.is_some() || windows {
            let path = if windows {
                windows::stage_path(&self.config.root, id)
            } else {
                self.firecracker_scratch(FIRECRACKER_STAGE, id)
            };
            if path
                .symlink_metadata()
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            {
                match fs::remove_file(path.with_extension("owner")) {
                    Ok(()) => (),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    Err(_) => {
                        return Err(DriverError::OutcomeUnknown(
                            ErrorCode::CannotConfirmDurableInstanceDirectory,
                        ))
                    }
                }
            }
        }
        Ok(())
    }

    fn clear_firecracker_reap(&self, id: Uuid, handle: Option<&InstanceHandle>) -> Result<()> {
        let path = self.firecracker_scratch(FIRECRACKER_REAP, id);
        let Some(reserved) = self.identity_reservation(id)? else {
            return if handle.is_none() && !path.exists() {
                Ok(())
            } else {
                Err(DriverError::Refused(ErrorCode::InstanceNotOwned))
            };
        };
        if handle.is_some_and(|handle| *handle != reserved.handle) {
            return Err(DriverError::Refused(ErrorCode::InstanceNotOwned));
        }
        if !reserved.retiring {
            return if handle.is_none() && !path.exists() {
                Ok(())
            } else {
                Err(DriverError::Refused(ErrorCode::InstanceNotOwned))
            };
        }
        authorize_supervisor(Some(reserved.verifier), self.supervisor)?;
        let record = match self.record(&path) {
            Ok(Some(record)) => record,
            Ok(None) => return self.release_identity(id),
            Err(DriverError::OutcomeUnknown(ErrorCode::CannotReadOwnershipRecord))
                if disk::private_directory(&path).is_ok() =>
            {
                // The separate reservation proves this detached directory's
                // ownership even after its inner receipt was unlinked.
                fs::remove_dir(&path).map_err(|_| {
                    DriverError::Failed(ErrorCode::CannotRemoveDetachedInstanceFiles)
                })?;
                return self.release_identity(id);
            }
            Err(error) => return Err(error),
        };
        if record.handle != reserved.handle || !self.runtime_matches(&record) {
            return Err(DriverError::Refused(ErrorCode::InstanceNotOwned));
        }
        authorize_supervisor(record.supervisor_verifier, self.supervisor)?;
        // Keep ownership proof through cleanup. Once only the receipt is
        // left, remove it and the empty scratch directory under the same lock.
        let remove = || -> io::Result<()> {
            for entry in fs::read_dir(&path)? {
                let entry = entry?;
                if entry.file_name() == RECORD {
                    continue;
                }
                if entry.file_type()?.is_dir() {
                    fs::remove_dir_all(entry.path())?;
                } else {
                    fs::remove_file(entry.path())?;
                }
            }
            disk::sync(&path)?;
            fs::remove_file(path.join(RECORD))?;
            #[cfg(feature = "testing")]
            if self.config.root.join("fixture-firecracker-reap").exists() {
                std::process::exit(86);
            }
            fs::remove_dir(&path)?;
            disk::sync(&self.config.root)
        };
        remove().map_err(|_| DriverError::Failed(ErrorCode::CannotRemoveDetachedInstanceFiles))?;
        self.release_identity(id)
    }

    fn stage(
        &self,
        directory: &Path,
        spec: &VmSpec,
        handle: &InstanceHandle,
        base_stamp: disk::BaseStamp,
        mut base: File,
        runtime: Option<crate::firecracker::Runtime>,
    ) -> Result<()> {
        let is_windows = spec.boot.is_windows();
        let windows_stage = if is_windows {
            Some(windows::prepare_stage(
                &self.config.root,
                handle,
                self.supervisor,
            )?)
        } else {
            None
        };
        let mut create = || -> io::Result<()> {
            let durable = is_windows || self.firecracker.is_some();
            let stage = windows_stage.as_ref().map_or_else(
                || self.firecracker_scratch(FIRECRACKER_STAGE, handle.id),
                |(path, _)| path.clone(),
            );
            let receipt = stage.with_extension("owner");
            let temporary;
            let dir = if is_windows {
                &stage
            } else if durable {
                // The receipt precedes every staged artifact. A retry can
                // discard that generation only on the same supervisor scope.
                let verifier = self.supervisor.as_ref().map(SupervisorToken::verifier);
                if let Some((installation, previous)) =
                    read_optional::<(Uuid, Option<[u8; 32]>)>(&receipt)?
                {
                    if installation != self.config.installation
                        || previous.is_none()
                        || authorize_supervisor(previous, self.supervisor).is_err()
                    {
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                    match disk::private_directory(&stage) {
                        Ok(()) => fs::remove_dir_all(&stage)?,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                        Err(error) => return Err(error),
                    }
                } else if stage.symlink_metadata().is_ok() {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                disk::write(&receipt, &(self.config.installation, verifier))?;
                fs::DirBuilder::new().mode(0o700).create(&stage)?;
                &stage
            } else {
                temporary = tempfile::Builder::new()
                    .prefix(".stage-")
                    .permissions(fs::Permissions::from_mode(0o700))
                    .tempdir_in(&self.config.root)?;
                temporary.path()
            };
            if let Some(runtime) = &runtime {
                firecracker_adapter::stage(dir, spec, runtime, &mut base)?;
                base_stamp.verify(&base)?;
                #[cfg(feature = "testing")]
                if self
                    .config
                    .root
                    .join("fixture-firecracker-prepare")
                    .exists()
                {
                    std::process::exit(86);
                }
            } else {
                let overlay = dir.join(OVERLAY);
                let mut tool = quiet_command(&self.config.qemu_img);
                process::configure_child(&mut tool);
                tool.args(["create", "-u", "-f", "qcow2", "-F", "raw", "-b"])
                    .arg(&spec.disk.base)
                    .arg(&overlay)
                    .arg(base_stamp.size.to_string());
                let child = process::spawn_native(&mut tool)?;
                wait_tool(child)?;
                disk::sync(&overlay)?;
            }
            let windows = match &spec.boot {
                Boot::Windows(boot) => Some(windows::stage(
                    boot,
                    dir,
                    &windows_stage.as_ref().expect("Windows stage prepared").1,
                )?),
                _ => None,
            };
            let firmware = if spec.boot == Boot::Efi {
                self.config.firmware.as_ref()
            } else {
                None
            };
            if let Some(firmware) = firmware {
                let mut source = File::open(&firmware.variables_template)?;
                let mut vars = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(dir.join(FIRMWARE_VARS))?;
                io::copy(&mut source, &mut vars)?;
                vars.sync_all()?;
            }
            if spec.serial_log {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(dir.join(SERIAL_LOG))?
                    .sync_all()?;
            }
            write_owner(
                &dir.join(RECORD),
                &Record {
                    spec: spec.clone(),
                    handle: handle.clone(),
                    firmware_code: firmware.map(|fw| fw.code.clone()),
                    windows,
                    base_stamp: Some(base_stamp),
                    firecracker: runtime.clone(),
                    supervisor_verifier: self.supervisor.as_ref().map(SupervisorToken::verifier),
                },
            )?;
            #[cfg(feature = "testing")]
            if is_windows && self.config.root.join("fixture-windows-stage-cut").exists() {
                std::process::exit(86);
            }
            fs::rename(dir, directory)?;
            if durable {
                disk::sync(&self.config.root)?;
                #[cfg(feature = "testing")]
                if is_windows
                    && self
                        .config
                        .root
                        .join("fixture-windows-publish-cut")
                        .exists()
                {
                    std::process::exit(86);
                }
                fs::remove_file(receipt)?;
            }
            Ok(())
        };
        create().map_err(|_| DriverError::Failed(ErrorCode::CannotStageInstanceDiskOrBootFiles))?;
        disk::sync(&self.config.root).map_err(|_| {
            DriverError::OutcomeUnknown(ErrorCode::CannotConfirmDurableInstanceDirectory)
        })
    }
}

fn wait_tool(child: Child) -> io::Result<()> {
    wait_tool_until(child, BootInstant::after(TOOL_TIMEOUT))
}

fn wait_tool_until(mut child: Child, deadline: BootInstant) -> io::Result<()> {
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

fn clear_run(dir: &Path, run: &Run) -> Result<()> {
    let clear = || -> io::Result<()> {
        match fs::remove_file(dir.join(RUN)) {
            Ok(()) => disk::sync(dir)?,
            Err(error) if run.windows.is_some() && error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        if run.windows.is_some() {
            disk::write(&dir.join(windows::LAUNCH_FENCE), &Option::<Run>::None)?;
        }
        Ok(())
    };
    clear().map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotConfirmLaunchIntentRemoval))
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum HaltEvidence {
    Confirmed,
    CancelledBeforeExec,
    Acknowledged,
    Legacy,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum HaltRecord {
    WithEvidence {
        generation: Uuid,
        evidence: HaltEvidence,
    },
    Legacy(Uuid),
}

fn halt_evidence(dir: &Path, run: &Run) -> Result<Option<HaltEvidence>> {
    let record = read_optional::<HaltRecord>(&dir.join(HALT))
        .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotReadHaltConfirmation))?;
    Ok(match record {
        Some(HaltRecord::WithEvidence {
            generation,
            evidence,
        }) if generation == run.generation => Some(evidence),
        Some(HaltRecord::Legacy(generation)) if generation == run.generation => {
            Some(HaltEvidence::Legacy)
        }
        _ => None,
    })
}

fn halt_recorded(dir: &Path, run: &Run) -> Result<bool> {
    Ok(halt_evidence(dir, run)?.is_some())
}

fn persist_halt(dir: &Path, run: &Run, evidence: HaltEvidence) -> Result<()> {
    let record = HaltRecord::WithEvidence {
        generation: run.generation,
        evidence,
    };
    disk::write(&dir.join(HALT), &record)
        .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::CannotPersistHaltConfirmation))
}

fn matching_run(dir: &Path, reference: &RunRef) -> Result<Run> {
    read_run(dir)?
        .filter(|run| run.generation == reference.generation)
        .ok_or(DriverError::Refused(ErrorCode::StaleRun))
}

fn base_stamp_check(stamp: disk::BaseStamp, base: &File) -> Result<()> {
    stamp
        .verify(base)
        .map_err(|_| DriverError::Refused(ErrorCode::BaseImageVerificationFailed))
}

#[derive(Deserialize, Serialize)]
struct RunEnd {
    generation: Uuid,
    ticks: u64,
}

fn record_end(dir: &Path, run: &Run) -> io::Result<()> {
    let path = dir.join(ENDED);
    if read_optional::<RunEnd>(&path)?.is_some_and(|end| end.generation == run.generation) {
        return Ok(());
    }
    disk::write(
        &path,
        &RunEnd {
            generation: run.generation,
            ticks: process::elapsed_ticks()?,
        },
    )
}

fn absent_state(dir: &Path, id: Uuid, run: &Run, boot: Uuid) -> Result<VmState> {
    validate_namespace(run)?;
    if run.boot != boot {
        return Ok(VmState::Stopped);
    }
    #[cfg(feature = "testing")]
    if dir.join("fixture-hide-exit").exists() {
        return Err(DriverError::OutcomeUnknown(
            ErrorCode::CannotVerifyWorkloadStop,
        ));
    }
    watchdog::verify_empty(id, run)?;
    if tpm_process(run)?.is_some() {
        return Err(DriverError::OutcomeUnknown(
            ErrorCode::RunContainmentUnverified,
        ));
    }
    let ended = read_optional::<RunEnd>(&dir.join(ENDED))
        .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::RunContainmentUnverified))?
        .filter(|end| end.generation == run.generation);
    process::verify_group_empty(run.identity.as_ref(), ended.map(|end| end.ticks))?;
    if halt_recorded(dir, run)?
        || (run.identity.is_none() && read_launch_error(dir, run)?.is_some())
    {
        return Ok(VmState::Stopped);
    }
    Ok(if run.pending(boot) {
        VmState::LaunchUnknown
    } else if run.identity.is_some() {
        VmState::ExitedUnverified
    } else {
        VmState::Stopped
    })
}

fn record_install_execution(
    lock: File,
    dir: &Path,
    run: &Run,
    deadline: BootInstant,
) -> Result<()> {
    if run.windows != Some(crate::WindowsPhase::Install) {
        return Ok(());
    }
    let unknown = || DriverError::OutcomeUnknown(ErrorCode::CannotPersistLaunchIntent);
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    let dir = dir.to_owned();
    let generation = run.generation;
    thread::Builder::new()
        .spawn(move || {
            // A late fsync must finish under the same lock so it cannot
            // publish an execution receipt into a replacement instance.
            let result = windows::executed(&dir, generation).and_then(|written| {
                if written {
                    Ok(())
                } else {
                    windows::record_execution(&dir, generation)
                }
            });
            drop(lock);
            let _ = send.send(result);
        })
        .map_err(|_| unknown())?;
    receive
        .recv_timeout(deadline.remaining())
        .map_err(|_| unknown())?
        .map_err(|_| unknown())
}

/// Starts a machine whose `prelaunch` status this connection just observed.
/// A failure after the first byte of `cont` is uncertain, and so is any
/// state other than an observed `Running` afterwards.
fn resume_prelaunch(qmp: &mut Qmp, deadline: BootInstant) -> Result<()> {
    let unknown = || DriverError::OutcomeUnknown(ErrorCode::QmpStateChangeUnconfirmed);
    qmp.command("cont", deadline).map_err(|_| unknown())?;
    match qmp.status(deadline).map_err(|_| unknown())? {
        Status::Running => Ok(()),
        _ => Err(unknown()),
    }
}

fn status_change(qmp: &mut Qmp, command: &str, running: bool, deadline: BootInstant) -> Result<()> {
    let after = || DriverError::OutcomeUnknown(ErrorCode::QmpStateChangeUnconfirmed);
    if (qmp.status(deadline).map_err(|_| after())? == Status::Running) == running {
        return Ok(());
    }
    qmp.command(command, deadline).map_err(|_| after())?;
    if (qmp.status(deadline).map_err(|_| after())? == Status::Running) == running {
        Ok(())
    } else {
        Err(DriverError::Failed(ErrorCode::HypervisorDidNotChangeState))
    }
}

impl Driver for QemuDriver {
    fn for_supervisor(&self, owner: &SupervisorToken) -> Box<dyn Driver + '_> {
        Box::new(Self {
            supervisor: Some(*owner),
            ..self.clone()
        })
    }
    fn probe(&self) -> Result<Probe> {
        let accelerator_present = kvm_available();
        let available = (accelerator_present || self.software)
            && process::native_available(&self.config.qemu_system)
            && self.firecracker.as_ref().is_none_or(|pool| {
                firecracker_adapter::validate_runtime(&pool.runtime(*pool.ids.start())).is_ok()
            });
        Ok(Probe {
            architectures: native_architecture()
                .filter(|_| available)
                .into_iter()
                .collect(),
            accelerator_present,
            limits: self.config.limits,
            supervised_deadlines: true,
            driver_version: env!("CARGO_PKG_VERSION").into(),
        })
    }

    fn prepare(&self, id: Uuid, spec: &VmSpec) -> Result<Prepared> {
        if spec.boot.is_macos() {
            return Err(DriverError::Refused(ErrorCode::WrongGuestOs));
        }
        crate::firecracker::reject_legacy_isolated_attachment(spec)?;
        if self.firecracker.is_some() && self.supervisor.is_none() {
            return Err(DriverError::Refused(ErrorCode::SupervisorTokenRequired));
        }
        let dir = self.instance_directory(id);
        if let Boot::Windows(boot) = &spec.boot {
            spec.validate_windows()?;
            if self.firecracker.is_some() {
                return Err(DriverError::Refused(ErrorCode::WrongGuestOs));
            }
            if self.record(&dir)?.is_none() {
                args::validate(spec, &dir)
                    .map_err(|_| DriverError::Refused(ErrorCode::UnsupportedOrInvalidVmSpec))?;
                if !process::native_available(&self.config.qemu_system)
                    || !process::native_available(&self.config.qemu_img)
                {
                    return Err(DriverError::Refused(ErrorCode::UnsupportedOrInvalidVmSpec));
                }
                self.windows_host(spec, BootInstant::after(TOOL_TIMEOUT))?;
                windows::verify_sources(boot)?;
            }
        }
        let _lock = retryable_lock(&self.config.root, id, BootInstant::after(LOCK_TIMEOUT))?;
        if windows::reap_pending(&self.config.root, id)?
            || (!spec.boot.is_windows() && windows::stage_pending(&self.config.root, id)?)
        {
            return Err(DriverError::Refused(ErrorCode::InstanceStopIsInProgress));
        }
        if let Some(record) = self.record(&dir)? {
            if record.handle.installation != self.config.installation
                || record.handle.id != id
                || record.spec != *spec
                || !self.runtime_matches(&record)
            {
                return Err(DriverError::Refused(
                    ErrorCode::InstanceOwnershipOrSpecDiffers,
                ));
            }
            authorize_supervisor(record.supervisor_verifier, self.supervisor)?;
            if self.retiring_identity(id)? {
                return Err(DriverError::Refused(ErrorCode::InstanceStopIsInProgress));
            }
            self.finish_preparation(id, record.windows.is_some())?;
            // Retry also completes a lost directory fsync reply.
            disk::sync(&self.config.root).map_err(|_| {
                DriverError::OutcomeUnknown(ErrorCode::CannotConfirmDurableInstanceDirectory)
            })?;
            return Ok(record.prepared(&dir));
        }
        if spec.vcpus == 0
            || spec.vcpus > self.config.limits.vcpus
            || spec.memory_mib == 0
            || spec.memory_mib > self.config.limits.memory_mib
            || (Some(spec.architecture) != native_architecture()
                && !(spec.boot.is_windows() && self.software))
            || if self.firecracker.is_some() {
                firecracker_adapter::validate_spec(spec, &dir).is_err()
            } else {
                args::validate(spec, &dir).is_err()
            }
        {
            return Err(DriverError::Refused(ErrorCode::UnsupportedOrInvalidVmSpec));
        }
        if spec.boot == Boot::Efi && self.config.firmware.is_none() {
            return Err(DriverError::Refused(ErrorCode::UnsupportedBoot));
        }
        drop(_lock);
        self.verify_firecracker_engine()?;
        let (base, stamp) = disk::open_base(&spec.disk.base, &spec.disk.sha256, None, &dir)
            .map_err(|_| DriverError::Refused(ErrorCode::BaseImageVerificationFailed))?;
        let _lock = retryable_lock(&self.config.root, id, BootInstant::after(LOCK_TIMEOUT))?;
        if windows::reap_pending(&self.config.root, id)?
            || (!spec.boot.is_windows() && windows::stage_pending(&self.config.root, id)?)
        {
            return Err(DriverError::Refused(ErrorCode::InstanceStopIsInProgress));
        }
        if let Some(record) = self.record(&dir)? {
            if record.handle.installation != self.config.installation
                || record.handle.id != id
                || record.spec != *spec
                || !self.runtime_matches(&record)
            {
                return Err(DriverError::Refused(
                    ErrorCode::InstanceOwnershipOrSpecDiffers,
                ));
            }
            authorize_supervisor(record.supervisor_verifier, self.supervisor)?;
            if self.retiring_identity(id)? {
                return Err(DriverError::Refused(ErrorCode::InstanceStopIsInProgress));
            }
            self.finish_preparation(id, record.windows.is_some())?;
            disk::sync(&self.config.root).map_err(|_| {
                DriverError::OutcomeUnknown(ErrorCode::CannotConfirmDurableInstanceDirectory)
            })?;
            return Ok(record.prepared(&dir));
        }
        if self.firecracker.is_some() {
            self.clear_firecracker_reap(id, None)?;
        }
        base_stamp_check(stamp, &base)?;
        let (handle, runtime) = if let Some(pool) = &self.firecracker {
            let reserved = self.reserve_identity(id, pool)?;
            #[cfg(feature = "testing")]
            if self
                .config
                .root
                .join("fixture-firecracker-reserve")
                .exists()
            {
                std::process::exit(86);
            }
            (reserved.handle, Some(pool.runtime(reserved.identity)))
        } else {
            (InstanceHandle::issue(self.config.installation, id), None)
        };
        if let Err(error) = self.stage(&dir, spec, &handle, stamp, base, runtime) {
            if self.firecracker.is_some() && !self.reclaim_unpublished_identity(id)? {
                return Err(DriverError::OutcomeUnknown(
                    ErrorCode::CannotConfirmDurableInstanceDirectory,
                ));
            }
            return Err(error);
        }
        Ok(self
            .record(&dir)?
            .ok_or(DriverError::OutcomeUnknown(
                ErrorCode::CannotReadOwnershipRecord,
            ))?
            .prepared(&dir))
    }

    fn list(&self) -> Result<Vec<Prepared>> {
        let error = || DriverError::OutcomeUnknown(ErrorCode::InstanceListUnavailable);
        let mut owned = Vec::new();
        for entry in fs::read_dir(&self.config.root).map_err(|_| error())? {
            let entry = entry.map_err(|_| error())?;
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<Uuid>().ok())
            else {
                continue;
            };
            let _lock = retryable_lock(&self.config.root, id, BootInstant::after(LOCK_TIMEOUT))?;
            if let Some(record) = self.record(&entry.path())? {
                if record.handle.installation == self.config.installation
                    && record.handle.id == id
                    && self.runtime_matches(&record)
                {
                    owned.push(record.prepared(&entry.path()));
                }
            }
        }
        owned.sort_by_key(|prepared| prepared.instance.id);
        Ok(owned)
    }

    fn start(&self, handle: &InstanceHandle) -> Result<RunRef> {
        self.start_inner(handle, false)
    }

    fn start_paused(&self, handle: &InstanceHandle) -> Result<RunRef> {
        self.start_inner(handle, true)
    }

    fn continuous_now(&self) -> Result<ContinuousInstant> {
        Ok(BootInstant::now().portable())
    }

    fn arm_deadline(
        &self,
        reference: &RunRef,
        instant: ContinuousInstant,
        epoch: u64,
    ) -> Result<()> {
        let (_lock, dir, owner) = self.lock_owned(&reference.instance)?;
        authorize_supervisor(owner.supervisor_verifier, self.supervisor)?;
        let run = matching_run(&dir, reference)?;
        if process_for(&run, self.boot)?.is_none() {
            return Err(DriverError::Refused(ErrorCode::NoLiveInstanceToArm));
        }
        require_live_tpm(&run)?;
        let instant = u64::try_from(instant.elapsed().as_nanos())
            .map_err(|_| DriverError::Refused(ErrorCode::DeadlineIsOutOfRange))?;
        watchdog::arm(&dir, run.generation, instant, epoch)
    }

    fn pause(&self, reference: &RunRef) -> Result<()> {
        self.command(reference, "stop")
    }

    fn resume(&self, reference: &RunRef) -> Result<()> {
        self.command(reference, "cont")
    }

    fn force_stop(&self, reference: &RunRef) -> Result<StopOutcome> {
        let deadline = BootInstant::after(STOP_BOUND);
        let driver = self.clone();
        let reference = reference.clone();
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        thread::Builder::new()
            .spawn(move || {
                let _ = send.send(driver.stop_inner(&reference, deadline));
            })
            .map_err(|_| DriverError::OutcomeUnknown(ErrorCode::StopTimedOut))?;
        loop {
            let remaining = deadline.remaining();
            if remaining.is_zero() {
                return Err(DriverError::OutcomeUnknown(ErrorCode::StopTimedOut));
            }
            match receive.recv_timeout(remaining.min(Duration::from_millis(10))) {
                Ok(result) if !deadline.expired() => return result,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                _ => return Err(DriverError::OutcomeUnknown(ErrorCode::StopTimedOut)),
            }
        }
    }

    fn observe(&self, handle: &InstanceHandle) -> Result<Observation> {
        let (_lock, dir, owner) = match self.lock_owned(handle) {
            Ok(owned) => owned,
            Err(DriverError::Refused(_)) => return Ok(Observation::new(VmState::NotOwned, None)),
            Err(error) => return Err(error),
        };
        let Some(run) = read_run(&dir)? else {
            return Ok(Observation::new(VmState::Stopped, None));
        };
        let state = match process_for(&run, self.boot)? {
            Some(_)
                if owner.supervisor_verifier.is_some()
                    && authorize_supervisor(owner.supervisor_verifier, self.supervisor)
                        .is_err() =>
            {
                VmState::Unknown
            }
            Some(process) => {
                require_live_tpm(&run)?;
                let deadline = BootInstant::after(QMP_TIMEOUT);
                match process
                    .qmp(&dir, deadline)
                    .and_then(|mut qmp| qmp.status(deadline))
                {
                    Ok(Status::Running) => VmState::Running,
                    Ok(Status::Prelaunch | Status::Halted) => VmState::Paused,
                    Ok(Status::Suspended) => VmState::Suspended,
                    Err(_) if process.exited().unwrap_or(false) => {
                        absent_state(&dir, handle.id, &run, self.boot)?
                    }
                    Err(_) => {
                        return Err(DriverError::OutcomeUnknown(
                            ErrorCode::CannotObserveHypervisorState,
                        ))
                    }
                }
            }
            None => absent_state(&dir, handle.id, &run, self.boot)?,
        };
        Ok(Observation::new(state, Some(run.generation)))
    }

    fn acknowledge_exit(&self, reference: &RunRef) -> Result<()> {
        let (_lock, dir, owner) = self.lock_owned(&reference.instance)?;
        authorize_supervisor(owner.supervisor_verifier, self.supervisor)?;
        let run = matching_run(&dir, reference)?;
        if process_for(&run, self.boot)?.is_some() {
            return Err(DriverError::Refused(ErrorCode::ExitNotAcknowledgeable));
        }
        match absent_state(&dir, reference.instance.id, &run, self.boot)? {
            VmState::Stopped => Ok(()),
            VmState::ExitedUnverified => {
                // Both processes are gone. Record the TPM state they left now
                // rather than at the next start; a failure leaves the state
                // for that start to verify or refuse.
                let _ = windows::seal_tpm(&dir, &run);
                persist_halt(&dir, &run, HaltEvidence::Acknowledged)
            }
            _ => Err(DriverError::Refused(ErrorCode::ExitNotAcknowledgeable)),
        }
    }

    fn destroy(&self, handle: &InstanceHandle) -> Result<()> {
        let (_lock, dir, owner) = match self.lock_owned(handle) {
            Err(DriverError::Refused(ErrorCode::InstanceNotOwned))
                if self.firecracker.is_some()
                    && handle.installation == self.config.installation =>
            {
                let _lock = retryable_lock(
                    &self.config.root,
                    handle.id,
                    BootInstant::after(LOCK_TIMEOUT),
                )?;
                if self.record(&self.instance_directory(handle.id))?.is_none() {
                    return self.clear_firecracker_reap(handle.id, Some(handle));
                }
                return Err(DriverError::Refused(ErrorCode::InstanceNotOwned));
            }
            Err(DriverError::Refused(ErrorCode::InstanceNotOwned))
                if handle.installation == self.config.installation =>
            {
                let _lock = retryable_lock(
                    &self.config.root,
                    handle.id,
                    BootInstant::after(LOCK_TIMEOUT),
                )?;
                if !windows::reap_pending(&self.config.root, handle.id)?
                    || self.record(&self.instance_directory(handle.id))?.is_some()
                {
                    return Err(DriverError::Refused(ErrorCode::InstanceNotOwned));
                }
                return windows::finish_reap(&self.config.root, handle, self.supervisor);
            }
            result => result?,
        };
        authorize_supervisor(owner.supervisor_verifier, self.supervisor)?;
        if let Some(run) = read_run(&dir)? {
            if process_for(&run, self.boot)?.is_some() {
                return Err(DriverError::Refused(
                    ErrorCode::InstanceStillHasALiveProcess,
                ));
            }
            if absent_state(&dir, handle.id, &run, self.boot)? == VmState::LaunchUnknown {
                return Err(DriverError::OutcomeUnknown(ErrorCode::LaunchPending));
            }
            if run.boot == self.boot {
                watchdog::verify_empty(handle.id, &run)?;
                watchdog::remove_cgroup(handle.id, &run)?;
                watchdog::remove_watch_group(handle.id, &run)?;
            }
        }
        if self.firecracker.is_some() {
            self.retire_identity(handle.id)?;
            let detached = self.firecracker_scratch(FIRECRACKER_REAP, handle.id);
            fs::rename(&dir, detached)
                .map_err(|_| DriverError::Failed(ErrorCode::CannotDetachInstanceDirectory))?;
            disk::sync(&self.config.root).map_err(|_| {
                DriverError::OutcomeUnknown(ErrorCode::CannotConfirmDurableInstanceDeletion)
            })?;
            #[cfg(feature = "testing")]
            if self
                .config
                .root
                .join("fixture-firecracker-destroy")
                .exists()
            {
                std::process::exit(86);
            }
            return self.clear_firecracker_reap(handle.id, Some(handle));
        }
        if owner.windows.is_some() {
            return windows::destroy(&self.config.root, &dir, handle, &owner, self.supervisor);
        }
        let scratch = tempfile::Builder::new()
            .prefix(".reap-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.config.root)
            .map_err(|_| DriverError::Failed(ErrorCode::CannotStageInstanceDeletion))?;
        fs::rename(&dir, scratch.path().join("instance"))
            .map_err(|_| DriverError::Failed(ErrorCode::CannotDetachInstanceDirectory))?;
        disk::sync(&self.config.root).map_err(|_| {
            DriverError::OutcomeUnknown(ErrorCode::CannotConfirmDurableInstanceDeletion)
        })?;
        scratch
            .close()
            .map_err(|_| DriverError::Failed(ErrorCode::CannotRemoveDetachedInstanceFiles))
    }

    fn stop_bound(&self) -> Duration {
        STOP_BOUND
    }
}
