use crate::{Deadline, Instant};
use canaveral_vm::{Observation, VmState};
use serde::{Deserialize, Serialize};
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
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Inventory {
    state: VmState,
    generation: Option<Uuid>,
    uncertain: Option<Dispatched>,
    dispatched_at: Option<Instant>,
    observed_at: Option<Instant>,
    paused_at: Option<Instant>,
    stop_initiated_at: Option<Instant>,
    last_execution_by: Option<Instant>,
    stop_completed: Option<Instant>,
    armed: Option<Arm>,
    arming: Option<Arm>,
}

impl Inventory {
    pub(crate) fn unknown(generation: Option<Uuid>) -> Self {
        Self::fresh(VmState::Unknown, generation, None)
    }

    fn fresh(state: VmState, generation: Option<Uuid>, at: Option<Instant>) -> Self {
        Self {
            state,
            generation,
            uncertain: None,
            dispatched_at: None,
            observed_at: at,
            paused_at: None,
            stop_initiated_at: None,
            last_execution_by: None,
            stop_completed: None,
            armed: None,
            arming: None,
        }
    }

    /// A new process keeps the run identity and its timer arms, not the
    /// previous process's timestamps.
    pub(crate) fn recovered(prior: Option<Self>) -> Self {
        let Some(prior) = prior else {
            return Self::unknown(None);
        };
        Self {
            armed: prior.armed,
            arming: prior.arming,
            ..Self::unknown(prior.generation)
        }
    }

    pub fn state(&self) -> VmState {
        self.state
    }
    pub fn generation(&self) -> Option<Uuid> {
        self.generation
    }
    pub fn observation(&self) -> Observation {
        Observation::new(self.state, self.generation)
    }
    /// The dispatched operation whose outcome this value still awaits.
    pub fn uncertain(&self) -> Option<Dispatched> {
        self.uncertain
    }
    /// When the supervisor last dispatched an operation that can change this
    /// run or its timer. Every later halt or pause time is at or after it.
    pub fn dispatched_at(&self) -> Option<Instant> {
        self.dispatched_at
    }
    /// When the supervisor established this value for this generation.
    pub fn observed_at(&self) -> Option<Instant> {
        self.observed_at
    }
    pub fn paused_at(&self) -> Option<Instant> {
        self.paused_at
    }
    pub fn stop_initiated_at(&self) -> Option<Instant> {
        self.stop_initiated_at
    }
    /// Upper bound from pause or halt proof about this generation.
    pub fn last_execution_by(&self) -> Option<Instant> {
        self.last_execution_by
    }
    pub fn stop_completed(&self) -> Option<Instant> {
        self.stop_completed
    }
    /// The latest arm the driver confirmed for this generation.
    pub fn armed(&self) -> Option<Arm> {
        self.armed
    }
    /// An arm dispatched without confirmation. The timer may hold it.
    pub fn arming(&self) -> Option<Arm> {
        self.arming
    }

    /// Start from scratch unless the generation is the same one.
    fn scope(&mut self, generation: Option<Uuid>) {
        if self.generation != generation {
            *self = Self::unknown(generation);
        }
    }

    /// A time for evidence about this run, refused if it predates the latest
    /// dispatch. Proof cannot be older than the operation that produced it.
    fn stamp(&self, at: Option<Instant>) -> Option<Instant> {
        at.filter(|at| {
            self.dispatched_at
                .is_none_or(|dispatched| *at >= dispatched)
        })
    }

    fn set(&mut self, state: VmState, at: Option<Instant>) {
        self.state = state;
        self.observed_at = self.stamp(at);
        if state == VmState::Running {
            self.paused_at = None;
            self.last_execution_by = None;
            self.stop_completed = None;
        }
    }

    /// Record a driver observation. Only a definite state clears uncertainty.
    pub(crate) fn observe(&mut self, observed: Observation, at: Instant) {
        self.scope(observed.generation);
        self.set(observed.state, Some(at));
        if matches!(
            observed.state,
            VmState::Stopped | VmState::Paused | VmState::Running
        ) {
            self.uncertain = None;
        } else {
            self.paused_at = None;
            self.last_execution_by = None;
            self.stop_completed = None;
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
            self.uncertain = Some(operation);
            self.dispatched_at = Some(at);
            return;
        }
        self.scope(generation);
        self.dispatched_at = self.dispatched_at.max(Some(at));
        self.set(VmState::Unknown, Some(at));
        self.uncertain = Some(operation);
        match operation {
            // A resume whose reply is lost may already have run the guest.
            Dispatched::Resume => {
                self.paused_at = None;
                self.last_execution_by = None;
            }
            Dispatched::Stop => {
                self.stop_initiated_at.get_or_insert(at);
            }
            Dispatched::Start | Dispatched::Pause => {}
        }
    }

    /// The start's dispatch time carries over to the run it created.
    pub(crate) fn started(&mut self, generation: Uuid, at: Instant) {
        let dispatched = self.dispatched_at;
        *self = Self::fresh(VmState::Paused, Some(generation), None);
        self.dispatched_at = dispatched;
        self.set(VmState::Paused, Some(at));
    }

    pub(crate) fn resumed(&mut self, at: Instant) {
        self.set(VmState::Running, Some(at));
        self.uncertain = None;
    }

    pub(crate) fn paused(&mut self, at: Instant) {
        self.set(VmState::Paused, Some(at));
        self.uncertain = None;
        self.paused_at = self.observed_at;
        self.last_execution_by = self.observed_at;
    }

    /// Halt proof for this generation at `at`, or without a clock reading.
    /// Without one the value carries no time at all: an earlier sample would
    /// date the halt before the operation that proved it.
    pub(crate) fn halted(&mut self, at: Option<Instant>) {
        let at = self.stamp(at);
        self.set(VmState::Stopped, at);
        self.uncertain = None;
        if let Some(at) = at {
            self.last_execution_by.get_or_insert(at);
            self.stop_completed = Some(at);
        }
        self.armed = None;
        self.arming = None;
    }

    /// The state is no longer known. Facts already proven about this
    /// generation stay true and remain reported.
    pub(crate) fn unsettled(&mut self, at: Option<Instant>) {
        let state = if self.uncertain == Some(Dispatched::Start) {
            VmState::LaunchUnknown
        } else {
            VmState::Unknown
        };
        self.set(state, at);
    }

    /// A stop failed or exited without halt proof. Report no bound.
    pub(crate) fn suspect(&mut self, at: Option<Instant>) {
        self.unsettled(at);
        self.last_execution_by = None;
        self.stop_completed = None;
    }

    /// An escalation result names its own generation and carries no clock.
    pub(crate) fn escalated(&mut self, generation: Option<Uuid>, halted: bool) {
        self.scope(generation);
        if halted {
            self.halted(None);
        } else {
            self.unsettled(self.observed_at);
        }
    }

    pub(crate) fn clock_lost(&mut self) {
        self.unsettled(None);
    }

    pub(crate) fn arm_dispatched(&mut self, generation: Uuid, arm: Arm, at: Instant) {
        self.scope(Some(generation));
        self.dispatched_at = self.dispatched_at.max(Some(at));
        self.arming = Some(arm);
    }

    pub(crate) fn arm_confirmed(&mut self) {
        self.armed = self.arming.take().or(self.armed);
    }

    /// Compare two reports' values without their sample times.
    pub(crate) fn same_apart_from_sample(&self, other: &Self) -> bool {
        Self {
            observed_at: other.observed_at,
            ..*self
        } == *other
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
