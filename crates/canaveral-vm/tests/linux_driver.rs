#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
mod linux {
    use canaveral_vm::{
        qemu::{run_helper, Config, QemuDriver, StartStep},
        testing::{driver_conformance, Fixture, LaunchCut, RecoveryCut, StopCut},
        Architecture, Boot, BootDisk, Driver, DriverError, ErrorCode, InstanceHandle, Limits,
        Network, PinnedWindowsMedia, RunRef, StopOutcome, SupervisorToken, VmSpec, VmState,
        WindowsBoot, WindowsFirmware, WindowsPhase,
    };
    use rustix::process::{pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::{
        ffi::OsString,
        fs::{self, File},
        io::{self, BufRead, BufReader, Read, Write},
        os::unix::{
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
        path::{Path, PathBuf},
        process::{Child, Command, Stdio},
        thread,
        time::{Duration, Instant},
    };
    use tempfile::TempDir;
    use uuid::Uuid;

    const BASE: &[u8] = &[0; 4096];

    struct FixtureState {
        temp: TempDir,
        install: Uuid,
        cut: std::sync::Mutex<Option<LaunchCut>>,
        supervisor: SupervisorToken,
    }

    fn config(root: PathBuf, installation: Uuid) -> Config {
        let binary = std::env::current_exe().unwrap();
        Config {
            installation,
            root,
            qemu_system: binary.clone(),
            qemu_img: binary.clone(),
            helper: binary,
            cgroup_subtree: None,
            firmware: None,
            limits: Limits {
                vcpus: 8,
                memory_mib: 1024,
            },
        }
    }

    impl FixtureState {
        fn new() -> Self {
            let temp = tempfile::Builder::new()
                .prefix("cnv-")
                .tempdir_in("/tmp")
                .unwrap();
            fs::create_dir(temp.path().join("vms")).unwrap();
            fs::set_permissions(temp.path().join("vms"), fs::Permissions::from_mode(0o700))
                .unwrap();
            let base = temp.path().join("base.raw");
            fs::write(&base, BASE).unwrap();
            fs::set_permissions(&base, fs::Permissions::from_mode(0o400)).unwrap();
            Self {
                temp,
                install: Uuid::new_v4(),
                cut: std::sync::Mutex::new(None),
                supervisor: SupervisorToken::issue(),
            }
        }

        fn root(&self) -> PathBuf {
            self.temp.path().join("vms")
        }

        fn driver(&self) -> QemuDriver {
            QemuDriver::new(config(self.root(), self.install))
                .unwrap()
                .with_test_emulation()
        }

        fn prepare(&self, mode: &str) -> (InstanceHandle, PathBuf) {
            self.prepare_id(mode, Uuid::new_v4())
        }

        fn prepare_id(&self, mode: &str, id: Uuid) -> (InstanceHandle, PathBuf) {
            let driver = self.driver();
            let handle = driver.prepare(id, &self.spec(id)).unwrap().instance;
            let directory = driver.instance_directory(id);
            fs::write(directory.join("fixture-mode"), mode).unwrap();
            (handle, directory)
        }
    }

    impl Drop for FixtureState {
        fn drop(&mut self) {
            if let Ok(entries) = fs::read_dir(self.root()) {
                for entry in entries.flatten() {
                    let owner = fs::read(entry.path().join("owner.json"));
                    if let Ok(owner) = owner {
                        let Ok(value) = serde_json::from_slice::<Value>(&owner) else {
                            continue;
                        };
                        let protected = value.get("protected_owner_v1");
                        let Ok(handle) = serde_json::from_value::<InstanceHandle>(
                            protected.unwrap_or(&value)["handle"].clone(),
                        ) else {
                            continue;
                        };
                        let _ = fs::remove_file(entry.path().join("fixture-block-halt"));
                        let driver = self.driver();
                        if let Ok(observed) = driver.observe(&handle) {
                            if let Some(generation) = observed.generation {
                                let run = RunRef {
                                    instance: handle,
                                    generation,
                                };
                                if protected.is_some() {
                                    let _ =
                                        driver.for_supervisor(&self.supervisor).force_stop(&run);
                                } else {
                                    let _ = driver.force_stop(&run);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    impl Fixture for FixtureState {
        type Driver = QemuDriver;

        fn supervisor_token(&self) -> SupervisorToken {
            self.supervisor
        }

        fn reopen(&self) -> QemuDriver {
            let driver = self.driver();
            if let Some(cut) = self.cut.lock().unwrap().take() {
                driver.interrupt_next_launch(cut);
            }
            driver
        }

        fn foreign(&self) -> QemuDriver {
            QemuDriver::new(config(self.root(), Uuid::new_v4()))
                .unwrap()
                .with_test_emulation()
        }

        fn spec(&self, _: Uuid) -> VmSpec {
            VmSpec {
                architecture: if cfg!(target_arch = "aarch64") {
                    Architecture::Aarch64
                } else {
                    Architecture::X86_64
                },
                vcpus: 1,
                memory_mib: 128,
                disk: BootDisk {
                    base: self.temp.path().join("base.raw"),
                    sha256: Sha256::digest(BASE).into(),
                },
                boot: Boot::Kernel {
                    kernel: self.temp.path().join("base.raw"),
                    initrd: None,
                    command_line: "quiet".into(),
                },
                network: Network::None,
                serial_log: true,
                agent_channel: true,
                additional_devices: Vec::new(),
            }
        }

        fn interrupt_launch(&self, cut: LaunchCut) {
            *self.cut.lock().unwrap() = Some(cut);
        }

        fn interrupt_recovery(&self, handle: &InstanceHandle, cut: RecoveryCut) {
            let driver = self.driver();
            let dir = driver.instance_directory(handle.id);
            if matches!(
                cut,
                RecoveryCut::GuestExit | RecoveryCut::RebootWithRunningGuest
            ) {
                let fd = fixture_pidfd(&dir, "fixture-pid");
                pidfd_send_signal(&fd, Signal::KILL).unwrap();
                eventual(|| state(&driver, handle) == Ok(VmState::ExitedUnverified));
            }
            if !matches!(cut, RecoveryCut::GuestExit) {
                let path = dir.join("run.json");
                let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                match cut {
                    RecoveryCut::ExpireUnlaunchedIntent => record["startup_deadline_ns"] = json!(0),
                    _ => record["boot"] = json!(Uuid::new_v4()),
                }
                fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
            }
        }
        fn set_stop_cut(&self, run: &RunRef, cut: Option<StopCut>) {
            let dir = self.driver().instance_directory(run.instance.id);
            for (marker, enabled) in [
                ("fixture-drop-halt", cut == Some(StopCut::LoseHaltProof)),
                ("fixture-hide-exit", cut == Some(StopCut::ObscureExit)),
            ] {
                let path = dir.join(marker);
                if enabled {
                    fs::write(path, b"").unwrap();
                } else if let Err(error) = fs::remove_file(path) {
                    assert_eq!(error.kind(), io::ErrorKind::NotFound);
                }
            }
        }

        fn process_has_exited(&self, run: &RunRef) -> bool {
            let dir = self.driver().instance_directory(run.instance.id);
            let pid = Pid::from_raw(
                fs::read_to_string(dir.join("fixture-pid"))
                    .unwrap()
                    .parse()
                    .unwrap(),
            )
            .unwrap();
            match pidfd_open(pid, PidfdFlags::empty()) {
                Ok(fd) => exited(&fd),
                Err(rustix::io::Errno::SRCH) => true,
                Err(error) => panic!("cannot check fixture QEMU exit: {error}"),
            }
        }
    }

    fn state(driver: &dyn Driver, handle: &InstanceHandle) -> canaveral_vm::Result<VmState> {
        driver.observe(handle).map(|observation| observation.state)
    }

    fn fixture_pidfd(dir: &Path, name: &str) -> rustix::fd::OwnedFd {
        let pid =
            Pid::from_raw(fs::read_to_string(dir.join(name)).unwrap().parse().unwrap()).unwrap();
        pidfd_open(pid, PidfdFlags::empty()).unwrap()
    }

    fn exited(fd: &rustix::fd::OwnedFd) -> bool {
        use rustix::event::{poll, PollFd, PollFlags, Timespec};
        let mut fds = [PollFd::new(fd, PollFlags::IN)];
        poll(
            &mut fds,
            Some(&Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            }),
        )
        .unwrap()
            != 0
    }

    fn eventual(mut predicate: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !predicate() {
            assert!(
                Instant::now() < deadline,
                "fixture did not reach expected state"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn start_retries_unconfirmed_qmp_transition() {
        for mode in ["slow-prelaunch", "lost-cont-reply"] {
            let fixture = FixtureState::new();
            let (handle, dir) = fixture.prepare(mode);
            let driver = fixture.driver();
            driver.interrupt_next_launch(LaunchCut::AfterExecutionBeforeAck);
            let started = driver.start(&handle);
            assert!(
                dir.join("fixture-qmp-stall").exists(),
                "{mode}: fault was never reached"
            );
            let expected = match mode {
                "slow-prelaunch" => ErrorCode::InterruptedLaunch,
                // QEMU may have applied cont even though its reply was lost.
                "lost-cont-reply" => ErrorCode::QmpStateChangeUnconfirmed,
                _ => unreachable!(),
            };
            assert_eq!(
                started,
                Err(DriverError::OutcomeUnknown(expected)),
                "{mode}: unexpected startup outcome; state {:?}",
                state(&driver, &handle),
            );
            let observed = fixture.driver().observe(&handle).unwrap();
            assert_eq!(observed.state, VmState::Running, "{mode}");
            let run = RunRef {
                instance: handle.clone(),
                generation: observed.generation.unwrap(),
            };
            assert_eq!(driver.force_stop(&run), Ok(StopOutcome::Stopped));
            driver.destroy(&handle).unwrap();
        }
    }

    fn force_cases() {
        for mode in ["ignore-quit", "ignore-term", "hang"] {
            let fixture = FixtureState::new();
            let (handle, dir) = fixture.prepare(mode);
            let driver = fixture.driver();
            let run = driver.start(&handle).unwrap();
            driver.system_powerdown(&run).unwrap();
            if mode == "hang" {
                fs::write(dir.join("hang-now"), b"").unwrap();
            }
            let start = Instant::now();
            let result = driver.force_stop(&run);
            assert!(start.elapsed() <= driver.stop_bound());
            if mode == "hang" {
                assert_eq!(result, Ok(StopOutcome::ExitedUnverified));
                assert_eq!(state(&driver, &handle), Ok(VmState::ExitedUnverified));
            } else {
                assert_eq!(result, Ok(StopOutcome::Stopped));
                assert_eq!(state(&driver, &handle), Ok(VmState::Stopped));
            }
            driver.destroy(&handle).unwrap();
        }

        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("exit");
        let driver = fixture.driver();
        thread::scope(|scope| {
            let start = scope.spawn(|| driver.start(&handle));
            // Hold the fake QEMU before it opens QMP. Pin its identity before
            // allowing it to exit, so startup and exit are separate events.
            eventual(|| dir.join("fixture-pid").is_file());
            let guest = fixture_pidfd(&dir, "fixture-pid");
            pidfd_send_signal(&guest, Signal::KILL).unwrap();
            eventual(|| exited(&guest));
            let result = start.join().unwrap();
            assert!(
                matches!(
                    result,
                    Err(DriverError::Failed(
                        ErrorCode::ProcessExitedWithoutConfirmedVcpuHalt
                    )) | Err(DriverError::OutcomeUnknown(
                        ErrorCode::RunContainmentUnverified
                            | ErrorCode::LaunchNotConfirmedWithinStartupWindow
                            | ErrorCode::InstanceLockUnavailable
                    ))
                ),
                "startup without QMP returned {result:?}"
            );
        });
        eventual(|| state(&driver, &handle) == Ok(VmState::ExitedUnverified));
        assert_eq!(
            driver.start(&handle),
            Err(DriverError::Refused(
                ErrorCode::ProcessExitedWithoutConfirmedVcpuHalt
            ))
        );
        driver.destroy(&handle).unwrap();
    }

    fn rejects_script_executable() {
        let fixture = FixtureState::new();
        let program = fixture.temp.path().join("not-an-elf");
        fs::write(&program, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let mut settings = config(fixture.root(), fixture.install);
        settings.qemu_img = program;
        let driver = QemuDriver::new(settings).unwrap().with_test_emulation();
        let id = Uuid::new_v4();
        assert!(matches!(
            driver.prepare(id, &fixture.spec(id)),
            Err(DriverError::Failed(_))
        ));
        assert!(!driver.instance_directory(id).exists());
    }

    fn wrong_process_token() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        let driver = fixture.driver();
        let run = driver.start(&handle).unwrap();
        let path = dir.join("run.json");
        let original = fs::read(&path).unwrap();
        let mut edited: Value = serde_json::from_slice(&original).unwrap();
        edited["identity"]["token"] = json!(Uuid::new_v4());
        fs::write(&path, serde_json::to_vec(&edited).unwrap()).unwrap();
        let stop = driver.force_stop(&run);
        fs::write(&path, original).unwrap();
        assert!(matches!(stop, Err(DriverError::OutcomeUnknown(_))));
        assert_eq!(state(&driver, &handle), Ok(VmState::Running));
        driver.force_stop(&run).unwrap();
    }

    fn parent_death() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        let driver = fixture.driver();
        driver.start(&handle).unwrap();
        let parent = watchdog_pid(&dir);
        let fd = pidfd_open(Pid::from_raw(parent).unwrap(), PidfdFlags::empty()).unwrap();
        pidfd_send_signal(&fd, Signal::KILL).unwrap();
        eventual(|| state(&driver, &handle) == Ok(VmState::ExitedUnverified));
        driver.destroy(&handle).unwrap();
    }

    fn watchdog_pid(dir: &Path) -> i32 {
        let pid: i32 = fs::read_to_string(dir.join("fixture-pid"))
            .unwrap()
            .parse()
            .unwrap();
        let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        let parent: i32 = status
            .lines()
            .find_map(|line| line.strip_prefix("PPid:"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(parent > 1);
        parent
    }

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn daemon_deadline() {
        run_daemon_deadline(false);
    }

    fn windows_daemon_deadline() {
        run_daemon_deadline(true);
    }

    fn run_daemon_deadline(windows: bool) {
        let fixture = FixtureState::new();
        let executable = std::env::current_exe().unwrap();
        let driver = if windows {
            windows_driver(&fixture, executable.clone())
        } else {
            fixture.driver()
        };
        let (handle, dir) = if windows {
            let id = Uuid::new_v4();
            (
                driver
                    .prepare(id, &windows_spec(&fixture, id))
                    .unwrap()
                    .instance,
                driver.instance_directory(id),
            )
        } else {
            fixture.prepare("")
        };
        let child = Command::new(executable)
            .arg("fixture-daemon")
            .arg(fixture.root())
            .arg(fixture.install.to_string())
            .arg(handle.id.to_string())
            .arg(if windows { "windows" } else { "kernel" })
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut daemon = ChildGuard(child);
        eventual(|| {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "fixture daemon exited before publishing the armed deadline"
            );
            dir.join("fixture-armed").exists()
        });
        let guest = fixture_pidfd(&dir, "fixture-pid");
        let tpm = windows.then(|| fixture_pidfd(&dir, "fixture-tpm-pid"));
        daemon.0.kill().unwrap();
        daemon.0.wait().unwrap();
        assert!(
            !exited(&guest),
            "guest expired before the daemon was killed"
        );
        // Observe takes the same instance lock as the watchdog's halt-proof
        // path. Wait for the process independent of that lock so the test
        // does not turn its own observation into an unverified stop.
        use rustix::event::{poll, PollFd, PollFlags, Timespec};
        let mut fds = [PollFd::new(&guest, PollFlags::IN)];
        let ceiling = Instant::now() + Duration::from_secs(8);
        loop {
            let remaining = ceiling.saturating_duration_since(Instant::now());
            let timeout = Timespec {
                tv_sec: remaining.as_secs() as i64,
                tv_nsec: remaining.subsec_nanos().into(),
            };
            match poll(&mut fds, Some(&timeout)) {
                Ok(1) => break,
                Err(rustix::io::Errno::INTR) if !remaining.is_zero() => continue,
                result => panic!("guest did not exit after the daemon was killed: {result:?}"),
            }
        }
        assert!(exited(&guest), "guest pidfd became ready without exit");
        if let Some(tpm) = tpm {
            eventual(|| exited(&tpm));
        }
        eventual(|| match state(&driver, &handle) {
            Ok(VmState::Stopped) => true,
            Err(DriverError::OutcomeUnknown(ErrorCode::InstanceLockUnavailable)) => false,
            state => panic!("guest exited without the expected watchdog halt proof: {state:?}"),
        });
        driver.destroy(&handle).unwrap();
    }

    fn proof_without_owner_lock() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        let driver = fixture.driver();
        let run = driver.start(&handle).unwrap();
        let pid: i32 = fs::read_to_string(dir.join("fixture-pid"))
            .unwrap()
            .parse()
            .unwrap();
        let fd = pidfd_open(Pid::from_raw(pid).unwrap(), PidfdFlags::empty()).unwrap();
        let deadline = driver
            .continuous_now()
            .unwrap()
            .checked_add(Duration::from_millis(750))
            .unwrap();
        driver.arm_deadline(&run, deadline, 1).unwrap();
        let lock = fixture
            .root()
            .join(format!(".lock-{:02x}", handle.id.as_bytes()[0]));
        let lock = File::open(lock).unwrap();
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
        eventual(|| exited(&fd));
        drop(lock);
        eventual(|| state(&driver, &handle) == Ok(VmState::ExitedUnverified));
        driver.destroy(&handle).unwrap();
    }

    fn stalled_proof() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("ignore-term");
        let driver = fixture.driver();
        let run = driver.start(&handle).unwrap();
        let fd = fixture_pidfd(&dir, "fixture-pid");
        let marker = dir.join("fixture-block-halt");
        fs::write(&marker, b"").unwrap();
        let begin = Instant::now();
        let result = driver.force_stop(&run);
        let elapsed = begin.elapsed();
        let guest_exited = exited(&fd);
        fs::remove_file(marker).unwrap();
        assert_eq!(
            result,
            Err(DriverError::OutcomeUnknown(ErrorCode::StopTimedOut))
        );
        assert!(guest_exited, "halt proof I/O blocked signal escalation");
        assert!(elapsed >= driver.stop_bound());
        assert!(
            elapsed < driver.stop_bound() + Duration::from_millis(300),
            "{elapsed:?}"
        );
        eventual(|| state(&driver, &handle) == Ok(VmState::Stopped));
        driver.destroy(&handle).unwrap();
    }

    fn lost_halt_proof() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        let driver = fixture.driver();
        let run = driver.start(&handle).unwrap();
        fs::write(dir.join("fixture-drop-halt"), b"").unwrap();
        assert_eq!(driver.force_stop(&run), Ok(StopOutcome::ExitedUnverified));
        let restarted = fixture.driver();
        assert_eq!(state(&restarted, &handle), Ok(VmState::ExitedUnverified));
        restarted.acknowledge_exit(&run).unwrap();
        assert!(dir.join("boot.qcow2").exists());
    }

    fn watchdog_stalled_proof() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("ignore-term");
        let driver = fixture.driver();
        let run = driver.start(&handle).unwrap();
        let fd = fixture_pidfd(&dir, "fixture-pid");
        let marker = dir.join("fixture-block-halt");
        fs::write(&marker, b"").unwrap();
        let expiry = driver
            .continuous_now()
            .unwrap()
            .checked_add(Duration::from_millis(250))
            .unwrap();
        driver.arm_deadline(&run, expiry, 1).unwrap();
        eventual(|| exited(&fd));
        fs::remove_file(marker).unwrap();
        eventual(|| state(&driver, &handle) == Ok(VmState::Stopped));
    }

    fn descendants() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("descendant");
        let driver = fixture.driver();
        let run = driver.start(&handle).unwrap();
        let child = fixture_pidfd(&dir, "fixture-descendant");
        assert_eq!(driver.force_stop(&run), Ok(StopOutcome::Stopped));
        assert!(exited(&child));
    }

    fn validates_base_again() {
        let fixture = FixtureState::new();
        let (handle, _) = fixture.prepare("");
        let path = fixture.temp.path().join("base.raw");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, [1; 4096]).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        let driver = fixture.driver();
        assert_eq!(
            driver.start(&handle),
            Err(DriverError::Refused(ErrorCode::BaseImageVerificationFailed))
        );
        assert_eq!(state(&driver, &handle), Ok(VmState::Stopped));
    }

    fn swap_base_path(fixture: &FixtureState, bytes: &[u8]) {
        let replacement = fixture.temp.path().join("replacement.raw");
        fs::write(&replacement, bytes).unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o400)).unwrap();
        fs::rename(replacement, fixture.temp.path().join("base.raw")).unwrap();
    }

    fn descriptor_survives_path_swap() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        let driver = fixture.driver();
        let marker = dir.join("fixture-block-base-handoff");
        fs::write(&marker, b"").unwrap();
        let thread_driver = driver.clone();
        let thread_handle = handle.clone();
        let starting = thread::spawn(move || thread_driver.start(&thread_handle));
        eventual(|| dir.join("fixture-base-handoff").exists());
        swap_base_path(&fixture, &[1; 4096]);
        fs::remove_file(marker).unwrap();
        match starting.join().unwrap() {
            Ok(run) => {
                assert!(dir.join("fixture-read-base").exists());
                driver.force_stop(&run).unwrap();
            }
            Err(DriverError::Failed(ErrorCode::BaseImageVerificationFailed)) => {
                assert_eq!(state(&driver, &handle), Ok(VmState::Stopped));
            }
            other => panic!("unexpected base swap result: {other:?}"),
        }
    }

    fn start_waits_for_launch_lock() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        let driver = fixture.driver();
        let marker = dir.join("fixture-block-base-handoff");
        fs::write(&marker, b"").unwrap();
        let starting = {
            let driver = driver.clone();
            let handle = handle.clone();
            thread::spawn(move || driver.start(&handle))
        };
        // The watchdog holds the instance lock while it is blocked here.
        eventual(|| dir.join("fixture-base-handoff").exists());
        // Release it only once the start has timed out on that lock at least
        // once, or has already returned.
        eventual(|| driver.launch_handover_waits() > 0 || starting.is_finished());
        fs::remove_file(marker).unwrap();
        let run = starting.join().unwrap().unwrap();
        assert_eq!(state(&driver, &handle), Ok(VmState::Running));
        driver.force_stop(&run).unwrap();
    }

    /// The current run, once QMP answers for it.
    fn run_of(driver: &QemuDriver, handle: &InstanceHandle) -> RunRef {
        let mut generation = None;
        eventual(|| {
            generation = driver
                .observe(handle)
                .ok()
                .and_then(|observed| observed.generation);
            generation.is_some()
        });
        RunRef {
            instance: handle.clone(),
            generation: generation.unwrap(),
        }
    }

    fn neighbour_lock_after_handover() {
        let fixture = FixtureState::new();
        let (handle, _) = fixture.prepare("");
        // The neighbour's ID shares the first byte and so the lock file.
        let mut id = *handle.id.as_bytes();
        id[15] ^= 1;
        let (neighbour, neighbour_dir) = fixture.prepare_id("", Uuid::from_bytes(id));
        let driver = fixture.driver();
        let hold = driver.hold_start_at(StartStep::AfterHandover);
        let starting = {
            let driver = driver.clone();
            let handle = handle.clone();
            thread::spawn(move || driver.start(&handle))
        };
        assert!(hold.reached());
        // The neighbour's watchdog holds the shared lock during its launch.
        let marker = neighbour_dir.join("fixture-block-base-handoff");
        fs::write(&marker, b"").unwrap();
        let neighbour_start = {
            let driver = fixture.driver();
            let neighbour = neighbour.clone();
            thread::spawn(move || driver.start(&neighbour))
        };
        eventual(|| neighbour_dir.join("fixture-base-handoff").exists());
        hold.release();
        assert_eq!(
            starting.join().unwrap(),
            Err(DriverError::OutcomeUnknown(
                ErrorCode::InstanceLockUnavailable
            ))
        );
        fs::remove_file(marker).unwrap();
        let neighbour_run = neighbour_start.join().unwrap().unwrap();
        // The launch itself went ahead and was never continued.
        assert_eq!(state(&driver, &handle), Ok(VmState::Paused));
        assert_eq!(
            driver.force_stop(&run_of(&driver, &handle)),
            Ok(StopOutcome::Stopped)
        );
        driver.force_stop(&neighbour_run).unwrap();
    }

    fn permanent_lock_error_after_handover() {
        let fixture = FixtureState::new();
        let (handle, _) = fixture.prepare("");
        let driver = fixture.driver();
        let hold = driver.hold_start_at(StartStep::AfterHandover);
        let starting = {
            let driver = driver.clone();
            let handle = handle.clone();
            thread::spawn(move || driver.start(&handle))
        };
        assert!(hold.reached());
        // The lock is opened without following links, so this never clears.
        let lock = fixture
            .root()
            .join(format!(".lock-{:02x}", handle.id.as_bytes()[0]));
        let saved = fixture.temp.path().join("saved-lock");
        fs::rename(&lock, &saved).unwrap();
        std::os::unix::fs::symlink(&saved, &lock).unwrap();
        hold.release();
        let result = starting.join().unwrap();
        fs::remove_file(&lock).unwrap();
        fs::rename(&saved, &lock).unwrap();
        assert_eq!(
            result,
            Err(DriverError::OutcomeUnknown(
                ErrorCode::InstanceLockUnavailable
            ))
        );
        assert_eq!(
            driver.force_stop(&run_of(&driver, &handle)),
            Ok(StopOutcome::Stopped)
        );
    }

    fn window_ends_during_lock_wait() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        // The watchdog records this failure and exits, so a late start would
        // otherwise report it as a known result.
        fs::write(dir.join("fixture-no-delegation"), b"").unwrap();
        let driver = fixture.driver();
        driver.expire_start_window_at(StartStep::AfterLock);
        assert_eq!(
            driver.start(&handle),
            Err(DriverError::OutcomeUnknown(
                ErrorCode::LaunchNotConfirmedWithinStartupWindow
            ))
        );
        assert_eq!(state(&driver, &handle), Ok(VmState::Stopped));
    }

    fn window_ends_during_launch_result() {
        let fixture = FixtureState::new();
        let (handle, _) = fixture.prepare("");
        let driver = fixture.driver();
        driver.expire_start_window_at(StartStep::AfterStatus);
        assert_eq!(
            driver.start(&handle),
            Err(DriverError::OutcomeUnknown(
                ErrorCode::LaunchNotConfirmedWithinStartupWindow
            ))
        );
        // The continue was confirmed before the window ended. Observation
        // reports the truthful state.
        assert_eq!(state(&driver, &handle), Ok(VmState::Running));
        driver.force_stop(&run_of(&driver, &handle)).unwrap();
    }

    fn start_after_replacement() {
        let fixture = FixtureState::new();
        let (handle, _) = fixture.prepare("");
        let driver = fixture.driver();
        let hold = driver.hold_start_at(StartStep::AfterHandover);
        let starting = {
            let driver = driver.clone();
            let handle = handle.clone();
            thread::spawn(move || driver.start(&handle))
        };
        assert!(hold.reached());
        let other = fixture.driver();
        let launched = run_of(&other, &handle);
        assert_eq!(other.force_stop(&launched), Ok(StopOutcome::Stopped));
        let replacement = other.start(&handle).unwrap();
        assert_ne!(replacement, launched);
        hold.release();
        assert_eq!(
            starting.join().unwrap(),
            Err(DriverError::Failed(ErrorCode::LaunchWasCancelled))
        );
        assert_eq!(
            driver.observe(&handle).unwrap().generation,
            Some(replacement.generation)
        );
        assert_eq!(state(&driver, &handle), Ok(VmState::Running));
        other.force_stop(&replacement).unwrap();
    }

    fn unconfirmed() -> canaveral_vm::Result<RunRef> {
        Err(DriverError::OutcomeUnknown(
            ErrorCode::LaunchNotConfirmedWithinStartupWindow,
        ))
    }

    /// Start in another thread, and hold the launch at a fixture marker
    /// until the start has given up at the end of its startup window.
    fn start_past_window(driver: &QemuDriver, handle: &InstanceHandle, marker: &Path, held: &Path) {
        fs::write(marker, b"").unwrap();
        let starting = {
            let driver = driver.clone();
            let handle = handle.clone();
            thread::spawn(move || driver.start(&handle))
        };
        eventual(|| held.exists());
        assert_eq!(starting.join().unwrap(), unconfirmed());
        fs::remove_file(marker).unwrap();
    }

    fn no_authorization_after_window() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        let driver = fixture.driver();
        // The watchdog's durable identity write stalls past the window.
        start_past_window(
            &driver,
            &handle,
            &dir.join("fixture-block-identity-write"),
            &dir.join("fixture-identity-write-held"),
        );
        // The watchdog kills the bootstrap it never authorized, so the
        // workload never runs and the generation is known to be stopped.
        eventual(|| state(&driver, &handle) == Ok(VmState::Stopped));
        assert!(!dir.join("fixture-read-base").exists());
        let record: Value =
            serde_json::from_slice(&fs::read(dir.join("launch-failure.json")).unwrap()).unwrap();
        assert_eq!(
            record["code"],
            json!(ErrorCode::LaunchNotConfirmedWithinStartupWindow)
        );
        driver.destroy(&handle).unwrap();
    }

