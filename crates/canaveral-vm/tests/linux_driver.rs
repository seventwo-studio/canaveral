#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
mod linux {
    use canaveral_vm::{
        qemu::{run_helper, Config, QemuDriver, StartStep},
        testing::{driver_conformance, Fixture, LaunchCut, RecoveryCut, StopCut},
        Architecture, Boot, BootDisk, Driver, DriverError, ErrorCode, InstanceHandle, Limits,
        Network, RunRef, StopOutcome, SupervisorToken, VmSpec, VmState,
    };
    use rustix::process::{pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::{
        ffi::OsString,
        fs::{self, File},
        io::{self, BufRead, BufReader, Read, Write},
        os::unix::{
            fs::{OpenOptionsExt, PermissionsExt},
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

    fn state(driver: &QemuDriver, handle: &InstanceHandle) -> canaveral_vm::Result<VmState> {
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
        let fixture = FixtureState::new();
        let (handle, dir) = fixture.prepare("");
        let child = Command::new(std::env::current_exe().unwrap())
            .arg("fixture-daemon")
            .arg(fixture.root())
            .arg(fixture.install.to_string())
            .arg(handle.id.to_string())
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
        let driver = fixture.driver();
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

    fn daemon(arguments: &[OsString]) {
        let install = arguments[1].to_str().unwrap().parse().unwrap();
        let driver = QemuDriver::new(config(PathBuf::from(&arguments[0]), install))
            .unwrap()
            .with_test_emulation();
        let dir = driver.instance_directory(arguments[2].to_str().unwrap().parse().unwrap());
        let value: Value =
            serde_json::from_slice(&fs::read(dir.join("owner.json")).unwrap()).unwrap();
        let handle = serde_json::from_value(value["handle"].clone()).unwrap();
        let run = driver.start_paused(&handle).unwrap();
        assert_eq!(state(&driver, &handle), Ok(VmState::Paused));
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
        let path = arguments[pos + 1]
            .to_str()
            .unwrap()
            .strip_prefix("unix:")
            .unwrap()
            .strip_suffix(",server=on,wait=off")
            .unwrap();
        let path = Path::new(path);
        let dir = path.parent().unwrap();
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
        let mut negotiated = false;
        let mut continued = false;
        while io.read_line(&mut line)? != 0 {
            let message: Value = serde_json::from_str(&line)?;
            line.clear();
            let command = message["execute"].as_str().unwrap();
            assert!(negotiated || command == "qmp_capabilities");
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
            Some("create") => image(&arguments),
            Some("-nodefaults") => std::process::exit(i32::from(qemu(&arguments).is_err())),
            Some("fixture-daemon") => daemon(&arguments[1..]),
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
