use crate::{
    Command, Completion, Config, Decision, EmergencyStopResult, Event, Instant, Machine, Outcome,
    Report, Request, Store,
};
use canaveral_vm::{
    ContinuousInstant, Driver, DriverError, ErrorCode, InstanceHandle, Observation, RunRef,
    StopOutcome, SupervisorToken, VmState,
};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::Duration;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct Dispatch {
    pub report: Report,
    pub outcome: Option<Outcome>,
}

type StopResult = (Option<Uuid>, EmergencyStopResult);

/// Controls the wait budget independently of the VM's authority clock.
pub trait DriverWaitClock: Send + Sync {
    fn wait(&self, completed: &mpsc::Receiver<()>, budget: Duration) -> bool;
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
}

impl<'a, D: Driver + 'static, S: Store> DriverBinding<'a, D, S> {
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
        };
        if !binding.machine.managed() {
            return Ok(binding);
        }
        if let Some(record) = binding.machine.startup_record() {
            if binding.store.save(&record).is_ok() {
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

    pub fn record_request(&mut self) -> Result<Request, Outcome> {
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
        if self.store.save(&record).is_err() {
            let decision = self.machine.persistence_failed();
            self.drive(decision);
            return Err(Outcome::DurableStateUnavailable);
        }
        Ok(self.machine.request_committed(record))
    }

    pub fn dispatch(&mut self, event: Event<'_>) -> Dispatch {
        if let Some(outcome) = self.offline {
            if event == Event::Tick {
                self.escalate(self.machine.report().inventory.generation(), outcome);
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
        if let Some(record) = self.machine.report_to_persist() {
            if self.store.save(&record).is_err() {
                let decision = self.machine.persistence_failed();
                result = self.drive(decision);
            } else {
                self.machine.report_saved(record);
            }
        }
        result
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
                    if self.store.save(&record).is_err() {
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
        if let Ok(mut record) = self.store.load() {
            if record.target == report.target
                && record.process_counter == report.origin.supervisor
                && record.last_report.as_ref() != Some(&report)
            {
                record.last_report = Some(report);
                record.outstanding = None;
                let _ = self.store.save(&record);
            }
        }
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
            return Ok(match self.store.save(&record) {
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
