use crate::{ClockOrigin, Deadline, Instant, Request};
use canaveral_vm::{Observation, VmState};
use serde::{de, Deserialize, Deserializer, Serialize};
use uuid::Uuid;

/// A driver operation whose effect on the run is not yet known.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Dispatched {
    Start,
    Resume,
    Pause,
    Stop,
}

/// A deadline set on the driver's timer for this run in one epoch.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Arm {
    pub deadline: Deadline,
    pub epoch: u64,
    /// The supervisor process that set this arm. An expiry occurrence names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<ClockOrigin>,
    /// The request whose send stamp anchors this deadline. An admission-only
    /// update keeps it so that only a renewal can move the arm forward.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<Request>,
}

/// Everything the supervisor knows about one physical run.
///
/// Every fact is about [`Inventory::generation`] and nothing else. A value for
/// another generation replaces the whole value, so evidence about one run
/// cannot be read as evidence about another. Dispatching an operation that can
/// change what runs makes the value uncertain before the call, and only a
/// generation-matched reply or observation makes it definite again.
///
/// No halt or pause time is ever earlier than the latest dispatch to this run:
/// a proof stamped before the operation that produced it is refused, so the
/// value carries no time for it rather than a backdated one.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Inventory(Evidence);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    state: VmState,
    generation: Option<Uuid>,
    uncertain: Option<Dispatched>,
    dispatched_at: Option<Instant>,
    observed_at: Option<Instant>,
    paused_at: Option<Instant>,
    stop_initiated_at: Option<Instant>,
    stop_completed: Option<Instant>,
    armed: Option<Arm>,
    arming: Option<Arm>,
}

impl<'de> Deserialize<'de> for Inventory {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let inventory = Self(Evidence::deserialize(deserializer)?);
        if !inventory.valid() {
            return Err(de::Error::custom("inconsistent run evidence"));
        }
        Ok(inventory)
    }
}

impl Inventory {
    pub(crate) fn unknown(generation: Option<Uuid>) -> Self {
        Self::fresh(VmState::Unknown, generation, None)
    }

    fn fresh(state: VmState, generation: Option<Uuid>, at: Option<Instant>) -> Self {
        Self(Evidence {
            state,
            generation,
            uncertain: None,
            dispatched_at: None,
            observed_at: at,
            paused_at: None,
            stop_initiated_at: None,
            stop_completed: None,
            armed: None,
            arming: None,
        })
    }

    /// Keep the same-boot history needed to date the next proof. Begin
    /// with uncertain inventory even if an earlier process observed a pause.
    pub(crate) fn recovered(prior: Option<Self>) -> Self {
        let Some(prior) = prior else {
            return Self::unknown(None);
        };
        Self(Evidence {
            uncertain: prior.0.uncertain,
            dispatched_at: prior.0.dispatched_at,
            stop_initiated_at: prior.0.stop_initiated_at,
            armed: prior.0.armed,
            arming: prior.0.arming,
            ..Self::unknown(prior.0.generation).0
        })
    }

    /// A same-boot reading before any durable sample cannot date new evidence.
    pub(crate) fn clock_floor(&self) -> Option<Instant> {
        self.0.dispatched_at.max(self.0.observed_at)
    }

    pub fn state(&self) -> VmState {
        self.0.state
    }
    pub fn generation(&self) -> Option<Uuid> {
        self.0.generation
    }
    pub fn observation(&self) -> Observation {
        Observation::new(self.0.state, self.0.generation)
    }
    /// The dispatched operation whose outcome this value still awaits.
    pub fn uncertain(&self) -> Option<Dispatched> {
        self.0.uncertain
    }
    /// When the supervisor last dispatched an operation that can change this
    /// run or its timer. Every later halt or pause time is at or after it.
    pub fn dispatched_at(&self) -> Option<Instant> {
        self.0.dispatched_at
    }
    /// When the supervisor established this value for this generation.
    pub fn observed_at(&self) -> Option<Instant> {
        self.0.observed_at
    }
    pub fn paused_at(&self) -> Option<Instant> {
        self.0.paused_at
    }
    pub fn stop_initiated_at(&self) -> Option<Instant> {
        self.0.stop_initiated_at
    }
    /// Upper bound from irreversible halt proof about this generation.
    pub fn last_execution_by(&self) -> Option<Instant> {
        self.0.stop_completed
    }
    pub fn stop_completed(&self) -> Option<Instant> {
        self.0.stop_completed
    }
    /// The latest arm the driver confirmed for this generation.
    pub fn armed(&self) -> Option<Arm> {
        self.0.armed
    }
    /// An arm dispatched without confirmation. The timer may hold it.
    pub fn arming(&self) -> Option<Arm> {
        self.0.arming
    }

