use crate::{
    Command, Completion, Decision, Event, Instant, Machine, Outcome, Report, Request, Store,
};
use canaveral_vm::{ContinuousInstant, Driver, InstanceHandle, RunRef};
use std::time::Duration;
use uuid::Uuid;

#[derive(Clone, Copy, Debug)]
pub struct Dispatch {
    pub report: Report,
    pub outcome: Option<Outcome>,
}

/// Serial executor for one owned VM. The driver retains an armed deadline
/// independently. Keep this binding off the daemon's execution path.
pub struct DriverBinding<'a, D, S> {
    driver: &'a D,
    store: &'a mut S,
    instance: &'a InstanceHandle,
    machine: Machine,
}

impl<'a, D: Driver, S: Store> DriverBinding<'a, D, S> {
    pub fn new(
        driver: &'a D,
        store: &'a mut S,
        instance: &'a InstanceHandle,
        machine: Machine,
    ) -> Result<Self, Outcome> {
        let target = machine.report().target;
        if instance.id != target.workload || instance.installation != target.installation {
            return Err(Outcome::WrongTarget);
        }
        if machine.managed() && driver.stop_bound() > machine.stop_bound() {
            return Err(Outcome::InvalidDeadline);
        }
        let mut binding = Self {
            driver,
            store,
            instance,
            machine,
        };
        binding.dispatch(Event::Tick);
        Ok(binding)
    }

    pub fn record_request(&mut self) -> Result<Request, Outcome> {
        if !self.machine.managed() {
            return Err(Outcome::Unmanaged);
        }
        let Some(now) = self.clock() else {
            self.lose_clock();
            return Err(Outcome::ClockUncertain);
        };
        let request = self.machine.record_request(now);
        if request == Err(Outcome::ClockUncertain) {
            self.lose_clock();
        }
        request
    }

    pub fn dispatch(&mut self, event: Event<'_>) -> Dispatch {
        if !self.machine.managed() {
            return Dispatch {
                report: self.machine.report(),
                outcome: Some(Outcome::Unmanaged),
            };
        }
        let Some(now) = self.clock() else {
            return self.lose_clock();
        };
        let decision = self.machine.step(now, event);
        let mut dispatch = self.drive(decision);
        if let Some(record) = self.machine.report_to_persist() {
            if self.store.save(&record).is_err() {
                let decision = self.machine.persistence_failed();
                dispatch = self.drive(decision);
            } else {
                self.machine.report_saved(record);
            }
        }
        dispatch
    }

    pub fn report(&self) -> Report {
        self.machine.report()
    }

    fn clock(&self) -> Option<Instant> {
        let reading = self.driver.continuous_now().ok()?;
        u64::try_from(reading.elapsed().as_nanos())
            .ok()
            .map(Instant)
    }

    fn drive(&mut self, mut decision: Decision) -> Dispatch {
        let mut outcome = decision.outcome;
        while let Some(command) = decision.command {
            if let Command::EmergencyStop(generation) = command {
                return self.emergency_stop(generation);
            }
            let execution_due = match command {
                Command::Arm { deadline, .. } => Some(
                    self.machine
                        .report()
                        .armed
                        .map_or(deadline.due, |old| old.due.min(deadline.due)),
                ),
                Command::Resume(_) => Some(
                    self.machine
                        .report()
                        .armed
                        .expect("resume requires an arm")
                        .due,
                ),
                _ => None,
            };
            let completion = if let Some(due) = execution_due {
                let Some(now) = self.clock() else {
                    return self.lose_clock();
                };
                if !self.machine.note_clock(now) {
                    return self.lose_clock();
                }
                if now < due {
                    self.execute(command)
                } else {
                    Completion::Failed
                }
            } else {
                self.execute(command)
            };
            let Some(now) = self.clock() else {
                return self.lose_clock();
            };
            decision = self.machine.complete(now, completion);
            outcome = decision.outcome.or(outcome);
        }
        Dispatch {
            report: self.machine.report(),
            outcome,
        }
    }

    fn lose_clock(&mut self) -> Dispatch {
        let decision = self.machine.lose_clock();
        self.drive(decision)
    }

    fn emergency_stop(&self, generation: Option<Uuid>) -> Dispatch {
        let generation = generation.or_else(|| {
            self.driver
                .observe(self.instance)
                .ok()
                .and_then(|obs| obs.generation)
        });
        if let Some(generation) = generation {
            let _ = self.driver.force_stop(&self.run(generation));
        }
        Dispatch {
            report: self.machine.report(),
            outcome: Some(Outcome::ClockUncertain),
        }
    }

    fn run(&self, generation: Uuid) -> RunRef {
        RunRef {
            instance: self.instance.clone(),
            generation,
        }
    }

    fn execute(&mut self, command: Command) -> Completion {
        match command {
            Command::Observe => self
                .driver
                .observe(self.instance)
                .map(Completion::Observed)
                .unwrap_or(Completion::Failed),
            Command::Persist => match self
                .store
                .save(&self.machine.record_to_commit().expect("pending record"))
            {
                Ok(()) => Completion::Persisted,
                Err(_) => Completion::Failed,
            },
            Command::StartPaused => self
                .driver
                .start_paused(self.instance)
                .map(|run| Completion::Started(run.generation))
                .unwrap_or(Completion::Failed),
            Command::Arm {
                generation,
                epoch,
                deadline,
                ..
            } => {
                let instant = ContinuousInstant::from_elapsed(Duration::from_nanos(deadline.due.0));
                acknowledge(
                    self.driver
                        .arm_deadline(&self.run(generation), instant, epoch),
                )
            }
            Command::Pause(generation) => acknowledge(self.driver.pause(&self.run(generation))),
            Command::Resume(generation) => acknowledge(self.driver.resume(&self.run(generation))),
            Command::ForceStop(generation) => self
                .driver
                .force_stop(&self.run(generation))
                .map(Completion::Stopped)
                .unwrap_or(Completion::Failed),
            Command::EmergencyStop(_) => unreachable!("emergency stop bypasses the clock"),
        }
    }
}

fn acknowledge(result: canaveral_vm::Result<()>) -> Completion {
    if result.is_ok() {
        Completion::Acknowledged
    } else {
        Completion::Failed
    }
}
