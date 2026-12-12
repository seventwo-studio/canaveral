use crate::renewal::{ConfigurationInput, Heartbeat, VerifiedEnvelope};
use crate::{
    Command, Completion, Config, Decision, EmergencyStopResult, Event, Instant, Machine, Outcome,
    ProtectedLeaseExpired, Record, RecordError, Report, Request, Store,
};
use canaveral_vm::{
    ContinuousInstant, Driver, DriverError, ErrorCode, InstanceHandle, Observation, RunRef,
    StopOutcome, SupervisorToken, VmState,
};
use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::Duration;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct Dispatch {
    pub report: Report,
    pub outcome: Option<Outcome>,
}

type StopResult = (Option<Uuid>, EmergencyStopResult);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageStopAttempt {
    pub generation: Uuid,
    pub started: Instant,
    pub result: Result<StopOutcome, DriverError>,
}

const STORAGE_STOP_HISTORY: usize = 16;

/// Controls the wait budget independently of the VM's authority clock.
pub trait DriverWaitClock: Send + Sync {
    fn wait(&self, completed: &mpsc::Receiver<()>, budget: Duration) -> bool;

    fn wait_for_save(&self, completed: &mpsc::Receiver<()>, budget: Duration) -> bool {
        SystemWaitClock.wait(completed, budget)
    }
}

struct SystemWaitClock;

impl DriverWaitClock for SystemWaitClock {
    fn wait(&self, completed: &mpsc::Receiver<()>, budget: Duration) -> bool {
        completed.recv_timeout(budget) != Err(mpsc::RecvTimeoutError::Timeout)
    }
}

struct Worker<T> {
    result: mpsc::Receiver<T>,
    completed: mpsc::Receiver<()>,
}

impl<T> Worker<T> {
    fn wait(&self, clock: &dyn DriverWaitClock, budget: Duration) -> Result<T, ()> {
        if clock.wait(&self.completed, budget) {
            self.result.try_recv().map_err(|_| ())
        } else {
            Err(())
        }
    }
}

static ACTIVE: Mutex<Vec<(InstanceHandle, Weak<()>)>> = Mutex::new(Vec::new());

fn claim(instance: &InstanceHandle) -> Result<Arc<()>, Outcome> {
    let mut active = ACTIVE.lock().expect("binding registry poisoned");
    active.retain(|(_, binding)| binding.strong_count() > 0);
    if active.iter().any(|(owned, _)| owned == instance) {
        return Err(Outcome::DriverTimedOut);
    }
    let lease = Arc::new(());
    active.push((instance.clone(), Arc::downgrade(&lease)));
    Ok(lease)
}

/// One isolated executor per owned VM. A timed-out driver worker is never
/// reused. An independent escalation worker can still attempt physical stop.
pub struct DriverBinding<'a, D, S> {
    driver: Arc<D>,
    store: &'a mut S,
    instance: InstanceHandle,
    /// The token from the recovered authority record. Start, arm and resume
    /// require it.
    owner: Option<SupervisorToken>,
    /// The token for observe, pause and stop. It falls back to a record that
    /// decodes for this target but failed recovery checks. Without any token,
    /// only an instance without a verifier accepts those calls.
    containment: Option<SupervisorToken>,
    machine: Machine,
    timeout: Duration,
    offline: Option<Outcome>,
    wait_clock: Arc<dyn DriverWaitClock>,
    lease: Arc<()>,
    pending_mutation: Option<Worker<Completion>>,
    late_generation: Option<Uuid>,
    escalation: Option<(Worker<StopResult>, bool)>,
    storage_stops: VecDeque<StorageStopAttempt>,
    storage_stop_count: u64,
}

/// The transport holds this loan for a renewal operation. Configuration,
/// placement, wake, start and stop remain on the supervisory binding.
///
/// ```compile_fail
/// # use canaveral_supervisor::{RenewalClient, Store};
/// # use canaveral_vm::Driver;
/// # fn attempt<D: Driver + 'static, S: Store>(mut client: RenewalClient<'_, '_, D, S>) {
/// client.apply_renewal_configuration(None);
/// # }
/// ```
pub struct RenewalClient<'binding, 'store, D, S>(&'binding mut DriverBinding<'store, D, S>);

