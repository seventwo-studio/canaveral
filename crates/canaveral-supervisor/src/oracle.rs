//! Model the driver and the disk separately from the supervisor. Faults are
//! injected at command boundaries so exploration does not need threads or I/O.

use super::*;
use crate::{FirstPlacement, TimingLimits};
use canaveral_vm::SupervisorToken;
use std::collections::{BTreeMap, BTreeSet};

const TARGET: Target = Target {
    installation: Uuid::from_u128(1),
    host: Uuid::from_u128(2),
    workload: Uuid::from_u128(3),
};
const PLACEMENT: Placement = Placement {
    epoch: 1,
    incarnation: 1,
    generation: 1,
};

/// The token provisioned with the first placement. Every saved record must
/// keep it.
fn owner() -> SupervisorToken {
    serde_json::from_value(serde_json::json!([Uuid::from_u128(5), Uuid::from_u128(6)])).unwrap()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Tick,
    Grant,
    Start,
    Sleep,
    Wake,
    Replace,
    Remove,
    Exit,
    Suspend,
    ExternalResume,
    Halt,
    Restart,
    Regress,
    Reboot,
    Prepare,
    Ack,
    Lost,
    Failed,
    Timeout,
    TimeoutAfterEffect,
    EmergencyUnknown,
    EmergencyUnverified,
    WorkerReturns,
    CrashBeforeReply,
    CrashBeforeReplyRegressed,
    UnknownNamed,
    UnknownUnnamed,
    NotOwned,
    LaunchUnknown,
    StopUnverified,
}

const IDLE: &[Action] = &[
    Action::Tick,
    Action::Grant,
    Action::Start,
    Action::Sleep,
    Action::Wake,
    Action::Replace,
    Action::Remove,
    Action::Exit,
    Action::Suspend,
    Action::ExternalResume,
    Action::Halt,
    Action::Restart,
    Action::Regress,
    Action::Reboot,
];
const MUTATION: &[Action] = &[
    Action::Ack,
    Action::Lost,
    Action::Failed,
    Action::Timeout,
    Action::TimeoutAfterEffect,
    Action::CrashBeforeReply,
    Action::CrashBeforeReplyRegressed,
    Action::Restart,
    Action::Reboot,
    Action::Replace,
    Action::Remove,
    Action::ExternalResume,
];
const OBSERVE: &[Action] = &[
    Action::Ack,
    Action::Failed,
    Action::Timeout,
    Action::Restart,
    Action::Reboot,
    Action::UnknownNamed,
    Action::UnknownUnnamed,
    Action::NotOwned,
    Action::LaunchUnknown,
];

#[derive(Clone)]
struct Guest {
    created: Instant,
    last_execution: Option<Instant>,
    can_execute: bool,
    halt: Option<Instant>,
    dispatches: BTreeSet<Instant>,
    stop_dispatches: BTreeSet<Instant>,
    pauses: BTreeSet<Instant>,
    arms: Vec<Arm>,
    confirmed: Vec<Arm>,
}

#[derive(Clone)]
struct World {
    boot: Uuid,
    wall: u64,
    tick: Instant,
    next: u128,
    current: Observation,
    guests: BTreeMap<Uuid, Guest>,
    // Delivered identities and terminal proofs are independent of what the
    // supervisor remembered. Unpublished observations can be lost on crash.
    known: BTreeSet<Uuid>,
    proved: BTreeSet<Uuid>,
    displaced: BTreeSet<Uuid>,
    admission_unknown: bool,
}

impl World {
    fn new() -> Self {
        Self {
            boot: Uuid::from_u128(4),
            wall: 0,
            tick: Instant(10),
            next: 10,
            current: Observation::new(VmState::Stopped, None),
            guests: BTreeMap::new(),
            known: BTreeSet::new(),
            proved: BTreeSet::new(),
            displaced: BTreeSet::new(),
            admission_unknown: true,
        }
    }

    fn advance(&mut self) {
        self.wall += 1;
        self.tick.0 += 1;
        for guest in self.guests.values_mut().filter(|guest| guest.can_execute) {
            guest.last_execution = Some(self.tick);
        }
    }