    fn no_exec_after_window() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        let driver = fixture.driver();
        // The bootstrap is authorized in time but reaches exec too late.
        start_past_window(
            &driver,
            &handle,
            &dir.join("fixture-block-exec"),
            &dir.join("fixture-exec-held"),
        );
        // The bootstrap exits instead. Its recorded identity can no longer
        // be told apart from an exited workload.
        eventual(|| state(&driver, &handle) == Ok(VmState::ExitedUnverified));
        assert!(!dir.join("fixture-read-base").exists());
        driver.acknowledge_exit(&run_of(&driver, &handle)).unwrap();
        driver.destroy(&handle).unwrap();
    }

    fn late_deadline_stop_keeps_newer_records() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        let driver = fixture.driver();
        let first = driver.start(&handle).unwrap();
        let watchdog = pidfd_open(
            Pid::from_raw(watchdog_pid(&dir)).unwrap(),
            PidfdFlags::empty(),
        )
        .unwrap();
        // Hold the first watchdog's deadline stop before it takes the lock.
        let marker = dir.join("fixture-block-watchdog-stop");
        fs::write(&marker, b"").unwrap();
        let expiry = driver
            .continuous_now()
            .unwrap()
            .checked_add(Duration::from_millis(100))
            .unwrap();
        driver.arm_deadline(&first, expiry, 1).unwrap();
        eventual(|| dir.join("fixture-watchdog-stop-held").exists());
        assert_eq!(driver.force_stop(&first), Ok(StopOutcome::Stopped));
        let second = driver.start(&handle).unwrap();
        assert_eq!(driver.force_stop(&second), Ok(StopOutcome::Stopped));
        fs::remove_file(&marker).unwrap();
        // The first watchdog still contains its own process, then exits
        // without replacing the second generation's records.
        eventual(|| exited(&watchdog));
        let ended: Value =
            serde_json::from_slice(&fs::read(dir.join("ended.json")).unwrap()).unwrap();
        assert_eq!(ended["generation"], json!(second.generation));
        let halt: Uuid = serde_json::from_slice(&fs::read(dir.join("halt.json")).unwrap()).unwrap();
        assert_eq!(halt, second.generation);
        assert_eq!(state(&driver, &handle), Ok(VmState::Stopped));
        driver.destroy(&handle).unwrap();
    }

    fn start_needs_running_launch() {
        for (mode, observed) in [
            ("report-paused", VmState::Paused),
            ("report-suspended", VmState::Suspended),
        ] {
            let fixture = FixtureState::new();
            let (handle, _) = fixture.prepare(mode);
            let driver = fixture.driver();
            assert_eq!(
                driver.start(&handle),
                Err(DriverError::Failed(ErrorCode::HypervisorDidNotChangeState)),
                "{mode}"
            );
            assert_eq!(state(&driver, &handle), Ok(observed), "{mode}");
            assert_eq!(
                driver.force_stop(&run_of(&driver, &handle)),
                Ok(StopOutcome::Stopped),
                "{mode}"
            );
        }
    }

    fn start_confirms_continue_within_startup_window() {
        for adopt in [false, true] {
            let fixture = FixtureState::new();
            let (handle, dir) = fixture.prepare("slow-continue-readback");
            let driver = fixture.driver();
            let run = if adopt {
                let (launched, adopted) = thread::scope(|scope| {
                    let hold = driver.hold_start_at(StartStep::AfterHandover);
                    let starting = scope.spawn(|| driver.start(&handle));
                    assert!(hold.reached());
                    let adopted = fixture.driver().start(&handle);
                    hold.release();
                    (starting.join().unwrap(), adopted)
                });
                let run = adopted.unwrap();
                assert_eq!(launched, Ok(run.clone()));
                run
            } else {
                driver.start(&handle).unwrap()
            };
            assert_eq!(state(&driver, &handle), Ok(VmState::Running));
            assert_eq!(
                fs::read(dir.join("fixture-continue-requests")).unwrap(),
                b"c"
            );
            assert_eq!(driver.force_stop(&run), Ok(StopOutcome::Stopped));
        }

        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("lost-continue-readback");
        let driver = fixture.driver();
        assert_eq!(
            driver.start(&handle),
            Err(DriverError::OutcomeUnknown(
                ErrorCode::QmpStateChangeUnconfirmed
            ))
        );
        assert_eq!(
            fs::read(dir.join("fixture-continue-requests")).unwrap(),
            b"c"
        );
        assert_eq!(state(&driver, &handle), Ok(VmState::Running));
        assert_eq!(
            driver.force_stop(&run_of(&driver, &handle)),
            Ok(StopOutcome::Stopped)
        );
    }

    fn does_not_resubmit_ambiguous_continue() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("lost-continue-reply");
        for _ in 0..2 {
            assert_eq!(
                fixture.driver().start(&handle),
                Err(DriverError::OutcomeUnknown(
                    ErrorCode::QmpStateChangeUnconfirmed
                ))
            );
        }
        assert_eq!(
            fs::read(dir.join("fixture-continue-requests")).unwrap(),
            b"c"
        );
        let driver = fixture.driver();
        assert_eq!(state(&driver, &handle), Ok(VmState::Paused));
        assert_eq!(
            driver.force_stop(&run_of(&driver, &handle)),
            Ok(StopOutcome::Stopped)
        );
    }

    fn hung_readback_expires_at_startup_deadline() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("hung-continue-readback");
        let driver = fixture.driver();
        let started = Instant::now();
        assert_eq!(
            driver.start(&handle),
            Err(DriverError::OutcomeUnknown(
                ErrorCode::QmpStateChangeUnconfirmed
            ))
        );
        let elapsed = started.elapsed();
        assert!(
            (Duration::from_secs(5)..Duration::from_secs(7)).contains(&elapsed),
            "{elapsed:?}"
        );
        assert!(dir.join("fixture-continue-readback").exists());
        assert_eq!(
            fs::read(dir.join("fixture-continue-requests")).unwrap(),
            b"c"
        );
        assert_eq!(
            driver.force_stop(&run_of(&driver, &handle)),
            Ok(StopOutcome::Stopped)
        );
    }

    fn force_stop_during_start_readback() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("hung-continue-readback");
        let driver = fixture.driver();
        thread::scope(|scope| {
            let start = scope.spawn(|| driver.start(&handle));
            eventual(|| dir.join("fixture-continue-readback").exists());
            assert!(!start.is_finished());
            let record: Value =
                serde_json::from_slice(&fs::read(dir.join("run.json")).unwrap()).unwrap();
            let run = RunRef {
                instance: handle.clone(),
                generation: serde_json::from_value(record["generation"].clone()).unwrap(),
            };
            assert_eq!(driver.force_stop(&run), Ok(StopOutcome::Stopped));
            assert_eq!(
                start.join().unwrap(),
                Err(DriverError::OutcomeUnknown(
                    ErrorCode::QmpStateChangeUnconfirmed
                ))
            );
        });
        assert_eq!(state(&driver, &handle), Ok(VmState::Stopped));
        assert_eq!(
            fs::read(dir.join("fixture-continue-requests")).unwrap(),
            b"c"
        );
    }

    fn rejects_readback_after_concurrent_stop() {
        let fixture = FixtureState::new();
        let (handle, _) = fixture.prepare("");
        let driver = fixture.driver();
        thread::scope(|scope| {
            let hold = driver.hold_start_at(StartStep::AfterStatus);
            let start = scope.spawn(|| driver.start(&handle));
            let reached = hold.reached();
            let stopped = reached.then(|| driver.force_stop(&run_of(&driver, &handle)));
            hold.release();
            assert_eq!(stopped, Some(Ok(StopOutcome::Stopped)));
            assert_eq!(
                start.join().unwrap(),
                Err(DriverError::Failed(ErrorCode::LaunchWasCancelled))
            );
        });
    }

    fn adoption_cannot_continue_after_startup_deadline() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        let driver = fixture.driver();
        thread::scope(|scope| {
            let hold = driver.hold_start_at(StartStep::AfterHandover);
            let original = scope.spawn(|| driver.start(&handle));
            assert!(hold.reached());
            eventual(|| state(&driver, &handle) == Ok(VmState::Paused));
            let path = dir.join("run.json");
            let mut run: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            run["startup_deadline_ns"] = json!(0);
            fs::write(path, serde_json::to_vec(&run).unwrap()).unwrap();
            let adopted = fixture.driver().start(&handle);
            let sent_continue = dir.join("fixture-continue-requests").exists();
            hold.release();
            let launched = original.join().unwrap().unwrap();
            assert_eq!(
                adopted,
                Err(DriverError::OutcomeUnknown(
                    ErrorCode::LaunchNotConfirmedWithinStartupWindow
                ))
            );
            assert!(!sent_continue);
            assert_eq!(driver.force_stop(&launched), Ok(StopOutcome::Stopped));
        });
    }

    fn adopts_established_run_with_busy_qmp() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        let driver = fixture.driver();
        let run = driver.start(&handle).unwrap();

        // Age the run without spending its full startup window in the test.
        let path = dir.join("run.json");
        let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        record["startup_deadline_ns"] = json!(0);
        fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();

        // Read the greeting to ensure the sole QMP client slot is occupied
        // before start tries to adopt the run.
        let client = UnixStream::connect(dir.join("qmp.sock")).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut client = BufReader::new(client);
        assert!(client.read_line(&mut String::new()).unwrap() > 0);
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(400));
            drop(client);
        });
        let adopted = fixture.driver().start(&handle);
        release.join().unwrap();
        assert_eq!(adopted, Ok(run.clone()));
        assert_eq!(driver.force_stop(&run), Ok(StopOutcome::Stopped));
    }

    fn does_not_rehash_unchanged_base() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        let driver = fixture.driver();
        let original = driver.start(&handle).unwrap();
        driver.force_stop(&original).unwrap();
        fs::write(dir.join("fixture-deny-hash"), b"").unwrap();
        let restarted = fixture.driver();
        let next = restarted.start(&handle).unwrap();
        assert_ne!(original.generation, next.generation);
        restarted.force_stop(&next).unwrap();
    }

    fn observe_during_hash() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        swap_base_path(&fixture, BASE);
        let marker = dir.join("fixture-block-hash");
        fs::write(&marker, b"").unwrap();
        let driver = fixture.driver();
        let thread_driver = driver.clone();
        let thread_handle = handle.clone();
        let starting = thread::spawn(move || thread_driver.start(&thread_handle));
        eventual(|| dir.join("fixture-hashing").exists());
        let observed = state(&driver, &handle);
        fs::remove_file(marker).unwrap();
        let run = starting.join().unwrap().unwrap();
        assert_eq!(observed, Ok(VmState::Stopped));
        driver.force_stop(&run).unwrap();
    }

    fn a_different_pid_namespace_is_unknown() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        let driver = fixture.driver();
        let run = driver.start(&handle).unwrap();
        let path = dir.join("run.json");
        let original = fs::read(&path).unwrap();
        let mut edited: Value = serde_json::from_slice(&original).unwrap();
        edited["namespace"]["ino"] = json!(0);
        fs::write(&path, serde_json::to_vec(&edited).unwrap()).unwrap();
        let error = Err(DriverError::OutcomeUnknown(
            ErrorCode::PidNamespaceUnverified,
        ));
        assert_eq!(state(&fixture.driver(), &handle), error);
        assert_eq!(fixture.driver().acknowledge_exit(&run), error.map(|_| ()));
        assert_eq!(
            fixture.driver().force_stop(&run),
            error.map(|_| StopOutcome::Stopped)
        );
        fs::write(&path, original).unwrap();
        assert_eq!(state(&driver, &handle), Ok(VmState::Running));
        driver.force_stop(&run).unwrap();
    }

    fn reports_startup_errors() {
        for (marker, code) in [
            (
                "fixture-no-delegation",
                ErrorCode::CgroupDelegationUnavailable,
            ),
            ("fixture-no-cgroup-kill", ErrorCode::CgroupKillUnavailable),
            ("fixture-close-range", ErrorCode::CloseRangeUnavailable),
        ] {
            let fixture = FixtureState::new();
            let (handle, dir) = fixture.prepare("");
            fs::write(dir.join(marker), b"").unwrap();
            let driver = fixture.driver();
            let before = Instant::now();
            assert_eq!(
                driver.start(&handle),
                Err(DriverError::Failed(code)),
                "{marker}"
            );
            assert!(before.elapsed() < Duration::from_secs(4), "{marker}");
            let record: Value =
                serde_json::from_slice(&fs::read(dir.join("launch-failure.json")).unwrap())
                    .unwrap();
            assert_eq!(record["code"], json!(code));
            let detail = record["detail"].as_str().unwrap();
            assert!(!detail.contains('/'));
            assert_eq!(state(&fixture.driver(), &handle), Ok(VmState::Stopped));
        }
    }

    fn closes_inherited_fd() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("inspect-fds");
        let path = dir.join("fixture-fd");
        let file = File::create(path).unwrap();
        rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty()).unwrap();
        let driver = fixture.driver();
        let run = driver.start(&handle).unwrap();
        rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::CLOEXEC).unwrap();
        assert!(dir.join("fixture-fds-clean").exists());
        let descriptors = fs::read_dir(format!("/proc/{}/fd", watchdog_pid(&dir))).unwrap();
        assert!(!descriptors.flatten().any(
            |entry| fs::read_link(entry.path()).is_ok_and(|path| path.ends_with("fixture-fd"))
        ));
        driver.force_stop(&run).unwrap();
    }

    fn cgroup_config_requires_cgroupfs() {
        let fixture = FixtureState::new();
        let mut settings = config(fixture.root(), fixture.install);
        settings.cgroup_subtree = Some(fixture.temp.path().to_path_buf());
        let result = QemuDriver::new(settings);
        assert!(matches!(
            result,
            Err(DriverError::Refused(ErrorCode::InvalidCgroupV2Subtree))
        ));
    }

    fn qmp_faults() {
        for mode in ["oversize", "event-flood", "eof", "suspended"] {
            eprintln!("QMP fixture {mode}");
            let fixture = FixtureState::new();
            let (handle, dir) = fixture.prepare(mode);
            let driver = fixture.driver();
            let run = driver.start(&handle).unwrap();
            let fault = dir.join("fixture-fault");
            fs::write(&fault, b"").unwrap();
            let before = Instant::now();
            let observed = state(&driver, &handle);
            assert!(before.elapsed() < Duration::from_secs(1), "{mode}");
            if mode == "suspended" {
                assert_eq!(observed, Ok(VmState::Suspended));
            } else {
                assert!(
                    matches!(observed, Err(DriverError::OutcomeUnknown(_))),
                    "{mode}: {observed:?}"
                );
            }
            fs::remove_file(fault).unwrap();
            assert_eq!(driver.force_stop(&run), Ok(StopOutcome::Stopped));
        }
    }

    fn windows_driver(fixture: &FixtureState, tpm: PathBuf) -> QemuDriver {
        let mut settings = config(fixture.root(), fixture.install);
        settings.limits.memory_mib = 8192;
        QemuDriver::new(settings)
            .unwrap()
            .with_test_emulation()
            .with_swtpm(tpm)
    }

    fn windows_spec(fixture: &FixtureState, id: Uuid) -> VmSpec {
        let media = |name: &str| {
            let path = fixture.temp.path().join(name);
            let bytes = name.as_bytes();
            if !path.exists() {
                fs::write(&path, bytes).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
            }
            PinnedWindowsMedia {
                path,
                sha256: Sha256::digest(bytes).into(),
            }
        };
        let mut spec = fixture.spec(id);
        spec.architecture = Architecture::X86_64;
        spec.vcpus = 2;
        spec.memory_mib = 4096;
        spec.serial_log = false;
        spec.agent_channel = false;
        spec.network = Network::None;
        spec.boot = Boot::Windows(Box::new(WindowsBoot {
            firmware: WindowsFirmware {
                code: media("firmware"),
                variables_template: media("initial variables"),
                secure_boot: true,
            },
            installer: media("install disc"),
            drivers: Some(media("driver disc")),
            answer: Some(media("answer disc")),
        }));
        spec
    }

    fn windows_prepare(fixture: &FixtureState, driver: &QemuDriver) -> (InstanceHandle, PathBuf) {
        let id = Uuid::new_v4();
        let scoped = driver.for_supervisor(&fixture.supervisor);
        let handle = scoped
            .prepare(id, &windows_spec(fixture, id))
            .unwrap()
            .instance;
        let directory = driver.instance_directory(id);
        (handle, directory)
    }

    fn arm_windows(driver: &dyn Driver, run: &RunRef) {
        let deadline = driver
            .continuous_now()
            .unwrap()
            .checked_add(Duration::from_secs(30))
            .unwrap();
        driver.arm_deadline(run, deadline, 1).unwrap();
        driver.resume(run).unwrap();
    }

    fn windows_lifecycle() {
        let fixture = FixtureState::new();
        eprintln!("Windows vTPM fixture: stand-in executable");
        let binary = std::env::current_exe().unwrap();
        let driver = windows_driver(&fixture, binary.clone());
        let (handle, dir) = windows_prepare(&fixture, &driver);
        let scope = driver.for_supervisor(&fixture.supervisor);
        assert_eq!(driver.windows_phase(&handle), Ok(WindowsPhase::Install));
        fs::remove_file(fixture.temp.path().join("install disc")).unwrap();
        let run = scope.start_paused(&handle).unwrap();
        let installer = dir.join("windows-install.iso");
        assert_eq!(fs::metadata(installer).unwrap().mode() & 0o777, 0o400);
        assert_eq!(fs::metadata(dir.join("tpm")).unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            fs::metadata(dir.join("tpm.sock")).unwrap().mode() & 0o077,
            0
        );
        assert_eq!(
            driver.complete_windows_install(&run, None),
            Err(DriverError::Refused(ErrorCode::SupervisorTokenRequired))
        );
        assert_eq!(
            driver.complete_windows_install(&run, Some(&fixture.supervisor)),
            Err(DriverError::Refused(ErrorCode::WindowsInstallUnconfirmed))
        );
        let args = fs::read_to_string(dir.join("fixture-windows-media")).unwrap();
        assert_eq!(args, "2,3,4,5,6");
        let mut vars = fs::OpenOptions::new()
            .append(true)
            .open(dir.join("firmware-vars.fd"))
            .unwrap();
        vars.write_all(b" guest variable").unwrap();
        fs::write(dir.join("tpm/fixture-persistent"), b"guest TPM data").unwrap();
        arm_windows(scope.as_ref(), &run);
        let qemu = fixture_pidfd(&dir, "fixture-pid");
        let tpm = fixture_pidfd(&dir, "fixture-tpm-pid");
        assert_eq!(scope.force_stop(&run), Ok(StopOutcome::Stopped));
        eventual(|| exited(&qemu) && exited(&tpm));

        driver
            .complete_windows_install(&run, Some(&fixture.supervisor))
            .unwrap();
        assert_eq!(driver.windows_phase(&handle), Ok(WindowsPhase::Run));
        let reopened = windows_driver(&fixture, binary);
        let receipt = dir.join("windows-installed.json");
        let retained = dir.join("saved-completion");
        fs::rename(&receipt, &retained).unwrap();
        assert!(matches!(
            reopened.windows_phase(&handle),
            Err(DriverError::OutcomeUnknown(_))
        ));
        fs::rename(retained, receipt).unwrap();

        let scope = reopened.for_supervisor(&fixture.supervisor);
        let next = scope.start_paused(&handle).unwrap();
        assert_ne!(run.generation, next.generation);
        assert_eq!(
            fs::read_to_string(dir.join("fixture-windows-media")).unwrap(),
            "2,3"
        );
        assert_eq!(
            fs::read(dir.join("firmware-vars.fd")).unwrap(),
            b"initial variables guest variable"
        );
        assert_eq!(
            fs::read(dir.join("tpm/fixture-persistent")).unwrap(),
            b"guest TPM data"
        );
        assert_eq!(
            reopened.complete_windows_install(&run, Some(&fixture.supervisor)),
            Err(DriverError::Refused(ErrorCode::StaleRun))
        );
        assert_eq!(scope.force_stop(&next), Ok(StopOutcome::Stopped));
        scope.destroy(&handle).unwrap();
        assert!(!dir.exists());
    }

    fn windows_completion_recovery(crash: bool) {
        for entry in ["start", "phase", "completion"] {
            let fixture = FixtureState::new();
            let executable = std::env::current_exe().unwrap();
            let driver = windows_driver(&fixture, executable.clone());
            let id = Uuid::new_v4();
            let handle = driver
                .prepare(id, &windows_spec(&fixture, id))
                .unwrap()
                .instance;
            let dir = driver.instance_directory(id);
            let run = driver.start(&handle).unwrap();
            if crash {
                // Simulate interruption between the durable fence and
                // journal writes for each startup marker.
                let journal = dir.join("run.json");
                let confirmed = fs::read(&journal).unwrap();
                let mut pending: Value = serde_json::from_slice(&confirmed).unwrap();
                assert_eq!(pending["startup_cont_submitted"], true);
                assert_eq!(pending["startup_confirmed"], true);
                pending["startup_cont_submitted"] = json!(false);
                pending["startup_confirmed"] = json!(false);
                fs::write(&journal, serde_json::to_vec(&pending).unwrap()).unwrap();
                assert_eq!(state(&driver, &handle), Ok(VmState::Running));
            }
            assert_eq!(driver.force_stop(&run), Ok(StopOutcome::Stopped));
            let owner = dir.join("owner.json");
            let initial_owner = fs::read(&owner).unwrap();
            let receipt = dir.join("windows-installed.json");
            let persist_error = Err(DriverError::OutcomeUnknown(
                ErrorCode::CannotPersistLaunchIntent,
            ));

            if crash {
                let cut = dir.join("fixture-windows-completion-cut");
                fs::write(&cut, b"").unwrap();
                let status = Command::new(&executable)
                    .arg("fixture-windows-completion")
                    .arg(fixture.root())
                    .arg(serde_json::to_string(&run).unwrap())
                    .status()
                    .unwrap();
                assert_eq!(status.code(), Some(86));
                fs::remove_file(cut).unwrap();
            } else {
                let cut = dir.join("fixture-windows-completion-owner-failure");
                fs::write(&cut, b"").unwrap();
                assert_eq!(driver.complete_windows_install(&run, None), persist_error);
                assert_eq!(
                    driver.start_paused(&handle),
                    Err(DriverError::OutcomeUnknown(
                        ErrorCode::CannotPersistLaunchIntent
                    ))
                );
                assert!(dir.join("run.json").is_file());
                fs::remove_file(cut).unwrap();
            }
            let saved_receipt = fs::read(&receipt).unwrap();
            assert_eq!(
                serde_json::from_slice::<Uuid>(&saved_receipt).unwrap(),
                run.generation
            );
            assert_eq!(fs::read(&owner).unwrap(), initial_owner);
            let reopened = windows_driver(&fixture, executable);

            if entry == "phase" {
                // Refuse an unrelated receipt without destroying the recovery evidence.
                fs::write(&receipt, serde_json::to_vec(&Uuid::new_v4()).unwrap()).unwrap();
                let mismatch = DriverError::OutcomeUnknown(ErrorCode::CannotReadLaunchRecord);
                assert_eq!(reopened.windows_phase(&handle), Err(mismatch));
                assert_eq!(reopened.start_paused(&handle), Err(mismatch));
                assert_eq!(fs::read(&owner).unwrap(), initial_owner);
                assert!(dir.join("run.json").is_file());
                fs::write(&receipt, saved_receipt).unwrap();
            }
            if entry == "completion" && crash {
                // Recreate a stopped run cleared by a driver predating recovery.
                fs::remove_file(dir.join("run.json")).unwrap();
                fs::write(dir.join("windows-launch.json"), b"null").unwrap();
            }
            if entry == "completion" {
                reopened.complete_windows_install(&run, None).unwrap();
            }
            if entry == "phase" {
                assert_eq!(reopened.windows_phase(&handle), Ok(WindowsPhase::Run));
                reopened.complete_windows_install(&run, None).unwrap();
            }
            let next = reopened.start_paused(&handle).unwrap();
            assert_ne!(next.generation, run.generation);
            assert_eq!(reopened.windows_phase(&handle), Ok(WindowsPhase::Run));
            assert_eq!(
                fs::read_to_string(dir.join("fixture-windows-media")).unwrap(),
                "2,3"
            );
            assert_eq!(reopened.force_stop(&next), Ok(StopOutcome::Stopped));
            reopened.destroy(&handle).unwrap();
        }
    }

    fn windows_completion_child(arguments: &[OsString]) {
        let [root, reference] = arguments else {
            panic!("invalid completion case");
        };
        let run: RunRef = serde_json::from_str(reference.to_str().unwrap()).unwrap();
        let mut settings = config(root.into(), run.instance.installation);
        settings.limits.memory_mib = 8192;
        let driver = QemuDriver::new(settings).unwrap().with_test_emulation();
        driver.complete_windows_install(&run, None).unwrap();
        panic!("completion case did not hit crash cut");
    }

    fn windows_media_and_host_refusals() {
        let fixture = FixtureState::new();
        let binary = std::env::current_exe().unwrap();
        let driver = windows_driver(&fixture, binary);
        let id = Uuid::new_v4();
        let mut spec = windows_spec(&fixture, id);
        let Boot::Windows(boot) = &mut spec.boot else {
            unreachable!()
        };
        fs::set_permissions(&boot.firmware.code.path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            driver.prepare(id, &spec),
            Err(DriverError::Refused(ErrorCode::WindowsFirmwareUnavailable))
        ));
        assert!(!driver.instance_directory(id).exists());
        fs::set_permissions(boot_path(&spec, true), fs::Permissions::from_mode(0o400)).unwrap();
        fs::remove_file(boot_path(&spec, false)).unwrap();
        assert!(matches!(
            driver.prepare(id, &spec),
            Err(DriverError::Refused(ErrorCode::WindowsMediaUnverified))
        ));
        assert!(!driver.instance_directory(id).exists());
        let spec = windows_spec(&fixture, id);
        assert!(matches!(
            fixture.driver().prepare(id, &spec),
            Err(DriverError::Refused(ErrorCode::SwtpmUnavailable))
        ));
        assert!(!driver.instance_directory(id).exists());
        let production = QemuDriver::new(config(fixture.root(), fixture.install)).unwrap();
        let preflight_refusal = if cfg!(target_arch = "aarch64") {
            Some(ErrorCode::WrongGuestOs)
        } else if !production.probe().unwrap().accelerator_present {
            Some(ErrorCode::KvmIsUnavailable)
        } else {
            None
        };
        if let Some(code) = preflight_refusal {
            assert!(
                matches!(production.prepare(id, &spec), Err(DriverError::Refused(actual)) if actual == code)
            );
            assert!(!driver.instance_directory(id).exists());
        }
        let mut config = config(fixture.root(), fixture.install);
        config.qemu_system = PathBuf::from("/bin/false");
        config.limits.memory_mib = 8192;
        let unsupported = QemuDriver::new(config)
            .unwrap()
            .with_test_emulation()
            .with_swtpm(std::env::current_exe().unwrap());
        assert!(matches!(
            unsupported.prepare(id, &spec),
            Err(DriverError::Refused(ErrorCode::WindowsHardwareUnavailable))
        ));
        assert!(!driver.instance_directory(id).exists());
        let (handle, dir) = windows_prepare(&fixture, &driver);
        fs::write(dir.join("fixture-block-windows-handoff"), b"").unwrap();
        let scoped = driver.for_supervisor(&fixture.supervisor);
        thread::scope(|threads| {
            let launch = threads.spawn(|| scoped.start_paused(&handle));
            eventual(|| dir.join("fixture-windows-handoff").exists());
            let replacement = dir.join("replacement.iso");
            fs::write(&replacement, b"install disc").unwrap();
            fs::set_permissions(&replacement, fs::Permissions::from_mode(0o400)).unwrap();
            fs::rename(replacement, dir.join("windows-install.iso")).unwrap();
            fs::remove_file(dir.join("fixture-block-windows-handoff")).unwrap();
            assert!(matches!(
                launch.join().unwrap(),
                Err(DriverError::Failed(ErrorCode::WindowsMediaUnverified))
            ));
        });
        eventual(|| !matches!(state(scoped.as_ref(), &handle), Ok(VmState::LaunchUnknown)));
        assert!(!dir.join("fixture-pid").exists());
    }

    fn boot_path(spec: &VmSpec, firmware: bool) -> PathBuf {
        let Boot::Windows(boot) = &spec.boot else {
            unreachable!()
        };
        if firmware {
            boot.firmware.code.path.clone()
        } else {
            boot.installer.path.clone()
        }
    }

    fn windows_process_death() {
        for first in ["fixture-pid", "fixture-tpm-pid", "watchdog"] {
            let fixture = FixtureState::new();
            let driver = windows_driver(&fixture, std::env::current_exe().unwrap());
            let (handle, dir) = windows_prepare(&fixture, &driver);
            let scope = driver.for_supervisor(&fixture.supervisor);
            let run = scope.start_paused(&handle).unwrap();
            arm_windows(scope.as_ref(), &run);
            let qemu = fixture_pidfd(&dir, "fixture-pid");
            let tpm = fixture_pidfd(&dir, "fixture-tpm-pid");
            let watchdog = pidfd_open(
                Pid::from_raw(watchdog_pid(&dir)).unwrap(),
                PidfdFlags::empty(),
            )
            .unwrap();
            let fd = match first {
                "fixture-pid" => &qemu,
                "fixture-tpm-pid" => &tpm,
                _ => &watchdog,
            };
            pidfd_send_signal(fd, Signal::KILL).unwrap();
            eventual(|| exited(&qemu) && exited(&tpm));
            eventual(|| {
                matches!(
                    scope.observe(&handle).map(|obs| obs.state),
                    Ok(VmState::Stopped | VmState::ExitedUnverified)
                )
            });
            scope.destroy(&handle).unwrap();
        }
    }

    fn windows_journal_cuts() {
        let fixture = FixtureState::new();
        let binary = std::env::current_exe().unwrap();
        let driver = windows_driver(&fixture, binary.clone());
        let (handle, dir) = windows_prepare(&fixture, &driver);
        let scope = driver.for_supervisor(&fixture.supervisor);
        let run = scope.start_paused(&handle).unwrap();
        let journal = dir.join("run.json");
        let bytes = fs::read(&journal).unwrap();
        let mut old: Value = serde_json::from_slice(&bytes).unwrap();
        old["identity"] = Value::Null;
        old.as_object_mut().unwrap().remove("tpm");
        fs::write(&journal, serde_json::to_vec(&old).unwrap()).unwrap();
        let reopened = windows_driver(&fixture, binary.clone());
        let recovered = reopened.for_supervisor(&fixture.supervisor);
        assert_eq!(recovered.start_paused(&handle).unwrap(), run);
        fs::remove_file(&journal).unwrap();
        let lost = recovered.start_paused(&handle);
        fs::write(&journal, &bytes).unwrap();
        assert_eq!(lost.unwrap(), run);
        fs::remove_file(&journal).unwrap();
        assert!(recovered.destroy(&handle).is_err());
        let fence = dir.join("windows-launch.json");
        let moved = dir.join("saved-fence.json");
        fs::rename(&fence, &moved).unwrap();
        assert!(matches!(
            recovered.observe(&handle),
            Err(DriverError::OutcomeUnknown(_))
        ));
        fs::rename(moved, fence).unwrap();
        assert_eq!(recovered.force_stop(&run), Ok(StopOutcome::Stopped));
        recovered.destroy(&handle).unwrap();

        for cut in [
            "fixture-tpm-before-record",
            "fixture-windows-fence-cut",
            "fixture-tpm-before-qemu",
        ] {
            let fixture = FixtureState::new();
            let driver = windows_driver(&fixture, binary.clone());
            let (handle, dir) = windows_prepare(&fixture, &driver);
            let scope = driver.for_supervisor(&fixture.supervisor);
            fs::write(dir.join(cut), b"").unwrap();
            assert!(scope.start_paused(&handle).is_err());
            assert!(
                !dir.join("fixture-pid").exists(),
                "{cut}: QEMU ran before authorization"
            );
            fs::remove_file(dir.join(cut)).unwrap();
            if cut == "fixture-tpm-before-record" {
                assert!(
                    !dir.join("fixture-tpm-pid").exists(),
                    "swtpm ran before identities were durable"
                );
            }
            if cut == "fixture-tpm-before-qemu" {
                eventual(|| {
                    matches!(
                        scope.observe(&handle).map(|obs| obs.state),
                        Ok(VmState::ExitedUnverified)
                    )
                });
            }
            scope.destroy(&handle).unwrap();
        }
    }

    fn windows_exit_ack_is_not_install_halt() {
        let fixture = FixtureState::new();
        let driver = windows_driver(&fixture, std::env::current_exe().unwrap());
        let (handle, dir) = windows_prepare(&fixture, &driver);
        let scope = driver.for_supervisor(&fixture.supervisor);
        let run = scope.start_paused(&handle).unwrap();
        arm_windows(scope.as_ref(), &run);
        let qemu = fixture_pidfd(&dir, "fixture-pid");
        pidfd_send_signal(&qemu, Signal::KILL).unwrap();
        eventual(|| {
            scope
                .observe(&handle)
                .is_ok_and(|state| state.state == VmState::ExitedUnverified)
        });
        scope.acknowledge_exit(&run).unwrap();
        assert_eq!(state(scope.as_ref(), &handle), Ok(VmState::Stopped));
        assert_eq!(
            driver.complete_windows_install(&run, Some(&fixture.supervisor)),
            Err(DriverError::Refused(
                ErrorCode::WindowsInstallHaltUnverified
            ))
        );
        assert_eq!(driver.windows_phase(&handle), Ok(WindowsPhase::Install));
        // The install media stay attached for the next generation.
        let next = scope.start_paused(&handle).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("fixture-windows-media")).unwrap(),
            "2,3,4,5,6"
        );
        assert_eq!(scope.force_stop(&next), Ok(StopOutcome::Stopped));
        scope.destroy(&handle).unwrap();
    }

    fn start_unknown_when_paused_after_uncertain_cont() {
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("pause-after-cont");
        let driver = fixture.driver();
        // cont takes effect, its reply is lost and the machine is paused
        // before the startup recheck. The fixture fails a repeated cont.
        let result = driver.start(&handle);
        assert!(dir.join("fixture-qmp-stall").exists());
        assert_eq!(
            result,
            Err(DriverError::OutcomeUnknown(
                ErrorCode::QmpStateChangeUnconfirmed
            ))
        );
        let observed = driver.observe(&handle).unwrap();
        assert_eq!(observed.state, VmState::Paused);
        let run = RunRef {
            instance: handle.clone(),
            generation: observed.generation.unwrap(),
        };
        assert_eq!(driver.force_stop(&run), Ok(StopOutcome::Stopped));
        driver.destroy(&handle).unwrap();
    }

    fn set_tpm_state(dir: &Path, state: serde_json::Value) {
        let path = dir.join("owner.json");
        let mut owner: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let slot = &mut owner["protected_owner_v1"]["windows"]["tpm_state"];
        assert!(!slot.is_null(), "owner record has no TPM state");
        *slot = state;
        fs::write(path, serde_json::to_vec(&owner).unwrap()).unwrap();
    }

    fn windows_tpm_state_identity() {
        let fixture = FixtureState::new();
        let driver = windows_driver(&fixture, std::env::current_exe().unwrap());
        let (handle, dir) = windows_prepare(&fixture, &driver);
        let scope = driver.for_supervisor(&fixture.supervisor);
        let permanent = dir.join("tpm/tpm2-00.permall");
        let saved = dir.join("saved-permall");
        let refused = Err(DriverError::Refused(ErrorCode::WindowsTpmStateUnverified));
        let cycle = |expect: &[u8]| {
            let run = scope.start_paused(&handle).unwrap_or_else(|error| {
                panic!(
                    "start before {:?}: {error:?}",
                    String::from_utf8_lossy(expect)
                )
            });
            assert_eq!(fs::read(&permanent).unwrap(), expect);
            assert_eq!(scope.force_stop(&run), Ok(StopOutcome::Stopped));
        };

        // The first install start creates the TPM; later starts reuse it.
        cycle(b"fixture permanent TPM state");
        fs::write(&permanent, b"guest TPM data").unwrap();
        // A change made while no writer ran is refused.
        assert_eq!(scope.start_paused(&handle), refused);
        fs::write(&permanent, b"fixture permanent TPM state").unwrap();
        cycle(b"fixture permanent TPM state");

        // Lost state is refused, never recreated, while the record says
        // it was initialised. Restoring the same state permits a start.
        fs::rename(&permanent, &saved).unwrap();
        assert_eq!(scope.start_paused(&handle), refused);
        assert!(!permanent.exists());
        fs::rename(&saved, &permanent).unwrap();
        cycle(b"fixture permanent TPM state");

        // An unconfirmed exit seals what its writer left at acknowledgement.
        let run = scope.start_paused(&handle).unwrap();
        arm_windows(scope.as_ref(), &run);
        fs::write(&permanent, b"written by the guest").unwrap();
        pidfd_send_signal(fixture_pidfd(&dir, "fixture-pid"), Signal::KILL).unwrap();
        eventual(|| {
            state(scope.as_ref(), &handle).is_ok_and(|state| state == VmState::ExitedUnverified)
        });
        scope.acknowledge_exit(&run).unwrap();
        fs::write(&permanent, b"restored from elsewhere").unwrap();
        assert_eq!(scope.start_paused(&handle), refused);
        fs::write(&permanent, b"written by the guest").unwrap();
        cycle(b"written by the guest");

        // A writer that ended unsealed (launcher loss) leaves an in-use
        // record: present state is kept, missing state is refused.
        let in_use = |initialised| serde_json::json!({"in_use": {"generation": Uuid::new_v4(), "initialised": initialised}});
        set_tpm_state(&dir, in_use(true));
        cycle(b"written by the guest");
        set_tpm_state(&dir, in_use(true));
        fs::rename(&permanent, &saved).unwrap();
        assert_eq!(scope.start_paused(&handle), refused);
        // Only an initialisation that never reached a guest may start over.
        set_tpm_state(&dir, in_use(false));
        cycle(b"fixture permanent TPM state");
        set_tpm_state(&dir, serde_json::json!("fresh"));
        assert_eq!(scope.start_paused(&handle), refused);
        scope.destroy(&handle).unwrap();
    }

    fn windows_media_swap_after_verification() {
        let fixture = FixtureState::new();
        let driver = windows_driver(&fixture, std::env::current_exe().unwrap());
        let (handle, dir) = windows_prepare(&fixture, &driver);
        let scope = driver.for_supervisor(&fixture.supervisor);
        let marker = dir.join("fixture-block-verified-windows-media");
        fs::write(&marker, b"").unwrap();
        let run = thread::scope(|threads| {
            let launch = threads.spawn(|| scope.start_paused(&handle));
            eventual(|| dir.join("fixture-verified-windows-media").exists());
            let replacement = dir.join("replacement.iso");
            fs::write(&replacement, b"substituted after verification").unwrap();
            fs::set_permissions(&replacement, fs::Permissions::from_mode(0o400)).unwrap();
            fs::rename(replacement, dir.join("windows-install.iso")).unwrap();
            fs::remove_file(marker).unwrap();
            launch.join().unwrap().unwrap()
        });
        // The fixture QEMU validates the installer bytes from the inherited fd.
        assert_eq!(
            fs::read_to_string(dir.join("fixture-windows-media")).unwrap(),
            "2,3,4,5,6"
        );
        assert_eq!(scope.force_stop(&run), Ok(StopOutcome::Stopped));
        scope.destroy(&handle).unwrap();
    }

    fn exercise_windows_directory_substitution(reaping: bool) {
        let fixture = FixtureState::new();
        let executable = std::env::current_exe().unwrap();
        let driver = windows_driver(&fixture, executable.clone());
        let id = Uuid::new_v4();
        let spec = windows_spec(&fixture, id);
        fs::write(
            fixture.root().join("fixture-windows-spec"),
            serde_json::to_vec(&spec).unwrap(),
        )
        .unwrap();
        let (action, cut, prefix, handle) = if reaping {
            (
                "destroy",
                "fixture-windows-destroy-cut",
                "reap",
                Some(driver.prepare(id, &spec).unwrap().instance),
            )
        } else {
            ("prepare", "fixture-windows-stage-cut", "stage", None)
        };
        let trigger = fixture.root().join(cut);
        fs::write(&trigger, b"").unwrap();
        let status = Command::new(executable)
            .arg("fixture-windows-directory")
            .arg(fixture.root())
            .arg(fixture.install.to_string())
            .arg(id.to_string())
            .arg(action)
            .status()
            .unwrap();
        fs::remove_file(trigger).unwrap();
        assert_eq!(status.code(), Some(86));
        let path = fixture.root().join(format!(".windows-{prefix}-{id}"));
        let original = fixture.root().join("saved-owned-directory");
        fs::rename(&path, &original).unwrap();
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        // Copy the marker too, so checking only its contents cannot pass.
        for marker in ["owner.json", ".directory-owner.json"] {
            if original.join(marker).exists() {
                fs::copy(original.join(marker), path.join(marker)).unwrap();
            }
        }
        let sentinel = path.join("substituted-data");
        fs::write(&sentinel, b"must survive").unwrap();
        let result = match handle {
            Some(handle) => driver.destroy(&handle),
            None => driver.prepare(id, &spec).map(|_| ()),
        };
        assert!(
            result == Err(DriverError::Refused(ErrorCode::InstanceNotOwned)) && sentinel.exists(),
            "{prefix} did not refuse the substitute: {result:?}"
        );
    }

    fn windows_directory_recovery() {
        let fixture = FixtureState::new();
        let executable = std::env::current_exe().unwrap();
        let driver = windows_driver(&fixture, executable.clone());
        let id = Uuid::new_v4();
        let spec = windows_spec(&fixture, id);
        fs::write(
            fixture.root().join("fixture-windows-spec"),
            serde_json::to_vec(&spec).unwrap(),
        )
        .unwrap();
        let stage = fixture.root().join(format!(".windows-stage-{id}"));
        let reap = fixture.root().join(format!(".windows-reap-{id}"));
        let directory = driver.instance_directory(id);
        let crash = |cut: &str, action: &str| {
            let marker = fixture.root().join(cut);
            fs::write(&marker, b"").unwrap();
            let status = Command::new(&executable)
                .arg("fixture-windows-directory")
                .arg(fixture.root())
                .arg(fixture.install.to_string())
                .arg(id.to_string())
                .arg(action)
                .status()
                .unwrap();
            fs::remove_file(marker).unwrap();
            assert_eq!(status.code(), Some(86), "{cut}");
        };

        crash("fixture-windows-stage-cut", "prepare");
        assert!(stage.join("firmware-vars.fd").exists());
        assert!(!directory.exists());
        crash("fixture-windows-publish-cut", "prepare");
        assert!(!stage.exists());
        assert!(stage.with_extension("owner").exists());
        let mut handle = driver.prepare(id, &spec).unwrap().instance;
        assert!(!stage.with_extension("owner").exists());

        for cut in [
            "fixture-windows-destroy-intent",
            "fixture-windows-destroy-cut",
            "fixture-windows-reap-cut",
        ] {
            crash(cut, "destroy");
            assert!(reap.with_extension("owner").exists());
            assert!(matches!(
                driver.prepare(id, &spec),
                Err(DriverError::Refused(ErrorCode::InstanceStopIsInProgress))
            ));
            driver.destroy(&handle).unwrap();
            assert!(!directory.exists());
            assert!(!reap.exists());
            assert!(!reap.with_extension("owner").exists());

            let replacement = driver.prepare(id, &spec).unwrap().instance;
            assert!(matches!(
                driver.destroy(&handle),
                Err(DriverError::Refused(ErrorCode::InstanceNotOwned))
            ));
            handle = replacement;
        }
        driver.destroy(&handle).unwrap();
    }

    fn windows_directory_child(arguments: &[OsString]) {
        let [root, install, id, action] = arguments else {
            panic!("invalid directory case")
        };
        let root = PathBuf::from(root);
        let id = id.to_str().unwrap().parse().unwrap();
        let mut settings = config(root.clone(), install.to_str().unwrap().parse().unwrap());
        settings.limits.memory_mib = 8192;
        let driver = QemuDriver::new(settings)
            .unwrap()
            .with_test_emulation()
            .with_swtpm(std::env::current_exe().unwrap());
        if action == "prepare" {
            let spec: VmSpec =
                serde_json::from_slice(&fs::read(root.join("fixture-windows-spec")).unwrap())
                    .unwrap();
            driver.prepare(id, &spec).unwrap();
        } else {
            let value: Value = serde_json::from_slice(
                &fs::read(driver.instance_directory(id).join("owner.json")).unwrap(),
            )
            .unwrap();
            let handle = serde_json::from_value(value["handle"].clone()).unwrap();
            driver.destroy(&handle).unwrap();
        }
        panic!("directory case did not hit crash cut");
    }

    /// Sends swtpm's control-channel INIT, as QEMU does when it starts.
    fn send_tpm_init(dir: &Path) {
        use std::{io::Read, os::unix::net::UnixStream};
        let mut socket = UnixStream::connect(dir.join("tpm.sock")).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        // CMD_INIT (2) with init_flags 0, both big-endian u32.
        socket.write_all(&[0, 0, 0, 2, 0, 0, 0, 0]).unwrap();
        let mut reply = [0; 4];
        socket.read_exact(&mut reply).unwrap();
        assert_eq!(reply, [0; 4]);
    }

    fn windows_real_tpm_when_available() {
        let path = PathBuf::from("/usr/bin/swtpm");
        if !path.is_file() {
            assert!(
                std::env::var_os("CANAVERAL_REQUIRE_SWTPM").as_deref()
                    != Some(std::ffi::OsStr::new("1")),
                "CANAVERAL_REQUIRE_SWTPM=1 but /usr/bin/swtpm is missing"
            );
            eprintln!("Windows vTPM: /usr/bin/swtpm absent; stand-in lifecycle exercised");
            return;
        }
        canaveral_vm::qemu::probe_swtpm(&path).unwrap();
        eprintln!("Windows vTPM: real swtpm with fixture QEMU");
        let fixture = FixtureState::new();
        let driver = windows_driver(&fixture, path);
        let (handle, dir) = windows_prepare(&fixture, &driver);
        let scope = driver.for_supervisor(&fixture.supervisor);
        let permanent = dir.join("tpm/tpm2-00.permall");
        let run = scope.start_paused(&handle).unwrap();
        assert!(
            permanent.is_file(),
            "the first install start did not initialise permanent TPM state"
        );
        let saved: Value =
            serde_json::from_slice(&fs::read(dir.join("run.json")).unwrap()).unwrap();
        let pid = i32::try_from(saved["tpm"]["pid"].as_i64().unwrap()).unwrap();
        let tpm = pidfd_open(Pid::from_raw(pid).unwrap(), PidfdFlags::empty()).unwrap();
        assert!(!exited(&tpm));
        assert_eq!(scope.force_stop(&run), Ok(StopOutcome::Stopped));
        assert!(exited(&tpm));
        let initialised = fs::read(&permanent).unwrap();

        // Restart with the state intact: no new TPM, and the TPM loads it.
        let intact = scope.start_paused(&handle).unwrap();
        assert_eq!(fs::read(&permanent).unwrap(), initialised);
        send_tpm_init(&dir);
        assert_eq!(scope.force_stop(&intact), Ok(StopOutcome::Stopped));
        let again = scope.start_paused(&handle).unwrap();
        send_tpm_init(&dir);
        assert_eq!(scope.force_stop(&again), Ok(StopOutcome::Stopped));

        // Replaced or removed state is refused, never recreated.
        let kept = fs::read(&permanent).unwrap();
        let replacement = permanent.with_extension("replacement");
        fs::write(&replacement, b"different permanent state").unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o600)).unwrap();
        fs::rename(replacement, &permanent).unwrap();
        let refused = Err(DriverError::Refused(ErrorCode::WindowsTpmStateUnverified));
        assert_eq!(scope.start_paused(&handle), refused);
        fs::remove_file(&permanent).unwrap();
        assert_eq!(scope.start_paused(&handle), refused);
        assert!(!permanent.exists(), "a refused start recreated TPM state");
        fs::write(&permanent, kept).unwrap();
        fs::set_permissions(&permanent, fs::Permissions::from_mode(0o600)).unwrap();
        let restored = scope.start_paused(&handle).unwrap();
        send_tpm_init(&dir);
        assert_eq!(scope.force_stop(&restored), Ok(StopOutcome::Stopped));
        scope.destroy(&handle).unwrap();
    }

    fn swtpm(arguments: &[OsString]) -> io::Result<()> {
        if arguments
            .get(1)
            .is_some_and(|arg| arg == "--print-capabilities")
        {
            println!("{}", json!({"features": ["tpm-2.0"]}));
            return Ok(());
        }
        assert_eq!(arguments[1], "--tpm2");
        assert_eq!(arguments[2], "--tpmstate");
        let state = arguments[3]
            .to_str()
            .unwrap()
            .strip_prefix("dir=")
            .unwrap()
            .strip_suffix(",mode=0600")
            .unwrap();
        assert!(state.starts_with("/proc/self/fd/"));
        fs::write(
            Path::new(state).join("fixture-opened"),
            b"state through descriptor",
        )?;
        assert_eq!(arguments[4], "--ctrl");
        assert_eq!(arguments[5], "type=unixio,path=tpm.sock,mode=0600");
        fs::write("fixture-tpm-pid", std::process::id().to_string())?;
        use std::io::Read;
        let listener = UnixListener::bind("tpm.sock")?;
        for socket in listener.incoming() {
            let mut socket = socket?;
            let mut code = [0; 4];
            while socket.read_exact(&mut code).is_ok() {
                match u32::from_be_bytes(code) {
                    2 => {
                        let mut flags = [0; 4];
                        socket.read_exact(&mut flags)?;
                        let permanent = Path::new(state).join("tpm2-00.permall");
                        if !permanent.exists() {
                            fs::write(permanent, b"fixture permanent TPM state")?;
                        }
                    }
                    14 => (),
                    _ => return Err(io::ErrorKind::InvalidData.into()),
                }
                socket.write_all(&[0; 4])?;
            }
        }
        Ok(())
    }

    fn daemon(arguments: &[OsString]) {
        let install = arguments[1].to_str().unwrap().parse().unwrap();
        let windows = arguments.get(3).is_some_and(|arg| arg == "windows");
        let mut settings = config(PathBuf::from(&arguments[0]), install);
        if windows {
            settings.limits.memory_mib = 8192;
        }
        let mut driver = QemuDriver::new(settings).unwrap().with_test_emulation();
        if windows {
            driver = driver.with_swtpm(std::env::current_exe().unwrap());
        }
        let dir = driver.instance_directory(arguments[2].to_str().unwrap().parse().unwrap());
        let value: Value =
            serde_json::from_slice(&fs::read(dir.join("owner.json")).unwrap()).unwrap();
        let handle = serde_json::from_value(value["handle"].clone()).unwrap();
        let run = driver.start_paused(&handle).unwrap();
        assert_eq!(state(&driver, &handle), Ok(VmState::Paused));
        if windows {
            // A receipt write slower than the QMP budget must still let the
            // daemon confirm resume before the watchdog takes over.
            fs::write(dir.join("fixture-slow-install-execution"), b"").unwrap();
        }
        let instant = driver
            .continuous_now()
            .unwrap()
            .checked_add(Duration::from_secs(3))
            .unwrap();
        driver.arm_deadline(&run, instant, 1).unwrap();
        driver.resume(&run).unwrap();
        fs::write(dir.join("fixture-armed"), b"").unwrap();
        // Keep the daemon available until the parent test kills it, with
        // stdin EOF as a cleanup path if the parent exits unexpectedly.
        let _ = io::stdin().read_line(&mut String::new());
    }

    fn image(arguments: &[OsString]) {
        assert_eq!(&arguments[1..7], ["-u", "-f", "qcow2", "-F", "raw", "-b"]);
        let path = PathBuf::from(&arguments[8]);
        assert_eq!(arguments[9], "4096");
        assert_eq!(path.file_name().unwrap(), "boot.qcow2");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap()
            .write_all(b"fixture overlay")
            .unwrap();
    }

    fn qemu(arguments: &[OsString]) -> io::Result<()> {
        let pos = arguments.iter().position(|arg| arg == "-qmp").unwrap();
        if arguments[pos + 1] == "stdio" {
            assert!(arguments.iter().any(|arg| arg == "pc-q35-8.2,smm=on"));
            assert!(arguments
                .iter()
                .any(|arg| arg == "Skylake-Client-noTSX-IBRS,enforce"));
            let lines = io::stdin()
                .lock()
                .lines()
                .collect::<io::Result<Vec<String>>>()?;
            assert_eq!(
                lines,
                [r#"{"execute":"qmp_capabilities"}"#, r#"{"execute":"quit"}"#]
            );
            return Ok(());
        }
        let path = arguments[pos + 1]
            .to_str()
            .unwrap()
            .strip_prefix("unix:")
            .unwrap()
            .strip_suffix(",server=on,wait=off")
            .unwrap();
        let path = Path::new(path);
        let dir = path.parent().unwrap();
        if arguments.iter().any(|arg| arg == "tpm-tis,tpmdev=tpm0") {
            let mut ids = Vec::new();
            for pair in arguments.windows(2).filter(|pair| pair[0] == "-add-fd") {
                let (fd, set) = pair[1].to_str().unwrap().split_once(",set=").unwrap();
                let set: u8 = set.parse().unwrap();
                if set == 1 {
                    continue;
                }
                let bytes = fs::read(format!("/proc/self/fd/{}", fd.strip_prefix("fd=").unwrap()))?;
                let expected: &[u8] = match set {
                    2 => b"firmware",
                    3 => b"initial variables",
                    4 => b"install disc",
                    5 => b"driver disc",
                    6 => b"answer disc",
                    _ => panic!("unexpected Windows media descriptor"),
                };
                assert!(bytes.starts_with(expected));
                ids.push(set.to_string());
            }
            ids.sort();
            fs::write(dir.join("fixture-windows-media"), ids.join(","))?;
        }
        let mode = fs::read_to_string(dir.join("fixture-mode")).unwrap_or_default();
        let fd_arg = arguments.iter().position(|arg| arg == "-add-fd").unwrap();
        let base_fd: u32 = arguments[fd_arg + 1]
            .to_str()
            .unwrap()
            .strip_prefix("fd=")
            .unwrap()
            .strip_suffix(",set=1")
            .unwrap()
            .parse()
            .unwrap();
        assert!(base_fd >= 3);
        assert_eq!(fs::read(format!("/proc/self/fd/{base_fd}"))?, BASE);
        fs::write(dir.join("fixture-read-base"), b"")?;
        if mode == "exit" {
            fs::write(
                dir.join("fixture-pid-pending"),
                std::process::id().to_string(),
            )?;
            fs::rename(dir.join("fixture-pid-pending"), dir.join("fixture-pid"))?;
            // The test kills the process via pidfd. The bound also cleans up
            // a fixture whose controller failed before delivering the signal.
            let deadline = Instant::now() + Duration::from_secs(12);
            while Instant::now() < deadline {
                thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
            }
            return Err(io::Error::other("fixture early exit"));
        }
        if mode == "ignore-term" {
            let mut signals = nix::sys::signal::SigSet::empty();
            signals.add(nix::sys::signal::Signal::SIGTERM);
            signals.thread_block()?;
        }
        if mode == "descendant" {
            let child = Command::new(std::env::current_exe()?)
                .arg("fixture-descendant")
                .spawn()?;
            fs::write(dir.join("fixture-descendant"), child.id().to_string())?;
            // The watchdog must clean up this child after the QMP leader exits.
            drop(child);
        }
        if mode == "inspect-fds" {
            for entry in fs::read_dir("/proc/self/fd")? {
                if fs::read_link(entry?.path()).is_ok_and(|path| path.ends_with("fixture-fd")) {
                    return Err(io::Error::other("fixture inherited daemon descriptor"));
                }
            }
            fs::write(dir.join("fixture-fds-clean"), b"")?;
        }
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        fs::write(dir.join("fixture-pid"), std::process::id().to_string())?;
        let limit = Instant::now() + Duration::from_secs(20);
        let mut state = match mode.as_str() {
            "report-paused" => "paused",
            "report-suspended" => "suspended",
            _ => "prelaunch",
        };
        while Instant::now() < limit {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
                    if handle_qmp(BufReader::new(stream), &mode, dir, &mut state, limit)
                        .unwrap_or(false)
                    {
                        return Ok(());
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2))
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn handle_qmp(
        mut io: BufReader<std::os::unix::net::UnixStream>,
        mode: &str,
        dir: &Path,
        state: &mut &'static str,
        limit: Instant,
    ) -> io::Result<bool> {
        writeln!(
            io.get_mut(),
            "{}",
            json!({"QMP":{"version":{},"capabilities":[]}})
        )?;
        let mut line = String::new();
        let mut status_queries = 0;
        let mut negotiated = false;
        let mut continued = false;
        while io.read_line(&mut line)? != 0 {
            let message: Value = serde_json::from_str(&line)?;
            line.clear();
            let command = message["execute"].as_str().unwrap();
            assert!(negotiated || command == "qmp_capabilities");
            if command == "query-status" {
                status_queries += 1;
            }
            let stall = dir.join("fixture-qmp-stall");
            if (mode == "slow-prelaunch"
                && command == "query-status"
                && status_queries == 1
                && *state == "prelaunch"
                && !stall.exists())
                || (matches!(mode, "lost-cont-reply" | "pause-after-cont") && command == "cont")
            {
                assert!(!stall.exists(), "launch repeated an already applied cont");
                if command == "cont" {
                    *state = if mode == "pause-after-cont" {
                        "paused"
                    } else {
                        "running"
                    };
                }
                fs::write(stall, b"")?;
                // Omit this reply until the client's RPC budget expires and
                // the stream closes. The next connection can query status.
                io::copy(&mut io, &mut io::sink())?;
                return Ok(false);
            }
            let reply = match command {
                "qmp_capabilities" => {
                    negotiated = true;
                    json!({})
                }
                "query-status" if mode == "hang" && dir.join("hang-now").exists() => {
                    io.get_mut().write_all(b"{\"return\":")?;
                    thread::sleep(limit.saturating_duration_since(Instant::now()));
                    return Ok(true);
                }
                "query-status" if dir.join("fixture-fault").exists() => match mode {
                    "oversize" => {
                        io.get_mut().write_all(&vec![b'x'; 65_537])?;
                        return Ok(false);
                    }
                    "event-flood" => {
                        while Instant::now() < limit {
                            writeln!(io.get_mut(), "{{\"event\":\"FIXTURE_EVENT\"}}")?;
                        }
                        return Ok(false);
                    }
                    "eof" => {
                        io.get_mut().write_all(b"{\"return\":")?;
                        return Ok(false);
                    }
                    "suspended" => json!({"running": false, "status": "suspended"}),
                    _ => unreachable!(),
                },
                "query-status" => {
                    if continued {
                        match mode {
                            // Exceeds the 125 ms discovery budget, but fits the startup window.
                            "slow-continue-readback" => thread::sleep(Duration::from_millis(250)),
                            "lost-continue-readback" => return Ok(false),
                            "hung-continue-readback" => {
                                // Keep this connection open without replying. The
                                // listener can still accept a separate stop client.
                                let mut stalled = io.get_mut().try_clone()?;
                                stalled.set_read_timeout(None)?;
                                fs::write(dir.join("fixture-continue-readback"), b"")?;
                                thread::spawn(move || {
                                    let _ = stalled.read(&mut [0]);
                                });
                                return Ok(false);
                            }
                            _ => {}
                        }
                        continued = false;
                    }
                    json!({"running": *state == "running", "status": *state})
                }
                "cont" => {
                    File::options()
                        .create(true)
                        .append(true)
                        .open(dir.join("fixture-continue-requests"))?
                        .write_all(b"c")?;
                    if mode == "lost-continue-reply" {
                        return Ok(false);
                    }
                    *state = "running";
                    continued = true;
                    json!({})
                }
                "stop" => {
                    *state = "paused";
                    json!({})
                }
                "system_powerdown" => json!({}),
                "quit" if matches!(mode, "ignore-quit" | "ignore-term") => json!({}),
                "quit" => return Ok(true),
                _ => panic!("unexpected fixture command"),
            };
            writeln!(
                io.get_mut(),
                "{}",
                json!({"event": "FIXTURE_EVENT", "data": {}})
            )?;
            writeln!(
                io.get_mut(),
                "{}",
                json!({"return": reply, "id": message["id"]})
            )?;
        }
        Ok(false)
    }

    const CASES: &[(&str, fn())] = &[
        ("driver conformance", || {
            driver_conformance(&FixtureState::new())
        }),
        (
            "start retries unconfirmed QMP transition",
            start_retries_unconfirmed_qmp_transition,
        ),
        ("stop escalation", force_cases),
        ("script refusal", rejects_script_executable),
        ("owned process identity", wrong_process_token),
        ("launcher death", parent_death),
        ("independent deadline", daemon_deadline),
        ("held instance lock", proof_without_owner_lock),
        ("bounded caller stop with stalled proof", stalled_proof),
        ("watchdog with stalled proof", watchdog_stalled_proof),
        ("interrupted stop proof persistence", lost_halt_proof),
        ("process group cleanup", descendants),
        ("base validation on launch", validates_base_again),
        (
            "verified descriptor after pathname swap",
            descriptor_survives_path_swap,
        ),
        ("start during the launch lock", start_waits_for_launch_lock),
        (
            "neighbour lock after the launch handover",
            neighbour_lock_after_handover,
        ),
        (
            "permanent lock error after the launch handover",
            permanent_lock_error_after_handover,
        ),
        (
            "startup window ends during the lock wait",
            window_ends_during_lock_wait,
        ),
        (
            "startup window ends during the launch result",
            window_ends_during_launch_result,
        ),
        ("start after a replacement launch", start_after_replacement),
        (
            "start requires a running launch",
            start_needs_running_launch,
        ),
        (
            "start confirms continue within the startup window",
            start_confirms_continue_within_startup_window,
        ),
        (
            "start does not resubmit ambiguous continue",
            does_not_resubmit_ambiguous_continue,
        ),
        (
            "hung start readback expires at the startup deadline",
            hung_readback_expires_at_startup_deadline,
        ),
        (
            "force-stop during start readback",
            force_stop_during_start_readback,
        ),
        (
            "start rejects readback after concurrent stop",
            rejects_readback_after_concurrent_stop,
        ),
        (
            "adoption cannot continue after the startup deadline",
            adoption_cannot_continue_after_startup_deadline,
        ),
        (
            "adopts an established run with busy QMP",
            adopts_established_run_with_busy_qmp,
        ),
        (
            "no exec authorization after the startup window",
            no_authorization_after_window,
        ),
        (
            "no workload exec after the startup window",
            no_exec_after_window,
        ),
        (
            "late deadline stop keeps newer records",
            late_deadline_stop_keeps_newer_records,
        ),
        ("digest cache across reopen", does_not_rehash_unchanged_base),
        ("observation during hashing", observe_during_hash),
        (
            "PID namespace mismatch",
            a_different_pid_namespace_is_unknown,
        ),
        ("durable startup failures", reports_startup_errors),
        ("inherited FD cleanup", closes_inherited_fd),
        (
            "invalid cgroup configuration",
            cgroup_config_requires_cgroupfs,
        ),
        (
            "Windows no install completion after exit acknowledgement",
            windows_exit_ack_is_not_install_halt,
        ),
        (
            "start unknown when paused after an uncertain cont",
            start_unknown_when_paused_after_uncertain_cont,
        ),
        ("Windows TPM state identity", windows_tpm_state_identity),
        (
            "Windows verified media survives pathname replacement",
            windows_media_swap_after_verification,
        ),
        ("Windows stage substitution is refused", || {
            exercise_windows_directory_substitution(false)
        }),
        ("Windows reap substitution is refused", || {
            exercise_windows_directory_substitution(true)
        }),
        ("Windows install phases and persistence", windows_lifecycle),
        ("Windows completion recovers after a crash", || {
            windows_completion_recovery(true)
        }),
        (
            "Windows completion recovers after an owner write failure",
            || windows_completion_recovery(false),
        ),
        (
            "Windows host refusal and verified media handoff",
            windows_media_and_host_refusals,
        ),
        ("Windows QEMU, TPM and watchdog loss", windows_process_death),
        (
            "Windows deadline after launcher loss",
            windows_daemon_deadline,
        ),
        ("Windows launch journal recovery", windows_journal_cuts),
        (
            "Windows directory transaction recovery",
            windows_directory_recovery,
        ),
        (
            "Windows real swtpm when available",
            windows_real_tpm_when_available,
        ),
        ("QMP transport faults and S3", qmp_faults),
    ];

    pub fn main() {
        let arguments: Vec<_> = std::env::args_os().skip(1).collect();
        if let Some(result) = run_helper(&arguments) {
            std::process::exit(i32::from(result.is_err()));
        }
        match arguments.first().and_then(|arg| arg.to_str()) {
            Some("--list") => {
                for (name, _) in CASES {
                    println!("{name}: test");
                }
            }
            Some("--case") => {
                let name = arguments[1].to_str().unwrap();
                let (_, run) = CASES
                    .iter()
                    .find(|(candidate, _)| candidate == &name)
                    .unwrap();
                eprintln!("Linux VM fixture {name}");
                run();
            }
            Some("create") => image(&arguments),
            Some("socket") => std::process::exit(i32::from(swtpm(&arguments).is_err())),
            Some("-nodefaults") => std::process::exit(i32::from(qemu(&arguments).is_err())),
            Some("fixture-daemon") => daemon(&arguments[1..]),
            Some("fixture-windows-directory") => windows_directory_child(&arguments[1..]),
            Some("fixture-windows-completion") => windows_completion_child(&arguments[1..]),
            Some("fixture-descendant") => thread::sleep(Duration::from_secs(20)),
            _ if arguments.iter().any(|arg| arg == "--ignored") => {}
            _ => {
                for (name, run) in CASES {
                    eprintln!("Linux VM fixture {name}");
                    run();
                }
                println!("Linux VM lifecycle fixtures passed");
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}