/// Lets a transport hand work to the thread that owns a supervisor. The loan
/// never crosses the network wait and carries no placement authority.
pub trait RenewalAccess {
    fn record_request(&mut self, retry: Option<u64>) -> Result<Heartbeat, Outcome>;
    fn deliver(&mut self, reply: &VerifiedEnvelope);
}

impl<D: Driver + 'static, S: Store> RenewalAccess for RenewalClient<'_, '_, D, S> {
    fn record_request(&mut self, retry: Option<u64>) -> Result<Heartbeat, Outcome> {
        RenewalClient::record_request(self, retry)
    }

    fn deliver(&mut self, reply: &VerifiedEnvelope) {
        RenewalClient::deliver(self, reply);
    }
}

impl<D: Driver + 'static, S: Store> RenewalClient<'_, '_, D, S> {
    pub fn record_request(&mut self, retry: Option<u64>) -> Result<Heartbeat, Outcome> {
        self.0.record_request(retry)
    }

    pub fn deliver(&mut self, reply: &VerifiedEnvelope) -> Dispatch {
        self.0.dispatch(Event::Renewal(reply))
    }
}

impl<'a, D: Driver + 'static, S: Store> DriverBinding<'a, D, S> {
    pub fn renewal_client(&mut self) -> RenewalClient<'_, 'a, D, S> {
        RenewalClient(self)
    }
    /// Recover existing placement state. Every load failure leaves the VM
    /// fenced. First placement is a separate store operation.
    pub fn recover(
        driver: Arc<D>,
        store: &'a mut S,
        instance: InstanceHandle,
        config: Config,
        timeout: Duration,
    ) -> Result<Self, Outcome> {
        Self::recover_with_wait_clock(
            driver,
            store,
            instance,
            config,
            timeout,
            Arc::new(SystemWaitClock),
        )
    }

    pub fn recover_with_wait_clock(
        driver: Arc<D>,
        store: &'a mut S,
        instance: InstanceHandle,
        config: Config,
        timeout: Duration,
        wait_clock: Arc<dyn DriverWaitClock>,
    ) -> Result<Self, Outcome> {
        if instance.id != config.target.workload
            || instance.installation != config.target.installation
        {
            return Err(Outcome::WrongTarget);
        }
        let lease = claim(&instance)?;
        let managed = config.protected && config.has_other_node;
        let record = if managed { store.load().ok() } else { None };
        let target = config.target;
        let machine = Machine::recover(config, Instant(0), record.as_ref());
        let owner = machine.durable().map(|record| record.supervisor_token);
        let containment = owner.or_else(|| {
            managed
                .then(|| store.containment().ok())
                .flatten()
                .filter(|record| record.target == target)
                .map(|record| record.supervisor_token)
        });
        let mut binding = Self {
            driver,
            store,
            instance,
            owner,
            containment,
            machine,
            timeout,
            offline: None,
            wait_clock,
            lease,
            pending_mutation: None,
            late_generation: None,
            escalation: None,
            storage_stops: VecDeque::new(),
            storage_stop_count: 0,
        };
        if !binding.machine.managed() {
            return Ok(binding);
        }
        if let Some(record) = binding.machine.startup_record() {
            if binding.save(&record).is_ok() {
                binding.machine.startup_committed();
            }
        }
        match binding.call(timeout, |driver, _| driver.stop_bound()) {
            Ok(bound) if bound <= binding.machine.stop_bound() && !timeout.is_zero() => {
                binding.dispatch(Event::Tick);
            }
            Ok(_) => {
                binding.disable(Outcome::InvalidDeadline);
            }
            Err(_) => {
                binding.disable(Outcome::DriverTimedOut);
            }
        }
        if let Ok(evidence) = binding.expiry_evidence() {
            if let Some(latest) = evidence.last() {
                binding.machine.expiry_saved(*latest);
            }
        }
        Ok(binding)
    }

    /// Run one binding on its own thread. The runner receives its recovered
    /// binding and owns event delivery and deadline ticks for this instance.
    pub fn spawn<T: Send + 'static>(
        driver: Arc<D>,
        mut store: S,
        instance: InstanceHandle,
        config: Config,
        timeout: Duration,
        run: impl for<'store> FnOnce(DriverBinding<'store, D, S>) -> T + Send + 'static,
    ) -> std::io::Result<std::thread::JoinHandle<Result<T, Outcome>>>
    where
        S: Send + 'static,
    {
        std::thread::Builder::new().spawn(move || {
            // Use the binding associated with the store's actual loan lifetime.
            DriverBinding::recover(driver, &mut store, instance, config, timeout).map(run)
        })
    }

    /// Register a new heartbeat before exposing it, or recover the original
    /// bytes' inputs for a retry of the same outstanding challenge.
    fn record_request(&mut self, retry: Option<u64>) -> Result<Heartbeat, Outcome> {
        if let Some(outcome) = self.offline {
            return Err(outcome);
        }
        if !self.machine.managed() {
            return Err(Outcome::Unmanaged);
        }
        let now = self.clock().inspect_err(|&outcome| {
            self.disable(outcome);
        })?;
        let (heartbeat, record) =
            self.machine
                .prepare_heartbeat(now, retry)
                .inspect_err(|&outcome| {
                    if outcome == Outcome::ClockUncertain {
                        self.disable(outcome);
                    }
                })?;
        if let Some(record) = record {
            if self.save_renewal_state(record).is_err() {
                return Err(Outcome::DurableStateUnavailable);
            }
        }
        Ok(heartbeat)
    }

    /// Feed authenticated applied configuration from the control client.
    /// Verification of an individual reply cannot set this input.
    pub fn apply_renewal_configuration(
        &mut self,
        config: Option<ConfigurationInput<'_>>,
    ) -> Result<(), Outcome> {
        if let Some(outcome) = self.offline {
            return Err(outcome);
        }
        let trust = config
            .map(ConfigurationInput::verify)
            .transpose()
            .map_err(|_| Outcome::WrongRenewalPolicy)?;
        if let Some(record) = self.machine.apply_renewal_trust(trust)? {
            self.save_renewal_state(record)?;
        }
        Ok(())
    }

    fn save_renewal_state(&mut self, record: Record) -> Result<(), Outcome> {
        if self.save(&record).is_err() {
            let decision = self.machine.persistence_failed();
            self.drive(decision);
            self.flush_expiry();
            return Err(Outcome::DurableStateUnavailable);
        }
        self.machine.renewal_state_committed(record);
        Ok(())
    }

    pub fn record_placement_request(&mut self) -> Result<Request, Outcome> {
        if let Some(outcome) = self.offline {
            return Err(outcome);
        }
        if !self.machine.managed() {
            return Err(Outcome::Unmanaged);
        }
        let now = self.clock().inspect_err(|&outcome| {
            self.disable(outcome);
        })?;
        let record = match self.machine.prepare_request(now) {
            Err(Outcome::ClockUncertain) => {
                self.disable(Outcome::ClockUncertain);
                return Err(Outcome::ClockUncertain);
            }
            result => result?,
        };
        if self.save(&record).is_err() {
            let decision = self.machine.persistence_failed();
            self.drive(decision);
            return Err(Outcome::DurableStateUnavailable);
        }
        Ok(self.machine.request_committed(record))
    }

    pub fn dispatch(&mut self, event: Event<'_>) -> Dispatch {
        if matches!(event, Event::Renewal(_)) && self.report().inventory.state() == VmState::Running
        {
            let checked = self.dispatch(Event::Tick);
            if checked.outcome.is_some() {
                return checked;
            }
            if checked.report.inventory.state() != VmState::Running {
                return self.result(Some(Outcome::WrongExecution));
            }
        }
        if let Some(outcome) = self.offline {
            if event == Event::Tick {
                self.escalate(self.machine.report().inventory.generation(), outcome);
                self.flush_expiry();
            }
            return self.result(Some(outcome));
        }
        if !self.machine.managed() {
            return self.result(Some(Outcome::Unmanaged));
        }
        let now = match self.clock() {
            Ok(now) => now,
            Err(outcome) => return self.disable(outcome),
        };
        let decision = self.machine.step(now, event);
        let mut result = self.drive(decision);
        self.flush_expiry();
        if let Some(record) = self.machine.report_to_persist() {
            if self.save(&record).is_err() {
                let decision = self.machine.persistence_failed();
                result = self.drive(decision);
            } else {
                self.machine.report_saved(record);
            }
        }
        self.result(result.outcome)
    }

    fn flush_expiry(&mut self) {
        if let Some(expiry) = self.machine.pending_expiry() {
            if self
                .guard_storage(|store| store.save_expiry(expiry))
                .is_ok()
            {
                self.machine.expiry_saved(expiry);
            }
        }
    }

    /// Read the oldest batch of unacknowledged durable occurrences.
    pub fn expiry_evidence(&self) -> Result<Vec<ProtectedLeaseExpired>, RecordError> {
        self.store.load_expiries()
    }

    /// Acknowledge the processed prefix of the last batch, through this occurrence.
    pub fn acknowledge_expiries(
        &mut self,
        through: ProtectedLeaseExpired,
    ) -> Result<(), RecordError> {
        self.guard_storage(|store| store.acknowledge_expiries(through))
    }

    /// Call before ordinary reconciliation requests a driver start. Protected
    /// starts require separate placement authority through this supervisor.
    pub fn allow_reconciler_start(&self) -> Result<(), Outcome> {
        if self.machine.managed() {
            Err(Outcome::StartRefused)
        } else {
            Ok(())
        }
    }

    pub fn report(&self) -> Report {
        self.machine.report()
    }

    fn result(&self, outcome: Option<Outcome>) -> Dispatch {
        Dispatch {
            report: self.report(),
            outcome,
        }
    }

    fn clock(&self) -> Result<Instant, Outcome> {
        let reading = self
            .call(self.timeout, |driver, _| driver.continuous_now())
            .map_err(|_| Outcome::DriverTimedOut)?
            .map_err(|_| Outcome::ClockUncertain)?;
        u64::try_from(reading.elapsed().as_nanos())
            .map(Instant)
            .map_err(|_| Outcome::ClockUncertain)
    }

    fn drive(&mut self, mut decision: Decision) -> Dispatch {
        let mut outcome = decision.outcome;
        while let Some(command) = decision.command {
            if matches!(command, Command::EmergencyStop(_)) {
                return self.disable(outcome.unwrap_or(Outcome::ClockUncertain));
            }
            // The machine already made the inventory uncertain. Make that
            // durable first, so no saved report predates this dispatch.
            if Machine::report_precedes(command) {
                if let Some(record) = self.machine.report_to_persist() {
                    if self.save(&record).is_err() {
                        decision = self.machine.dispatch_unrecorded();
                        outcome = decision.outcome.or(outcome);
                        continue;
                    }
                    self.machine.report_saved(record);
                }
            }
            let armed = self.report().inventory.armed().map(|arm| arm.deadline.due);
            let execution_due = match command {
                Command::Arm { deadline, .. } => {
                    Some(armed.map_or(deadline.due, |old| old.min(deadline.due)))
                }
                Command::Resume(_) => Some(armed.expect("resume requires an arm")),
                _ => None,
            };
            let mut in_time = true;
            if let Some(due) = execution_due {
                let now = match self.clock() {
                    Ok(now) => now,
                    Err(outcome) => return self.disable(outcome),
                };
                if !self.machine.note_clock(now) {
                    return self.disable(Outcome::ClockUncertain);
                }
                in_time = now < due;
            }
            let completion = if in_time {
                match self.execute(command) {
                    Ok(completion) => completion,
                    Err(outcome) => return self.disable(outcome),
                }
            } else {
                Completion::Failed
            };
            let now = match self.clock() {
                Ok(now) => now,
                Err(outcome) => return self.disable(outcome),
            };
            decision = self.machine.complete(now, completion);
            outcome = decision.outcome.or(outcome);
        }
        self.result(outcome)
    }

    fn disable(&mut self, outcome: Outcome) -> Dispatch {
        self.offline = Some(outcome);
        let decision = if outcome == Outcome::ClockUncertain {
            self.machine.lose_clock()
        } else {
            self.machine.driver_timed_out()
        };
        if let Some(Command::EmergencyStop(generation)) = decision.command {
            self.escalate(generation, outcome);
        }
        self.result(Some(outcome))
    }

    fn escalate(&mut self, generation: Option<Uuid>, outcome: Outcome) {
        let report = self.report();
        if report.emergency_stop == Some(EmergencyStopResult::Driver(StopOutcome::Stopped))
            && report.emergency_generation == report.inventory.generation()
            && report.inventory.state() == VmState::Stopped
        {
            return;
        }
        if let Some(worker) = &self.pending_mutation {
            match worker.result.try_recv() {
                Ok(completion) => {
                    if let Completion::Started(generation) = completion {
                        self.late_generation = Some(generation);
                    }
                    self.pending_mutation = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.pending_mutation = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let late_generation = self.late_generation;
        let generation = late_generation.or(generation);
        if self.escalation.is_none() {
            let quiesced = self.pending_mutation.is_none();
            let displaced = report.superseded;
            let owner = self.containment;
            let worker = self.worker(move |driver, instance| {
                let stop = |generation| {
                    if displaced
                        .iter()
                        .any(|run| run.generation() == Some(generation))
                    {
                        return EmergencyStopResult::GenerationUnknown;
                    }
                    match contain(&*driver, owner, |driver| {
                        driver.force_stop(&RunRef {
                            instance: instance.clone(),
                            generation,
                        })
                    }) {
                        Ok(stop) => EmergencyStopResult::Driver(stop),
                        Err(error) => EmergencyStopResult::DriverError(error),
                    }
                };
                let generation = if quiesced {
                    // Even a known prior handle can refer to an older generation.
                    match observe(&*driver, owner, &instance) {
                        Ok(obs)
                            if obs.state == VmState::Stopped
                                && obs.generation.is_some()
                                && late_generation
                                    .is_none_or(|late| obs.generation == Some(late)) =>
                        {
                            return (
                                obs.generation,
                                EmergencyStopResult::Driver(StopOutcome::Stopped),
                            );
                        }
                        Ok(obs)
                            if late_generation.is_some() && obs.generation != late_generation =>
                        {
                            // Stop the late run by its returned identity. A view
                            // of another generation cannot prove its absence.
                            let result = stop(late_generation.expect("late run"));
                            return (
                                late_generation,
                                if result == EmergencyStopResult::Driver(StopOutcome::Stopped) {
                                    EmergencyStopResult::GenerationUnknown
                                } else {
                                    result
                                },
                            );
                        }
                        Ok(obs) => obs.generation.or(generation),
                        Err(error) => {
                            let result = generation.map(stop);
                            return (
                                generation,
                                match result {
                                    None
                                    | Some(EmergencyStopResult::Driver(StopOutcome::Stopped)) => {
                                        EmergencyStopResult::DriverError(error)
                                    }
                                    Some(result) => result,
                                },
                            );
                        }
                    }
                } else {
                    generation
                };
                (
                    generation,
                    generation.map_or(EmergencyStopResult::GenerationUnknown, stop),
                )
            });
            self.escalation = worker.map(|worker| (worker, quiesced));
        }
        let stop_timeout = self.timeout.min(self.machine.stop_bound());
        let (generation, stop) = match &self.escalation {
            Some((worker, quiesced)) => match worker.wait(&*self.wait_clock, stop_timeout) {
                Ok((generation, stop)) => {
                    let quiesced = *quiesced;
                    self.escalation = None;
                    (
                        generation,
                        if quiesced {
                            stop
                        } else {
                            EmergencyStopResult::MutationPending
                        },
                    )
                }
                Err(()) => {
                    if worker.completed.try_recv() == Err(mpsc::TryRecvError::Disconnected) {
                        self.escalation = None;
                    }
                    (generation, EmergencyStopResult::TimedOut)
                }
            },
            None => (generation, EmergencyStopResult::TimedOut),
        };
        self.machine
            .emergency_result(generation, stop, outcome != Outcome::ClockUncertain);
        self.save_emergency_report();
    }

    fn save_emergency_report(&mut self) {
        // A grant write could have committed immediately before a clock failure.
        // Read the latest disk record so reporting cannot roll its floors back.
        let report = self.report();
        let pending_expiry = self.machine.pending_expiry();
        if let Ok(mut record) = self.store.load() {
            if record.target == report.target
                && record.process_counter == report.origin.supervisor
                && (record.last_report.as_ref() != Some(&report)
                    || record.pending_expiry != pending_expiry)
            {
                record.last_report = Some(report);
                record.outstanding = None;
                record.pending_expiry = pending_expiry;
                let _ = self.store.save(&record);
            }
        }
    }

    fn save(&mut self, record: &Record) -> Result<(), RecordError> {
        self.guard_storage(|store| store.save(record))
    }

    fn guard_storage(
        &mut self,
        write: impl FnOnce(&mut S) -> Result<(), RecordError>,
    ) -> Result<(), RecordError> {
        let report = self.machine.report();
        let (Some(generation), Some(deadline), Some(owner)) = (
            report.inventory.generation(),
            report.inventory.armed().map(|arm| arm.deadline),
            self.owner,
        ) else {
            return write(self.store);
        };
        let interval = self.timeout.min(self.machine.storage_poll_interval());
        let instance = self.instance.clone();
        let driver = &self.driver;
        let wait_clock = &self.wait_clock;
        // The worker shares neither the store nor the runner. The existing
        // arm is stable until the write finishes and the worker joins.
        std::thread::scope(|scope| {
            let (done, completed) = mpsc::channel();
            let guard =
                std::thread::Builder::new().spawn_scoped(scope, move || {
                    let run = RunRef {
                        instance,
                        generation,
                    };
                    let mut attempts = VecDeque::new();
                    let mut count = 0_u64;
                    loop {
                        if wait_clock.wait_for_save(&completed, interval) {
                            break;
                        }
                        let Some(now) = driver.continuous_now().ok().and_then(|now| {
                            u64::try_from(now.elapsed().as_nanos()).ok().map(Instant)
                        }) else {
                            // The native watchdog retains the arm if this clock
                            // read fails. Never infer expiry from a failed read.
                            continue;
                        };
                        if now < deadline.due {
                            continue;
                        }
                        let result = driver.for_supervisor(&owner).force_stop(&run);
                        count = count.saturating_add(1);
                        push_storage_stop(
                            &mut attempts,
                            StorageStopAttempt {
                                generation,
                                started: now,
                                result,
                            },
                        );
                        if result == Ok(StopOutcome::Stopped) {
                            break;
                        }
                    }
                    (count, attempts)
                })?;
            let saved = write(self.store);
            let _ = done.send(());
            let (count, attempts) = guard
                .join()
                .map_err(|_| std::io::Error::other("storage stop worker failed"))?;
            self.storage_stop_count = self.storage_stop_count.saturating_add(count);
            for attempt in attempts {
                push_storage_stop(&mut self.storage_stops, attempt);
            }
            if count > 0 {
                Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into())
            } else {
                saved
            }
        })
    }

    /// Total attempts and the most recent results, oldest first.
    pub fn storage_stop_attempts(&self) -> (u64, &VecDeque<StorageStopAttempt>) {
        (self.storage_stop_count, &self.storage_stops)
    }

    fn worker<T: Send + 'static>(
        &self,
        call: impl FnOnce(Arc<D>, InstanceHandle) -> T + Send + 'static,
    ) -> Option<Worker<T>> {
        let (send, receive) = mpsc::sync_channel(1);
        let (complete, completed) = mpsc::channel();
        let driver = Arc::clone(&self.driver);
        let lease = Arc::clone(&self.lease);
        let instance = self.instance.clone();
        std::thread::Builder::new()
            .spawn(move || {
                let value = call(driver, instance);
                drop(lease);
                let _ = send.send(value);
                let _ = complete.send(());
            })
            .ok()?;
        Some(Worker {
            result: receive,
            completed,
        })
    }

    fn call<T: Send + 'static>(
        &self,
        timeout: Duration,
        call: impl FnOnce(Arc<D>, InstanceHandle) -> T + Send + 'static,
    ) -> Result<T, ()> {
        self.worker(call)
            .ok_or(())?
            .wait(&*self.wait_clock, timeout)
    }

    fn execute(&mut self, command: Command) -> Result<Completion, Outcome> {
        if command == Command::Persist {
            let record = self.machine.record_to_commit().expect("pending record");
            return Ok(match self.save(&record) {
                Ok(()) => Completion::Persisted,
                Err(_) => Completion::Failed,
            });
        }
        let timeout = if matches!(command, Command::ForceStop(_)) {
            self.timeout.min(self.machine.stop_bound())
        } else {
            self.timeout
        };
        let (owner, containment) = (self.owner, self.containment);
        let worker = self
            .worker(move |driver, instance| {
                let driver = &*driver;
                let run = |generation| RunRef {
                    instance: instance.clone(),
                    generation,
                };
                match command {
                    Command::Observe => observe(driver, containment, &instance)
                        .map(Completion::Observed)
                        .unwrap_or(Completion::Failed),
                    Command::StartPaused => {
                        scoped(driver, owner, |driver| driver.start_paused(&instance))
                            .map(|run| Completion::Started(run.generation))
                            .unwrap_or(Completion::Failed)
                    }
                    Command::Arm {
                        generation,
                        epoch,
                        deadline,
                        ..
                    } => {
                        let instant =
                            ContinuousInstant::from_elapsed(Duration::from_nanos(deadline.due.0));
                        acknowledge(scoped(driver, owner, |driver| {
                            driver.arm_deadline(&run(generation), instant, epoch)
                        }))
                    }
                    Command::Pause(generation) => {
                        acknowledge(contain(driver, containment, |driver| {
                            driver.pause(&run(generation))
                        }))
                    }
                    Command::Resume(generation) => acknowledge(scoped(driver, owner, |driver| {
                        driver.resume(&run(generation))
                    })),
                    Command::ForceStop(generation) => settle(
                        contain(driver, containment, |driver| {
                            driver.force_stop(&run(generation))
                        }),
                        Completion::Stopped,
                    ),
                    Command::Persist | Command::EmergencyStop(_) => {
                        unreachable!("command is handled outside the driver worker")
                    }
                }
            })
            .ok_or(Outcome::DriverTimedOut)?;
        match worker.wait(&*self.wait_clock, timeout) {
            Ok(completion) => Ok(completion),
            Err(()) => {
                if command != Command::Observe {
                    self.pending_mutation = Some(worker);
                }
                Err(Outcome::DriverTimedOut)
            }
        }
    }
}