    fn create(&mut self) -> Uuid {
        let run = Uuid::from_u128(self.next);
        self.next += 1;
        self.guests.insert(
            run,
            Guest {
                created: self.tick,
                last_execution: None,
                can_execute: false,
                halt: None,
                dispatches: BTreeSet::new(),
                stop_dispatches: BTreeSet::new(),
                pauses: BTreeSet::new(),
                arms: Vec::new(),
                confirmed: Vec::new(),
            },
        );
        self.current = Observation::new(VmState::Paused, Some(run));
        run
    }

    fn resume(&mut self, run: Uuid) {
        let guest = self.guests.get_mut(&run).unwrap();
        assert!(guest.halt.is_none());
        guest.can_execute = true;
        guest.last_execution = Some(self.tick);
        self.current.state = VmState::Running;
    }

    fn halt(&mut self, run: Uuid) {
        let guest = self.guests.get_mut(&run).unwrap();
        guest.can_execute = false;
        guest.halt.get_or_insert(self.tick);
        if self.current.generation == Some(run) {
            self.current.state = VmState::Stopped;
        }
    }

    fn saw(&mut self, run: Uuid, stopped: bool) {
        self.known.insert(run);
        if stopped {
            assert!(self.guests[&run].halt.is_some());
            self.proved.insert(run);
            self.displaced.remove(&run);
        }
    }

    fn observation(&mut self, observation: Observation) {
        self.admission_unknown = !matches!(
            observation.state,
            VmState::Stopped | VmState::Running | VmState::Paused
        );
        if let Some(run) = observation.generation {
            if Some(run) == self.current.generation {
                self.displaced.extend(
                    self.known
                        .iter()
                        .copied()
                        .filter(|known| *known != run && !self.proved.contains(known)),
                );
            }
            self.saw(run, observation.state == VmState::Stopped);
        }
    }

    fn check(&self, report: &Report) {
        if report.origin.boot != self.boot {
            return;
        }
        if report.emergency_stop == Some(EmergencyStopResult::Driver(StopOutcome::Stopped)) {
            let run = report
                .emergency_generation
                .expect("unscoped emergency halt");
            assert!(self.proved.contains(&run) && self.guests[&run].halt.is_some());
        }
        let mut ids = BTreeSet::new();
        for inventory in std::iter::once(&report.inventory).chain(&report.superseded) {
            let Some(run) = inventory.generation() else {
                assert!(inventory.paused_at().is_none());
                assert!(inventory.stop_initiated_at().is_none());
                assert!(inventory.last_execution_by().is_none());
                assert!(inventory.stop_completed().is_none());
                assert!(inventory.armed().is_none() && inventory.arming().is_none());
                continue;
            };
            assert!(ids.insert(run), "duplicate run {run}");
            let guest = &self.guests[&run];
            if inventory.state() == VmState::Stopped {
                assert!(!guest.can_execute && guest.halt.is_some(), "{inventory:?}");
                assert!(self.proved.contains(&run), "halt without delivered proof");
                if let Some(sample) = inventory.observed_at() {
                    assert!(guest.halt.unwrap() <= sample, "{inventory:?}");
                }
            }
            if let Some(bound) = inventory.last_execution_by() {
                assert!(!guest.can_execute, "{inventory:?}");
                assert!(guest.last_execution.is_none_or(|last| last <= bound));
            }
            if let Some(at) = inventory.stop_completed() {
                assert!(guest.halt.is_some_and(|halt| halt <= at));
                assert!(inventory
                    .dispatched_at()
                    .is_none_or(|dispatch| dispatch <= at));
            }
            if let Some(at) = inventory.paused_at() {
                assert!(guest.pauses.contains(&at), "pause belongs to another run");
            }
            if let Some(at) = inventory.stop_initiated_at() {
                assert!(
                    guest.stop_dispatches.contains(&at),
                    "stop belongs to another run"
                );
            }
            if let Some(at) = inventory.dispatched_at() {
                assert!(
                    guest.dispatches.contains(&at),
                    "dispatch belongs to another run"
                );
            }
            if let Some(at) = inventory.observed_at() {
                assert!(guest.created <= at && at <= self.tick, "{inventory:?}");
            }
            // The driver sees only the deadline and epoch of an arm.
            let timer = |arm: Arm| Arm {
                origin: None,
                request: None,
                ..arm
            };
            if let Some(arm) = inventory.arming() {
                assert!(
                    guest.arms.contains(&timer(arm)),
                    "arm belongs to another run"
                );
            }
            if let Some(arm) = inventory.armed() {
                assert!(
                    guest.confirmed.contains(&timer(arm)),
                    "unconfirmed or misattributed arm"
                );
            }
        }
        assert!(report.clock_floor <= self.tick);
    }
}

