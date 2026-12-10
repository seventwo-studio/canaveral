#![cfg(feature = "testing")]

use canaveral_vm::{
    apple::{AppleDriver, Backend, Channel, Recovery},
    apple_protocol::{self, Frame, Reply, Request},
    testing::{driver_conformance, Fixture, LaunchCut, RecoveryCut, StopCut},
    Architecture, Boot, BootDisk, ContinuousInstant, Driver, DriverError, ErrorCode,
    InstanceHandle, Limits, Network, Observation, Probe, Result, RunRef, StopOutcome, VmSpec,
    VmState,
};
use std::{
    collections::HashMap,
    fs, io,
    path::Path,
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    Hang,
    IgnoreStop,
    GarbleStop,
    WrongStopId,
    StaleGeneration,
    Garble,
    /// Another controller attached: every request but hello is refused.
    Revoked,
}

struct Guest {
    run: RunRef,
    state: VmState,
    exited: bool,
    launch_cut: Option<LaunchCut>,
    stop_cut: Option<StopCut>,
    fault: Option<Fault>,
    supervised: bool,
    started: bool,
    epoch: Option<u64>,
    configure_gate: Option<ConfigureGate>,
}

struct ConfigureGate {
    entered: mpsc::SyncSender<()>,
    resume: mpsc::Receiver<()>,
}

#[derive(Clone)]
struct FakeChannel(Arc<Mutex<Guest>>);