    /// Start from scratch unless the generation is the same one.
    fn scope(&mut self, generation: Option<Uuid>) {
        if self.0.generation != generation {
            *self = Self::unknown(generation);
        }
    }

    /// A time for evidence about this run, refused if it predates the latest
    /// dispatch. Proof cannot be older than the operation that produced it.
    fn stamp(&self, at: Option<Instant>) -> Option<Instant> {
        at.filter(|at| {
            self.0
                .dispatched_at
                .is_none_or(|dispatched| *at >= dispatched)
        })
    }

    fn set(&mut self, state: VmState, at: Option<Instant>) {
        self.0.state = state;
        self.0.observed_at = self.stamp(at);
        if state != VmState::Paused {
            self.0.paused_at = None;
        }
        if state != VmState::Stopped {
            self.0.stop_completed = None;
        }
    }

    /// Record an observation of the current generation or a newly named run.
    pub(crate) fn observe(&mut self, observed: Observation, at: Instant) {
        self.scope(observed.generation);
        self.set(observed.state, Some(at));
        if matches!(
            observed.state,
            VmState::Stopped | VmState::Paused | VmState::Running
        ) {
            self.0.uncertain = None;
        }
    }

    /// The operation may now change what runs. A start may create a run the
    /// supervisor cannot name, so nothing about the previous run survives it.
    pub(crate) fn dispatch(
        &mut self,
        operation: Dispatched,
        generation: Option<Uuid>,
        at: Instant,
    ) {
        if operation == Dispatched::Start {
            *self = Self::fresh(VmState::LaunchUnknown, None, Some(at));
            self.0.uncertain = Some(operation);
            self.0.dispatched_at = Some(at);
            return;
        }
        self.scope(generation);
        self.0.dispatched_at = self.0.dispatched_at.max(Some(at));
        self.set(VmState::Unknown, Some(at));
        self.0.uncertain = Some(operation);
        if operation == Dispatched::Stop {
            self.0.stop_initiated_at.get_or_insert(at);
        }
    }

    /// The start's dispatch time carries over to the run it created.
    pub(crate) fn started(&mut self, generation: Uuid, at: Instant) {
        let dispatched = self.0.dispatched_at;
        *self = Self::fresh(VmState::Paused, Some(generation), None);
        self.0.dispatched_at = dispatched;
        self.set(VmState::Paused, Some(at));
    }

    pub(crate) fn resumed(&mut self, at: Instant) {
        self.set(VmState::Running, Some(at));
        self.0.uncertain = None;
    }

    pub(crate) fn paused(&mut self, at: Instant) {
        self.set(VmState::Paused, Some(at));
        self.0.uncertain = None;
        self.0.paused_at = self.0.observed_at;
    }

    /// Halt proof for this generation at `at`, or without a clock reading.
    /// Without one the value carries no time at all: an earlier sample would
    /// date the halt before the operation that proved it.
    pub(crate) fn halted(&mut self, at: Option<Instant>) {
        let at = self.stamp(at);
        self.set(VmState::Stopped, at);
        self.0.uncertain = None;
        self.0.stop_completed = at;
        self.0.armed = None;
        self.0.arming = None;
    }

    /// The state is no longer known. Keep identity and dispatch history.
    pub(crate) fn unsettled(&mut self, at: Option<Instant>) {
        let state = if self.0.uncertain == Some(Dispatched::Start) {
            VmState::LaunchUnknown
        } else {
            VmState::Unknown
        };
        self.set(state, at);
    }

    /// An escalation result names its own generation and carries no clock.
    pub(crate) fn escalated(&mut self, generation: Option<Uuid>, halted: bool) {
        self.scope(generation);
        if halted {
            self.halted(None);
        } else {
            self.unsettled(self.0.observed_at);
        }
    }

    pub(crate) fn clock_lost(&mut self) {
        self.unsettled(None);
    }

    pub(crate) fn arm_dispatched(&mut self, generation: Uuid, arm: Arm, at: Instant) {
        self.scope(Some(generation));
        self.0.dispatched_at = self.0.dispatched_at.max(Some(at));
        self.0.observed_at = None;
        self.0.paused_at = None;
        self.0.arming = Some(arm);
    }

    pub(crate) fn arm_confirmed(&mut self) {
        self.0.armed = self.0.arming.take().or(self.0.armed);
    }