#[derive(Clone)]
struct Scenario {
    world: World,
    machine: Machine,
    saved: Record,
    /// The token the binding recovered. `None` models a survivor from before
    /// ownership enforcement: no usable record, and a legacy instance that
    /// accepts ordinary observe, pause and stop but never a start.
    owner: Option<SupervisorToken>,
    command: Option<Command>,
    issue_at: Instant,
    prepared: bool,
    disabled: bool,
    regressed: bool,
    pending_worker: bool,
    refused: Vec<Command>,
    steps: usize,
}

impl Scenario {
    fn new() -> Self {
        let world = World::new();
        let initial = FirstPlacement::from_verified_new_placement(
            AppliedPlacement {
                target: TARGET,
                placement: PLACEMENT,
            },
            owner(),
        )
        .initial_record();
        let mut machine = Machine::recover(Self::config(&world), Instant(0), Some(&initial));
        let saved = machine.startup_record().unwrap();
        machine.startup_committed();
        Self {
            world,
            machine,
            saved,
            owner: Some(owner()),
            command: None,
            issue_at: Instant(0),
            prepared: false,
            disabled: false,
            regressed: false,
            pending_worker: false,
            refused: Vec::new(),
            steps: 0,
        }
    }

    fn config(world: &World) -> Config {
        Config {
            target: TARGET,
            boot: world.boot,
            timing: Timing::new(TimingLimits {
                fast_rate_ppm: 1_000_000,
                max_duration_ns: 150,
                initiation_real_ns: 10,
                completion_host_ns: 10,
                lost_host_ns: 0,
                timer_quantum_ns: 1,
            })
            .unwrap(),
            protected: true,
            has_other_node: true,
        }
    }

    fn clock(&self) -> Instant {
        if self.regressed {
            Instant(0)
        } else {
            self.world.tick
        }
    }

    fn check(&self) {
        let report = self.machine.report();
        self.world.check(&report);
        if let Some(saved) = &self.saved.last_report {
            self.world.check(saved);
        }
        for run in self.world.known.difference(&self.world.proved) {
            assert!(
                report.inventory.generation() == Some(*run)
                    || report
                        .superseded
                        .iter()
                        .any(|entry| entry.generation() == Some(*run)),
                "lost unresolved generation {run}: {report:?}"
            );
        }
        if self.command.is_none()
            && (self.owner.is_none()
                || self.world.admission_unknown
                || !self.world.displaced.is_empty())
        {
            assert!(self.machine.clone().prepare_request(self.clock()).is_err());
        }
    }

    fn save(&mut self, record: Record) {
        assert!(record.valid(), "{record:?}");
        // Only a recovered token can be persisted, and no transition changes it.
        assert_eq!(Some(record.supervisor_token), self.owner, "token changed");
        if let Some(previous) = self
            .saved
            .last_report
            .as_ref()
            .filter(|report| report.origin.boot == self.world.boot)
        {
            let updated = record.last_report.as_ref().unwrap();
            assert!(updated.clock_floor >= previous.clock_floor);
            for run in previous
                .superseded
                .iter()
                .chain(std::iter::once(&previous.inventory))
            {
                if let Some(id) = run
                    .generation()
                    .filter(|id| !self.world.proved.contains(id))
                {
                    assert!(
                        updated.inventory.generation() == Some(id)
                            || updated
                                .superseded
                                .iter()
                                .any(|entry| entry.generation() == Some(id)),
                        "lost durable unresolved generation {id}"
                    );
                }
            }
        }
        self.saved = record;
    }

