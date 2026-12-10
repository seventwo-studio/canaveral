use crate::inventory::{Arm, Dispatched, Inventory};
use crate::{Deadline, Instant, Record, Timing};
use canaveral_vm::{DriverError, Observation, StopOutcome, VmState};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Target {
    pub installation: Uuid,
    pub host: Uuid,
    pub workload: Uuid,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Placement {
    pub epoch: u64,
    pub incarnation: u64,
    pub generation: u64,
}

/// The boot identifies the clock epoch. The supervisor counter is allocated on disk.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClockOrigin {
    pub boot: Uuid,
    pub supervisor: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Request {
    pub origin: ClockOrigin,
    pub challenge: u64,
    pub sent: Instant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Grant {
    pub target: Target,
    pub placement: Placement,
    pub request: Request,
    pub duration_ns: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AppliedPlacement {
    pub target: Target,
    pub placement: Placement,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Admission {
    pub target: Target,
    pub placement: Placement,
    pub admitted: bool,
    pub applied_revocation: u64,
    pub required_revocation: u64,
}

/// An assertion by the trusted control client, which must verify all three
/// inputs independently. There is deliberately no deserialization path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VerifiedEnvelope {
    grant: Grant,
    applied: AppliedPlacement,
    admission: Admission,
}

impl VerifiedEnvelope {
    pub fn from_verified(grant: Grant, applied: AppliedPlacement, admission: Admission) -> Self {
        Self {
            grant,
            applied,
            admission,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnsupportedAuthority {
    Promise,
    Membership,
    Recovery,
    Maintenance,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event<'a> {
    Tick,
    PrepareSleep,
    Wake,
    Start,
    Authority(&'a VerifiedEnvelope),
    Unsupported(UnsupportedAuthority),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Condition {
    DurableStateUnavailable,
    ClockUncertain,
    InventoryUnknown,
    StopUnconfirmed,
    ExitWithoutHaltProof,
    UnannouncedWake,
    LatePause,
    StopBoundUnproven,
    UnexpectedExecution,
    DriverOperationFailed,
    /// The driver refused a run as no longer current while its halt was
    /// unproven. Admission stays closed until a reboot or operator reset.
    RunSuperseded,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum EmergencyStopResult {
    Driver(StopOutcome),
    DriverError(DriverError),
    GenerationUnknown,
    MutationPending,
    TimedOut,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Report {
    pub target: Target,
    pub origin: ClockOrigin,
    pub placement: Option<Placement>,
    pub authority: Option<Deadline>,
    /// The run, its state and every piece of evidence about it, keyed by
    /// its generation. No evidence lives outside it.
    pub inventory: Inventory,
    /// A run the driver no longer treats as current, whose halt was never
    /// proven. Its whole value is kept unchanged and none of it describes the
    /// current run. While it is set the workload cannot be admitted.
    pub superseded: Option<Inventory>,
    pub emergency_stop: Option<EmergencyStopResult>,
    pub condition: Option<Condition>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Accepted(Deadline),
    Replay(Deadline),
    Unmanaged,
    NotSupportedYet(UnsupportedAuthority),
    NoOutstandingRequest,
    ForeignOrigin,
    WrongTarget,
    StalePlacement,
    InvalidPlacementEvidence,
    AdmissionNotCurrent,
    RevocationsMissing,
    InvalidDeadline,
    Expired,
    NonForwardDeadline,
    StartRefused,
    ClockUncertain,
    DurableStateUnavailable,
    DriverTimedOut,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command {
    Observe,
    Persist,
    StartPaused,
    Arm {
        generation: Uuid,
        epoch: u64,
        deadline: Deadline,
        resume_after_arm: bool,
    },
    Pause(Uuid),
    Resume(Uuid),
    ForceStop(Uuid),
    /// An independent stop attempt. The executor records proof without inventing timestamps.
    EmergencyStop(Option<Uuid>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Completion {
    Observed(Observation),
    Persisted,
    Started(Uuid),
    Acknowledged,
    Stopped(StopOutcome),
    /// The driver refused the run as no longer the instance's current run,
    /// without changing anything.
    StaleRun,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Decision {
    pub command: Option<Command>,
    pub outcome: Option<Outcome>,
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub target: Target,
    pub boot: Uuid,
    pub timing: Timing,
    pub protected: bool,
    pub has_other_node: bool,
}

pub struct Machine {
    target: Target,
    origin: ClockOrigin,
    timing: Timing,
    managed: bool,
    blocked: bool,
    now: Instant,
    next_challenge: u64,
    outstanding: Option<Request>,
    last_replay: Option<(VerifiedEnvelope, Deadline)>,
    durable: Option<Record>,
    staged: Option<Record>,
    pause_requested: Option<Instant>,
    // Authority usable for the current placement. Recovery never restores it.
    eligible: Option<Deadline>,
    pending: Option<Command>,
    // The run the driver just refused as stale, awaiting a fresh observation.
    refused: Option<Uuid>,
    sleeping: bool,
    report: Report,
}

impl Machine {
    pub fn recover(config: Config, now: Instant, record: Option<&Record>) -> Self {
        let Config {
            target,
            boot,
            timing,
            protected,
            has_other_node,
        } = config;
        let managed = protected && has_other_node;
        let durable = record.copied().filter(|record| record.target == target);
        let counter = durable.and_then(|record| record.process_counter.checked_add(1));
        let blocked = managed;
        let origin = ClockOrigin {
            boot,
            supervisor: counter.unwrap_or(0),
        };
        // A previous boot's generation is stopped, so only this boot's runs
        // carry over.
        let prior = durable
            .and_then(|record| record.last_report)
            .filter(|report| report.origin.boot == origin.boot);
        let prior_run = prior.filter(|report| report.inventory.state() != VmState::Stopped);
        let superseded = prior.and_then(|report| report.superseded);
        Self {
            target,
            origin,
            timing,
            managed,
            blocked,
            now,
            next_challenge: 0,
            outstanding: None,
            last_replay: None,
            durable,
            staged: None,
            pause_requested: None,
            eligible: None,
            pending: None,
            refused: None,
            sleeping: false,
            report: Report {
                target,
                origin,
                placement: durable.map(|record| record.placement),
                authority: None,
                inventory: Inventory::recovered(prior_run.map(|report| report.inventory)),
                superseded,
                emergency_stop: None,
                condition: if blocked {
                    Some(Condition::DurableStateUnavailable)
                } else {
                    superseded.map(|_| Condition::RunSuperseded)
                },
            },
        }
    }

    pub fn startup_record(&self) -> Option<Record> {
        let mut record = self.durable?;
        if self.origin.supervisor == 0
            || !self.managed
            || record.process_counter >= self.origin.supervisor
        {
            return None;
        }
        record.process_counter = self.origin.supervisor;
        record.outstanding = None;
        Some(record)
    }

    /// Acknowledge only after the startup record has been durably saved.
    pub fn startup_committed(&mut self) {
        if let Some(record) = self.startup_record() {
            self.durable = Some(record);
            self.blocked = false;
            self.report.condition = self.report.superseded.map(|_| Condition::RunSuperseded);
        }
    }

    pub(crate) fn note_clock(&mut self, now: Instant) -> bool {
        if now < self.now {
            return false;
        }
        self.now = now;
        true
    }

    pub fn managed(&self) -> bool {
        self.managed
    }
    pub fn report(&self) -> Report {
        self.report
    }
    pub fn durable(&self) -> Option<Record> {
        self.durable
    }

    pub fn record_to_commit(&self) -> Option<Record> {
        self.staged
    }

    pub(crate) fn stop_bound(&self) -> std::time::Duration {
        std::time::Duration::from_nanos(self.timing.completion_host_ns())
    }

    pub(crate) fn report_to_persist(&self) -> Option<Record> {
        let mut record = self.durable?;
        let same = record.last_report.is_some_and(|previous| {
            previous
                .inventory
                .same_apart_from_sample(&self.report.inventory)
                && Report {
                    inventory: self.report.inventory,
                    ..previous
                } == self.report
        });
        if self.blocked || (same && record.outstanding == self.outstanding) {
            return None;
        }
        record.last_report = Some(self.report);
        record.outstanding = self.outstanding;
        Some(record)
    }

    pub(crate) fn report_saved(&mut self, record: Record) {
        self.durable = Some(record);
    }

    /// Whether the binding must persist the report before executing the
    /// pending command. Without it, a crash before the reply could leave a
    /// durable report that understates what may be running or armed.
    pub(crate) fn report_precedes(command: Command) -> bool {
        matches!(
            command,
            Command::StartPaused | Command::Arm { .. } | Command::Resume(_)
        )
    }

    /// The pending command was not dispatched because its report could not be
    /// persisted. The uncertain inventory stays until an observation.
    pub(crate) fn dispatch_unrecorded(&mut self) -> Decision {
        self.pending = None;
        self.persistence_failed()
    }

    /// Register before transmitting. A newer request supersedes the earlier one.
    pub fn prepare_request(&mut self, now: Instant) -> Result<Record, Outcome> {
        if !self.managed {
            return Err(Outcome::Unmanaged);
        }
        if !self.note_clock(now) {
            self.blocked = true;
            self.invalidate();
            return Err(Outcome::ClockUncertain);
        }
        if self.blocked {
            return Err(Outcome::DurableStateUnavailable);
        }
        if self.sleeping || self.pending.is_some() || !self.can_accept_at(now) {
            return Err(Outcome::StartRefused);
        }
        self.next_challenge = self
            .next_challenge
            .checked_add(1)
            .ok_or(Outcome::StartRefused)?;
        let request = Request {
            origin: self.origin,
            challenge: self.next_challenge,
            sent: now,
        };
        let mut record = self.durable.ok_or(Outcome::DurableStateUnavailable)?;
        record.outstanding = Some(request);
        Ok(record)
    }

    /// Expose the challenge only after its record has been committed.
    pub fn request_committed(&mut self, record: Record) -> Request {
        let request = record.outstanding.expect("prepared request");
        self.outstanding = Some(request);
        self.durable = Some(record);
        request
    }

    pub fn step(&mut self, now: Instant, event: Event<'_>) -> Decision {
        assert!(self.pending.is_none(), "complete the pending command first");
        if !self.managed {
            return Self::outcome(Outcome::Unmanaged);
        }
        if !self.note_clock(now) {
            return self.lose_clock();
        }

        if let Event::Unsupported(kind) = event {
            return Self::outcome(Outcome::NotSupportedYet(kind));
        }
        if self.expired(now)
            && !matches!(event, Event::Wake | Event::PrepareSleep)
            && !(event == Event::Tick && self.report.inventory.state() == VmState::Unknown)
        {
            let mut decision = self.fence(None);
            decision.outcome = Some(Outcome::Expired);
            return decision;
        }
        match event {
            Event::Tick => self.issue(Command::Observe),
            Event::PrepareSleep => self.prepare_sleep(),
            Event::Wake => self.wake(),
            Event::Start => self.start(),
            Event::Authority(envelope) => self.authority(*envelope),
            Event::Unsupported(_) => unreachable!(),
        }
    }

    pub fn complete(&mut self, now: Instant, result: Completion) -> Decision {
        let command = self
            .pending
            .take()
            .expect("completion requires a pending command");
        if !self.note_clock(now) {
            return self.lose_clock();
        }
        match (command, result) {
            (Command::Observe, Completion::Observed(observation)) => self.observed(observation),
            (Command::Observe, Completion::Failed) => self.fence(Some(Condition::InventoryUnknown)),
            (Command::Persist, Completion::Persisted) => {
                let record = self
                    .staged
                    .take()
                    .expect("record staged before persistence");
                self.persisted(record)
            }
            (Command::Persist, Completion::Failed) => self.persistence_failed(),
            (Command::StartPaused, Completion::Started(generation)) => {
                self.report.inventory.started(generation, now);
                self.arm_or_resume(generation, true)
            }
            (Command::StartPaused, Completion::Failed) => {
                self.invalidate();
                self.report.condition = Some(Condition::DriverOperationFailed);
                self.issue(Command::Observe)
            }
            (
                Command::Arm {
                    generation,
                    resume_after_arm,
                    ..
                },
                Completion::Acknowledged,
            ) => {
                let prior_expired = self.expired(now);
                self.report.inventory.arm_confirmed();
                if prior_expired || self.expired(now) {
                    return self.fence(None);
                }
                if resume_after_arm {
                    return self.issue(Command::Resume(generation));
                }
                Decision::default()
            }
            (Command::Pause(_), Completion::Acknowledged) => {
                self.report.inventory.paused(now);
                let pause_late = self.pause_requested.take().is_some_and(|requested| {
                    now.0 - requested.0 > self.timing.initiation_host_ns()
                });
                if pause_late || self.expired(now) {
                    return self.fence(Some(Condition::LatePause));
                }
                Decision::default()
            }
            (Command::Resume(_), Completion::Acknowledged) => {
                self.report.inventory.resumed(now);
                self.report.condition = None;
                if self.expired(now) {
                    return self.fence(None);
                }
                Decision::default()
            }
            (Command::ForceStop(_), Completion::Stopped(StopOutcome::Stopped)) => {
                self.stop_confirmed();
                Decision::default()
            }
            (Command::ForceStop(_), Completion::Stopped(StopOutcome::ExitedUnverified)) => {
                self.report.inventory.suspect(Some(now));
                self.report.condition = Some(Condition::ExitWithoutHaltProof);
                Decision::default()
            }
            (Command::ForceStop(_), Completion::Stopped(_) | Completion::Failed) => {
                self.report.inventory.suspect(Some(now));
                self.report.condition = Some(Condition::StopUnconfirmed);
                Decision::default()
            }
            (
                Command::ForceStop(run)
                | Command::Pause(run)
                | Command::Resume(run)
                | Command::Arm {
                    generation: run, ..
                },
                Completion::StaleRun,
            ) => self.stale(run),
            (Command::Pause(_), Completion::Failed) if self.expired(now) => {
                self.fence(Some(Condition::LatePause))
            }
            (Command::Pause(_) | Command::Arm { .. } | Command::Resume(_), Completion::Failed) => {
                self.fence(Some(Condition::DriverOperationFailed))
            }
            _ => panic!("completion does not match pending command"),
        }
    }

    fn authority(&mut self, envelope: VerifiedEnvelope) -> Decision {
        let VerifiedEnvelope {
            grant,
            applied,
            admission,
        } = envelope;
        if self.blocked {
            return Self::outcome(Outcome::DurableStateUnavailable);
        }
        if grant.target != self.target {
            return Self::outcome(Outcome::WrongTarget);
        }
        if grant.request.origin != self.origin {
            return Self::outcome(Outcome::ForeignOrigin);
        }
        let p = grant.placement;
        if let Some(record) = self.durable {
            let old = record.placement;
            if p.epoch < old.epoch
                || p.incarnation < old.incarnation
                || p.generation < old.generation
            {
                return Self::outcome(Outcome::StalePlacement);
            }
        }
        if let Some((previous, deadline)) = self.last_replay {
            if envelope == previous {
                return Self::outcome(if deadline.due <= self.now {
                    Outcome::Expired
                } else {
                    Outcome::Replay(deadline)
                });
            }
        }
        if self.outstanding != Some(grant.request) {
            return Self::outcome(Outcome::NoOutstandingRequest);
        }
        self.outstanding = None;
        if applied.target != self.target
            || applied.placement != p
            || admission.target != self.target
            || admission.placement != p
        {
            let mut decision = self.fence(Some(Condition::UnexpectedExecution));
            decision.outcome = Some(Outcome::InvalidPlacementEvidence);
            return decision;
        }

        // Persist authenticated fencing high-water marks even for an expired
        // reply or one that cannot admit the workload.
        let same_epoch = self.durable.filter(|old| old.placement.epoch == p.epoch);
        let required = admission
            .required_revocation
            .max(same_epoch.map_or(0, |old| old.required_revocation.max(old.applied_revocation)));
        let applied = admission.applied_revocation;
        let still_denied = self.durable.is_some_and(|old| {
            old.placement == p
                && !old.admitted
                && applied <= old.required_revocation.max(old.applied_revocation)
        });
        let deadline = self.timing.deadline(grant.request.sent, grant.duration_ns);
        self.last_replay = deadline
            .filter(|_| admission.admitted && !still_denied && applied >= required)
            .map(|deadline| (envelope, deadline));
        let record = Record {
            target: self.target,
            placement: p,
            admitted: admission.admitted && !still_denied,
            required_revocation: required,
            applied_revocation: applied.max(same_epoch.map_or(0, |old| old.applied_revocation)),
            caught_up: applied >= required,
            process_counter: self.origin.supervisor,
            outstanding: None,
            request: Some(grant.request),
            duration_ns: grant.duration_ns,
            deadline,
            last_report: Some(self.report),
        };
        self.staged = Some(record);
        self.issue(Command::Persist)
    }

    fn persisted(&mut self, record: Record) -> Decision {
        let changed = self.report.placement.is_some_and(|p| p != record.placement);
        self.durable = Some(record);
        self.report.placement = Some(record.placement);
        self.report.authority = record.deadline;
        let result = if !record.admitted {
            Err(Outcome::AdmissionNotCurrent)
        } else if !record.caught_up {
            Err(Outcome::RevocationsMissing)
        } else {
            record
                .deadline
                .ok_or(Outcome::InvalidDeadline)
                .and_then(|deadline| {
                    if deadline.due <= self.now {
                        Err(Outcome::Expired)
                    } else {
                        Ok(deadline)
                    }
                })
        };
        if let Err(outcome) = result {
            self.eligible = None;
            let mut decision = if matches!(
                outcome,
                Outcome::AdmissionNotCurrent | Outcome::InvalidDeadline
            ) || changed
                || self.report.inventory.state() == VmState::Running
            {
                self.fence(None)
            } else {
                Decision::default()
            };
            decision.outcome = Some(outcome);
            return decision;
        }
        let deadline = result.expect("checked");
        if changed
            && matches!(
                self.report.inventory.state(),
                VmState::Running | VmState::Paused
            )
        {
            let mut decision = self.fence(None);
            decision.outcome = Some(Outcome::StartRefused);
            return decision;
        }
        if !self.can_accept_at(self.now) {
            let mut decision = self.fence(None);
            decision.outcome = Some(Outcome::StartRefused);
            return decision;
        }
        let inventory = self.report.inventory;
        if [inventory.armed(), inventory.arming()]
            .into_iter()
            .flatten()
            .any(|arm| deadline.due < arm.deadline.due)
        {
            let mut decision = self.fence(None);
            decision.outcome = Some(Outcome::NonForwardDeadline);
            return decision;
        }
        self.eligible = Some(deadline);
        let mut decision = if self.report.inventory.state() == VmState::Running {
            self.arm_or_resume(
                self.report
                    .inventory
                    .generation()
                    .expect("running has a generation"),
                false,
            )
        } else {
            Decision::default()
        };
        decision.outcome = Some(Outcome::Accepted(deadline));
        decision
    }

    fn start(&mut self) -> Decision {
        if self.blocked
            || self.sleeping
            || !self.can_accept_at(self.now)
            || self
                .eligible
                .is_none_or(|deadline| deadline.due <= self.now)
        {
            return Self::outcome(Outcome::StartRefused);
        }
        match self.report.inventory.observation() {
            Observation {
                state: VmState::Stopped,
                ..
            } => self.issue(Command::StartPaused),
            Observation {
                state: VmState::Paused,
                generation: Some(generation),
            } => self.arm_or_resume(generation, true),
            _ => Self::outcome(Outcome::StartRefused),
        }
    }

    fn arm_or_resume(&mut self, generation: Uuid, resume_after_arm: bool) -> Decision {
        let Some(deadline) = self.eligible else {
            return self.fence(None);
        };
        if deadline.due <= self.now || self.expired(self.now) || self.sleeping || self.blocked {
            return self.fence(None);
        }
        if self.report.inventory.generation() == Some(generation)
            && self.report.inventory.armed().is_some_and(|old| {
                old.deadline.due == deadline.due
                    && Some(old.epoch) == self.report.placement.map(|p| p.epoch)
            })
        {
            return if resume_after_arm {
                self.issue(Command::Resume(generation))
            } else {
                Decision::default()
            };
        }
        let epoch = self
            .report
            .placement
            .expect("usable authority has a placement")
            .epoch;
        self.issue(Command::Arm {
            generation,
            epoch,
            deadline,
            resume_after_arm,
        })
    }

    fn prepare_sleep(&mut self) -> Decision {
        self.sleeping = true;
        self.invalidate();
        if self.expired(self.now) {
            return self.fence(Some(Condition::LatePause));
        }
        match self.report.inventory.observation() {
            Observation {
                state: VmState::Running,
                generation: Some(generation),
            } => {
                self.pause_requested = Some(self.now);
                self.issue(Command::Pause(generation))
            }
            Observation {
                state: VmState::Stopped | VmState::Paused,
                ..
            } => Decision::default(),
            _ => self.fence(Some(Condition::InventoryUnknown)),
        }
    }

    fn wake(&mut self) -> Decision {
        let planned = std::mem::replace(&mut self.sleeping, false);
        self.invalidate();
        if !planned {
            return self.fence(Some(Condition::UnannouncedWake));
        }
        if self.expired(self.now) {
            return self.fence(None);
        }
        self.issue(Command::Observe)
    }

    /// The driver refused `run` as no longer its current run. Retrying it
    /// can never succeed, so reconcile against a fresh observation instead.
    fn stale(&mut self, run: Uuid) -> Decision {
        self.invalidate();
        if self.report.inventory.generation() == Some(run) {
            self.report.inventory.unsettled(Some(self.now));
        }
        self.refused = Some(run);
        self.issue(Command::Observe)
    }

    /// Keep a run whose halt is unproven, whole, outside the current value.
    /// The earliest such run stays reported; any later one also leaves
    /// admission closed and needs the same reconciliation.
    fn supersede(&mut self) {
        let run = std::mem::replace(&mut self.report.inventory, Inventory::unknown(None));
        if run.state() != VmState::Stopped && run.generation().is_some() {
            self.report.superseded.get_or_insert(run);
        }
        self.report.condition = Some(Condition::RunSuperseded);
    }

    fn observed(&mut self, observed: Observation) -> Decision {
        let refused = self.refused.take();
        let mut prev = self.report.inventory;
        let other_run = prev.state() != VmState::Stopped
            && prev.generation().is_some()
            && match observed.state {
                VmState::Stopped => prev.generation() != observed.generation,
                _ => observed
                    .generation
                    .is_some_and(|run| Some(run) != prev.generation()),
            };
        if other_run {
            if refused.is_some() && refused == prev.generation() {
                // The driver refused the named run as stale and now names
                // another or none. That proves the named run is not current,
                // not that it halted, so it is kept apart, unresolved.
                self.supersede();
                prev = self.report.inventory;
            } else {
                // A view of another generation cannot prove this run's
                // absence. Stop the named run; a stale refusal reconciles.
                return self.fence(Some(Condition::InventoryUnknown));
            }
        } else if refused.is_some() && refused == observed.generation {
            // The driver names the run it just refused. Do not retry within
            // this event; the next tick observes again.
            self.report.inventory.unsettled(Some(self.now));
            self.report.condition = Some(Condition::InventoryUnknown);
            return Decision::default();
        }
        let observed = match observed.state {
            VmState::ExitedUnverified | VmState::Unknown | VmState::LaunchUnknown => {
                Observation::new(observed.state, observed.generation.or(prev.generation()))
            }
            _ => observed,
        };
        // A different generation replaces every fact about the previous one,
        // which by now was stopped, unnamed or kept apart as superseded.
        self.report.inventory.observe(observed, self.now);
        match observed.state {
            VmState::Stopped => {
                if prev.observation() != observed {
                    self.invalidate();
                    if observed.generation.is_some() {
                        self.stop_confirmed();
                    }
                }
                Decision::default()
            }
            VmState::ExitedUnverified => self.fence(Some(Condition::ExitWithoutHaltProof)),
            VmState::Paused | VmState::Running
                if observed.generation.is_some()
                    && prev.observation() == observed
                    && prev.uncertain().is_none()
                    && self.report.inventory.armed().is_some()
                    && !self.expired(self.now)
                    && !self.blocked =>
            {
                Decision::default()
            }
            VmState::Unknown | VmState::LaunchUnknown | VmState::NotOwned => {
                self.fence(Some(Condition::InventoryUnknown))
            }
            _ => self.fence(Some(Condition::UnexpectedExecution)),
        }
    }

    pub fn persistence_failed(&mut self) -> Decision {
        self.blocked = true;
        self.staged = None;
        let mut decision = self.fence(Some(Condition::DurableStateUnavailable));
        decision.outcome = Some(Outcome::DurableStateUnavailable);
        decision
    }

    /// The executor's wait for the pending driver call expired. Disables
    /// admission and asks for an independent emergency stop.
    pub fn driver_timed_out(&mut self) -> Decision {
        self.blocked = true;
        self.pending = None;
        self.staged = None;
        self.invalidate();
        let sampled = self.report.inventory.observed_at();
        self.report.inventory.unsettled(sampled);
        self.report.condition = Some(Condition::StopUnconfirmed);
        Decision {
            command: Some(Command::EmergencyStop(self.report.inventory.generation())),
            outcome: Some(Outcome::DriverTimedOut),
        }
    }

    /// The executor reports an emergency stop for the run it names. It has no
    /// clock reading, so any halt it proves carries no time.
    pub fn emergency_result(
        &mut self,
        generation: Option<Uuid>,
        result: EmergencyStopResult,
        clock_valid: bool,
    ) {
        self.report.emergency_stop = Some(result);
        // Another generation replaces the whole inventory value, and the
        // escalation worker records proof without inventing timestamps. If
        // the worker found a different current run while this one was
        // unresolved, this one is kept apart rather than dropped.
        let named = self.report.inventory;
        if generation.is_some()
            && named.generation().is_some()
            && named.generation() != generation
            && named.state() != VmState::Stopped
        {
            self.supersede();
        }
        let halted = result == EmergencyStopResult::Driver(StopOutcome::Stopped);
        self.report.inventory.escalated(generation, halted);
        if clock_valid {
            self.report.condition = Some(if halted {
                Condition::DriverOperationFailed
            } else {
                Condition::StopUnconfirmed
            });
        }
    }

    pub(crate) fn lose_clock(&mut self) -> Decision {
        self.blocked = true;
        self.pending = None;
        self.staged = None;
        self.invalidate();
        self.report.condition = Some(Condition::ClockUncertain);
        // A stop after clock failure cannot be timestamped on this origin.
        self.report.inventory.clock_lost();
        Decision {
            command: Some(Command::EmergencyStop(self.report.inventory.generation())),
            outcome: Some(Outcome::ClockUncertain),
        }
    }

    fn fence(&mut self, condition: Option<Condition>) -> Decision {
        self.invalidate();
        if let Some(condition) = condition {
            self.report.condition = Some(condition);
        }
        // Stopped is only ever generation-matched halt proof. Any dispatch
        // since that proof replaced it with an uncertain value.
        if self.report.inventory.state() == VmState::Stopped {
            return Decision::default();
        }
        let named = self.report.inventory.generation();
        if let Some(generation) = named.filter(|run| self.refused != Some(*run)) {
            self.issue(Command::ForceStop(generation))
        } else {
            // No run can be named, or the driver refused the named one as
            // stale and only an observation can reconcile it.
            // Stay ineligible and observe on the next tick.
            self.report.inventory.unsettled(Some(self.now));
            self.report
                .condition
                .get_or_insert(Condition::InventoryUnknown);
            Decision::default()
        }
    }

    fn invalidate(&mut self) {
        self.eligible = None;
        self.outstanding = None;
        self.last_replay = None;
    }

    fn stop_confirmed(&mut self) {
        let inventory = self.report.inventory;
        let deadline_missed = inventory
            .armed()
            .is_some_and(|arm| self.now > arm.deadline.complete_by);
        let stop_late = inventory.stop_initiated_at().is_some_and(|initiated| {
            self.now.0.saturating_sub(initiated.0) > self.timing.completion_host_ns()
        });
        self.invalidate();
        self.report.inventory.halted(Some(self.now));
        if deadline_missed || stop_late {
            self.report.condition = Some(Condition::StopBoundUnproven);
        }
    }

    fn expired(&self, now: Instant) -> bool {
        self.report
            .inventory
            .armed()
            .is_some_and(|arm| arm.deadline.due <= now)
    }

    fn can_accept_at(&self, now: Instant) -> bool {
        matches!(
            self.report.inventory.state(),
            VmState::Stopped | VmState::Paused | VmState::Running
        ) && !self.expired(now)
            && self.report.superseded.is_none()
    }

    /// Every command that can change what runs or what is armed makes the
    /// inventory uncertain before the binding dispatches it.
    fn issue(&mut self, command: Command) -> Decision {
        let now = self.now;
        let inventory = &mut self.report.inventory;
        match command {
            Command::StartPaused => inventory.dispatch(Dispatched::Start, None, now),
            Command::Resume(run) => inventory.dispatch(Dispatched::Resume, Some(run), now),
            Command::Pause(run) => inventory.dispatch(Dispatched::Pause, Some(run), now),
            Command::ForceStop(run) => inventory.dispatch(Dispatched::Stop, Some(run), now),
            Command::Arm {
                generation,
                epoch,
                deadline,
                ..
            } => inventory.arm_dispatched(generation, Arm { deadline, epoch }, now),
            Command::Observe | Command::Persist | Command::EmergencyStop(_) => {}
        }
        self.pending = Some(command);
        Decision {
            command: Some(command),
            outcome: None,
        }
    }

    fn outcome(outcome: Outcome) -> Decision {
        Decision {
            command: None,
            outcome: Some(outcome),
        }
    }
}
