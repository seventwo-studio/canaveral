use crate::inventory::{Arm, Dispatched, Inventory};
use crate::renewal::{
    AppliedRenewalTrust, ConfigurationIdentity, Execution, Heartbeat, Journal, Message,
    VerifiedEnvelope, JOURNAL_LIMIT,
};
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
pub struct PlacementAuthority {
    grant: Grant,
    applied: AppliedPlacement,
    admission: Admission,
    watermarks_only: bool,
}

impl PlacementAuthority {
    pub fn from_verified(grant: Grant, applied: AppliedPlacement, admission: Admission) -> Self {
        Self {
            grant,
            applied,
            admission,
            watermarks_only: false,
        }
    }

    /// An authenticated admission update without execution authority.
    /// The grant fields bind the placement and bound the update's freshness.
    pub fn from_verified_watermarks(
        grant: Grant,
        applied: AppliedPlacement,
        admission: Admission,
    ) -> Self {
        Self {
            watermarks_only: true,
            ..Self::from_verified(grant, applied, admission)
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
    Authority(&'a PlacementAuthority),
    Renewal(&'a VerifiedEnvelope),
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
    /// A displaced run has no halt proof. Admission stays closed.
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
pub struct ProtectedLeaseExpired {
    pub execution: Uuid,
    pub origin: ClockOrigin,
    pub due: Instant,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Report {
    pub target: Target,
    pub origin: ClockOrigin,
    /// Highest usable sample on this boot at this checkpoint.
    pub clock_floor: Instant,
    pub placement: Option<Placement>,
    pub authority: Option<Deadline>,
    /// The run, its state and every piece of evidence about it, keyed by
    /// its generation. No evidence lives outside it.
    pub inventory: Inventory,
    /// Displaced generations whose halt is unproven. Each retains its own
    /// evidence and prevents admission until matching halt proof or a reboot.
    pub superseded: Vec<Inventory>,
    pub emergency_stop: Option<EmergencyStopResult>,
    /// Generation named by the escalation worker, if it found one.
    pub emergency_generation: Option<Uuid>,
    pub condition: Option<Condition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_lease_expired: Option<ProtectedLeaseExpired>,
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
    RenewalRefused(crate::renewal::RefusalReason),
    JournalFull,
    WrongExecution,
    WrongRenewalPolicy,
    StaleRenewalTerm,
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

#[cfg_attr(test, derive(Clone))]
pub struct Machine {
    target: Target,
    origin: ClockOrigin,
    timing: Timing,
    managed: bool,
    blocked: bool,
    now: Instant,
    next_challenge: u64,
    outstanding: Option<Request>,
    last_replay: Option<(PlacementAuthority, Deadline)>,
    durable: Option<Record>,
    staged: Option<Record>,
    renewal_journal: Option<Journal>,
    applied_renewal_trust: Option<ConfigurationIdentity>,
    renewal_pending: bool,
    watermarks_pending: bool,
    pause_requested: Option<Instant>,
    // Authority usable for the current placement. Recovery never restores it.
    eligible: Option<Deadline>,
    pending: Option<Command>,
    reconciled_stale: bool,
    sleeping: bool,
    report: Report,
    pending_expiry: Option<ProtectedLeaseExpired>,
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
        let durable = record
            .filter(|record| record.target == target && record.valid())
            .cloned();
        let counter = durable
            .as_ref()
            .and_then(|record| record.process_counter.checked_add(1));
        let blocked = managed;
        let origin = ClockOrigin {
            boot,
            supervisor: counter.unwrap_or(0),
        };
        // A previous boot's generation is stopped, so only this boot's runs
        // carry over.
        let prior = durable
            .as_ref()
            .and_then(|record| record.last_report.as_ref())
            .filter(|report| report.origin.boot == origin.boot);
        let now = prior.map_or(now, |report| now.max(report.clock_floor));
        let prior_run = prior
            .map(|report| report.inventory.with_arm_origin(report.origin))
            .filter(|inventory| inventory.state() != VmState::Stopped);
        let superseded = prior.map_or_else(Vec::new, |report| report.superseded.clone());
        let placement = durable.as_ref().map(|record| record.placement);
        let renewal_journal = durable.as_ref().and_then(|record| record.renewal_journal);
        let pending_expiry = durable.as_ref().and_then(|record| record.pending_expiry);
        let protected_lease_expired = durable
            .as_ref()
            .and_then(|record| record.last_report.as_ref())
            .and_then(|report| report.protected_lease_expired);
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
            renewal_journal,
            applied_renewal_trust: None,
            renewal_pending: false,
            watermarks_pending: false,
            pause_requested: None,
            eligible: None,
            pending: None,
            reconciled_stale: false,
            sleeping: false,
            pending_expiry,
            report: Report {
                target,
                origin,
                clock_floor: now,
                placement,
                authority: None,
                inventory: Inventory::recovered(prior_run),
                superseded,
                emergency_stop: None,
                emergency_generation: None,
                condition: if blocked {
                    Some(Condition::DurableStateUnavailable)
                } else {
                    None
                },
                protected_lease_expired,
            },
        }
    }

    pub fn startup_record(&self) -> Option<Record> {
        let mut record = self.durable.clone()?;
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
            self.report.condition =
                (!self.report.superseded.is_empty()).then_some(Condition::RunSuperseded);
        }
    }

    pub(crate) fn note_clock(&mut self, now: Instant) -> bool {
        if now < self.now {
            return false;
        }
        self.now = now;
        self.report.clock_floor = now;
        true
    }

    pub fn managed(&self) -> bool {
        self.managed
    }
    pub fn report(&self) -> Report {
        self.report.clone()
    }
    pub fn durable(&self) -> Option<Record> {
        self.durable.clone()
    }

    pub fn record_to_commit(&self) -> Option<Record> {
        self.staged.clone()
    }

    pub(crate) fn stop_bound(&self) -> std::time::Duration {
        std::time::Duration::from_nanos(self.timing.completion_host_ns())
    }

    pub(crate) fn storage_poll_interval(&self) -> std::time::Duration {
        self.timing.storage_poll_interval()
    }

    pub(crate) fn report_to_persist(&self) -> Option<Record> {
        let mut record = self.durable.clone()?;
        let same = record.last_report.as_ref().is_some_and(|previous| {
            previous
                .inventory
                .same_apart_from_sample(&self.report.inventory)
                && Report {
                    inventory: self.report.inventory,
                    clock_floor: self.report.clock_floor,
                    ..previous.clone()
                } == self.report
        });
        if self.blocked
            || (same
                && record.outstanding == self.outstanding
                && record.renewal_journal == self.renewal_journal
                && record.pending_expiry == self.pending_expiry)
        {
            return None;
        }
        record.last_report = Some(self.report.clone());
        record.outstanding = self.outstanding;
        record.renewal_journal = self.renewal_journal;
        record.pending_expiry = self.pending_expiry;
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
        let mut record = self
            .durable
            .clone()
            .ok_or(Outcome::DurableStateUnavailable)?;
        record.outstanding = Some(request);
        record.last_report = Some(self.report.clone());
        Ok(record)
    }

    /// Expose the challenge only after its record has been committed.
    pub fn request_committed(&mut self, record: Record) -> Request {
        let request = record.outstanding.expect("prepared request");
        self.outstanding = Some(request);
        self.durable = Some(record);
        request
    }

    pub(crate) fn prepare_heartbeat(
        &mut self,
        now: Instant,
        retry: Option<u64>,
    ) -> Result<(Heartbeat, Option<Record>), Outcome> {
        if !self.note_clock(now) {
            return Err(Outcome::ClockUncertain);
        }
        let execution = self.live_execution().ok_or(Outcome::StartRefused)?;
        let mut record = self
            .durable
            .clone()
            .ok_or(Outcome::DurableStateUnavailable)?;
        let policy = self
            .renewal_trust(&record)
            .ok_or(Outcome::WrongRenewalPolicy)?
            .policy;
        if self
            .report
            .inventory
            .armed()
            .is_none_or(|arm| arm.deadline.duration_ns != policy.duration.0)
            || now.0.checked_add(policy.duration.0).is_none()
            // The authenticated bootstrap roster is at Raft (term 0, index 0).
            // A signed renewal must still come from a nonzero committing term.
            || (policy.roster.term == 0 && policy.roster.index != 0)
            || self.timing.deadline(now, policy.duration.0).is_none()
        {
            return Err(Outcome::WrongRenewalPolicy);
        }
        let mut journal = self
            .renewal_journal
            .filter(|journal| journal.execution == execution)
            .unwrap_or(Journal {
                execution,
                policy,
                entries: [None; JOURNAL_LIMIT],
            });
        journal.prune(now);
        if let Some(challenge) = retry {
            return journal
                .entries
                .into_iter()
                .flatten()
                .find(|h| h.request.challenge == challenge && h.request.origin == self.origin)
                .map(|heartbeat| (heartbeat, None))
                .ok_or(Outcome::NoOutstandingRequest);
        }
        let entry = journal
            .entries
            .iter_mut()
            .find(|entry| entry.is_none())
            .ok_or(Outcome::JournalFull)?;
        self.next_challenge = self
            .next_challenge
            .checked_add(1)
            .ok_or(Outcome::StartRefused)?;
        let heartbeat = Heartbeat {
            execution,
            request: Request {
                origin: self.origin,
                challenge: self.next_challenge,
                sent: now,
            },
            policy,
            term_floor: record.renewal_term,
        };
        *entry = Some(heartbeat);
        record.renewal_journal = Some(journal);
        Ok((heartbeat, Some(record)))
    }

    pub(crate) fn renewal_state_committed(&mut self, record: Record) {
        self.renewal_journal = record.renewal_journal;
        self.durable = Some(record);
    }

    pub(crate) fn apply_renewal_trust(
        &mut self,
        trust: Option<AppliedRenewalTrust>,
    ) -> Result<Option<Record>, Outcome> {
        let trust = trust.map(AppliedRenewalTrust::identity);
        self.applied_renewal_trust = trust;
        let mut record = self
            .durable
            .clone()
            .ok_or(Outcome::DurableStateUnavailable)?;
        let Some(trust) = trust else {
            return Ok(None);
        };
        if trust.installation != self.target.installation || trust.epoch != record.placement.epoch {
            self.applied_renewal_trust = None;
            return Err(Outcome::WrongRenewalPolicy);
        }
        if self.blocked || record.renewal_disabled {
            return Err(Outcome::WrongRenewalPolicy);
        }
        match record.renewal_policy {
            Some(pinned) if pinned == trust.policy => return Ok(None),
            Some(_) => {
                record.renewal_disabled = true;
                record.renewal_journal = None;
            }
            None => return Err(Outcome::WrongRenewalPolicy),
        }
        Ok(Some(record))
    }

    fn renewal_trust(&self, record: &Record) -> Option<ConfigurationIdentity> {
        self.applied_renewal_trust.filter(|trust| {
            !record.renewal_disabled
                && trust.epoch == record.placement.epoch
                && record.renewal_policy == Some(trust.policy)
        })
    }

    fn live_execution(&self) -> Option<Execution> {
        let generation = self.report.inventory.generation()?;
        let placement = self.report.placement?;
        let arm = self.report.inventory.armed()?;
        (!self.blocked
            && !self.sleeping
            && self.report.inventory.state() == VmState::Running
            && arm.epoch == placement.epoch
            && !self.expired(self.now))
        .then_some(Execution {
            target: self.target,
            placement,
            generation,
        })
    }

    fn renewal(&mut self, envelope: VerifiedEnvelope) -> Decision {
        let Some(execution) = self.live_execution() else {
            return Self::outcome(Outcome::WrongExecution);
        };
        let (heartbeat, term) = match envelope.message() {
            Message::Grant(grant) => (grant.heartbeat, grant.renewal.term),
            Message::Refusal(reply) => (reply.heartbeat, reply.term),
            Message::Request(_) => unreachable!("only signed replies can be verified"),
        };
        if heartbeat.request.origin != self.origin {
            return Self::outcome(Outcome::ForeignOrigin);
        }
        if heartbeat.execution != execution {
            return Self::outcome(Outcome::WrongExecution);
        }
        let mut record = self
            .durable
            .clone()
            .expect("live execution has durable placement");
        if self.renewal_trust(&record) != Some(envelope.trust()) {
            return Self::outcome(Outcome::WrongRenewalPolicy);
        }
        if term < record.renewal_term {
            return Self::outcome(Outcome::StaleRenewalTerm);
        }
        let Some(deadline) = self
            .timing
            .deadline(heartbeat.request.sent, heartbeat.policy.duration.0)
        else {
            return Self::outcome(Outcome::InvalidDeadline);
        };
        if deadline.due <= self.now {
            return Self::outcome(Outcome::Expired);
        }
        if !self
            .renewal_journal
            .is_some_and(|j| j.entries.contains(&Some(heartbeat)))
        {
            return Self::outcome(Outcome::NoOutstandingRequest);
        }
        let grant = match envelope.message() {
            Message::Grant(grant) => grant,
            Message::Refusal(reply) => return Self::outcome(Outcome::RenewalRefused(reply.reason)),
            Message::Request(_) => unreachable!("only signed replies can be verified"),
        };
        if !record.admitted || grant.required_revocation > record.applied_revocation {
            return Self::outcome(Outcome::RevocationsMissing);
        }
        let current = self
            .report
            .inventory
            .armed()
            .expect("live execution is armed")
            .deadline;
        let later = if deadline.due > current.due {
            deadline
        } else {
            current
        };
        if later == current && term == record.renewal_term {
            return Self::outcome(Outcome::Replay(current));
        }
        record.renewal_term = term;
        record.required_revocation = record.required_revocation.max(grant.required_revocation);
        if later != current {
            record.request = Some(heartbeat.request);
            record.duration_ns = deadline.duration_ns;
            record.deadline = Some(deadline);
        }
        record.renewal_journal = self.renewal_journal;
        record.last_report = Some(self.report.clone());
        self.staged = Some(record);
        self.renewal_pending = true;
        self.issue(Command::Persist)
    }

    fn persisted_renewal(&mut self, record: Record) -> Decision {
        let deadline = record.deadline.expect("renewal persisted its deadline");
        self.durable = Some(record);
        let Some(execution) = self.live_execution() else {
            return self.fence(None);
        };
        if self.report.inventory.armed().map(|arm| arm.deadline) == Some(deadline) {
            return Self::outcome(Outcome::Replay(deadline));
        }
        self.report.authority = Some(deadline);
        let mut decision = self.issue(Command::Arm {
            generation: execution.generation,
            epoch: execution.placement.epoch,
            deadline,
            resume_after_arm: false,
        });
        decision.outcome = Some(Outcome::Accepted(deadline));
        decision
    }

    fn note_expiry(&mut self) {
        let inventory = self.report.inventory;
        if let (Some(arm), Some(generation)) = (inventory.armed(), inventory.generation()) {
            if arm.deadline.due <= self.now
                && self.pending_expiry.is_none()
                && self
                    .report
                    .protected_lease_expired
                    .is_none_or(|expiry| expiry.execution != generation)
            {
                self.pending_expiry = Some(ProtectedLeaseExpired {
                    execution: generation,
                    origin: arm.origin.unwrap_or(self.origin),
                    due: arm.deadline.due,
                });
            }
        }
    }

    pub(crate) fn pending_expiry(&self) -> Option<ProtectedLeaseExpired> {
        self.pending_expiry
    }

    pub(crate) fn expiry_saved(&mut self, expiry: ProtectedLeaseExpired) {
        if self.report.protected_lease_expired.is_none_or(|previous| {
            crate::record::expiry_order(previous) <= crate::record::expiry_order(expiry)
        }) {
            self.report.protected_lease_expired = Some(expiry);
        }
        if self.pending_expiry == Some(expiry) {
            self.pending_expiry = None;
        }
    }

    pub fn step(&mut self, now: Instant, event: Event<'_>) -> Decision {
        assert!(self.pending.is_none(), "complete the pending command first");
        self.reconciled_stale = false;
        if !self.managed {
            return Self::outcome(Outcome::Unmanaged);
        }
        if !self.note_clock(now) {
            return self.lose_clock();
        }

        self.note_expiry();
        if let Some(journal) = &mut self.renewal_journal {
            journal.prune(now);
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
            Event::Renewal(envelope) => self.renewal(*envelope),
            Event::Unsupported(kind) => Self::outcome(Outcome::NotSupportedYet(kind)),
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
        self.note_expiry();
        match (command, result) {
            (Command::Observe, Completion::Observed(observation)) => self.observed(observation),
            (Command::Observe, Completion::Failed) => self.fence(Some(Condition::InventoryUnknown)),
            (Command::Persist, Completion::Persisted) => {
                let record = self
                    .staged
                    .take()
                    .expect("record staged before persistence");
                if std::mem::take(&mut self.renewal_pending) {
                    self.note_expiry();
                    self.persisted_renewal(record)
                } else {
                    let watermarks_only = std::mem::take(&mut self.watermarks_pending);
                    self.persisted(record, watermarks_only)
                }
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
                self.report.inventory.unsettled(Some(now));
                self.report.condition = Some(Condition::ExitWithoutHaltProof);
                Decision::default()
            }
            (Command::ForceStop(_), Completion::Stopped(_) | Completion::Failed) => {
                self.report.inventory.unsettled(Some(now));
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

    fn authority(&mut self, envelope: PlacementAuthority) -> Decision {
        let PlacementAuthority {
            grant,
            applied,
            admission,
            watermarks_only,
        } = envelope;
        if self.blocked {
            return Self::outcome(Outcome::DurableStateUnavailable);
        }
        // Every authority update carries the provisioned token forward.
        let Some(supervisor_token) = self.durable.as_ref().map(|record| record.supervisor_token)
        else {
            return Self::outcome(Outcome::DurableStateUnavailable);
        };
        if grant.target != self.target {
            return Self::outcome(Outcome::WrongTarget);
        }
        if grant.request.origin != self.origin {
            return Self::outcome(Outcome::ForeignOrigin);
        }
        let p = grant.placement;
        if let Some(record) = &self.durable {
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
        let same_epoch = self
            .durable
            .as_ref()
            .filter(|old| old.placement.epoch == p.epoch);
        let required = admission
            .required_revocation
            .max(same_epoch.map_or(0, |old| old.required_revocation.max(old.applied_revocation)));
        let applied = admission.applied_revocation;
        let still_denied = self.durable.as_ref().is_some_and(|old| {
            old.placement == p
                && !old.admitted
                && applied <= old.required_revocation.max(old.applied_revocation)
        });
        let mut deadline = self.timing.deadline(grant.request.sent, grant.duration_ns);
        let mut origin_request = grant.request;
        let mut duration_ns = grant.duration_ns;
        let current_admission = admission.admitted && !still_denied && applied >= required;
        if watermarks_only
            && (self.report.placement != Some(p)
                || !matches!(
                    self.report.inventory.state(),
                    VmState::Running | VmState::Paused
                )
                || self.report.inventory.armed().is_none()
                || (current_admission
                    && deadline.is_none_or(|candidate| candidate.due <= self.now)))
        {
            return Self::outcome(Outcome::StartRefused);
        }
        if self.report.placement == Some(p) && current_admission {
            if let Some((next, current)) = deadline.zip(self.report.inventory.armed()) {
                if watermarks_only || next.due > current.deadline.due {
                    match self.report.inventory.state() {
                        VmState::Running | VmState::Paused => {
                            // Admission updates can release a wake pause or advance
                            // revocations. Only a renewal can extend the arm.
                            let Some(request) = current.request else {
                                return self.fence(Some(Condition::InventoryUnknown));
                            };
                            origin_request = request;
                            duration_ns = current.deadline.duration_ns;
                            deadline = Some(current.deadline);
                        }
                        _ => {}
                    }
                }
            }
        }
        self.last_replay = deadline
            .filter(|_| admission.admitted && !still_denied && applied >= required)
            .map(|deadline| (envelope, deadline));
        let record = Record {
            supervisor_token,
            target: self.target,
            placement: p,
            admitted: admission.admitted && !still_denied,
            required_revocation: required,
            applied_revocation: applied.max(same_epoch.map_or(0, |old| old.applied_revocation)),
            caught_up: applied >= required,
            process_counter: self.origin.supervisor,
            outstanding: None,
            request: Some(origin_request),
            duration_ns,
            deadline,
            last_report: Some(self.report.clone()),
            renewal_policy: same_epoch.and_then(|record| record.renewal_policy),
            renewal_term: same_epoch.map_or(0, |record| record.renewal_term),
            renewal_disabled: same_epoch.is_some_and(|record| record.renewal_disabled),
            renewal_journal: self.renewal_journal,
            pending_expiry: self.pending_expiry,
        };
        self.staged = Some(record);
        self.watermarks_pending = watermarks_only;
        self.issue(Command::Persist)
    }

    fn persisted(&mut self, record: Record, watermarks_only: bool) -> Decision {
        let changed = self.report.placement.is_some_and(|p| p != record.placement);
        self.durable = Some(record.clone());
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
        if watermarks_only {
            return Self::outcome(Outcome::Accepted(deadline));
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
            || self.pending_expiry.is_some()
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

    /// A stale refusal settles the dispatch, never the run's halt. Move the
    /// identity out of the mutation path before asking the driver again.
    fn stale(&mut self, run: Uuid) -> Decision {
        debug_assert_eq!(self.report.inventory.generation(), Some(run));
        self.displace_current();
        if std::mem::replace(&mut self.reconciled_stale, true) {
            Decision::default()
        } else {
            self.issue(Command::Observe)
        }
    }

    fn displace_current(&mut self) {
        self.invalidate();
        let mut run = std::mem::replace(&mut self.report.inventory, Inventory::unknown(None));
        if run.state() != VmState::Stopped && run.generation().is_some() {
            run.unsettled(run.observed_at());
            self.report.superseded.push(run);
            self.report.condition = Some(Condition::RunSuperseded);
        }
    }

    fn observed(&mut self, observed: Observation) -> Decision {
        if let Some(index) = self
            .report
            .superseded
            .iter()
            .position(|run| run.generation() == observed.generation)
        {
            if observed.state != VmState::Stopped {
                self.invalidate();
                return Decision::default();
            }
            // Positive proof is the only way to clear a named run on this boot.
            let run = self.report.superseded.remove(index);
            let current = self.report.inventory;
            if current.generation().is_some() && current.state() != VmState::Stopped {
                return self.fence(Some(Condition::InventoryUnknown));
            }
            self.report.inventory = run;
            self.stop_confirmed();
            return Decision::default();
        }
        let mut prev = self.report.inventory;
        if observed.generation.is_none()
            && prev.generation().is_some()
            && prev.state() != VmState::Stopped
        {
            // Loss of the ownership or inventory record is no proof about a
            // run it used to name. Keep the identity until it can be settled.
            return self.fence(Some(Condition::InventoryUnknown));
        }
        if observed.generation.is_some()
            && prev.generation().is_some()
            && observed.generation != prev.generation()
        {
            self.displace_current();
            prev = self.report.inventory;
        }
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
        let result = match (generation, result) {
            (None, EmergencyStopResult::Driver(StopOutcome::Stopped)) => {
                EmergencyStopResult::GenerationUnknown
            }
            _ => result,
        };
        self.report.emergency_stop = Some(result);
        self.report.emergency_generation = generation;
        let halted = result == EmergencyStopResult::Driver(StopOutcome::Stopped);
        let named = self.report.inventory;
        if let Some(index) = self
            .report
            .superseded
            .iter()
            .position(|run| run.generation() == generation)
        {
            if halted {
                self.report.superseded.remove(index);
                if named.generation().is_none() {
                    self.report.inventory.escalated(generation, true);
                }
            }
        } else if generation.is_some() {
            if named.generation().is_some() && named.generation() != generation {
                self.displace_current();
            }
            self.report.inventory.escalated(generation, halted);
        } else {
            self.report.inventory.unsettled(None);
        }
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
        if let Some(generation) = self.report.inventory.generation() {
            self.issue(Command::ForceStop(generation))
        } else {
            // No current run can be named. Observe again on the next tick.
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
        self.renewal_journal = None;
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
            .clone()
            .inventory
            .armed()
            .is_some_and(|arm| arm.deadline.due <= now)
    }

    fn can_accept_at(&self, now: Instant) -> bool {
        matches!(
            self.report.inventory.state(),
            VmState::Stopped | VmState::Paused | VmState::Running
        ) && !self.expired(now)
            && self.report.superseded.is_empty()
    }

    /// Every command that can change what runs or what is armed makes the
    /// inventory uncertain before the binding dispatches it.
    fn issue(&mut self, command: Command) -> Decision {
        let now = self.now;
        let origin = self.origin;
        let anchor = self.durable.as_ref().and_then(|record| record.request);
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
            } => inventory.arm_dispatched(
                generation,
                Arm {
                    deadline,
                    epoch,
                    origin: Some(origin),
                    request: anchor.filter(|request| request.sent == deadline.sent),
                },
                now,
            ),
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

#[cfg(test)]
#[path = "oracle.rs"]
mod oracle;