    fn issue(&mut self, decision: Decision) {
        self.command = decision.command;
        self.prepared = false;
        self.issue_at = self.clock();
        if let Some(cmd) = self.command {
            self.steps += 1;
            assert!(self.steps <= 10, "drive did not return after ten commands");
            assert!(!self.refused.contains(&cmd), "retried stale {cmd:?}");
            // Without the token the binding can only contain execution.
            assert!(
                self.owner.is_some()
                    || matches!(
                        cmd,
                        Command::Observe
                            | Command::Pause(_)
                            | Command::ForceStop(_)
                            | Command::EmergencyStop(_)
                    ),
                "tokenless binding issued {cmd:?}"
            );
            let run = match cmd {
                Command::Arm {
                    generation,
                    deadline,
                    epoch,
                    ..
                } => {
                    let guest = self.world.guests.get_mut(&generation).unwrap();
                    guest.arms.push(Arm {
                        deadline,
                        epoch,
                        origin: None,
                        request: None,
                    });
                    Some(generation)
                }
                Command::ForceStop(run) => {
                    self.world
                        .guests
                        .get_mut(&run)
                        .unwrap()
                        .stop_dispatches
                        .insert(self.issue_at);
                    Some(run)
                }
                Command::Resume(run) | Command::Pause(run) => Some(run),
                _ => None,
            };
            if let Some(run) = run {
                self.world
                    .guests
                    .get_mut(&run)
                    .unwrap()
                    .dispatches
                    .insert(self.issue_at);
            }
        } else if let Some(record) = self.machine.report_to_persist() {
            self.save(record.clone());
            self.machine.report_saved(record);
        }
    }

    fn start_event(&mut self, event: Event<'_>) {
        self.refused.clear();
        self.steps = 0;
        let decision = self.machine.step(self.clock(), event);
        self.issue(decision);
    }

    fn grant(&mut self) {
        if let Ok(record) = self.machine.prepare_request(self.clock()) {
            self.save(record.clone());
            let request = self.machine.request_committed(record);
            let grant = PlacementAuthority::from_verified(
                Grant {
                    target: TARGET,
                    placement: PLACEMENT,
                    request,
                    duration_ns: 150,
                },
                AppliedPlacement {
                    target: TARGET,
                    placement: PLACEMENT,
                },
                Admission {
                    target: TARGET,
                    placement: PLACEMENT,
                    admitted: true,
                    applied_revocation: 1,
                    required_revocation: 1,
                },
            );
            self.start_event(Event::Authority(&grant));
        }
    }

    fn restart(&mut self, action: Action) {
        if action == Action::Reboot {
            self.world.boot = Uuid::from_u128(self.world.boot.as_u128() + 1);
            // The reboot terminates every previous-boot generation.
            self.world.tick = Instant(1);
            self.world.guests.clear();
            self.world.current = Observation::new(VmState::Stopped, None);
        }
        self.world.admission_unknown = true;
        self.world.known.clear();
        self.world.displaced.clear();
        if let Some(report) = self
            .saved
            .last_report
            .as_ref()
            .filter(|report| report.origin.boot == self.world.boot)
        {
            self.world.known.extend(report.inventory.generation());
            for run in &report.superseded {
                self.world.known.extend(run.generation());
                self.world.displaced.extend(run.generation());
            }
        }
        self.world
            .proved
            .retain(|run| self.world.guests.contains_key(run));
        self.regressed = action == Action::Regress
            && self.saved.last_report.as_ref().is_some_and(|report| {
                report.origin.boot == self.world.boot && report.clock_floor > Instant(0)
            });
        self.disabled = false;
        self.pending_worker = false;
        if self.owner.is_some() {
            self.machine =
                Machine::recover(Self::config(&self.world), Instant(0), Some(&self.saved));
            self.saved = self.machine.startup_record().unwrap();
            self.machine.startup_committed();
        } else {
            self.machine = Machine::recover(Self::config(&self.world), Instant(0), None);
        }
        self.start_event(Event::Tick);
    }

