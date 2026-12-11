use canaveral_supervisor::*;
use canaveral_vm::{testing::MemoryDriver, *};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

pub const SECOND: u64 = 1_000_000_000;
pub const L: u64 = SECOND / 5;
pub const S: u64 = SECOND;
pub const PAD: u64 = L + S;
pub const INSTALLATION: Uuid = Uuid::from_u128(1);
pub const TARGET: Target = Target {
    installation: INSTALLATION,
    host: Uuid::from_u128(2),
    workload: Uuid::from_u128(3),
};
pub const PLACEMENT: Placement = Placement {
    epoch: 2,
    incarnation: 2,
    generation: 2,
};

type Block = (mpsc::Sender<()>, mpsc::Receiver<()>);
/// Each driver call with the durable record it found.
pub type DispatchLog = Arc<Mutex<Vec<(&'static str, Option<Record>)>>>;
type SaveWait = Box<dyn FnMut(&mpsc::Receiver<()>, Duration) -> bool + Send>;

#[derive(Default)]
pub struct ManualWait {
    expiry: Mutex<Option<(usize, mpsc::Receiver<()>)>>,
    pub elapsed: AtomicU64,
    pub blocked_save: Mutex<Option<SaveWait>>,
}

impl ManualWait {
    pub fn expire_after(&self, calls: usize, entered: mpsc::Receiver<()>) {
        *self.expiry.lock().unwrap() = Some((calls, entered));
    }
}

impl DriverWaitClock for ManualWait {
    fn wait(&self, completed: &mpsc::Receiver<()>, budget: Duration) -> bool {
        let entered = {
            let mut expiry = self.expiry.lock().unwrap();
            match expiry.as_mut() {
                Some((0, _)) => expiry.take().map(|(_, entered)| entered),
                Some((calls, _)) => {
                    *calls -= 1;
                    None
                }
                None => None,
            }
        };
        if let Some(entered) = entered {
            entered
                .recv_timeout(Duration::from_secs(5))
                .expect("driver did not block");
            self.elapsed
                .fetch_add(budget.as_nanos().try_into().unwrap(), Relaxed);
            false
        } else {
            assert_ne!(
                completed.recv_timeout(Duration::from_secs(5)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            true
        }
    }

    fn wait_for_save(&self, completed: &mpsc::Receiver<()>, budget: Duration) -> bool {
        let script = self.blocked_save.lock().unwrap().take();
        if let Some(mut script) = script {
            let done = script(completed, budget);
            if !done {
                *self.blocked_save.lock().unwrap() = Some(script);
            }
            return done;
        }
        assert_ne!(
            completed.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        true
    }
}

#[derive(Clone)]
pub struct TestVm {
    pub memory: MemoryDriver,
    /// The instance carries the fixture token's verifier.
    pub protected: bool,
    pub handle: InstanceHandle,
    /// Helper is gone while the framework's VM service keeps running.
    pub helper_gone: Arc<AtomicBool>,
    /// Model a main actor stuck in a driver whose timer shares the actor.
    pub timer_blocked: Arc<AtomicBool>,
    pub observe_busy: Arc<AtomicBool>,
    pub observations: Arc<Mutex<VecDeque<Observation>>>,
    pub pause_delay: Arc<AtomicU64>,
    pub clock_loss: Arc<AtomicU64>,
    pub watchdog_pad: Arc<AtomicU64>,
    pub block_observe: Arc<Mutex<Option<Block>>>,
    pub block_start: Arc<Mutex<Option<Block>>>,
    pub block_stop: Arc<Mutex<Option<Block>>>,
    /// Every force stop the driver received.
    pub stops: Arc<AtomicU64>,
    /// Start the run, then lose the reply.
    pub start_reply_lost: Arc<AtomicBool>,
    pub stop_fails: Arc<AtomicBool>,
    /// The store's latest durable record, shared through `MemoryStore::mirror`.
    pub durable: Arc<Mutex<Option<Record>>>,
    /// The durable record each start, arm and resume found when it ran.
    pub durable_at_dispatch: DispatchLog,
    pub stop_signal: Arc<Mutex<Option<mpsc::Sender<Instant>>>>,
}

impl TestVm {
    pub fn new() -> Self {
        Self::with_memory(MemoryDriver::new(INSTALLATION), TARGET.workload)
    }

    /// An instance prepared through an ordinary handle, as before ownership
    /// enforcement: it has no verifier and accepts no token.
    pub fn legacy() -> Self {
        Self::prepare(MemoryDriver::new(INSTALLATION), TARGET.workload, false)
    }

    /// A protected instance prepared with the fixture's supervisor token.
    pub fn with_memory(memory: MemoryDriver, workload: Uuid) -> Self {
        Self::prepare(memory, workload, true)
    }

    fn prepare(memory: MemoryDriver, workload: Uuid, protected: bool) -> Self {
        let spec = VmSpec {
            architecture: Architecture::Aarch64,
            vcpus: 1,
            memory_mib: 128,
            disk: BootDisk {
                base: "unused".into(),
                sha256: [0; 32],
            },
            boot: Boot::Efi,
            network: Network::None,
            serial_log: false,
            agent_channel: false,
            additional_devices: Vec::new(),
        };
        let handle = if protected {
            memory.scoped(&fixture_owner()).prepare(workload, &spec)
        } else {
            memory.prepare(workload, &spec)
        }
        .unwrap()
        .instance;
        Self {
            memory,
            protected,
            handle,
            helper_gone: Arc::new(false.into()),
            timer_blocked: Arc::new(false.into()),
            observe_busy: Arc::new(false.into()),
            observations: Arc::default(),
            pause_delay: Arc::new(0.into()),
            clock_loss: Arc::new(0.into()),
            watchdog_pad: Arc::new(PAD.into()),
            block_observe: Arc::default(),
            block_start: Arc::default(),
            block_stop: Arc::default(),
            stops: Arc::default(),
            start_reply_lost: Arc::default(),
            stop_fails: Arc::default(),
            durable: Arc::default(),
            durable_at_dispatch: Arc::default(),
            stop_signal: Arc::default(),
        }
    }

    fn dispatched(&self, call: &'static str) {
        let durable = self.durable.lock().unwrap().clone();
        self.durable_at_dispatch
            .lock()
            .unwrap()
            .push((call, durable));
    }

    /// The test's own control of the instance, outside the supervisor.
    pub fn control(&self) -> MemoryDriver {
        if self.protected {
            self.memory.scoped(&fixture_owner())
        } else {
            self.memory.clone()
        }
    }

    pub fn physical(&self) -> Observation {
        self.control().observe(&self.handle).unwrap()
    }

    pub fn advance(&self, ns: u64) {
        self.memory.advance(Duration::from_nanos(ns));
    }

    pub fn now(&self) -> Instant {
        Instant(
            self.memory
                .continuous_now()
                .unwrap()
                .elapsed()
                .as_nanos()
                .try_into()
                .unwrap(),
        )
    }

    pub fn interlock_before_wake(&self) {
        let physical = self.physical();
        if physical.state == VmState::Running {
            self.control()
                .pause(&RunRef {
                    instance: self.handle.clone(),
                    generation: physical.generation.unwrap(),
                })
                .unwrap();
        }
    }
}

impl Driver for TestVm {
    fn for_supervisor(&self, owner: &SupervisorToken) -> Box<dyn Driver + '_> {
        let mut scoped = self.clone();
        scoped.memory = scoped.memory.scoped(owner);
        Box::new(scoped)
    }
    fn probe(&self) -> canaveral_vm::Result<Probe> {
        self.memory.probe()
    }
    fn list(&self) -> canaveral_vm::Result<Vec<Prepared>> {
        self.memory.list()
    }
    fn prepare(&self, id: Uuid, spec: &VmSpec) -> canaveral_vm::Result<Prepared> {
        self.memory.prepare(id, spec)
    }
    fn start(&self, instance: &InstanceHandle) -> canaveral_vm::Result<RunRef> {
        self.memory.start(instance)
    }
    fn start_paused(&self, instance: &InstanceHandle) -> canaveral_vm::Result<RunRef> {
        let block = self.block_start.lock().unwrap().take();
        if let Some((entered, release)) = block {
            let _ = entered.send(());
            let _ = release.recv();
        }
        self.dispatched("start");
        let run = self.memory.start_paused(instance)?;
        if self.start_reply_lost.swap(false, Relaxed) {
            return Err(DriverError::OutcomeUnknown(ErrorCode::ScriptedFailure));
        }
        Ok(run)
    }
    fn continuous_now(&self) -> canaveral_vm::Result<ContinuousInstant> {
        self.memory.continuous_now().map(|now| {
            ContinuousInstant::from_elapsed(
                now.elapsed()
                    .saturating_sub(Duration::from_nanos(self.clock_loss.load(Relaxed))),
            )
        })
    }
    fn arm_deadline(
        &self,
        run: &RunRef,
        due: ContinuousInstant,
        epoch: u64,
    ) -> canaveral_vm::Result<()> {
        self.dispatched("arm");
        // Model worst-case watchdog completion, separately from supervisor
        // checks. The stalled timer fault delays it outside the test horizon.
        let delay = if self.timer_blocked.load(Relaxed) {
            1000 * SECOND
        } else {
            self.watchdog_pad.load(Relaxed)
        };
        self.memory.arm_deadline(
            run,
            due.checked_add(Duration::from_nanos(delay)).unwrap(),
            epoch,
        )
    }
    fn pause(&self, run: &RunRef) -> canaveral_vm::Result<()> {
        self.advance(self.pause_delay.swap(0, Relaxed));
        self.memory.pause(run)
    }
    fn resume(&self, run: &RunRef) -> canaveral_vm::Result<()> {
        self.dispatched("resume");
        self.memory.resume(run)
    }
    fn force_stop(&self, run: &RunRef) -> canaveral_vm::Result<StopOutcome> {
        self.stops.fetch_add(1, Relaxed);
        let block = self.block_stop.lock().unwrap().take();
        if let Some((entered, release)) = block {
            let _ = entered.send(());
            let _ = release.recv();
        }
        if self.stop_fails.swap(false, Relaxed) {
            return Err(DriverError::OutcomeUnknown(ErrorCode::ScriptedFailure));
        }
        if self.helper_gone.load(Relaxed) {
            return Ok(StopOutcome::ExitedUnverified);
        }
        let result = self.memory.force_stop(run);
        if let Some(signal) = self.stop_signal.lock().unwrap().as_ref() {
            let _ = signal.send(self.now());
        }
        result
    }
    fn observe(&self, instance: &InstanceHandle) -> canaveral_vm::Result<Observation> {
        let blocked = self.block_observe.lock().unwrap().take();
        if let Some((entered, release)) = blocked {
            let _ = entered.send(());
            let _ = release.recv();
        }
        if self.observe_busy.swap(false, Relaxed) {
            return Err(DriverError::OutcomeUnknown(
                ErrorCode::InstanceLockUnavailable,
            ));
        }
        if let Some(observation) = self.observations.lock().unwrap().pop_front() {
            return Ok(observation);
        }
        let observation = self.memory.observe(instance)?;
        if self.helper_gone.load(Relaxed) {
            return Ok(Observation::new(
                VmState::ExitedUnverified,
                observation.generation,
            ));
        }
        Ok(observation)
    }
    fn acknowledge_exit(&self, run: &RunRef) -> canaveral_vm::Result<()> {
        self.memory.acknowledge_exit(run)
    }
    fn destroy(&self, instance: &InstanceHandle) -> canaveral_vm::Result<()> {
        self.memory.destroy(instance)
    }
    fn stop_bound(&self) -> Duration {
        Duration::from_nanos(S)
    }
}

#[derive(Default)]
pub struct MemoryStore {
    pub record: Option<Record>,
    pub crash_on_request: Option<Request>,
    pub fail: bool,
    pub fail_next: Arc<AtomicBool>,
    /// Receives every committed record, for drivers that inspect durability.
    pub mirror: Option<Arc<Mutex<Option<Record>>>>,
    pub expiries: Vec<ProtectedLeaseExpired>,
    pub fail_expiry: Arc<AtomicBool>,
    pub block_save: Arc<Mutex<Option<Block>>>,
}

impl Store for MemoryStore {
    fn load(&self) -> std::result::Result<Record, RecordError> {
        self.record.clone().ok_or(RecordError::Malformed)
    }

    fn save(&mut self, record: &Record) -> std::result::Result<(), RecordError> {
        let block = self.block_save.lock().unwrap().take();
        if let Some((entered, release)) = block {
            let _ = entered.send(());
            let _ = release.recv();
        }
        if self.fail || self.fail_next.swap(false, Relaxed) {
            return Err(RecordError::Malformed);
        }
        self.record = Some(record.clone());
        if let Some(mirror) = &self.mirror {
            *mirror.lock().unwrap() = Some(record.clone());
        }
        assert!(
            self.crash_on_request.is_none() || self.crash_on_request != record.request,
            "power cut after store commit"
        );
        Ok(())
    }

    fn save_expiry(
        &mut self,
        expiry: ProtectedLeaseExpired,
    ) -> std::result::Result<(), RecordError> {
        if self.fail_expiry.swap(false, Relaxed) {
            return Err(RecordError::Malformed);
        }
        if !self.expiries.contains(&expiry) {
            self.expiries.push(expiry);
        }
        Ok(())
    }

    fn load_expiries(&self) -> std::result::Result<Vec<ProtectedLeaseExpired>, RecordError> {
        Ok(self.expiries.clone())
    }

    fn acknowledge_expiries(
        &mut self,
        through: ProtectedLeaseExpired,
    ) -> std::result::Result<(), RecordError> {
        let index = self
            .expiries
            .iter()
            .position(|event| *event == through)
            .ok_or(RecordError::ReceiptMismatch)?;
        self.expiries.drain(..=index);
        Ok(())
    }
}

pub fn limits() -> TimingLimits {
    TimingLimits {
        fast_rate_ppm: 1_000_000,
        max_duration_ns: 20 * SECOND,
        initiation_real_ns: L,
        completion_host_ns: S,
        lost_host_ns: 0,
        timer_quantum_ns: 1,
    }
}

pub fn origin(boot: u128, supervisor: u128) -> ClockOrigin {
    ClockOrigin {
        boot: Uuid::from_u128(boot),
        supervisor: supervisor.try_into().unwrap(),
    }
}

pub enum Recovery<'a> {
    Provision,
    Restored(&'a Record),
    Unavailable,
}

/// The token the fixture's protected instances were prepared with.
pub fn fixture_owner() -> SupervisorToken {
    static OWNER: std::sync::OnceLock<SupervisorToken> = std::sync::OnceLock::new();
    *OWNER.get_or_init(SupervisorToken::issue)
}

pub fn initial_record(target: Target, placement: Placement) -> Record {
    let first = FirstPlacement::from_verified_new_placement(
        AppliedPlacement { target, placement },
        fixture_owner(),
    );
    if placement == PLACEMENT && target.installation == TARGET.installation {
        return first
            .with_renewal_configuration(
                crate::renewal_tests::ScriptedControl::fixture_configuration(),
            )
            .unwrap()
            .initial_record();
    }
    first.initial_record()
}

pub fn binding<'a>(
    vm: &'a TestVm,
    store: &'a mut MemoryStore,
    clock: ClockOrigin,
    protected: bool,
    has_other_node: bool,
    recovery: Recovery<'_>,
) -> DriverBinding<'a, TestVm, MemoryStore> {
    store.record = match recovery {
        Recovery::Provision => Some(initial_record(TARGET, PLACEMENT)),
        Recovery::Restored(record) => Some(record.clone()),
        Recovery::Unavailable => None,
    };
    open(
        vm,
        store,
        clock.boot,
        limits(),
        protected,
        has_other_node,
        Duration::from_secs(2),
    )
}

pub fn open<'a, T: Store>(
    vm: &TestVm,
    store: &'a mut T,
    boot: Uuid,
    timing: TimingLimits,
    protected: bool,
    has_other_node: bool,
    timeout: Duration,
) -> DriverBinding<'a, TestVm, T> {
    let target = Target {
        workload: vm.handle.id,
        ..TARGET
    };
    DriverBinding::recover_with_wait_clock(
        Arc::new(vm.clone()),
        store,
        vm.handle.clone(),
        Config {
            target,
            boot,
            timing: Timing::new(timing).unwrap(),
            protected,
            has_other_node,
        },
        timeout,
        Arc::new(ManualWait::default()),
    )
    .unwrap()
}