/// Calls that can grant execution (start, arm and resume) require the
/// supervisor token.
fn scoped<D: Driver, T>(
    driver: &D,
    owner: Option<SupervisorToken>,
    call: impl FnOnce(&dyn Driver) -> canaveral_vm::Result<T>,
) -> canaveral_vm::Result<T> {
    match owner {
        Some(owner) => call(&*driver.for_supervisor(&owner)),
        None => Err(DriverError::Refused(ErrorCode::SupervisorTokenRequired)),
    }
}

/// Containment calls (pause and stop) use the token-scoped handle. Without a
/// token, or when the driver reports that the instance has no matching
/// verifier, they use an ordinary handle. The driver accepts that only for
/// an instance prepared before ownership enforcement, so a surviving legacy
/// run is stopped rather than left to the watchdog. A protected instance
/// refuses it, which keeps the stop uncertain.
fn contain<D: Driver, T>(
    driver: &D,
    owner: Option<SupervisorToken>,
    call: impl Fn(&dyn Driver) -> canaveral_vm::Result<T>,
) -> canaveral_vm::Result<T> {
    let Some(owner) = owner else {
        return call(driver);
    };
    match call(&*driver.for_supervisor(&owner)) {
        Err(DriverError::Refused(ErrorCode::SupervisorTokenMismatch)) => call(driver),
        result => result,
    }
}