    fn dispatch(&mut self, cmd: Command, action: Action) -> Completion {
        let ack = action == Action::Ack;
        let effect = matches!(
            action,
            Action::Ack
                | Action::Lost
                | Action::CrashBeforeReply
                | Action::CrashBeforeReplyRegressed
                | Action::TimeoutAfterEffect
        );
        let mut result = Completion::Failed;
        let current = self.world.current.generation;
        let run = match cmd {
            Command::ForceStop(run) | Command::Pause(run) | Command::Resume(run) => Some(run),
            Command::Arm { generation, .. } => Some(generation),
            _ => None,
        };
        if let Some(run) = run.filter(|run| Some(*run) != current) {
            self.world.admission_unknown = true;
            self.world.displaced.insert(run);
            self.refused.push(cmd);
            return Completion::StaleRun;
        }
        match cmd {
            Command::Observe => {
                let observation = match action {
                    Action::Ack => self.world.current,
                    Action::UnknownNamed => Observation::new(VmState::Unknown, current),
                    Action::UnknownUnnamed => Observation::new(VmState::Unknown, None),
                    Action::NotOwned => Observation::new(VmState::NotOwned, None),
                    Action::LaunchUnknown => Observation::new(VmState::LaunchUnknown, current),
                    _ => {
                        self.world.admission_unknown = self
                            .world
                            .known
                            .difference(&self.world.proved)
                            .next()
                            .is_some()
                            || self.world.admission_unknown;
                        return result;
                    }
                };
                self.world.observation(observation);
                return Completion::Observed(observation);
            }
            Command::StartPaused if effect && self.world.current.state == VmState::Stopped => {
                let run = self.world.create();
                self.world
                    .guests
                    .get_mut(&run)
                    .unwrap()
                    .dispatches
                    .insert(self.issue_at);
                if ack {
                    self.world.saw(run, false);
                    result = Completion::Started(run);
                }
            }
            Command::Pause(run) if effect && self.world.current.state == VmState::Running => {
                let guest = self.world.guests.get_mut(&run).unwrap();
                guest.can_execute = false;
                self.world.current.state = VmState::Paused;
                if ack {
                    guest.pauses.insert(self.world.tick);
                    result = Completion::Acknowledged;
                }
            }
            Command::Resume(run) if effect && self.world.current.state == VmState::Paused => {
                self.world.resume(run);
                if ack {
                    result = Completion::Acknowledged;
                }
            }
            Command::Arm {
                generation,
                deadline,
                epoch,
                ..
            } if effect && self.world.guests[&generation].halt.is_none() => {
                if ack {
                    self.world
                        .guests
                        .get_mut(&generation)
                        .unwrap()
                        .confirmed
                        .push(Arm {
                            deadline,
                            epoch,
                            origin: None,
                            request: None,
                        });
                    result = Completion::Acknowledged;
                }
            }
            Command::ForceStop(run) if effect => {
                self.world.halt(run);
                if ack {
                    self.world.saw(run, true);
                    result = Completion::Stopped(StopOutcome::Stopped);
                }
            }
            Command::ForceStop(_) if action == Action::StopUnverified => {
                self.world.current.state = VmState::ExitedUnverified;
                result = Completion::Stopped(StopOutcome::ExitedUnverified);
            }
            _ => {}
        }
        self.world.admission_unknown = !matches!(
            result,
            Completion::Started(_)
                | Completion::Acknowledged
                | Completion::Stopped(StopOutcome::Stopped)
        );
        result
    }