pub fn envelope(
    request: Request,
    place: Placement,
    ns: u64,
    applied: u64,
    required: u64,
    admitted: bool,
) -> PlacementAuthority {
    PlacementAuthority::from_verified(
        Grant {
            target: TARGET,
            placement: place,
            request,
            duration_ns: ns,
        },
        AppliedPlacement {
            target: TARGET,
            placement: place,
        },
        Admission {
            target: TARGET,
            placement: place,
            admitted,
            applied_revocation: applied,
            required_revocation: required,
        },
    )
}

pub fn mint<S: Store>(
    binding: &mut DriverBinding<'_, TestVm, S>,
    place: Placement,
    ns: u64,
) -> PlacementAuthority {
    envelope(
        binding.record_placement_request().unwrap(),
        place,
        ns,
        4,
        4,
        true,
    )
}

pub fn launch<S: Store>(
    binding: &mut DriverBinding<'_, TestVm, S>,
    duration: u64,
) -> PlacementAuthority {
    assert_eq!(
        binding.dispatch(Event::Tick).report.inventory.state(),
        VmState::Stopped
    );
    let grant = mint(binding, PLACEMENT, duration);
    assert!(matches!(
        binding.dispatch(Event::Authority(&grant)).outcome,
        Some(Outcome::Accepted(_))
    ));
    assert_eq!(
        binding.dispatch(Event::Start).report.inventory.state(),
        VmState::Running
    );
    grant
}

