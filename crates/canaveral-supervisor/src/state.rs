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

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Report {
    pub target: Target,
    pub origin: ClockOrigin,
    pub placement: Option<Placement>,
    pub authority: Option<Deadline>,
    pub armed: Option<Deadline>,
    pub armed_epoch: Option<u64>,
    pub armed_generation: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub armed_origin: Option<ClockOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub armed_request: Option<Request>,
    pub inventory: Observation,
    pub observed_at: Option<Instant>,
    pub paused_at: Option<Instant>,
    pub stop_initiated_at: Option<Instant>,
    /// Upper bound from pause, halt, or process containment evidence.
    pub last_execution_by: Option<Instant>,
    pub stop_completed: Option<Instant>,
    pub emergency_stop: Option<EmergencyStopResult>,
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
        let durable = record.copied().filter(|record| record.target == target);
        let counter = durable.and_then(|record| record.process_counter.checked_add(1));
        let blocked = managed;
        let origin = ClockOrigin {
            boot,
            supervisor: counter.unwrap_or(0),
        };
        let prior_run = durable
            .and_then(|record| record.last_report)
            .filter(|report| {
                report.origin.boot == origin.boot && report.inventory.state != VmState::Stopped
            });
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
            renewal_journal: durable.and_then(|record| record.renewal_journal),
            applied_renewal_trust: None,
            renewal_pending: false,
            watermarks_pending: false,
            pause_requested: None,
            eligible: None,
            pending: None,
            sleeping: false,
            pending_expiry: durable.and_then(|record| record.pending_expiry),
            report: Report {
                target,
                origin,
                placement: durable.map(|record| record.placement),
                authority: None,
                armed: prior_run.and_then(|report| report.armed),
                armed_epoch: prior_run.and_then(|report| report.armed_epoch),
                armed_generation: prior_run.and_then(|report| report.armed_generation),
                armed_origin: prior_run.map(|report| report.armed_origin.unwrap_or(report.origin)),
                armed_request: prior_run.and_then(|report| report.armed_request),
                inventory: Observation::new(
                    VmState::Unknown,
                    prior_run.and_then(|report| report.inventory.generation),
                ),
                observed_at: None,
                paused_at: None,
                stop_initiated_at: None,
                last_execution_by: None,
                stop_completed: None,
                emergency_stop: None,
                condition: blocked.then_some(Condition::DurableStateUnavailable),
                protected_lease_expired: durable
                    .and_then(|record| record.last_report)
                    .and_then(|report| report.protected_lease_expired),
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
            self.report.condition = None;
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

    pub(crate) fn storage_poll_interval(&self) -> std::time::Duration {
        self.timing.storage_poll_interval()
    }

    pub(crate) fn report_to_persist(&self) -> Option<Record> {
        let mut record = self.durable?;
        let same = record.last_report.is_some_and(|mut previous| {
            previous.observed_at = self.report.observed_at;
            previous == self.report
        });
        if self.blocked
            || (same
                && record.outstanding == self.outstanding
                && record.renewal_journal == self.renewal_journal
                && record.pending_expiry == self.pending_expiry)
        {
            return None;
        }
        record.last_report = Some(self.report);
        record.outstanding = self.outstanding;
        record.renewal_journal = self.renewal_journal;
        record.pending_expiry = self.pending_expiry;
        Some(record)
    }

    pub(crate) fn report_saved(&mut self, record: Record) {
        self.durable = Some(record);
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

    pub(crate) fn prepare_heartbeat(
        &mut self,
        now: Instant,
        retry: Option<u64>,
    ) -> Result<(Heartbeat, Option<Record>), Outcome> {
        if !self.note_clock(now) {
            return Err(Outcome::ClockUncertain);
        }
        let execution = self.live_execution().ok_or(Outcome::StartRefused)?;
        let mut record = self.durable.ok_or(Outcome::DurableStateUnavailable)?;
        let policy = self
            .renewal_trust(&record)
            .ok_or(Outcome::WrongRenewalPolicy)?
            .policy;
        if self
            .report
            .armed
            .is_none_or(|armed| armed.duration_ns != policy.duration.0)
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
        let mut record = self.durable.ok_or(Outcome::DurableStateUnavailable)?;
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
        let generation = self.report.inventory.generation?;
        let placement = self.report.placement?;
        (!self.blocked
            && !self.sleeping
            && self.report.inventory.state == VmState::Running
            && self.report.armed_generation == Some(generation)
            && self.report.armed_epoch == Some(placement.epoch)
            && self.report.armed.is_some()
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
        let mut record = self.durable.expect("live execution has durable placement");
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
        let current = self.report.armed.expect("live execution is armed");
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
        record.last_report = Some(self.report);
        self.staged = Some(record);
        self.renewal_pending = true;
        self.issue(Command::Persist)
    }

    fn persisted_renewal(&mut self, record: Record) -> Decision {
        self.durable = Some(record);
        let Some(execution) = self.live_execution() else {
            return self.fence(None);
        };
        let deadline = record.deadline.expect("renewal persisted its deadline");
        if self.report.armed == Some(deadline) {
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
        if let (Some(armed), Some(generation)) = (self.report.armed, self.report.armed_generation) {
            if armed.due <= self.now
                && self.pending_expiry.is_none()
                && self
                    .report
                    .protected_lease_expired
                    .is_none_or(|expiry| expiry.execution != generation)
            {
                self.pending_expiry = Some(ProtectedLeaseExpired {
                    execution: generation,
                    origin: self.report.armed_origin.unwrap_or(self.origin),
                    due: armed.due,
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
            && !(event == Event::Tick && self.report.inventory.state == VmState::Unknown)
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
                self.inventory(VmState::Paused, Some(generation));
                self.report.stop_initiated_at = None;
                self.report.stop_completed = None;
                self.report.last_execution_by = None;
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
                    epoch,
                    deadline,
                    resume_after_arm,
                },
                Completion::Acknowledged,
            ) => {
                let prior_expired = self.expired(now);
                self.report.armed = Some(deadline);
                self.report.armed_epoch = Some(epoch);
                self.report.armed_generation = Some(generation);
                self.report.armed_origin = Some(self.origin);
                self.report.armed_request = self.durable.and_then(|record| record.request);
                if prior_expired || self.expired(now) {
                    return self.fence(None);
                }
                if resume_after_arm {
                    return self.issue(Command::Resume(generation));
                }
                Decision::default()
            }
            (Command::Pause(generation), Completion::Acknowledged) => {
                self.inventory(VmState::Paused, Some(generation));
                self.report.paused_at = Some(now);
                self.report.last_execution_by = Some(now);
                let pause_late = self.pause_requested.take().is_some_and(|requested| {
                    now.0 - requested.0 > self.timing.initiation_host_ns()
                });
                if pause_late || self.expired(now) {
                    return self.fence(Some(Condition::LatePause));
                }
                Decision::default()
            }
            (Command::Resume(generation), Completion::Acknowledged) => {
                self.inventory(VmState::Running, Some(generation));
                self.report.condition = None;
                self.report.last_execution_by = None;
                if self.expired(now) {
                    return self.fence(None);
                }
                Decision::default()
            }
            (Command::ForceStop(generation), Completion::Stopped(StopOutcome::Stopped)) => {
                self.stop_confirmed(Some(generation));
                Decision::default()
            }
            (
                Command::ForceStop(generation),
                Completion::Stopped(StopOutcome::ExitedUnverified),
            ) => {
                self.inventory(VmState::Unknown, Some(generation));
                self.report.last_execution_by = None;
                self.report.condition = Some(Condition::ExitWithoutHaltProof);
                Decision::default()
            }
            (Command::ForceStop(generation), Completion::Stopped(_) | Completion::Failed) => {
                self.inventory(VmState::Unknown, Some(generation));
                self.report.last_execution_by = None;
                self.report.condition = Some(Condition::StopUnconfirmed);
                Decision::default()
            }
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
        let mut deadline = self.timing.deadline(grant.request.sent, grant.duration_ns);
        let mut origin_request = grant.request;
        let mut duration_ns = grant.duration_ns;
        let current_admission = admission.admitted && !still_denied && applied >= required;
        if watermarks_only
            && (self.report.placement != Some(p)
                || !matches!(
                    self.report.inventory.state,
                    VmState::Running | VmState::Paused
                )
                || self.report.armed.is_none()
                || (current_admission
                    && deadline.is_none_or(|candidate| candidate.due <= self.now)))
        {
            return Self::outcome(Outcome::StartRefused);
        }
        if self.report.placement == Some(p) && current_admission {
            if let Some((next, current)) = deadline.zip(self.report.armed) {
                if watermarks_only || next.due > current.due {
                    match self.report.inventory.state {
                        VmState::Running | VmState::Paused => {
                            // Admission updates can release a wake pause or advance
                            // revocations. Only a renewal can extend the arm.
                            let Some(request) = self.report.armed_request else {
                                return self.fence(Some(Condition::InventoryUnknown));
                            };
                            origin_request = request;
                            duration_ns = current.duration_ns;
                            deadline = Some(current);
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
            supervisor_token: self.durable.and_then(|record| record.supervisor_token),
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
            last_report: Some(self.report),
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
                || self.report.inventory.state == VmState::Running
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
                self.report.inventory.state,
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
        if self
            .report
            .armed
            .is_some_and(|armed| deadline.due < armed.due)
        {
            let mut decision = self.fence(None);
            decision.outcome = Some(Outcome::NonForwardDeadline);
            return decision;
        }
        if watermarks_only {
            return Self::outcome(Outcome::Accepted(deadline));
        }
        self.eligible = Some(deadline);
        let mut decision = if self.report.inventory.state == VmState::Running {
            self.arm_or_resume(
                self.report
                    .inventory
                    .generation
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
        match self.report.inventory {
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
        if self.report.armed.is_some_and(|old| old.due == deadline.due)
            && self.report.armed_generation == Some(generation)
            && self.report.armed_epoch == self.report.placement.map(|p| p.epoch)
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
        match self.report.inventory {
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

    fn observed(&mut self, observed: Observation) -> Decision {
        let prev = self.report.inventory;
        self.report.inventory = observed;
        self.report.observed_at = Some(self.now);
        if observed.generation != prev.generation
            || (observed.state == VmState::Running && observed != prev)
        {
            self.report.last_execution_by = None;
        }
        match observed.state {
            VmState::Stopped => {
                if prev.state != VmState::Stopped
                    && prev.generation.is_some()
                    && prev.generation != observed.generation
                {
                    self.report.inventory = prev;
                    return self.fence(Some(Condition::InventoryUnknown));
                }
                if prev != observed {
                    self.invalidate();
                    if observed.generation.is_some() {
                        self.stop_confirmed(observed.generation);
                    }
                }
                Decision::default()
            }
            VmState::ExitedUnverified => {
                self.report.inventory.generation = observed.generation.or(prev.generation);
                self.fence(Some(Condition::ExitWithoutHaltProof))
            }
            VmState::Paused | VmState::Running
                if observed.generation.is_some()
                    && prev == observed
                    && self.report.armed.is_some()
                    && !self.expired(self.now)
                    && !self.blocked =>
            {
                Decision::default()
            }
            VmState::Unknown | VmState::LaunchUnknown => {
                self.report.inventory.generation = observed.generation.or(prev.generation);
                self.fence(Some(Condition::InventoryUnknown))
            }
            VmState::NotOwned => self.fence(Some(Condition::InventoryUnknown)),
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

    pub(crate) fn driver_timed_out(&mut self) -> Decision {
        self.blocked = true;
        self.pending = None;
        self.staged = None;
        self.invalidate();
        self.report.inventory.state = VmState::Unknown;
        self.report.condition = Some(Condition::StopUnconfirmed);
        Decision {
            command: Some(Command::EmergencyStop(self.report.inventory.generation)),
            outcome: Some(Outcome::DriverTimedOut),
        }
    }

    pub(crate) fn emergency_result(
        &mut self,
        generation: Option<Uuid>,
        result: EmergencyStopResult,
        clock_valid: bool,
    ) {
        self.report.emergency_stop = Some(result);
        self.report.inventory.generation = generation;
        if result == EmergencyStopResult::Driver(StopOutcome::Stopped) {
            self.report.inventory.state = VmState::Stopped;
            if clock_valid {
                self.report.condition = Some(Condition::DriverOperationFailed);
            }
            self.report.armed = None;
            self.report.armed_epoch = None;
            self.report.armed_generation = None;
            self.report.armed_origin = None;
            self.report.armed_request = None;
        } else {
            self.report.inventory.state = VmState::Unknown;
            if clock_valid {
                self.report.condition = Some(Condition::StopUnconfirmed);
            }
        }
    }

    pub(crate) fn lose_clock(&mut self) -> Decision {
        self.blocked = true;
        self.pending = None;
        self.staged = None;
        // A stop after clock failure cannot be timestamped on this origin.
        self.report.observed_at = None;
        self.invalidate();
        self.report.condition = Some(Condition::ClockUncertain);
        let generation = self.report.inventory.generation;
        self.report.inventory.state = VmState::Unknown;
        Decision {
            command: Some(Command::EmergencyStop(generation)),
            outcome: Some(Outcome::ClockUncertain),
        }
    }

    fn fence(&mut self, condition: Option<Condition>) -> Decision {
        self.invalidate();
        if let Some(condition) = condition {
            self.report.condition = Some(condition);
        }
        if matches!(self.report.inventory.state, VmState::Stopped) {
            return Decision::default();
        }
        let generation = self.report.inventory.generation;
        self.inventory(VmState::Unknown, generation);
        if let Some(generation) = generation {
            self.report.stop_initiated_at.get_or_insert(self.now);
            self.issue(Command::ForceStop(generation))
        } else {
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

    fn inventory(&mut self, state: VmState, generation: Option<Uuid>) {
        self.report.inventory = Observation::new(state, generation);
        self.report.observed_at = Some(self.now);
    }

    fn stop_confirmed(&mut self, generation: Option<Uuid>) {
        let deadline_missed = self
            .report
            .armed
            .is_some_and(|deadline| self.now > deadline.complete_by);
        let stop_late = self.report.stop_initiated_at.is_some_and(|initiated| {
            self.now.0.saturating_sub(initiated.0) > self.timing.completion_host_ns()
        });
        self.invalidate();
        self.inventory(VmState::Stopped, generation);
        self.report.last_execution_by.get_or_insert(self.now);
        self.report.stop_completed = Some(self.now);
        self.report.armed = None;
        self.report.armed_epoch = None;
        self.report.armed_generation = None;
        self.report.armed_origin = None;
        self.report.armed_request = None;
        if deadline_missed || stop_late {
            self.report.condition = Some(Condition::StopBoundUnproven);
        }
    }

    fn expired(&self, now: Instant) -> bool {
        self.report
            .armed
            .is_some_and(|deadline| deadline.due <= now)
    }

    fn can_accept_at(&self, now: Instant) -> bool {
        matches!(
            self.report.inventory.state,
            VmState::Stopped | VmState::Paused | VmState::Running
        ) && !self.expired(now)
    }

    fn issue(&mut self, command: Command) -> Decision {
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