    fn apply(&mut self, action: Action) {
        self.world.advance();
        match action {
            Action::Restart | Action::Regress | Action::Reboot => self.restart(action),
            Action::Replace => {
                self.world.create();
            }
            Action::Remove => self.world.current = Observation::new(VmState::NotOwned, None),
            Action::Exit | Action::Suspend | Action::Halt | Action::ExternalResume => {
                if let Some(run) = self
                    .world
                    .current
                    .generation
                    .filter(|run| self.world.guests[run].halt.is_none())
                {
                    match action {
                        Action::Exit => self.world.current.state = VmState::ExitedUnverified,
                        Action::Suspend => {
                            self.world.guests.get_mut(&run).unwrap().can_execute = false;
                            self.world.current.state = VmState::Suspended;
                        }
                        Action::Halt => self.world.halt(run),
                        Action::ExternalResume => self.world.resume(run),
                        _ => unreachable!(),
                    }
                }
            }
            Action::Prepare => {
                let cmd = self.command.unwrap();
                if cmd == Command::Persist {
                    self.save(self.machine.record_to_commit().unwrap());
                } else if let Some(record) = self.machine.report_to_persist() {
                    self.save(record.clone());
                    self.machine.report_saved(record);
                }
                self.prepared = true;
            }
            Action::Timeout | Action::TimeoutAfterEffect => {
                let cmd = self.command.unwrap();
                self.pending_worker = cmd != Command::Observe;
                if action == Action::TimeoutAfterEffect && self.pending_worker {
                    self.dispatch(cmd, action);
                }
                let decision = self.machine.driver_timed_out();
                self.issue(decision);
            }
            Action::WorkerReturns => self.pending_worker = false,
            Action::EmergencyUnknown => self.emergency(None),
            Action::EmergencyUnverified => {
                self.disabled = true;
                self.world.admission_unknown = true;
                self.world.observation(Observation::new(
                    VmState::ExitedUnverified,
                    self.world.current.generation,
                ));
                self.machine.emergency_result(
                    self.world.current.generation,
                    EmergencyStopResult::Driver(StopOutcome::ExitedUnverified),
                    !self.regressed,
                );
                self.command = None;
                self.save_emergency();
            }
            Action::Ack if self.command == Some(Command::Persist) => {
                let decision = self.machine.complete(self.clock(), Completion::Persisted);
                self.issue(decision);
            }
            Action::Failed if self.command == Some(Command::Persist) => {
                let decision = self.machine.complete(self.clock(), Completion::Failed);
                self.issue(decision);
            }
            Action::Ack if matches!(self.command, Some(Command::EmergencyStop(_))) => {
                self.emergency(self.world.current.generation);
            }
            Action::Ack
            | Action::Lost
            | Action::Failed
            | Action::CrashBeforeReply
            | Action::CrashBeforeReplyRegressed
            | Action::UnknownNamed
            | Action::UnknownUnnamed
            | Action::NotOwned
            | Action::LaunchUnknown
            | Action::StopUnverified => {
                let cmd = self.command.unwrap();
                let result = self.dispatch(cmd, action);
                if action == Action::CrashBeforeReplyRegressed {
                    self.restart(Action::Regress);
                } else if action == Action::CrashBeforeReply {
                    self.restart(Action::Restart);
                } else {
                    let decision = self.machine.complete(self.clock(), result);
                    self.issue(decision);
                }
            }
            Action::Tick if !self.disabled => self.start_event(Event::Tick),
            Action::Tick => self.emergency(self.world.current.generation),
            Action::Grant if !self.disabled => self.grant(),
            Action::Start if !self.disabled => self.start_event(Event::Start),
            Action::Sleep if !self.disabled => self.start_event(Event::PrepareSleep),
            Action::Wake if !self.disabled => self.start_event(Event::Wake),
            _ => {}
        }
        self.check();
    }

    fn emergency(&mut self, current: Option<Uuid>) {
        self.disabled = true;
        let report = self.machine.report();
        if report.emergency_stop == Some(EmergencyStopResult::Driver(StopOutcome::Stopped))
            && report.emergency_generation == report.inventory.generation()
            && report.inventory.state() == VmState::Stopped
        {
            return;
        }
        let known = self.machine.report().inventory.generation();
        let run = if self.pending_worker { known } else { current };
        let result = if self.pending_worker {
            EmergencyStopResult::MutationPending
        } else {
            run.map_or(EmergencyStopResult::GenerationUnknown, |run| {
                self.world.observation(self.world.current);
                self.world.halt(run);
                self.world.saw(run, true);
                EmergencyStopResult::Driver(StopOutcome::Stopped)
            })
        };
        self.machine.emergency_result(run, result, !self.regressed);
        self.command = None;
        self.save_emergency();
    }

