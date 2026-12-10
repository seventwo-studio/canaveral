#![cfg(feature = "testing")]

use canaveral_vm::{
    apple::{AppleDriver, Backend, Channel, Recovery},
    apple_protocol::{self, Frame, Reply, Request},
    testing::{driver_conformance, verify_supervisor, Fixture, LaunchCut, RecoveryCut, StopCut},
    Architecture, Boot, BootDisk, ContinuousInstant, Driver, DriverError, ErrorCode,
    InstanceHandle, Limits, Network, Observation, Probe, Result, RunRef, StopOutcome,
    SupervisorToken, VmSpec, VmState,
};
use sha2::{Digest, Sha256};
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
    StaleGeneration,
    Garble,
    ProofThenDisconnect(bool),
    LateMacStopProof,
}

struct Guest {
    protocol_version: u16,
    supervisor_verifier: Option<[u8; 32]>,
    detached: bool,
    attach_attempts: usize,
    run: RunRef,
    state: VmState,
    exited: bool,
    launch_cut: Option<LaunchCut>,
    stop_cut: Option<StopCut>,
    proof: Option<Uuid>,
    proof_checks_remaining: Option<usize>,
    fault: Option<Fault>,
    supervised: bool,
    started: bool,
    epoch: Option<u64>,
    configure_gate: Option<ConfigureGate>,
    requires_install: bool,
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
        let auth = match &frame.message {
            Request::Configure {
                supervisor_verifier,
                ..
            } => verify_supervisor(*supervisor_verifier, frame.owner),
            Request::Attach { .. } => {
                guest.attach_attempts += 1;
                verify_supervisor(guest.supervisor_verifier, frame.owner)
            }
            Request::Arm { .. }
            | Request::Start { .. }
            | Request::Install { .. }
            | Request::Pause { .. }
            | Request::Resume { .. }
            | Request::Stop { .. } => verify_supervisor(guest.supervisor_verifier, frame.owner),
            _ => Ok(()),
        };
        if auth.is_ok()
            && matches!(
                frame.message,
                Request::Stop { .. } | Request::Observe { .. }
            )
        {
            if let Some(Fault::ProofThenDisconnect(matches)) = guest.fault {
                guest.proof = Some(if matches {
                    guest.run.generation
                } else {
                    Uuid::nil()
                });
                guest.exited = true;
                return Err(io::ErrorKind::BrokenPipe.into());
            }
        }
        let reply = if let Err(error) = auth {
            Reply::Error(error)
        } else {
            match frame.message {
                Request::Hello { versions } if versions.contains(&guest.protocol_version) => {
                    Reply::Hello {
                        version: guest.protocol_version,
                    }
                }
                Request::Configure {
                    run,
                    supervised,
                    supervisor_verifier,
                    spec,
                } if run == guest.run => {
                    guest.supervisor_verifier = supervisor_verifier;
                    guest.requires_install = spec.boot.is_macos();
                    if let Some(gate) = guest.configure_gate.take() {
                        gate.entered.send(()).unwrap();
                        gate.resume.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                    guest.supervised = supervised;
                    guest.state = VmState::Paused;
                    Reply::Ack
                }
                Request::Attach { run, .. } if run == guest.run && guest.detached => {
                    guest.detached = false;
                    Reply::Ack
                }
                Request::Start { run } if run == guest.run && guest.started => Reply::Ack,
                Request::Start { run } | Request::Resume { run } if run == guest.run => {
                    if guest.supervised && guest.epoch.is_none() {
                        Reply::Error(DriverError::Refused(ErrorCode::DeadlineRequired))
                    } else if guest.requires_install {
                        Reply::Error(DriverError::Refused(ErrorCode::MacOsInstallRequired))
                    } else {
                        guest.state = VmState::Running;
                        guest.started = true;
                        if guest.launch_cut.take() == Some(LaunchCut::AfterExecutionBeforeAck) {
                            return Err(io::ErrorKind::TimedOut.into());
                        }
                        Reply::Ack
                    }
                }
                Request::Install { run } if run == guest.run => {
                    if guest.epoch.is_none() {
                        Reply::Error(DriverError::Refused(ErrorCode::DeadlineRequired))
                    } else {
                        guest.state = VmState::Installing;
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
                    if guest.fault == Some(Fault::LateMacStopProof) {
                        guest.proof_checks_remaining = Some(3);
                        return Ok(Frame {
                            id: frame.id,
                            owner: None,
                            message: Reply::Error(DriverError::OutcomeUnknown(
                                ErrorCode::CannotVerifyWorkloadStop,
                            )),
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
            }
        };
        let mut bytes = Vec::new();
        apple_protocol::write(
            &mut bytes,
            &Frame {
                id: frame.id,
                owner: None,
                message: reply,
            },
        )?;
        apple_protocol::read(&bytes[..])
    }

    fn reaped(&mut self) -> io::Result<bool> {
        let guest = self.0.lock().unwrap();
        Ok(guest.exited && guest.stop_cut != Some(StopCut::ObscureExit))
    }

    fn terminate(&mut self, _: Duration) -> io::Result<bool> {
        let mut guest = self.0.lock().unwrap();
        if guest.stop_cut == Some(StopCut::ObscureExit) {
            return Ok(false);
        }
        guest.exited = true;
        Ok(true)
    }
}

#[derive(Clone, Default)]
struct FakeBackend {
    live: Arc<Mutex<HashMap<Uuid, FakeChannel>>>,
    cut: Arc<Mutex<Option<LaunchCut>>>,
    configure_gate: Arc<Mutex<Option<ConfigureGate>>>,
    helper_exit_unknown: bool,
    legacy_protocol: bool,
    mac_preflights: Arc<Mutex<usize>>,
    reject_restore: bool,
}

impl Backend for FakeBackend {
    fn validate_macos_restore(&self, _: &VmSpec) -> Result<()> {
        *self.mac_preflights.lock().unwrap() += 1;
        if self.reject_restore {
            Err(DriverError::Refused(ErrorCode::MacOsRestoreUnsupported))
        } else {
            Ok(())
        }
    }
    fn helper_exit_proves_containment(&self) -> bool {
        !self.helper_exit_unknown
    }
    fn stopped_proof(&self, run: &RunRef, _: &Path) -> Result<bool> {
        Ok(self
            .live
            .lock()
            .unwrap()
            .get(&run.generation)
            .is_some_and(|channel| {
                let mut guest = channel.0.lock().unwrap();
                // Model a late fsync deterministically, after the old
                // implementation's immediate proof checks have passed.
                if let Some(remaining) = guest.proof_checks_remaining {
                    guest.proof_checks_remaining = remaining.checked_sub(1);
                    if remaining == 0 {
                        guest.proof = Some(run.generation);
                    }
                }
                guest.proof == Some(run.generation)
            }))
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
        let cut = self.cut.lock().unwrap().take();
        let guest = Guest {
            protocol_version: if self.legacy_protocol { 1 } else { 2 },
            supervisor_verifier: None,
            detached: false,
            attach_attempts: 0,
            run: run.clone(),
            state: VmState::LaunchUnknown,
            exited: cut == Some(LaunchCut::AfterIdentityBeforeExec),
            launch_cut: cut,
            stop_cut: None,
            proof: None,
            proof_checks_remaining: None,
            fault: None,
            supervised: false,
            started: false,
            epoch: None,
            configure_gate: self.configure_gate.lock().unwrap().take(),
            requires_install: false,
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

    fn recover(&self, run: &RunRef, _: &Path, owner: Option<SupervisorToken>) -> Result<Recovery> {
        let Some(mut channel) = self.live.lock().unwrap().get(&run.generation).cloned() else {
            return Ok(Recovery::Unknown);
        };
        let detached = channel.0.lock().unwrap().detached;
        if detached {
            let frame = Frame {
                id: 1,
                owner,
                message: Request::Attach {
                    run: run.clone(),
                    ticket: Uuid::nil(),
                    parent_pid: std::process::id(),
                },
            };
            match channel
                .exchange(frame, Duration::from_secs(2))
                .unwrap()
                .message
            {
                Reply::Ack => {}
                Reply::Error(error) => return Err(error),
                _ => return Ok(Recovery::Unknown),
            }
        }
        Ok(Recovery::Connected(Box::new(channel)))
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
            additional_devices: Vec::new(),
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
fn stop_and_observe_recheck_generation_proof_when_helper_disconnects() {
    for stopping in [false, true] {
        for matching in [false, true] {
            let mut fixture = TestFixture::new();
            fixture.backend.helper_exit_unknown = true;
            let driver = fixture.reopen();
            let id = Uuid::new_v4();
            let prepared = driver.prepare(id, &fixture.spec(id)).unwrap();
            let run = driver.start(&prepared.instance).unwrap();
            fixture.channel(&run).0.lock().unwrap().fault =
                Some(Fault::ProofThenDisconnect(matching));
            let fresh = fixture.reopen();
            let stopped = if stopping {
                fresh
                    .force_stop(&run)
                    .map(|outcome| outcome == StopOutcome::Stopped)
            } else {
                fresh
                    .observe(&run.instance)
                    .map(|observation| observation.state == VmState::Stopped)
            };
            if matching {
                assert_eq!(stopped, Ok(true));
            } else {
                assert!(matches!(stopped, Err(DriverError::OutcomeUnknown(_))));
            }
        }
    }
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
            assert_eq!(driver.force_stop(&run), Ok(StopOutcome::ExitedUnverified));
            assert!(fixture.process_has_exited(&run));
        } else {
            assert!(matches!(
                fixture.reopen().observe(&prepared.instance),
                Err(DriverError::OutcomeUnknown(_))
            ));
            assert!(!fixture.process_has_exited(&run));
        }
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
        Err(DriverError::Refused(ErrorCode::MacOsRestoreRequired))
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
fn protected_start_never_configures_a_legacy_helper() {
    let mut fixture = TestFixture::new();
    fixture.backend.legacy_protocol = true;
    let driver = fixture.reopen();
    let owner = canaveral_vm::SupervisorToken::issue();
    let scoped = driver.for_supervisor(&owner);
    let id = Uuid::new_v4();
    let instance = scoped.prepare(id, &fixture.spec(id)).unwrap().instance;
    assert_eq!(
        scoped.start_paused(&instance),
        Err(DriverError::Refused(
            ErrorCode::ProtectedHelperProtocolUnsupported
        ))
    );
    let live = fixture.backend.live.lock().unwrap();
    let guest = live.values().next().unwrap().0.lock().unwrap();
    assert_eq!(guest.state, VmState::LaunchUnknown);
    assert!(guest.supervisor_verifier.is_none());
}

#[test]
fn observing_a_detached_protected_helper_does_not_claim_it() {
    let fixture = TestFixture::new();
    let driver = fixture.reopen();
    let owner = SupervisorToken::issue();
    let unrelated = SupervisorToken::issue();
    let scoped = driver.for_supervisor(&owner);
    let id = Uuid::new_v4();
    let instance = scoped.prepare(id, &fixture.spec(id)).unwrap().instance;
    let run = scoped.start_paused(&instance).unwrap();
    let channel = fixture.channel(&run);
    channel.0.lock().unwrap().detached = true;

    let restarted = fixture.reopen();
    let unknown = Observation::new(VmState::Unknown, Some(run.generation));
    assert_eq!(restarted.observe(&instance).unwrap(), unknown);
    assert_eq!(
        restarted
            .for_supervisor(&unrelated)
            .observe(&instance)
            .unwrap(),
        unknown
    );
    assert_eq!(channel.0.lock().unwrap().attach_attempts, 0);
    for (token, code) in [
        (None, ErrorCode::SupervisorTokenRequired),
        (Some(unrelated), ErrorCode::SupervisorTokenMismatch),
    ] {
        assert!(matches!(
            fixture.backend.recover(&run, fixture.root.path(), token),
            Err(DriverError::Refused(actual)) if actual == code
        ));
        assert!(channel.0.lock().unwrap().detached);
    }

    let recovered = restarted.for_supervisor(&owner);
    assert_eq!(recovered.observe(&instance).unwrap().state, VmState::Paused);
    assert_eq!(channel.0.lock().unwrap().attach_attempts, 3);
    assert_eq!(recovered.force_stop(&run).unwrap(), StopOutcome::Stopped);
}

fn mac_spec(fixture: &TestFixture) -> VmSpec {
    let path = fixture.root.path().join("fixture.ipsw");
    fs::write(&path, b"deterministic fixture").unwrap();
    let mut spec = fixture.spec(Uuid::nil());
    spec.serial_log = false;
    spec.boot = Boot::MacOsRestore {
        restore: canaveral_vm::MacOsRestoreImage {
            staging_policy: Default::default(),
            path,
            sha256: Sha256::digest(b"deterministic fixture").into(),
        },
    };
    spec
}

#[test]
fn macos_prepare_checks_shape_digest_and_host_before_writing() {
    let mut fixture = TestFixture::new();
    fixture.backend.reject_restore = true;
    let driver = fixture.reopen();
    let token = SupervisorToken::issue();
    let scoped = driver.for_supervisor(&token);
    let id = Uuid::new_v4();
    let mut spec = mac_spec(&fixture);
    assert_eq!(
        driver.prepare(id, &spec),
        Err(DriverError::Refused(ErrorCode::SupervisorTokenRequired))
    );
    spec.architecture = Architecture::X86_64;
    assert_eq!(
        scoped.prepare(id, &spec),
        Err(DriverError::Refused(ErrorCode::WrongGuestOs))
    );
    spec.architecture = Architecture::Aarch64;
    spec.serial_log = true;
    assert_eq!(
        scoped.prepare(id, &spec),
        Err(DriverError::Refused(ErrorCode::UnsupportedOrInvalidVmSpec))
    );
    spec.serial_log = false;
    let Boot::MacOsRestore { restore } = &spec.boot else {
        unreachable!()
    };
    let path = restore.path.clone();
    fs::write(&path, b"substituted").unwrap();
    assert_eq!(
        scoped.prepare(id, &spec),
        Err(DriverError::Refused(ErrorCode::MacOsRestoreUnverified))
    );
    assert_eq!(*fixture.backend.mac_preflights.lock().unwrap(), 0);
    fs::write(path, b"deterministic fixture").unwrap();
    assert_eq!(
        scoped.prepare(id, &spec),
        Err(DriverError::Refused(ErrorCode::MacOsRestoreUnsupported))
    );
    assert_eq!(*fixture.backend.mac_preflights.lock().unwrap(), 1);
    assert_eq!(fs::read_dir(fixture.root.path()).unwrap().count(), 1);
}

#[test]
fn macos_stop_waits_for_a_late_generation_proof() {
    let fixture = TestFixture::new();
    let driver = fixture.reopen();
    let token = SupervisorToken::issue();
    let scoped = driver.for_supervisor(&token);
    let instance = scoped
        .prepare(Uuid::new_v4(), &mac_spec(&fixture))
        .unwrap()
        .instance;
    let run = scoped.start_paused(&instance).unwrap();
    fixture.channel(&run).0.lock().unwrap().fault = Some(Fault::LateMacStopProof);
    assert_eq!(scoped.force_stop(&run), Ok(StopOutcome::Stopped));
    assert_eq!(scoped.observe(&instance).unwrap().state, VmState::Stopped);
}

#[test]
fn macos_install_is_armed_and_missing_state_never_releases_the_instance() {
    let fixture = TestFixture::new();
    let driver = fixture.reopen();
    let token = SupervisorToken::issue();
    let scoped = driver.for_supervisor(&token);
    let spec = mac_spec(&fixture);
    let instance = scoped.prepare(Uuid::new_v4(), &spec).unwrap().instance;
    let run = scoped.start_paused(&instance).unwrap();
    assert_eq!(
        driver.install_macos(&run, &token),
        Err(DriverError::Refused(ErrorCode::DeadlineRequired))
    );
    let due = ContinuousInstant::from_elapsed(Duration::from_secs(30));
    scoped.arm_deadline(&run, due, 1).unwrap();
    assert_eq!(
        scoped.resume(&run),
        Err(DriverError::Refused(ErrorCode::MacOsInstallRequired))
    );
    let stale = RunRef {
        generation: Uuid::new_v4(),
        ..run.clone()
    };
    assert_eq!(
        driver.install_macos(&stale, &token),
        Err(DriverError::Refused(ErrorCode::StaleRun))
    );
    driver.install_macos(&run, &token).unwrap();
    driver.install_macos(&run, &token).unwrap();
    assert_eq!(
        scoped.observe(&instance).unwrap().state,
        VmState::Installing
    );
    assert_eq!(scoped.start_paused(&instance).unwrap(), run);

    let entry = fixture
        .backend
        .live
        .lock()
        .unwrap()
        .get(&run.generation)
        .unwrap()
        .clone();
    entry.0.lock().unwrap().exited = true;
    assert_eq!(scoped.observe(&instance).unwrap().state, VmState::Unknown);
    assert!(scoped.destroy(&instance).is_err());
    let path = fixture
        .root
        .path()
        .join(instance.id.to_string())
        .join("run.json");
    let lease = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    assert_eq!(
        scoped.observe(&instance).unwrap(),
        Observation::new(VmState::Unknown, Some(run.generation))
    );
    assert!(scoped.destroy(&instance).is_err());

    fs::write(path, lease).unwrap();
    let owner_path = fixture
        .root
        .path()
        .join(instance.id.to_string())
        .join("owner.json");
    let ownership = fs::read(&owner_path).unwrap();
    fs::remove_file(&owner_path).unwrap();
    assert!(matches!(
        scoped.observe(&instance),
        Err(DriverError::OutcomeUnknown(_))
    ));
    assert!(scoped.destroy(&instance).is_err());
    fs::write(owner_path, ownership).unwrap();
    entry.0.lock().unwrap().proof = Some(stale.generation);
    assert_eq!(scoped.observe(&instance).unwrap().state, VmState::Unknown);
    entry.0.lock().unwrap().proof = Some(run.generation);
    assert_eq!(scoped.observe(&instance).unwrap().state, VmState::Stopped);
    scoped.destroy(&instance).unwrap();
}

#[test]
fn macos_install_outcome_replays_and_keeps_typed_failure_after_helper_loss() {
    let fixture = TestFixture::new();
    let driver = fixture.reopen();
    let token = SupervisorToken::issue();
    let scoped = driver.for_supervisor(&token);
    let spec = mac_spec(&fixture);
    let instance = scoped.prepare(Uuid::new_v4(), &spec).unwrap().instance;
    let run = scoped.start_paused(&instance).unwrap();
    assert_eq!(driver.observe_macos_install(&run, &token).unwrap(), None);
    let receipt = fixture
        .root
        .path()
        .join(instance.id.to_string())
        .join(format!("mac-install-{}.json", run.generation));
    let initial = canaveral_vm::apple::MacOsInstallation {
        generation: run.generation,
        state: VmState::Installing,
        reason: None,
    };
    fs::write(&receipt, serde_json::to_vec(&initial).unwrap()).unwrap();
    let live = fixture
        .backend
        .live
        .lock()
        .unwrap()
        .get(&run.generation)
        .unwrap()
        .clone();
    live.0.lock().unwrap().state = VmState::Installing;
    assert_eq!(
        driver.observe_macos_install(&run, &token).unwrap(),
        Some(initial)
    );
    fixture.backend.live.lock().unwrap().remove(&run.generation);
    assert_eq!(
        fixture.reopen().observe_macos_install(&run, &token),
        Err(DriverError::OutcomeUnknown(
            ErrorCode::MacOsInstallOutcomeUnavailable
        ))
    );
    for (state, reason) in [
        (VmState::InstallFailed, Some(ErrorCode::MacOsInstallFailed)),
        (VmState::InstallCancelled, None),
        (VmState::Installed, None),
    ] {
        let outcome = canaveral_vm::apple::MacOsInstallation {
            generation: run.generation,
            state,
            reason,
        };
        fs::write(&receipt, serde_json::to_vec(&outcome).unwrap()).unwrap();
        assert_eq!(
            fixture
                .reopen()
                .observe_macos_install(&run, &token)
                .unwrap(),
            Some(outcome)
        );
    }
    assert!(matches!(
        driver.observe_macos_install(&run, &SupervisorToken::issue()),
        Err(DriverError::Refused(ErrorCode::SupervisorTokenMismatch))
    ));
    fs::write(
        receipt,
        serde_json::to_vec(&canaveral_vm::apple::MacOsInstallation {
            generation: Uuid::new_v4(),
            state: VmState::Installed,
            reason: None,
        })
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        driver.observe_macos_install(&run, &token),
        Err(DriverError::OutcomeUnknown(_))
    ));
    assert_eq!(
        fixture
            .reopen()
            .for_supervisor(&token)
            .observe(&instance)
            .unwrap()
            .state,
        VmState::Unknown
    );
}
