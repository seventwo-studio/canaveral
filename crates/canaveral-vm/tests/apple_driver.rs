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
    collections::{HashMap, HashSet},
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
    /// Negotiation times out with the helper still alive.
    HangHello,
    /// The helper exits during negotiation.
    DieAtHello,
    /// The helper refuses configuration, for example for a wrong token.
    RefuseConfigure(DriverError),
    HangConfigure,
    ProofThenDisconnect(bool),
    LateMacStopProof,
}

struct Guest {
    protocol_version: u16,
    supervisor_verifier: Option<[u8; 32]>,
    /// The helper lost its controller and admits a fresh attach.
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
        if matches!(frame.message, Request::Hello { .. }) {
            match guest.fault {
                Some(Fault::HangHello) => return Err(io::ErrorKind::TimedOut.into()),
                Some(Fault::DieAtHello) => {
                    guest.exited = true;
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                _ => {}
            }
        }
        let refuse_configure = match (&frame.message, guest.fault) {
            (Request::Configure { .. }, Some(Fault::RefuseConfigure(error))) => Some(error),
            (Request::Configure { .. }, Some(Fault::HangConfigure)) => {
                return Err(io::ErrorKind::TimedOut.into());
            }
            _ => None,
        };
        // The same token checks as the Swift helper: configuration binds the
        // verifier, and attach and every mutation of a protected run carry
        // the token. Observation and hello need none.
        let owner = match &frame.message {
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
        if matches!(
            &frame.message,
            Request::Stop { .. } | Request::Observe { .. }
        ) {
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
        let reply = match frame.message {
            Request::Hello { versions } if versions.contains(&guest.protocol_version) => {
                Reply::Hello {
                    version: guest.protocol_version,
                }
            }
            _ if guest.fault == Some(Fault::Revoked) => {
                Reply::Error(DriverError::Refused(ErrorCode::InstanceNotOwned))
            }
            _ if owner.is_err() => Reply::Error(owner.unwrap_err()),
            _ if refuse_configure.is_some() => Reply::Error(refuse_configure.unwrap()),
            Request::Attach { run, .. } if run == guest.run && guest.detached => {
                guest.detached = false;
                Reply::Attached {
                    session: Uuid::new_v4(),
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
            Request::Install { run } if run == guest.run => {
                if guest.epoch.is_none() {
                    Reply::Error(DriverError::Refused(ErrorCode::DeadlineRequired))
                } else {
                    guest.state = VmState::Installing;
                    Reply::Ack
                }
            }
            Request::Stop { run } if run == guest.run => {
                if guest.fault == Some(Fault::LateMacStopProof) {
                    guest.proof_checks_remaining = Some(3);
                    return Ok(Frame {
                        id: frame.id,
                        session: None,
                        owner: None,
                        message: Reply::Error(DriverError::OutcomeUnknown(
                            ErrorCode::CannotVerifyWorkloadStop,
                        )),
                    });
                }
                if guest.fault == Some(Fault::GarbleStop) {
                    return apple_protocol::read(&b"bad!"[..]);
                }
                if guest.fault == Some(Fault::WrongStopId) {
                    return Ok(Frame {
                        id: frame.id ^ 1,
                        session: None,
                        owner: None,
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
}

#[derive(Clone, Default)]
struct FakeBackend {
    live: Arc<Mutex<HashMap<Uuid, FakeChannel>>>,
    cut: Arc<Mutex<Option<LaunchCut>>>,
    configure_gate: Arc<Mutex<Option<ConfigureGate>>>,
    helper_exit_unknown: bool,
    /// Refuse the next launch with this error before any helper exists.
    refuse_launch: Arc<Mutex<Option<DriverError>>>,
    /// Launch helpers that speak only protocol version 1.
    legacy_protocol: bool,
    /// Give the next launched helper this fault.
    launch_fault: Arc<Mutex<Option<Fault>>>,
    /// Discarded helpers outlive their cleanup, as when signalling fails.
    survive_discard: bool,
    /// Generations whose discarded helper is still alive.
    lingering: Arc<Mutex<HashSet<Uuid>>>,
    admissions: Arc<Mutex<usize>>,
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
        if let Some(error) = self.refuse_launch.lock().unwrap().take() {
            return Err(error);
        }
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

            fault: self.launch_fault.lock().unwrap().take(),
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

    /// The fake helper exits once the driver discards it unconfigured.
    fn discard(&self, run: &RunRef) {
        if self.survive_discard {
            self.lingering.lock().unwrap().insert(run.generation);
        } else if let Some(channel) = self.live.lock().unwrap().get(&run.generation) {
            channel.0.lock().unwrap().exited = true;
        }
    }

    fn admit_launch(&self, directory: &Path) -> Result<()> {
        *self.admissions.lock().unwrap() += 1;
        let live = self.live.lock().unwrap();
        let lingering = self.lingering.lock().unwrap();
        if lingering.iter().any(|generation| {
            live.get(generation).is_some_and(|channel| {
                directory.ends_with(channel.0.lock().unwrap().run.instance.id.to_string())
            })
        }) {
            return Err(DriverError::Refused(
                ErrorCode::InstanceStillHasALiveProcess,
            ));
        }
        Ok(())
    }

    fn recover(&self, run: &RunRef, _: &Path, owner: Option<SupervisorToken>) -> Result<Recovery> {
        let Some(mut channel) = self.live.lock().unwrap().get(&run.generation).cloned() else {
            return Ok(Recovery::Unknown);
        };
        if channel.0.lock().unwrap().detached {
            let frame = Frame {
                id: 1,
                session: None,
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
                Reply::Attached { .. } => {}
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

/// The single run this fixture has launched.
fn only_run(fixture: &TestFixture) -> RunRef {
    let live = fixture.backend.live.lock().unwrap();
    assert_eq!(live.len(), 1);
    let run = live.values().next().unwrap().0.lock().unwrap().run.clone();
    run
}

/// After an exit before configuration, a reopened driver proves the run
/// stopped without its helper, stop succeeds, and the token holder can start
/// a fresh run with a v2 helper.
fn assert_stopped_then_retry(fixture: &TestFixture, owner: &SupervisorToken, run: &RunRef) {
    {
        let channel = fixture.channel(run);
        let guest = channel.0.lock().unwrap();
        assert!(guest.supervisor_verifier.is_none(), "never configured");
        assert_ne!(guest.state, VmState::Paused);
        assert!(guest.exited, "the unconfigured helper is released");
    }
    let successor = fixture.reopen();
    let stopped = Observation::new(VmState::Stopped, Some(run.generation));
    assert_eq!(successor.observe(&run.instance).unwrap(), stopped);
    let recovered = successor.for_supervisor(owner);
    assert_eq!(recovered.observe(&run.instance).unwrap(), stopped);
    assert_eq!(recovered.force_stop(run), Ok(StopOutcome::Stopped));
    let next = recovered.start_paused(&run.instance).unwrap();
    assert_ne!(next.generation, run.generation);
    let deadline = recovered
        .continuous_now()
        .unwrap()
        .checked_add(Duration::from_secs(30))
        .unwrap();
    recovered.arm_deadline(&next, deadline, 1).unwrap();
    recovered.resume(&next).unwrap();
    assert_eq!(
        recovered.observe(&run.instance).unwrap().state,
        VmState::Running
    );
    assert_eq!(recovered.force_stop(&next), Ok(StopOutcome::Stopped));
    recovered.destroy(&run.instance).unwrap();
}

#[test]
fn protected_start_never_configures_a_legacy_helper() {
    let mut fixture = TestFixture::new();
    fixture.backend.legacy_protocol = true;
    // As on the native backend, a helper exit alone proves nothing.
    fixture.backend.helper_exit_unknown = true;
    let driver = fixture.reopen();
    let owner = SupervisorToken::issue();
    let scoped = driver.for_supervisor(&owner);
    let id = Uuid::new_v4();
    let instance = scoped.prepare(id, &fixture.spec(id)).unwrap().instance;
    assert_eq!(
        scoped.start_paused(&instance),
        Err(DriverError::Refused(
            ErrorCode::ProtectedHelperProtocolUnsupported
        ))
    );
    let run = only_run(&fixture);
    assert_eq!(
        fixture.channel(&run).0.lock().unwrap().state,
        VmState::LaunchUnknown
    );
    fixture.backend.legacy_protocol = false;
    assert_stopped_then_retry(&fixture, &owner, &run);
}

#[test]
fn protected_launch_exits_before_configuration_leave_stop_proof() {
    let exits = [
        (
            Fault::HangHello,
            DriverError::Failed(ErrorCode::CannotLaunchWatchdog),
        ),
        (
            Fault::DieAtHello,
            DriverError::Failed(ErrorCode::CannotLaunchWatchdog),
        ),
        (
            Fault::RefuseConfigure(DriverError::Refused(ErrorCode::SupervisorTokenMismatch)),
            DriverError::Refused(ErrorCode::SupervisorTokenMismatch),
        ),
        (
            Fault::RefuseConfigure(DriverError::Failed(
                ErrorCode::CannotStageInstanceDiskOrBootFiles,
            )),
            DriverError::Failed(ErrorCode::CannotStageInstanceDiskOrBootFiles),
        ),
    ];
    for (fault, error) in exits {
        let mut fixture = TestFixture::new();
        fixture.backend.helper_exit_unknown = true;
        let driver = fixture.reopen();
        let owner = SupervisorToken::issue();
        let scoped = driver.for_supervisor(&owner);
        let id = Uuid::new_v4();
        let instance = scoped.prepare(id, &fixture.spec(id)).unwrap().instance;
        *fixture.backend.launch_fault.lock().unwrap() = Some(fault);
        assert_eq!(scoped.start_paused(&instance), Err(error));
        assert_stopped_then_retry(&fixture, &owner, &only_run(&fixture));
    }
}

/// A launch interrupted between negotiating v1 and recording the refusal
/// leaves an intent whose helper the token holder reaches again over v1.
#[test]
fn recovering_a_protected_run_over_v1_records_that_it_was_never_configured() {
    let mut fixture = TestFixture::new();
    fixture.backend.helper_exit_unknown = true;
    let driver = fixture.reopen();
    let owner = SupervisorToken::issue();
    let scoped = driver.for_supervisor(&owner);
    let id = Uuid::new_v4();
    let instance = scoped.prepare(id, &fixture.spec(id)).unwrap().instance;
    fixture.interrupt_launch(LaunchCut::AfterSpawnBeforeProcessRecord);
    assert!(matches!(
        scoped.start_paused(&instance),
        Err(DriverError::OutcomeUnknown(_))
    ));
    let run = only_run(&fixture);
    fixture.channel(&run).0.lock().unwrap().protocol_version = 1;
    assert_eq!(
        fixture.reopen().observe(&instance).unwrap(),
        Observation::new(VmState::Unknown, Some(run.generation))
    );
    assert_eq!(
        fixture
            .reopen()
            .for_supervisor(&owner)
            .observe(&instance)
            .unwrap()
            .state,
        VmState::Stopped
    );
    assert_stopped_then_retry(&fixture, &owner, &run);
}

#[test]
fn ordinary_runs_still_use_a_legacy_helper() {
    let mut fixture = TestFixture::new();
    fixture.backend.legacy_protocol = true;
    let driver = fixture.reopen();
    let id = Uuid::new_v4();
    let instance = driver.prepare(id, &fixture.spec(id)).unwrap().instance;
    let run = driver.start(&instance).unwrap();
    assert_eq!(driver.observe(&instance).unwrap().state, VmState::Running);
    assert_eq!(driver.force_stop(&run).unwrap(), StopOutcome::Stopped);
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

#[test]
fn protected_launch_refused_before_any_helper_keeps_never_launched_proof() {
    let mut fixture = TestFixture::new();
    fixture.backend.helper_exit_unknown = true;
    let driver = fixture.reopen();
    let owner = SupervisorToken::issue();
    let scoped = driver.for_supervisor(&owner);
    let id = Uuid::new_v4();
    let instance = scoped.prepare(id, &fixture.spec(id)).unwrap().instance;
    let refused = DriverError::Failed(ErrorCode::CannotLaunchWatchdog);
    *fixture.backend.refuse_launch.lock().unwrap() = Some(refused);
    assert_eq!(scoped.start_paused(&instance), Err(refused));
    // The never-launched proof is durable stop evidence, so an ordinary
    // observer and the token holder both see the generation stopped.
    let successor = fixture.reopen();
    assert_eq!(
        successor.observe(&instance).unwrap().state,
        VmState::Stopped
    );
    let recovered = successor.for_supervisor(&owner);
    assert_eq!(
        recovered.observe(&instance).unwrap().state,
        VmState::Stopped
    );
    // Retry and destroy still require the token.
    assert_eq!(
        successor.start_paused(&instance),
        Err(DriverError::Refused(ErrorCode::SupervisorTokenRequired))
    );
    assert_eq!(
        successor.destroy(&instance),
        Err(DriverError::Refused(ErrorCode::SupervisorTokenRequired))
    );
    *fixture.backend.refuse_launch.lock().unwrap() = Some(refused);
    assert_eq!(recovered.start_paused(&instance), Err(refused));
    let run = recovered.start_paused(&instance).unwrap();
    assert_eq!(recovered.force_stop(&run), Ok(StopOutcome::Stopped));
    recovered.destroy(&instance).unwrap();
}

/// A helper discarded before configuration keeps its never-ran proof while
/// it lingers, but the instance's next launch is refused until it is gone:
/// every launch rewrites the instance's shared rendezvous names. The first
/// launch of an instance has no earlier helper to wait for.
#[test]
fn relaunch_waits_until_the_previous_helper_is_gone() {
    let mut fixture = TestFixture::new();
    fixture.backend.survive_discard = true;
    let driver = fixture.reopen();
    let id = Uuid::new_v4();
    let instance = driver.prepare(id, &fixture.spec(id)).unwrap().instance;
    *fixture.backend.launch_fault.lock().unwrap() = Some(Fault::HangHello);
    assert_eq!(
        driver.start_paused(&instance),
        Err(DriverError::Failed(ErrorCode::CannotLaunchWatchdog))
    );
    assert_eq!(*fixture.backend.admissions.lock().unwrap(), 0);
    let stale = only_run(&fixture);
    let never_ran = Observation::new(VmState::Stopped, Some(stale.generation));
    assert_eq!(driver.observe(&instance).unwrap(), never_ran);
    assert_eq!(
        driver.start_paused(&instance),
        Err(DriverError::Refused(
            ErrorCode::InstanceStillHasALiveProcess
        ))
    );
    assert_eq!(driver.observe(&instance).unwrap(), never_ran);
    assert_eq!(only_run(&fixture), stale, "nothing was launched");
    fixture.backend.lingering.lock().unwrap().clear();
    let next = driver.start_paused(&instance).unwrap();
    assert_ne!(next.generation, stale.generation);
    assert_eq!(*fixture.backend.admissions.lock().unwrap(), 2);
    assert_eq!(driver.force_stop(&next), Ok(StopOutcome::Stopped));
    driver.destroy(&instance).unwrap();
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
fn macos_recovers_the_gap_between_owner_and_run_writes() {
    use serde_json::{json, Value};

    for (owner_first, first_launch) in [(true, true), (true, false), (false, true), (false, false)]
    {
        let fixture = TestFixture::new();
        let token = SupervisorToken::issue();
        let driver = fixture.reopen();
        let driver = driver.for_supervisor(&token);
        let id = Uuid::new_v4();
        let instance = driver.prepare(id, &mac_spec(&fixture)).unwrap().instance;
        let directory = fixture.root.path().join(id.to_string());
        let owner_path = directory.join("owner.json");
        let run_path = directory.join("run.json");
        let prior = (!first_launch).then(|| {
            let run = driver.start_paused(&instance).unwrap();
            assert_eq!(driver.force_stop(&run), Ok(StopOutcome::Stopped));
            run
        });
        let generation = Uuid::new_v4();
        let run = RunRef {
            instance: instance.clone(),
            generation,
        };
        let mut owner: Value = serde_json::from_slice(&fs::read(&owner_path).unwrap()).unwrap();
        let record = owner["protected_owner_v1"].as_object_mut().unwrap();
        if owner_first {
            record.insert("macos_generation".into(), json!(generation));
            record.insert(
                "macos_launch".into(),
                json!({
                    "previous_generation": prior.as_ref().map(|run| run.generation),
                }),
            );
        } else {
            // Legacy driver: it overwrote the prior run before advancing owner.
            record.remove("macos_launch");
            let intent = json!({
                "reference": run,
                "state": "launch_unknown",
                "supervised": true,
                "macos": true,
            });
            fs::write(&run_path, serde_json::to_vec(&intent).unwrap()).unwrap();
        }
        fs::write(&owner_path, serde_json::to_vec(&owner).unwrap()).unwrap();
        let reopened = fixture.reopen();
        let restarted = reopened.for_supervisor(&token);
        if owner_first && prior.is_some() {
            let stopped = fs::read(&run_path).unwrap();
            let mut older: Value = serde_json::from_slice(&stopped).unwrap();
            older["framework_stop_confirmed"] = json!(false);
            fs::write(&run_path, serde_json::to_vec(&older).unwrap()).unwrap();
            assert_eq!(
                restarted.observe(&instance).unwrap().state,
                VmState::Unknown
            );
            assert!(restarted.force_stop(&run).is_err());
            fs::write(&run_path, stopped).unwrap();
        }
        assert_eq!(
            restarted.observe(&instance).unwrap(),
            Observation::new(VmState::Stopped, Some(generation))
        );
        assert_eq!(restarted.force_stop(&run), Ok(StopOutcome::Stopped));
        let settled: Value = serde_json::from_slice(&fs::read(&run_path).unwrap()).unwrap();
        assert_eq!(settled["never_launched"], true);
        assert_eq!(reopened.observe_macos_install(&run, &token).unwrap(), None);
        let relaunched = restarted.start_paused(&instance).unwrap();
        assert_ne!(relaunched.generation, generation);
        assert_eq!(restarted.force_stop(&relaunched), Ok(StopOutcome::Stopped));
        restarted.destroy(&instance).unwrap();
    }
}

#[test]
fn macos_configure_timeout_preserves_uncertain_containment() {
    let fixture = TestFixture::new();
    let token = SupervisorToken::issue();
    let driver = fixture.reopen();
    let driver = driver.for_supervisor(&token);
    let instance = driver
        .prepare(Uuid::new_v4(), &mac_spec(&fixture))
        .unwrap()
        .instance;
    *fixture.backend.launch_fault.lock().unwrap() = Some(Fault::HangConfigure);
    assert_eq!(
        driver.start_paused(&instance),
        Err(DriverError::OutcomeUnknown(ErrorCode::MacOsRestoreTimedOut))
    );
    assert!(driver.destroy(&instance).is_err());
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