    fn save_emergency(&mut self) {
        // The binding rereads the store, which holds no usable record.
        if self.owner.is_none() {
            return;
        }
        let mut record = self.saved.clone();
        record.outstanding = None;
        record.last_report = Some(self.machine.report());
        self.save(record);
    }

    fn actions(&self) -> &[Action] {
        match self.command {
            Some(Command::EmergencyStop(_)) => &[
                Action::Ack,
                Action::EmergencyUnknown,
                Action::EmergencyUnverified,
                Action::WorkerReturns,
                Action::Restart,
            ],
            Some(Command::Persist) if !self.prepared => {
                &[Action::Prepare, Action::Failed, Action::Restart]
            }
            Some(Command::Persist) => &[Action::Ack, Action::Restart],
            Some(cmd) if Machine::report_precedes(cmd) && !self.prepared => {
                &[Action::Prepare, Action::Restart]
            }
            Some(Command::Observe) => OBSERVE,
            Some(Command::ForceStop(_)) => &[
                Action::Ack,
                Action::Lost,
                Action::Failed,
                Action::Timeout,
                Action::TimeoutAfterEffect,
                Action::CrashBeforeReply,
                Action::CrashBeforeReplyRegressed,
                Action::Restart,
                Action::Reboot,
                Action::Replace,
                Action::Remove,
                Action::ExternalResume,
                Action::StopUnverified,
            ],
            Some(_) => MUTATION,
            None if self.pending_worker => &[
                Action::WorkerReturns,
                Action::Tick,
                Action::Restart,
                Action::Reboot,
            ],
            None => IDLE,
        }
    }

    fn settle(&mut self) {
        while self.command.is_some() {
            let action = if self.actions().contains(&Action::Prepare) {
                Action::Prepare
            } else {
                Action::Ack
            };
            self.apply(action);
        }
    }

    fn event(&mut self, action: Action) {
        self.apply(action);
        self.settle();
    }
}

fn running() -> Scenario {
    let mut scenario = Scenario::new();
    for action in [Action::Tick, Action::Grant, Action::Start] {
        scenario.event(action);
    }
    assert_eq!(scenario.world.current.state, VmState::Running);
    scenario
}

fn paused() -> Scenario {
    let mut scenario = running();
    scenario.event(Action::Sleep);
    scenario.event(Action::Wake);
    scenario.event(Action::Grant);
    scenario
}

fn awaiting_resume() -> Scenario {
    let mut scenario = paused();
    scenario.apply(Action::Start);
    if matches!(scenario.command, Some(Command::Arm { .. })) {
        scenario.apply(Action::Prepare);
        scenario.apply(Action::Ack);
    }
    assert!(matches!(scenario.command, Some(Command::Resume(_))));
    scenario.apply(Action::Prepare);
    scenario
}

/// A run from before ownership enforcement is still executing, and the
/// supervisor starts without a usable record or token.
fn legacy_survivor() -> Scenario {
    let mut scenario = Scenario::new();
    let run = scenario.world.create();
    scenario.world.resume(run);
    scenario.owner = None;
    scenario.machine = Machine::recover(Scenario::config(&scenario.world), Instant(0), None);
    scenario.check();
    scenario
}

fn roots() -> Vec<Scenario> {
    let mut replacing = running();
    replacing.apply(Action::Replace);
    replacing.apply(Action::Wake);
    vec![
        Scenario::new(),
        running(),
        paused(),
        replacing,
        awaiting_resume(),
        legacy_survivor(),
    ]
}

fn explore(state: &Scenario, depth: usize, trace: &mut Vec<Action>) -> usize {
    if depth == 0 {
        return 1;
    }
    state
        .actions()
        .iter()
        .map(|action| {
            let mut state = state.clone();
            trace.push(*action);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                state.apply(*action);
            }));
            assert!(result.is_ok(), "counterexample at {trace:?}");
            let count = explore(&state, depth - 1, trace);
            trace.pop();
            count
        })
        .sum()
}

#[test]
fn bounded_exhaustive_inventory_oracle() {
    let started = std::time::Instant::now();
    let mut total = 0;
    for (index, root) in roots().iter().enumerate() {
        let count = explore(root, 6, &mut Vec::new());
        eprintln!("root {index}: {count} depth-six sequences");
        total += count;
    }
    assert!(total > 9_000_000);
    eprintln!(
        "exhaustive oracle: {total} sequences in {:?}",
        started.elapsed()
    );
}