/// Observation changes no execution authority. The scoped handle sees a
/// protected run's live state; an ordinary handle sees it as unknown.
fn observe<D: Driver>(
    driver: &D,
    owner: Option<SupervisorToken>,
    instance: &InstanceHandle,
) -> canaveral_vm::Result<Observation> {
    match owner {
        Some(owner) => driver.for_supervisor(&owner).observe(instance),
        None => driver.observe(instance),
    }
}

fn push_storage_stop(attempts: &mut VecDeque<StorageStopAttempt>, attempt: StorageStopAttempt) {
    if attempts.len() == STORAGE_STOP_HISTORY {
        attempts.pop_front();
    }
    attempts.push_back(attempt);
}

fn acknowledge(result: canaveral_vm::Result<()>) -> Completion {
    settle(result, |()| Completion::Acknowledged)
}

/// A run mutation's result. The driver contract refuses a stale generation
/// before changing the current run, so that refusal is kept apart: retrying
/// it cannot succeed and the machine reconciles by observing. Every other
/// error, including other refusals, leaves the outcome for the machine to
/// treat as unknown.
fn settle<T>(result: canaveral_vm::Result<T>, done: impl FnOnce(T) -> Completion) -> Completion {
    match result {
        Ok(value) => done(value),
        Err(DriverError::Refused(ErrorCode::StaleRun)) => Completion::StaleRun,
        Err(_) => Completion::Failed,
    }
}