impl Channel for FakeChannel {
    fn exchange(&mut self, frame: Frame<Request>, _: Duration) -> io::Result<Frame<Reply>> {
        let mut bytes = Vec::new();
        apple_protocol::write(&mut bytes, &frame)?;
        let frame = apple_protocol::read::<_, Request>(&bytes[..])?;
        let guest = &mut *self.0.lock().unwrap();
        let reply = match frame.message {
            Request::Hello { versions } if versions.contains(&1) => Reply::Hello { version: 1 },
            _ if guest.fault == Some(Fault::Revoked) => {
                Reply::Error(DriverError::Refused(ErrorCode::InstanceNotOwned))
            }
            Request::Configure {
                run, supervised, ..
            } if run == guest.run => {
                if let Some(gate) = guest.configure_gate.take() {
                    gate.entered.send(()).unwrap();
                    gate.resume.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                guest.supervised = supervised;
                guest.state = VmState::Paused;
                Reply::Ack
            }
            Request::Start { run } if run == guest.run && guest.started => Reply::Ack,
            Request::Start { run } | Request::Resume { run } if run == guest.run => {
                if guest.supervised && guest.epoch.is_none() {
                    Reply::Error(DriverError::Refused(ErrorCode::DeadlineRequired))
                } else {
                    guest.state = VmState::Running;
                    guest.started = true;
                    if guest.launch_cut.take() == Some(LaunchCut::AfterExecutionBeforeAck) {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    Reply::Ack
                }
            }
            Request::Pause { run } if run == guest.run => {
                guest.state = VmState::Paused;
                Reply::Ack
            }
            Request::Arm { run, epoch, .. } if run == guest.run => {
                if guest.epoch.is_some_and(|highest| epoch < highest) {
                    Reply::Error(DriverError::Refused(ErrorCode::DeadlineEpochStale))
                } else {
                    guest.epoch = Some(epoch);
                    Reply::Ack
                }
            }
            Request::Stop { run } if run == guest.run => {
                if guest.fault == Some(Fault::GarbleStop) {
                    return apple_protocol::read(&b"bad!"[..]);
                }
                if guest.fault == Some(Fault::WrongStopId) {
                    return Ok(Frame {
                        id: frame.id ^ 1,
                        session: None,
                        message: Reply::Stopped {
                            generation: run.generation,
                            outcome: StopOutcome::Stopped,
                        },
                    });
                }
                if guest.fault == Some(Fault::IgnoreStop) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                guest.exited = true;
                guest.state = VmState::Stopped;
                let outcome = match guest.stop_cut {
                    None => StopOutcome::Stopped,
                    Some(StopCut::LoseHaltProof) => StopOutcome::ExitedUnverified,
                    Some(StopCut::ObscureExit) => StopOutcome::Unknown,
                };
                Reply::Stopped {
                    generation: run.generation,
                    outcome,
                }
            }
            Request::Observe { run } if run == guest.run => {
                if matches!(guest.fault, Some(Fault::Hang))
                    || guest.stop_cut == Some(StopCut::ObscureExit)
                {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                if guest.fault == Some(Fault::Garble) {
                    return apple_protocol::read(&b"bad!"[..]);
                }
                let generation = if guest.fault == Some(Fault::StaleGeneration) {
                    Uuid::nil()
                } else {
                    run.generation
                };
                Reply::Observed(Observation::new(guest.state, Some(generation)))
            }
            _ => Reply::Error(DriverError::Refused(ErrorCode::StaleRun)),
        };
        let mut bytes = Vec::new();
        apple_protocol::write(
            &mut bytes,
            &Frame {
                id: frame.id,
                session: None,
                message: reply,
            },
        )?;
        apple_protocol::read(&bytes[..])
    }

    fn reaped(&mut self) -> io::Result<bool> {
        let guest = self.0.lock().unwrap();
        Ok(guest.exited && guest.stop_cut != Some(StopCut::ObscureExit))
    }
}

#[derive(Clone, Default)]
struct FakeBackend {
    live: Arc<Mutex<HashMap<Uuid, FakeChannel>>>,
    cut: Arc<Mutex<Option<LaunchCut>>>,
    configure_gate: Arc<Mutex<Option<ConfigureGate>>>,
    helper_exit_unknown: bool,
    /// Refuse the next launch with this error before any helper exists.
    refuse_launch: Arc<Mutex<Option<DriverError>>>,
}

impl Backend for FakeBackend {
    fn helper_exit_proves_containment(&self) -> bool {
        !self.helper_exit_unknown
    }
    fn probe(&self) -> Result<Probe> {
        Ok(Probe {
            architectures: vec![Architecture::Aarch64],
            accelerator_present: true,
            limits: Limits {
                vcpus: 8,
                memory_mib: 2048,
            },
            supervised_deadlines: true,
            driver_version: "fixture".into(),
        })
    }

    fn now(&self) -> Result<ContinuousInstant> {
        Ok(ContinuousInstant::from_elapsed(Duration::from_secs(5)))
    }

    fn launch(&self, run: &RunRef, _: &Path) -> Result<Box<dyn Channel>> {
        if let Some(error) = self.refuse_launch.lock().unwrap().take() {
            return Err(error);
        }
        let cut = self.cut.lock().unwrap().take();
        let guest = Guest {
            run: run.clone(),
            state: VmState::LaunchUnknown,
            exited: cut == Some(LaunchCut::AfterIdentityBeforeExec),
            launch_cut: cut,
            stop_cut: None,
            fault: None,
            supervised: false,
            started: false,
            epoch: None,
            configure_gate: self.configure_gate.lock().unwrap().take(),
        };
        let channel = FakeChannel(Arc::new(Mutex::new(guest)));
        self.live
            .lock()
            .unwrap()
            .insert(run.generation, channel.clone());
        match cut {
            Some(
                LaunchCut::AfterIntent
                | LaunchCut::AfterSpawnBeforeProcessRecord
                | LaunchCut::AfterIdentityBeforeExec,
            ) => Err(DriverError::OutcomeUnknown(ErrorCode::InterruptedLaunch)),
            _ => Ok(Box::new(channel)),
        }
    }

    fn recover(&self, run: &RunRef, _: &Path) -> Result<Recovery> {
        let live = self.live.lock().unwrap();
        Ok(match live.get(&run.generation).cloned() {
            Some(channel) => Recovery::Connected(Box::new(channel)),
            None => Recovery::Unknown,
        })
    }
}

struct TestFixture {
    root: tempfile::TempDir,
    installation: Uuid,
    backend: FakeBackend,
}

impl TestFixture {
    fn new() -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix("apple-fixture-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        Self {
            root: builder.tempdir().unwrap(),
            installation: Uuid::new_v4(),
            backend: FakeBackend::default(),
        }
    }

    fn channel(&self, run: &RunRef) -> FakeChannel {
        self.backend.live.lock().unwrap()[&run.generation].clone()
    }
}

impl Fixture for TestFixture {
    type Driver = AppleDriver<FakeBackend>;
    fn reopen(&self) -> Self::Driver {
        AppleDriver::new(
            self.root.path().to_owned(),
            self.installation,
            self.backend.clone(),
        )
        .unwrap()
    }
    fn foreign(&self) -> Self::Driver {
        AppleDriver::new(
            self.root.path().to_owned(),
            Uuid::new_v4(),
            self.backend.clone(),
        )
        .unwrap()
    }
    fn spec(&self, _: Uuid) -> VmSpec {
        VmSpec {
            architecture: Architecture::Aarch64,
            vcpus: 1,
            memory_mib: 128,
            disk: BootDisk {
                base: self.root.path().join("base.raw"),
                sha256: [0; 32],
            },
            boot: Boot::Efi,
            network: Network::None,
            serial_log: true,
            agent_channel: true,
        }
    }
    fn interrupt_launch(&self, cut: LaunchCut) {
        *self.backend.cut.lock().unwrap() = Some(cut);
    }

    fn interrupt_recovery(&self, instance: &InstanceHandle, cut: RecoveryCut) {
        let run_file = self
            .root
            .path()
            .join(instance.id.to_string())
            .join("run.json");
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(run_file).unwrap()).unwrap();
        let run: RunRef = serde_json::from_value(value["reference"].clone()).unwrap();
        let channel = self.channel(&run);
        let mut guest = channel.0.lock().unwrap();
        match cut {
            RecoveryCut::GuestExit => guest.exited = true,
            _ => guest.state = VmState::Stopped,
        }
    }

    fn set_stop_cut(&self, run: &RunRef, cut: Option<StopCut>) {
        self.channel(run).0.lock().unwrap().stop_cut = cut;
    }
    fn check_start_of_paused_run(&self, run: &RunRef) {
        assert!(matches!(
            self.reopen().start(&run.instance),
            Err(DriverError::OutcomeUnknown(_))
        ));
    }

    fn process_has_exited(&self, run: &RunRef) -> bool {
        self.channel(run).0.lock().unwrap().exited
    }
}

#[test]
fn apple_driver_conforms() {
    driver_conformance(&TestFixture::new());
}

#[test]
fn configuring_one_instance_does_not_block_observe_or_stop_of_another() {
    let fixture = TestFixture::new();
    let driver = fixture.reopen();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let first = driver
        .prepare(first, &fixture.spec(first))
        .unwrap()
        .instance;
    let second = driver
        .prepare(second, &fixture.spec(second))
        .unwrap()
        .instance;
    let running = driver.start(&second).unwrap();
    let (entered, waiting) = mpsc::sync_channel(0);
    let (resume, parked) = mpsc::channel();
    *fixture.backend.configure_gate.lock().unwrap() = Some(ConfigureGate {
        entered,
        resume: parked,
    });
    let peer = driver.clone();
    let start = std::thread::spawn(move || peer.start(&first));
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    let observation = driver.observe(&second);
    let stop = driver.force_stop(&running);
    resume.send(()).unwrap();
    start.join().unwrap().unwrap();
    assert_eq!(observation.unwrap().state, VmState::Running);
    assert_eq!(stop, Ok(StopOutcome::Stopped));
}

#[test]
fn helper_exit_cannot_authorize_stop_acknowledgement_or_destroy() {
    let mut fixture = TestFixture::new();
    fixture.backend.helper_exit_unknown = true;
    let driver = fixture.reopen();
    let id = Uuid::new_v4();
    let instance = driver.prepare(id, &fixture.spec(id)).unwrap().instance;
    let run = driver.start(&instance).unwrap();
    fixture.channel(&run).0.lock().unwrap().fault = Some(Fault::IgnoreStop);
    assert_eq!(
        driver.force_stop(&run),
        Err(DriverError::OutcomeUnknown(
            ErrorCode::CannotVerifyWorkloadStop
        ))
    );
    assert!(!fixture.process_has_exited(&run));
    fixture.channel(&run).0.lock().unwrap().exited = true;
    let unknown = DriverError::OutcomeUnknown(ErrorCode::RunContainmentUnverified);
    assert_eq!(driver.force_stop(&run), Err(unknown));
    let successor = fixture.reopen();
    assert_eq!(successor.observe(&instance), Err(unknown));
    assert_eq!(successor.acknowledge_exit(&run), Err(unknown));
    assert_eq!(successor.destroy(&instance), Err(unknown));
    let file = fixture.root.path().join(id.to_string()).join("run.json");
    let mut legacy: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    legacy["state"] = serde_json::json!(VmState::Stopped);
    legacy
        .as_object_mut()
        .unwrap()
        .remove("framework_stop_confirmed");
    fs::write(file, serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert_eq!(successor.force_stop(&run), Err(unknown));
    assert_eq!(successor.destroy(&instance), Err(unknown));
}

#[test]
fn launch_refused_before_any_helper_permits_retry_and_destroy() {
    let mut fixture = TestFixture::new();
    // Like Virtualization: helper exit never proves containment.
    fixture.backend.helper_exit_unknown = true;
    let driver = fixture.reopen();
    let id = Uuid::new_v4();
    let instance = driver.prepare(id, &fixture.spec(id)).unwrap().instance;
    let refused = DriverError::Failed(ErrorCode::CannotLaunchWatchdog);
    *fixture.backend.refuse_launch.lock().unwrap() = Some(refused);
    assert_eq!(driver.start(&instance), Err(refused));
    let successor = fixture.reopen();
    assert_eq!(
        successor.observe(&instance).unwrap().state,
        VmState::Stopped
    );
    // A retry reaches the backend again instead of reporting uncertainty.
    *fixture.backend.refuse_launch.lock().unwrap() = Some(refused);
    assert_eq!(successor.start_paused(&instance), Err(refused));
    let run = successor.start(&instance).unwrap();
    assert_eq!(successor.force_stop(&run), Ok(StopOutcome::Stopped));
    *fixture.backend.refuse_launch.lock().unwrap() = Some(refused);
    assert_eq!(successor.start(&instance), Err(refused));
    successor.destroy(&instance).unwrap();

    // A launch that may have started a helper stays uncertain.
    let id = Uuid::new_v4();
    let instance = driver.prepare(id, &fixture.spec(id)).unwrap().instance;
    let interrupted = DriverError::OutcomeUnknown(ErrorCode::InterruptedLaunch);
    *fixture.backend.refuse_launch.lock().unwrap() = Some(interrupted);
    assert_eq!(driver.start(&instance), Err(interrupted));
    let unknown = DriverError::OutcomeUnknown(ErrorCode::CannotObserveHypervisorState);
    assert_eq!(successor.observe(&instance), Err(unknown));
    assert_eq!(successor.start(&instance), Err(unknown));
    assert_eq!(successor.destroy(&instance), Err(unknown));
}

#[test]
fn faults_cannot_confirm_a_running_or_stale_guest_stopped() {
    for fault in [
        Fault::Hang,
        Fault::Garble,
        Fault::StaleGeneration,
        Fault::IgnoreStop,
    ] {
        let fixture = TestFixture::new();
        let id = Uuid::new_v4();
        let driver = fixture.reopen();
        let prepared = driver.prepare(id, &fixture.spec(id)).unwrap();
        let run = driver.start(&prepared.instance).unwrap();
        fixture.channel(&run).0.lock().unwrap().fault = Some(fault);
        if fault == Fault::IgnoreStop {
            assert!(matches!(
                driver.force_stop(&run),
                Err(DriverError::OutcomeUnknown(_))
            ));
            assert!(!fixture.process_has_exited(&run));
        } else {
            assert!(matches!(
                fixture.reopen().observe(&prepared.instance),
                Err(DriverError::OutcomeUnknown(_))
            ));
            assert!(!fixture.process_has_exited(&run));
        }
    }
}

/// A controller whose session was revoked no longer owns the run. Stop,
/// pause, observe and destroy are refused as not owned without signalling
/// the helper or recording anything. A stop without a reply stays uncertain.
#[test]
fn a_channel_without_control_never_signals_the_helper() {
    let fixture = TestFixture::new();
    let id = Uuid::new_v4();
    let driver = fixture.reopen();
    let instance = driver.prepare(id, &fixture.spec(id)).unwrap().instance;
    let run = driver.start(&instance).unwrap();
    let run_file = fixture.root.path().join(id.to_string()).join("run.json");
    let recorded = fs::read(&run_file).unwrap();
    let not_owned = DriverError::Refused(ErrorCode::InstanceNotOwned);

    fixture.channel(&run).0.lock().unwrap().fault = Some(Fault::Revoked);
    assert_eq!(driver.force_stop(&run), Err(not_owned));
    assert_eq!(driver.pause(&run), Err(not_owned));
    assert_eq!(driver.resume(&run), Err(not_owned));
    assert_eq!(driver.observe(&instance), Err(not_owned));
    assert_eq!(driver.destroy(&instance), Err(not_owned));
    assert!(!fixture.process_has_exited(&run));
    assert_eq!(fs::read(&run_file).unwrap(), recorded);
    assert!(fixture.root.path().join(id.to_string()).is_dir());

    for fault in [Fault::IgnoreStop, Fault::GarbleStop, Fault::WrongStopId] {
        fixture.channel(&run).0.lock().unwrap().fault = Some(fault);
        assert_eq!(
            driver.force_stop(&run),
            Err(DriverError::OutcomeUnknown(
                ErrorCode::CannotVerifyWorkloadStop
            ))
        );
        assert!(!fixture.process_has_exited(&run));
        assert_eq!(fs::read(&run_file).unwrap(), recorded);
    }
}

#[test]
fn parent_loss_recovery_follows_the_helpers_proof() {
    for survived in [false, true] {
        let fixture = TestFixture::new();
        let id = Uuid::new_v4();
        let parent = fixture.reopen();
        let prepared = parent.prepare(id, &fixture.spec(id)).unwrap();
        let run = parent.start(&prepared.instance).unwrap();
        let channel = fixture.channel(&run);
        {
            let mut guest = channel.0.lock().unwrap();
            guest.exited = !survived;
            guest.state = if survived {
                VmState::Paused
            } else {
                VmState::Stopped
            };
        }
        drop(parent);
        let successor = fixture.reopen();
        let expected = if survived {
            VmState::Paused
        } else {
            VmState::ExitedUnverified
        };
        assert_eq!(
            successor.observe(&prepared.instance).unwrap().state,
            expected
        );
        if survived {
            successor.resume(&run).unwrap();
            assert_eq!(
                successor.observe(&prepared.instance).unwrap().state,
                VmState::Running
            );
        }
    }
}

#[test]
fn destroy_reclaims_lock_and_old_handle_cannot_touch_recreated_instance() {
    let fixture = TestFixture::new();
    let driver = fixture.reopen();
    let id = Uuid::new_v4();
    let spec = fixture.spec(id);
    let mut previous = None;
    for _ in 0..8 {
        let instance = driver.prepare(id, &spec).unwrap().instance;
        assert_eq!(driver.observe(&instance).unwrap().state, VmState::Stopped);
        if let Some(old) = previous.as_ref() {
            assert_eq!(
                driver.destroy(old),
                Err(DriverError::Refused(ErrorCode::InstanceNotOwned))
            );
        }
        driver.destroy(&instance).unwrap();
        let remaining: Vec<_> = fs::read_dir(fixture.root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(remaining, [".instance-namespace.lock"]);
        previous = Some(instance);
    }
}

#[test]
fn held_instance_lock_reports_uncertainty() {
    let fixture = TestFixture::new();
    let driver = fixture.reopen();
    let id = Uuid::new_v4();
    let instance = driver.prepare(id, &fixture.spec(id)).unwrap().instance;
    driver.observe(&instance).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(
            fixture
                .root
                .path()
                .join(id.to_string())
                .join("instance.lock"),
        )
        .unwrap();
    lock.lock().unwrap();
    assert_eq!(
        fixture.reopen().observe(&instance),
        Err(DriverError::OutcomeUnknown(
            ErrorCode::InstanceLockUnavailable
        ))
    );
    drop(lock);
    assert_eq!(driver.observe(&instance).unwrap().state, VmState::Stopped);
}

#[test]
fn prepare_refuses_unsupported_boot_specs_and_conflicting_owners() {
    let fixture = TestFixture::new();
    let driver = fixture.reopen();
    let id = Uuid::new_v4();
    let mut spec = fixture.spec(id);
    spec.boot = Boot::MacOs;
    assert_eq!(
        driver.prepare(id, &spec),
        Err(DriverError::Refused(ErrorCode::UnsupportedBoot))
    );
    spec.boot = Boot::Efi;
    spec.vcpus = 0;
    assert_eq!(
        driver.prepare(id, &spec),
        Err(DriverError::Refused(ErrorCode::UnsupportedOrInvalidVmSpec))
    );
    spec.vcpus = 1;
    driver.prepare(id, &spec).unwrap();
    assert_eq!(
        fixture.foreign().prepare(id, &spec),
        Err(DriverError::Refused(
            ErrorCode::InstanceOwnershipOrSpecDiffers
        ))
    );
}

#[test]
fn start_requires_a_running_guest_after_ack() {
    let fixture = TestFixture::new();
    let driver = fixture.reopen();
    let id = Uuid::new_v4();
    let instance = driver.prepare(id, &fixture.spec(id)).unwrap().instance;
    let run = driver.start(&instance).unwrap();
    driver.pause(&run).unwrap();
    // An older helper could acknowledge Start while leaving the guest paused.
    assert!(matches!(
        driver.start(&instance),
        Err(DriverError::OutcomeUnknown(_))
    ));
    assert_eq!(driver.observe(&instance).unwrap().state, VmState::Paused);
    driver.resume(&run).unwrap();
    assert_eq!(driver.start(&instance).unwrap(), run);
}
