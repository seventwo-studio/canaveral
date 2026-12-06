use crate::{
    Command, Completion, Config, Decision, EmergencyStopResult, Event, Instant, Machine, Outcome,
    Report, Request, Store,
};
use canaveral_vm::{
    ContinuousInstant, Driver, DriverError, ErrorCode, InstanceHandle, RunRef, StopOutcome,
    SupervisorToken,
};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use uuid::Uuid;

#[derive(Clone, Copy, Debug)]
pub struct Dispatch {
    pub report: Report,
    pub outcome: Option<Outcome>,
}

type StopResult = (Option<Uuid>, EmergencyStopResult);

/// One isolated executor per owned VM. A timed-out driver worker is never
/// reused. An independent escalation worker can still attempt physical stop.
pub struct DriverBinding<'a, D, S> {
    driver: Arc<D>,
    store: &'a mut S,
    instance: InstanceHandle,
    owner: Option<SupervisorToken>,
    machine: Machine,
    timeout: Duration,
    offline: Option<Outcome>,
    escalation: Option<mpsc::Receiver<StopResult>>,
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
        if instance.id != config.target.workload
            || instance.installation != config.target.installation
        {
            return Err(Outcome::WrongTarget);
        }
        let record = if config.protected && config.has_other_node {
            store.load().ok().filter(|record| {
                record.target == config.target && record.supervisor_token.is_some()
            })
        } else {
            None
        };
        let machine = Machine::recover(config, Instant(0), record.as_ref());
        let mut binding = Self {
            driver,
            owner: record.as_ref().and_then(|record| record.supervisor_token),
            store,
            instance,
            machine,
            timeout,
            offline: None,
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
                self.escalate(self.machine.report().inventory.generation, outcome);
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
            let execution_due = match command {
                Command::Arm { deadline, .. } => Some(
                    self.report()
                        .armed
                        .map_or(deadline.due, |old| old.due.min(deadline.due)),
                ),
                Command::Resume(_) => {
                    Some(self.report().armed.expect("resume requires an arm").due)
                }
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
        if self.report().emergency_stop == Some(EmergencyStopResult::Driver(StopOutcome::Stopped)) {
            return;
        }
        if self.escalation.is_none() {
            let owner = self.owner;
            self.escalation = self.worker(move |driver, instance| {
                let generation = generation.or_else(|| {
                    driver
                        .observe(&instance)
                        .ok()
                        .and_then(|obs| obs.generation)
                });
                let stop = match generation {
                    Some(generation) => match owner
                        .ok_or(DriverError::Refused(ErrorCode::SupervisorTokenRequired))
                        .and_then(|owner| {
                            driver.for_supervisor(&owner).force_stop(&RunRef {
                                instance,
                                generation,
                            })
                        }) {
                        Ok(stop) => EmergencyStopResult::Driver(stop),
                        Err(error) => EmergencyStopResult::DriverError(error),
                    },
                    None => EmergencyStopResult::GenerationUnknown,
                };
                (generation, stop)
            });
        }
        if let Some(worker) = &self.escalation {
            let stop_timeout = self.timeout.min(self.machine.stop_bound());
            let (generation, stop) = match worker.recv_timeout(stop_timeout) {
                Ok(result) => {
                    self.escalation = None;
                    result
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.escalation = None;
                    (generation, EmergencyStopResult::TimedOut)
                }
                // The worker still owns the attempt. A later tick collects
                // its proof or retries a completed, inconclusive attempt.
                Err(mpsc::RecvTimeoutError::Timeout) => (generation, EmergencyStopResult::TimedOut),
            };
            self.machine
                .emergency_result(generation, stop, outcome != Outcome::ClockUncertain);
            self.save_emergency_report();
        }
    }

    fn save_emergency_report(&mut self) {
        // A grant write could have committed immediately before a clock failure.
        // Read the latest disk record so reporting cannot roll its floors back.
        let report = self.report();
        if let Ok(mut record) = self.store.load() {
            if record.target == report.target
                && record.process_counter == report.origin.supervisor
                && record.last_report != Some(report)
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
    ) -> Option<mpsc::Receiver<T>> {
        let (send, receive) = mpsc::sync_channel(1);
        let driver = Arc::clone(&self.driver);
        let instance = self.instance.clone();
        std::thread::Builder::new()
            .spawn(move || {
                let _ = send.send(call(driver, instance));
            })
            .ok()?;
        Some(receive)
    }

    fn call<T: Send + 'static>(
        &self,
        timeout: Duration,
        call: impl FnOnce(Arc<D>, InstanceHandle) -> T + Send + 'static,
    ) -> Result<T, ()> {
        self.worker(call)
            .ok_or(())?
            .recv_timeout(timeout)
            .map_err(|_| ())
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
        let owner = self.owner;
        self.call(timeout, move |driver, instance| {
            let run = |generation| RunRef {
                instance: instance.clone(),
                generation,
            };
            if matches!(command, Command::Observe) {
                return driver
                    .observe(&instance)
                    .map(Completion::Observed)
                    .unwrap_or(Completion::Failed);
            }
            let Some(owner) = owner else {
                return Completion::Failed;
            };
            let driver = driver.for_supervisor(&owner);
            match command {
                Command::StartPaused => driver
                    .start_paused(&instance)
                    .map(|run| Completion::Started(run.generation))
                    .unwrap_or(Completion::Failed),
                Command::Arm {
                    generation,
                    epoch,
                    deadline,
                    ..
                } => {
                    let instant =
                        ContinuousInstant::from_elapsed(Duration::from_nanos(deadline.due.0));
                    acknowledge(driver.arm_deadline(&run(generation), instant, epoch))
                }
                Command::Pause(generation) => acknowledge(driver.pause(&run(generation))),
                Command::Resume(generation) => acknowledge(driver.resume(&run(generation))),
                Command::ForceStop(generation) => driver
                    .force_stop(&run(generation))
                    .map(Completion::Stopped)
                    .unwrap_or(Completion::Failed),
                Command::Observe | Command::Persist | Command::EmergencyStop(_) => {
                    unreachable!("command is handled outside the driver worker")
                }
            }
        })
        .map_err(|_| Outcome::DriverTimedOut)
    }
}

fn acknowledge(result: canaveral_vm::Result<()>) -> Completion {
    if result.is_ok() {
        Completion::Acknowledged
    } else {
        Completion::Failed
    }
}