#[test]
fn seeded_inventory_soak() {
    for seed in [17_u64, 1729, 312_977, 2_414_001_287] {
        eprintln!("inventory seed {seed}");
        let mut rng = seed;
        let mut scenario = running();
        for step in 0..2048 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let actions = scenario.actions();
            let action = actions[(rng % actions.len() as u64) as usize];
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scenario.apply(action)));
            assert!(
                result.is_ok(),
                "seed {seed}, step {step}, action {action:?}"
            );
        }
    }
}

#[test]
fn tokenless_binding_stops_a_legacy_survivor_and_stays_closed() {
    let mut scenario = legacy_survivor();
    let run = scenario.world.current.generation.unwrap();
    scenario.event(Action::Tick);
    assert!(scenario.world.guests[&run].halt.is_some());
    assert_eq!(
        scenario.machine.report().inventory.state(),
        VmState::Stopped
    );
    for action in [Action::Grant, Action::Start, Action::Restart, Action::Tick] {
        scenario.event(action);
    }
    assert!(scenario.world.guests.len() == 1 && scenario.world.current.state == VmState::Stopped);
    assert!(scenario
        .machine
        .clone()
        .prepare_request(scenario.clock())
        .is_err());
}

#[test]
fn second_stale_refusal_ends_the_tick_without_dropping_either_generation() {
    let mut scenario = running();
    let a = scenario.world.current.generation.unwrap();
    scenario.apply(Action::Wake);
    scenario.apply(Action::Replace);
    let b = scenario.world.current.generation.unwrap();
    scenario.apply(Action::Ack); // StaleRun(A)
    scenario.apply(Action::Ack); // Observe B
    scenario.apply(Action::Replace);
    scenario.apply(Action::Ack); // StaleRun(B)
    assert!(scenario.command.is_none());
    let saved = scenario.saved.last_report.as_ref().unwrap();
    assert_eq!(
        saved
            .superseded
            .iter()
            .filter_map(Inventory::generation)
            .collect::<Vec<_>>(),
        [a, b]
    );
    scenario.event(Action::Restart);
    assert_eq!(scenario.machine.report().superseded.len(), 2);
}

#[test]
fn unknown_emergency_result_keeps_the_unproved_named_generation() {
    let mut scenario = running();
    let a = scenario.world.current.generation;
    scenario.apply(Action::Tick);
    scenario.apply(Action::Remove);
    scenario.apply(Action::Timeout);
    scenario.apply(Action::EmergencyUnknown);
    assert_eq!(scenario.machine.report().inventory.generation(), a);
    scenario.event(Action::Restart);
    assert!(scenario
        .machine
        .report()
        .superseded
        .iter()
        .any(|entry| entry.generation() == a));
}

#[test]
fn crash_after_resume_dispatch_uses_the_durable_same_boot_clock_floor() {
    let mut scenario = awaiting_resume();
    let floor = scenario.saved.last_report.as_ref().unwrap().clock_floor;
    scenario.apply(Action::CrashBeforeReplyRegressed);
    assert_eq!(scenario.world.current.state, VmState::Running);
    scenario.settle();
    let report = scenario.machine.report();
    assert_eq!(report.clock_floor, floor);
    assert_eq!(report.inventory.state(), VmState::Stopped);
    assert_eq!(report.inventory.stop_completed(), None);
}

#[test]
fn replacing_an_untimed_emergency_run_does_not_borrow_the_old_clock_sample() {
    let mut scenario = running();
    scenario.apply(Action::Regress);
    scenario.apply(Action::Replace);
    let b = scenario.world.current.generation;
    scenario.apply(Action::EmergencyUnverified);
    scenario.apply(Action::Replace);
    scenario.apply(Action::Tick);
    let report = scenario.machine.report();
    let b = report
        .superseded
        .iter()
        .find(|run| run.generation() == b)
        .unwrap();
    assert_eq!(b.observed_at(), None);
}
