// Built against the caller's private export of the macOS-capable Apple driver.
use canaveral_vm::{
    apple::{AppleDriver, MacOsInstallation, NativeBackend},
    Architecture, Boot, BootDisk, Driver, DriverError, ErrorCode, InstanceHandle,
    MacOsRestoreImage, MacOsRestoreStaging, Network, RunRef, StopOutcome, SupervisorToken, VmSpec,
    VmState,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    env, fs,
    io::{self, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime},
};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const INSTALL_LIMIT: Duration = Duration::from_secs(90 * 60);
const DISK_SAMPLE_INTERVAL: Duration = Duration::from_secs(20);

struct Trial {
    work: PathBuf,
    root: PathBuf,
    helper: PathBuf,
    logs: PathBuf,
    disk_probe: PathBuf,
}

#[derive(Deserialize, Serialize)]
struct Owner {
    installation: Uuid,
    workload: Uuid,
    token: SupervisorToken,
}

#[derive(Deserialize, Serialize)]
struct Ready {
    run: RunRef,
    deadline_ms: u64,
}

fn wait<T>(limit: Duration, mut poll: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let end = Instant::now() + limit;
    loop {
        if let Some(value) = poll()? {
            return Ok(value);
        }
        if Instant::now() >= end {
            return Err("timed out waiting for macOS guest evidence".into());
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn hash(path: PathBuf) -> Result<[u8; 32]> {
    let text = fs::read_to_string(path)?;
    let hex = text.get(..64).ok_or("missing SHA-256")?;
    let mut digest = [0; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)?;
    }
    Ok(digest)
}

fn observed(driver: &dyn Driver, instance: &InstanceHandle, expected: VmState) -> Result<()> {
    let actual = driver.observe(instance)?.state;
    println!("Driver observation: {actual:?}");
    if actual != expected {
        return Err(format!("expected {expected:?}, observed {actual:?}").into());
    }
    Ok(())
}

fn install_outcome(
    apple: &AppleDriver<NativeBackend>,
    run: &RunRef,
    owner: &SupervisorToken,
) -> Result<Option<MacOsInstallation>> {
    let outcome = apple.observe_macos_install(run, owner);
    if matches!(
        outcome,
        Err(DriverError::OutcomeUnknown(
            ErrorCode::MacOsInstallOutcomeUnavailable
        ))
    ) {
        eprintln!("Driver install outcome: mac_os_install_outcome_unavailable");
    }
    Ok(outcome?)
}

fn unix_ns(time: SystemTime) -> Result<String> {
    Ok(time
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_nanos()
        .to_string())
}

impl Trial {
    fn write_stop_event(&self, run: &RunRef, directory: &Path, event: Value) -> Result<()> {
        let process: (Uuid, Value) =
            serde_json::from_slice(&fs::read(directory.join("helper-process.json"))?)?;
        if process.0 != run.generation {
            return Err("helper PID record has a different generation".into());
        }
        let record = serde_json::json!({
            "generation": run.generation,
            "processID": std::process::id(),
            "helperPID": process.1["pid"].as_u64().ok_or("helper record has no PID")?,
            "observedUnixNs": unix_ns(SystemTime::now())?,
            "event": event,
        });
        writeln!(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.logs.join("stop.ndjson"))?,
            "{record}"
        )?;
        Ok(())
    }

    fn record_stop_receipt(&self, run: &RunRef, directory: &Path) -> Result<()> {
        let receipt = directory.join("framework-stopped.json");
        let metadata = match fs::metadata(&receipt) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let generation: Uuid = serde_json::from_slice(&fs::read(receipt)?)?;
        if generation != run.generation {
            return Err("stop proof generation mismatch".into());
        }
        self.write_stop_event(
            run,
            directory,
            serde_json::json!({
                "kind": "framework-stop-receipt",
                "modifiedUnixNs": unix_ns(metadata.modified()?)?,
            }),
        )
    }

    fn stop(&self, driver: &dyn Driver, run: &RunRef, directory: &Path) -> Result<()> {
        let requested = SystemTime::now();
        let reply = driver.force_stop(run);
        self.write_stop_event(
            run,
            directory,
            serde_json::json!({
                "kind": "driver-stop-reply",
                "requestedUnixNs": unix_ns(requested)?,
                "reply": format!("{reply:?}"),
            }),
        )?;
        self.record_stop_receipt(run, directory)?;
        let proof = reply?;
        println!("Driver stop outcome: {proof:?}");
        if proof != StopOutcome::Stopped {
            return Err("driver did not prove stop".into());
        }
        observed(driver, &run.instance, VmState::Stopped)
    }

    fn capacity(&self, guests: &str) -> Result<()> {
        let status = Command::new(self.disk_probe.with_file_name("apple-host"))
            .args(["sample", guests])
            .status()?;
        if !status.success() {
            return Err("macOS guest admission failed the host memory or load gate".into());
        }
        Ok(())
    }

    fn external_root(&self) -> Result<Option<PathBuf>> {
        match fs::read_to_string(self.work.join("external-path")) {
            Ok(path) => Ok(Some(path.trim().into())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn sample_disk(&self) -> Result<()> {
        let output = Command::new(&self.disk_probe)
            .arg("sample")
            .arg(&self.root)
            .args(self.external_root()?)
            .output()?;
        io::stdout().write_all(&output.stdout)?;
        io::stderr().write_all(&output.stderr)?;
        if !output.status.success() {
            return Err("install disk guard failed".into());
        }
        Ok(())
    }

    fn open(&self, root: &Path, installation: Uuid) -> Result<AppleDriver<NativeBackend>> {
        let backend = NativeBackend::new(self.helper.clone())?
            .with_reconnect_grace(Duration::from_secs(5))?;
        Ok(AppleDriver::new(root.to_owned(), installation, backend)?)
    }

    fn spec(&self) -> Result<VmSpec> {
        let staging_policy = match fs::read_to_string(self.work.join("restore-policy"))?.trim() {
            "clone-only" => MacOsRestoreStaging::CloneOnly,
            "copy-fallback" => MacOsRestoreStaging::CopyFallback,
            _ => return Err("unrecognized restore staging policy".into()),
        };
        Ok(VmSpec {
            architecture: Architecture::Aarch64,
            vcpus: 4,
            memory_mib: 8192,
            disk: BootDisk {
                base: self.work.join("base.raw"),
                sha256: hash(self.work.join("raw.sha256"))?,
            },
            boot: Boot::MacOsRestore {
                restore: MacOsRestoreImage {
                    staging_policy,
                    path: fs::read_to_string(self.work.join("restore-path"))?
                        .trim()
                        .into(),
                    sha256: hash(self.work.join("restore.sha256"))?,
                },
            },
            network: Network::None,
            serial_log: false,
            agent_channel: false,
            additional_devices: Vec::new(),
        })
    }

    fn record_pid(&self, instance: &Path) -> Result<u64> {
        use io::Write;
        let record: (Uuid, Value) =
            serde_json::from_slice(&fs::read(instance.join("helper-process.json"))?)?;
        let pid = record.1["pid"].as_u64().ok_or("helper record has no PID")?;
        writeln!(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.logs.join("helper.pid"))?,
            "{pid}"
        )?;
        println!("Helper PID: {pid}");
        Ok(pid)
    }

    fn launcher(&self) -> Result<()> {
        let owner: Owner = serde_json::from_reader(io::stdin().lock())?;
        let apple = self.open(&self.root, owner.installation)?;
        let driver = apple.for_supervisor(&owner.token);
        self.capacity("1")?;
        println!("Preparing and verifying the pinned restore.");
        let guest = driver.prepare(owner.workload, &self.spec()?)?;
        println!("Restore prepared. Configuring the first guest.");
        self.capacity("1")?;
        self.sample_disk()?;
        let run = driver.start_paused(&guest.instance)?;
        let directory = self.root.join(owner.workload.to_string());
        self.record_pid(&directory)?;
        driver.arm_deadline(
            &run,
            driver
                .continuous_now()?
                .checked_add(INSTALL_LIMIT + Duration::from_secs(10))
                .ok_or("install deadline overflow")?,
            1,
        )?;
        let installed = (|| {
            self.sample_disk()?;
            let start = driver.continuous_now()?;
            let wall_start = Instant::now();
            let mut last_sample = wall_start;
            apple.install_macos(&run, &owner.token)?;
            println!(
                "Install started at {} continuous ms.",
                start.elapsed().as_millis()
            );
            let mut installing = false;
            wait(INSTALL_LIMIT.saturating_sub(wall_start.elapsed()), || {
                if last_sample.elapsed() >= DISK_SAMPLE_INTERVAL {
                    self.sample_disk()?;
                    last_sample = Instant::now();
                }
                let outcome = install_outcome(&apple, &run, &owner.token)?;
                if wall_start.elapsed() >= INSTALL_LIMIT {
                    return Err("macOS install exceeded 90 minutes".into());
                }
                match outcome {
                    None => Ok(None),
                    Some(outcome) => {
                        match outcome.state {
                            VmState::Installing => {
                                if !installing {
                                    println!("Driver install outcome: Installing (live helper confirmed)");
                                    installing = true;
                                }
                                Ok(None)
                            }
                            VmState::Installed => {
                                println!("Driver install outcome: Installed");
                                self.sample_disk()?;
                                Ok(Some(start))
                            }
                            VmState::InstallCancelled => {
                                Err("driver install outcome: InstallCancelled".into())
                            }
                            VmState::InstallFailed => Err(format!(
                                "driver install outcome: InstallFailed ({:?})",
                                outcome.reason
                            )
                            .into()),
                            state => Err(format!("unexpected install outcome {state:?}").into()),
                        }
                    }
                }
            })
        })();
        let start = match installed {
            Ok(start) => start,
            Err(error) => {
                eprintln!("Install aborted: {error}");
                if let Err(stop_error) = self.stop(&*driver, &run, &directory) {
                    eprintln!("No confirmed stop: {stop_error}; writer uncertain, slot charged.");
                    return Err(error);
                }
                println!(
                    "Install outcome after stop: {:?}",
                    install_outcome(&apple, &run, &owner.token)?
                );
                println!("Retaining the disk and install receipt for operator inspection.");
                return Err(error);
            }
        };
        let completed = driver.continuous_now()?;
        println!(
            "Install completed at {} continuous ms, duration {} ms.",
            completed.elapsed().as_millis(),
            (completed.elapsed() - start.elapsed()).as_millis()
        );
        let boot = (|| -> Result<()> {
            let boot_limit = driver
                .continuous_now()?
                .checked_add(Duration::from_secs(90))
                .ok_or("boot hold deadline overflow")?;
            driver.arm_deadline(&run, boot_limit, 1)?;
            driver.resume(&run)?;
            observed(&*driver, &run.instance, VmState::Running)?;
            println!("Guest build verification unavailable with guest network and agent access disabled.");
            let running = Instant::now();
            let mut last_sample = running;
            while running.elapsed() < Duration::from_secs(60) {
                thread::sleep(Duration::from_secs(1));
                if last_sample.elapsed() >= DISK_SAMPLE_INTERVAL {
                    self.sample_disk()?;
                    last_sample = Instant::now();
                }
                let state = driver.observe(&run.instance)?.state;
                if state != VmState::Running {
                    return Err(
                        format!("expected Running during the hold, observed {state:?}").into(),
                    );
                }
            }
            println!("Observed Running throughout the 60-second hold.");
            driver.pause(&run)?;
            observed(&*driver, &run.instance, VmState::Paused)?;
            driver.resume(&run)?;
            observed(&*driver, &run.instance, VmState::Running)
        })();
        if let Err(error) = boot {
            eprintln!("Boot milestone failed: {error}");
            self.stop(&*driver, &run, &directory)?;
            return Err(error);
        }
        let deadline = driver
            .continuous_now()?
            .checked_add(Duration::from_secs(15))
            .ok_or("boot deadline overflow")?;
        driver.arm_deadline(&run, deadline, 1)?;
        let notice = Ready {
            run,
            deadline_ms: deadline.elapsed().as_millis().try_into()?,
        };
        let stage = self.root.join("ready.tmp");
        fs::write(&stage, serde_json::to_vec(&notice)?)?;
        fs::rename(stage, self.root.join("ready.json"))?;
        loop {
            thread::park();
        }
    }

    fn admission(
        &self,
        installed: &dyn Driver,
        first: &InstanceHandle,
        installation: Uuid,
    ) -> Result<()> {
        let mut roots = vec![];
        for name in ["second", "third"] {
            let root = self.root.join(name);
            fs::create_dir(&root)?;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
            roots.push(root);
        }
        let second = self.open(&roots[0], installation)?;
        let third = self.open(&roots[1], installation)?;
        let token = SupervisorToken::issue();
        let second = second.for_supervisor(&token);
        let third = third.for_supervisor(&token);
        let mut spec = self.spec()?;
        // These two requests only test configuration and slot accounting.
        // A small blank disk bounds allocation if the helper has to copy it.
        spec.disk = BootDisk {
            base: self.work.join("slot.raw"),
            sha256: hash(self.work.join("slot.sha256"))?,
        };
        let disk = Command::new("/bin/df")
            .arg("-Pk")
            .arg(&self.root)
            .env("LC_ALL", "C")
            .output()?;
        let available: u64 = std::str::from_utf8(&disk.stdout)?
            .lines()
            .nth(1)
            .and_then(|line| line.split_whitespace().nth(3))
            .ok_or("cannot read free disk space")?
            .parse()?;
        let restore_copy = match &spec.boot {
            Boot::MacOsRestore { restore }
                if restore.staging_policy == MacOsRestoreStaging::CopyFallback =>
            {
                fs::metadata(&restore.path)?.len().div_ceil(1024)
            }
            _ => 0,
        };
        if !disk.status.success() || available < (25_u64 << 20) + 2 * (64 << 10) + restore_copy {
            return Err("slot check does not fit the free-space floor".into());
        }
        let second_guest = second.prepare(Uuid::new_v4(), &spec)?;
        let third_guest = third.prepare(Uuid::new_v4(), &spec)?;
        self.capacity("2")?;
        self.sample_disk()?;
        let first = installed.start_paused(first)?;
        let mut second_run = None;
        let result: Result<()> = (|| {
            self.record_pid(&self.root.join(first.instance.id.to_string()))?;
            self.capacity("1")?;
            self.sample_disk()?;
            let next = second.start_paused(&second_guest.instance)?;
            second_run = Some(next.clone());
            self.record_pid(&roots[0].join(next.instance.id.to_string()))?;
            observed(installed, &first.instance, VmState::Paused)?;
            observed(&*second, &next.instance, VmState::Paused)?;
            println!("Two configured guests hold admission across distinct roots.");
            match third.start_paused(&third_guest.instance) {
                Err(DriverError::Refused(ErrorCode::MacOsGuestLimitReached)) => {
                    let third_directory = roots[1].join(third_guest.instance.id.to_string());
                    if third_directory.join("helper-process.json").is_file() {
                        let pid = self.record_pid(&third_directory)?;
                        fs::write(self.logs.join("refused-helper.pid"), format!("{pid}\n"))?;
                    }
                    println!("Third guest received typed MacOsGuestLimitReached.");
                }
                Ok(run) => {
                    self.stop(&*third, &run, &roots[1].join(run.instance.id.to_string()))?;
                    return Err("third guest was unexpectedly admitted".into());
                }
                Err(error) => return Err(error.into()),
            }
            Ok(())
        })();
        let first_stop = self.stop(
            installed,
            &first,
            &self.root.join(first.instance.id.to_string()),
        );
        if let Some(run) = second_run {
            self.stop(&*second, &run, &roots[0].join(run.instance.id.to_string()))?;
        }
        first_stop?;
        result?;
        second.destroy(&second_guest.instance)?;
        third.destroy(&third_guest.instance)?;
        if !second.list()?.is_empty() || !third.list()?.is_empty() {
            return Err("slot-test inventory is not empty".into());
        }
        Ok(())
    }

    fn supervise(&self) -> Result<()> {
        let owner = Owner {
            installation: Uuid::new_v4(),
            workload: Uuid::new_v4(),
            token: SupervisorToken::issue(),
        };
        let log = fs::File::create(self.logs.join("launcher.log"))?;
        let mut child = Launcher(
            Command::new(env::current_exe()?)
                .args(env::args_os().skip(1))
                .arg("--launcher")
                .stdin(Stdio::piped())
                .stdout(log.try_clone()?)
                .stderr(log)
                .spawn()?,
        );
        serde_json::to_writer(
            child.0.stdin.take().ok_or("launcher stdin unavailable")?,
            &owner,
        )?;
        let directory = self.root.join(owner.workload.to_string());
        let successor = self.open(&self.root, owner.installation)?;
        let driver = successor.for_supervisor(&owner.token);
        let now =
            || -> Result<u64> { Ok(driver.continuous_now()?.elapsed().as_millis().try_into()?) };
        // The driver separately bounds restore preflight and configure.
        let ready: Ready = wait(INSTALL_LIMIT + Duration::from_secs(520), || {
            if let Some(status) = child.0.try_wait()? {
                return Err(
                    format!("launcher exited before installation and boot: {status}").into(),
                );
            }
            match fs::read(self.root.join("ready.json")) {
                Ok(data) => Ok(Some(serde_json::from_slice(&data)?)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error.into()),
            }
        })?;
        let proof = directory.join("framework-stopped.json");
        wait(Duration::from_secs(15), || {
            Ok((now()? >= ready.deadline_ms - 2000).then_some(()))
        })?;
        let killed = now()?;
        if killed >= ready.deadline_ms || proof.exists() {
            return Err("could not induce launcher loss before expiry".into());
        }
        child.0.kill()?;
        if child.0.wait()?.signal() != Some(9) {
            return Err("launcher did not die from SIGKILL".into());
        }
        println!(
            "Launcher killed at {killed} continuous ms. Deadline {} ms.",
            ready.deadline_ms
        );
        let stopped = wait(Duration::from_secs(7), || {
            if !proof.exists() {
                return Ok(None);
            }
            let generation: Uuid = serde_json::from_slice(&fs::read(&proof)?)?;
            if generation != ready.run.generation {
                return Err("stop proof generation mismatch".into());
            }
            Ok(Some(now()?))
        })?;
        println!(
            "Matching generation {} stopped at {stopped} continuous ms.",
            ready.run.generation
        );
        self.record_stop_receipt(&ready.run, &directory)?;
        if stopped < ready.deadline_ms || stopped >= killed + 5000 {
            return Err("stop proof was outside the deadline-before-grace window".into());
        }
        observed(&*driver, &ready.run.instance, VmState::Stopped)?;
        let material = || -> Result<_> {
            let files =
                ["disk.raw", "mac-auxiliary.bin"].map(|name| fs::metadata(directory.join(name)));
            let [disk, aux] = files;
            let (disk, aux) = (disk?, aux?);
            let platform: Value =
                serde_json::from_slice(&fs::read(directory.join("mac-platform.json"))?)?;
            let identity = platform
                .get("identifier")
                .ok_or("machine identifier absent")?
                .clone();
            Ok((disk.dev(), disk.ino(), aux.dev(), aux.ino(), identity))
        };
        let before = material()?;
        self.capacity("1")?;
        let restart = driver.start_paused(&ready.run.instance)?;
        let result: Result<()> = (|| {
            self.record_pid(&directory)?;
            if restart.generation == ready.run.generation || material()? != before {
                return Err(
                    "restart did not retain the same material under a fresh generation".into(),
                );
            }
            let due = driver
                .continuous_now()?
                .checked_add(Duration::from_secs(60))
                .ok_or("restart deadline overflow")?;
            driver.arm_deadline(&restart, due, 1)?;
            driver.resume(&restart)?;
            observed(&*driver, &restart.instance, VmState::Running)?;
            println!(
                "Restarted generation {} with the same disk, auxiliary storage and identifier.",
                restart.generation
            );
            Ok(())
        })();
        self.stop(&*driver, &restart, &directory)?;
        result?;
        self.admission(&*driver, &restart.instance, owner.installation)?;
        observed(&*driver, &restart.instance, VmState::Stopped)?;
        println!("Inventory before destroy: {}", driver.list()?.len());
        fs::rename(directory.join("disk.raw"), self.logs.join("installed.raw"))?;
        driver.destroy(&restart.instance)?;
        let remaining = driver.list()?.len();
        println!("Inventory after destroy: {remaining}");
        if remaining != 0 {
            return Err("runtime inventory remains".into());
        }
        Ok(())
    }
}

struct Launcher(Child);
impl Drop for Launcher {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let mut path = || {
        args.next()
            .map(PathBuf::from)
            .ok_or("missing rehearsal argument")
    };
    let trial = Trial {
        work: path()?,
        root: path()?,
        helper: path()?,
        logs: path()?,
        disk_probe: path()?,
    };
    let _mode = path()?;
    if args.next().is_some_and(|argument| argument == "--launcher") {
        trial.launcher()
    } else {
        trial.supervise()
    }
}