    /// Arms recorded before the arming process was stored name the process
    /// whose report carried them.
    pub(crate) fn with_arm_origin(mut self, origin: ClockOrigin) -> Self {
        for arm in [&mut self.0.armed, &mut self.0.arming]
            .into_iter()
            .flatten()
        {
            arm.origin.get_or_insert(origin);
        }
        self
    }

    /// Reject records that claim proof or a timer without a matching run, or
    /// date evidence inconsistently with the samples that produced it.
    pub(crate) fn valid(&self) -> bool {
        let named = self.0.generation.is_some();
        let has_run_evidence = self.0.paused_at.is_some()
            || self.0.stop_initiated_at.is_some()
            || self.0.stop_completed.is_some()
            || self.0.armed.is_some()
            || self.0.arming.is_some();
        (!has_run_evidence || named)
            && match self.0.uncertain {
                Some(Dispatched::Start) => {
                    !named
                        && self.0.dispatched_at.is_some()
                        && matches!(self.0.state, VmState::Unknown | VmState::LaunchUnknown)
                }
                Some(_) => {
                    named && self.0.dispatched_at.is_some() && self.0.state == VmState::Unknown
                }
                None => true,
            }
            && self
                .0
                .observed_at
                .is_none_or(|at| self.stamp(Some(at)).is_some())
            && self
                .0
                .stop_initiated_at
                .is_none_or(|at| Some(at) <= self.0.dispatched_at)
            && self.0.paused_at.is_none_or(|at| {
                self.0.state == VmState::Paused
                    && Some(at) >= self.0.dispatched_at
                    && Some(at) <= self.0.observed_at
            })
            && self.0.stop_completed.is_none_or(|at| {
                self.0.state == VmState::Stopped
                    && Some(at) >= self.0.dispatched_at
                    && Some(at) <= self.0.observed_at
            })
            && (self.0.state != VmState::Stopped
                || (self.0.uncertain.is_none()
                    && self.0.armed.is_none()
                    && self.0.arming.is_none()))
            && (!matches!(self.0.state, VmState::Running | VmState::Paused) || named)
            && [self.0.armed, self.0.arming]
                .into_iter()
                .flatten()
                .all(|arm| {
                    arm.deadline.valid()
                        && Some(arm.deadline.sent) <= self.0.dispatched_at
                        && arm
                            .request
                            .is_none_or(|request| request.sent == arm.deadline.sent)
                })
    }

    /// Compare two reports' values without their sample times.
    pub(crate) fn same_apart_from_sample(&self, other: &Self) -> bool {
        Self(Evidence {
            observed_at: other.0.observed_at,
            ..self.0
        }) == *other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUN: Uuid = Uuid::from_u128(7);

    #[test]
    fn halt_and_pause_times_never_precede_the_latest_dispatch() {
        let mut inventory = Inventory::unknown(Some(RUN));
        inventory.dispatch(Dispatched::Stop, Some(RUN), Instant(10));
        inventory.halted(Some(Instant(5)));
        assert_eq!(inventory.state(), VmState::Stopped);
        assert_eq!(inventory.observed_at(), None);
        assert_eq!(inventory.stop_completed(), None);
        assert_eq!(inventory.last_execution_by(), None);

        let mut inventory = Inventory::unknown(Some(RUN));
        inventory.dispatch(Dispatched::Pause, Some(RUN), Instant(10));
        inventory.paused(Instant(9));
        assert_eq!(inventory.paused_at(), None);
        assert_eq!(inventory.last_execution_by(), None);
        inventory.dispatch(Dispatched::Stop, Some(RUN), Instant(12));
        inventory.halted(Some(Instant(12)));
        assert_eq!(inventory.stop_completed(), Some(Instant(12)));
        assert_eq!(inventory.observed_at(), Some(Instant(12)));
    }

    #[test]
    fn escalated_halt_without_a_clock_carries_no_earlier_sample() {
        let mut inventory = Inventory::unknown(Some(RUN));
        inventory.dispatch(Dispatched::Stop, Some(RUN), Instant(10));
        // A driver timeout keeps the dispatch sample on the unknown value.
        inventory.unsettled(inventory.observed_at());
        assert_eq!(inventory.observed_at(), Some(Instant(10)));
        inventory.escalated(Some(RUN), true);
        assert_eq!(inventory.state(), VmState::Stopped);
        assert_eq!(inventory.observed_at(), None);
        assert_eq!(inventory.stop_completed(), None);
        assert_eq!(inventory.stop_initiated_at(), Some(Instant(10)));
    }
}