pub fn open_manual<'a>(
    vm: &TestVm,
    store: &'a mut MemoryStore,
    clock: Arc<ManualWait>,
) -> std::result::Result<DriverBinding<'a, TestVm, MemoryStore>, Outcome> {
    DriverBinding::recover_with_wait_clock(
        Arc::new(vm.clone()),
        store,
        vm.handle.clone(),
        Config {
            target: Target {
                workload: vm.handle.id,
                ..TARGET
            },
            boot: origin(8, 0).boot,
            timing: Timing::new(limits()).unwrap(),
            protected: true,
            has_other_node: true,
        },
        Duration::from_millis(300),
        clock,
    )
}

/// The confirmed arm of a report's current run.
pub trait ArmedRun {
    fn armed(&self) -> Option<Deadline>;
    fn armed_generation(&self) -> Option<uuid::Uuid>;
    fn armed_request(&self) -> Option<Request>;
}

impl ArmedRun for Report {
    fn armed(&self) -> Option<Deadline> {
        self.inventory.armed().map(|arm| arm.deadline)
    }
    fn armed_generation(&self) -> Option<uuid::Uuid> {
        self.inventory.armed().and(self.inventory.generation())
    }
    fn armed_request(&self) -> Option<Request> {
        self.inventory.armed().and_then(|arm| arm.request)
    }
}
