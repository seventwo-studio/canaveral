use super::*;
use canaveral_vm::{Observation, StopOutcome};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

const STEP: u64 = SECOND / 5;

#[derive(Clone, Copy, Debug)]
enum Action {
    Request {
        field: u8,
        epoch: u64,
        ticks: u64,
        applied: u64,
        admitted: bool,
    },
    Reply(usize),
    Advance(u64),
    LostTime(u64),
    Start,
    Poll,
    Sleep(u64),
    Wake,
    Restart,
    Reboot,
    FailWrite,
    CrashAfterWrite,
    Regress(u64),
    HelperMissing(bool),
    TimerBlocked(bool),
    ResumeAckLost(bool),
    // One-shot faults: the next start creates a run but loses its reply, and
    // the next observation outside a restart fails.
    LoseStartReply,
    FailObserve,
    // The next stop blocks past the wait budget, and the escalation worker
    // then stops the run without a clock reading.
    StopTimesOut,
    // Outside the supervisor, the current run halts and the driver's slot
    // moves to a new, stopped generation. Mutations of the old run are then
    // refused as stale.
    Supersede,
}

impl Action {
    fn smaller(self) -> Option<Self> {
        match self {
            Self::Request {
                field,
                epoch,
                ticks,
                applied,
                admitted,
            } if ticks > 1 => Some(Self::Request {
                field,
                epoch,
                ticks: ticks / 2,
                applied,
                admitted,
            }),
            Self::Request {
                field,
                epoch,
                ticks,
                applied,
                admitted,
            } if epoch > 2 => Some(Self::Request {
                field,
                epoch: epoch - 1,
                ticks,
                applied,
                admitted,
            }),
            Self::Request {
                field,
                epoch,
                ticks,
                applied,
                admitted,
            } if applied > 0 => Some(Self::Request {
                field,
                epoch,
                ticks,
                applied: applied - 1,
                admitted,
            }),
            Self::Reply(depth) if depth > 0 => Some(Self::Reply(depth - 1)),
            Self::Advance(n) if n > 1 => Some(Self::Advance(n / 2)),
            Self::LostTime(n) if n > 1 => Some(Self::LostTime(n / 2)),
            Self::Sleep(n) if n > 0 => Some(Self::Sleep(n / 2)),
            Self::Regress(n) if n > 1 => Some(Self::Regress(n / 2)),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Parameters {
    lost: u64,
    quantum: u64,
    fast: u32,
}

impl Parameters {
    fn timing(self) -> Timing {
        Timing::new(TimingLimits {
            lost_host_ns: self.lost,
            timer_quantum_ns: self.quantum,
            fast_rate_ppm: self.fast,
            ..limits()
        })
        .unwrap()
    }

    fn local_latency(self) -> u64 {
        // Independent fixed-point conversion with a remainder.
        let scaled = u64::from(self.fast) * L;
        scaled / 1_000_000 + u64::from(!scaled.is_multiple_of(1_000_000))
    }
}

#[derive(Clone, Copy)]
struct Reply {
    wire: PlacementAuthority,
    sent: Request,
    placement: Placement,
    duration: u64,
    applied: u64,
    admitted: bool,
}

#[derive(Clone, Copy)]
struct Authority {
    reply: Reply,
    due: u64,
}

/// Physical facts about one run on the current boot's clock.
#[derive(Clone, Copy)]
struct Ledger {
    created: u64,
    last_ran: Option<u64>,
    halted: Option<u64>,
}

#[derive(Clone, Copy)]
struct Execution {
    run: Uuid,
    authority: Authority,
    physical_limit: u64,
}

struct Scenario {
    config: Config,
    machine: Machine,
    record: Record,
    parameters: Parameters,
    host: u64,
    elapsed: u64,
    missing: u64,
    next_run: u128,
    physical: Observation,
    replies: Vec<Reply>,
    // Independent authority ledger. Populated from the scripted requests,
    // reply facts and disk fault, without reading any supervisor outcome.
    outstanding: Option<Request>,
    floor: Placement,
    applied: u64,
    denied: bool,
    may_start: Option<Authority>,
    // Holds only the arm for this physical generation. No historical maximum.
    armed: Option<Execution>,
    execution: Option<Execution>,
    asleep: bool,
    sleep_requested: bool,
    fenced: bool,
    failed: bool,
    fail_write: bool,
    crash_write: bool,
    crashed: bool,
    missing_helper: bool,
    timer_blocked: bool,
    // A resume that executes but whose acknowledgement is lost.
    resume_ack_lost: bool,
    lose_start_reply: bool,
    fail_observe: bool,
    // A start ran with its reply lost and no observation has named the run.
    launch_uncertain: bool,
    // Creation, latest execution and halt of every physical run.
    runs: HashMap<Uuid, Ledger>,
    // When each run last received, while live, an operation that could halt
    // it. Halt proof can never be dated before the operation that produced
    // it. A dispatch to a run already halted produces no new halt, so earlier
    // proof of that halt stays valid.
    mutated: HashMap<Uuid, u64>,
    stop_times_out: bool,
    // Runs replaced outside the supervisor, whose mutations are refused.
    replaced: HashSet<Uuid>,
    // Every run the driver refused as stale, and those refused to this
    // process. Retrying one cannot succeed.
    refused: HashSet<Uuid>,
    refused_here: HashSet<Uuid>,
    // The supervisor holds a run it could not prove halted.
    unresolved: bool,
    // A refused run awaiting the observation that reconciles it.
    interlocks: bool,
    mutate_denial_stop: bool,
    halt_required: bool,
    reconcile_required: bool,
    unknown_inventory: bool,
    process: u64,
    request_number: u64,
}

impl Scenario {
    fn new(parameters: Parameters, interlocks: bool) -> Self {
        let config = Config {
            target: TARGET,
            boot: origin(8, 0).boot,
            timing: parameters.timing(),
            protected: true,
            has_other_node: true,
        };
        let record = initial_record(TARGET, PLACEMENT);
        let mut machine = Machine::recover(config, Instant(0), Some(&record));
        let record = machine.startup_record().unwrap();
        machine.startup_committed();
        Self {
            config,
            machine,
            record,
            parameters,
            interlocks,
            mutate_denial_stop: false,
            halt_required: false,
            reconcile_required: false,
            unknown_inventory: false,
            process: 1,
            request_number: 0,
            host: 0,
            elapsed: 0,
            missing: 0,
            next_run: 10,
            physical: Observation::new(VmState::Stopped, None),
            replies: vec![],
            outstanding: None,
            floor: PLACEMENT,
            applied: 0,
            denied: false,
            may_start: None,
            armed: None,
            execution: None,
            asleep: false,
            sleep_requested: false,
            fenced: false,
            failed: false,
            fail_write: false,
            crash_write: false,
            crashed: false,
            missing_helper: false,
            timer_blocked: false,
            resume_ack_lost: false,
            lose_start_reply: false,
            fail_observe: false,
            launch_uncertain: false,
            runs: HashMap::new(),
            mutated: HashMap::new(),
            stop_times_out: false,
            replaced: HashSet::new(),
            refused: HashSet::new(),
            refused_here: HashSet::new(),
            unresolved: false,
        }
    }

    fn gate(&mut self) {
        self.outstanding = None;
        self.may_start = None;
        self.fenced = true;
    }

    fn expired(&self) -> bool {
        self.armed.is_some_and(|arm| self.host >= arm.authority.due)
    }

    fn authority(&mut self, reply: Reply) {
        if self.failed
            || self.expired()
            || self.outstanding != Some(reply.sent)
            || reply.placement.epoch < self.floor.epoch
            || reply.placement.incarnation < self.floor.incarnation
            || reply.placement.generation < self.floor.generation
        {
            return;
        }
        self.outstanding = None;
        self.may_start = None;
        if self.fail_write {
            self.require_halt();
            return;
        }
        let changed = self.floor != reply.placement;
        let new_epoch = self.floor.epoch != reply.placement.epoch;
        let denied =
            !reply.admitted || (self.denied && !changed && reply.applied <= self.applied.max(4));
        let required = if new_epoch { 4 } else { self.applied.max(4) };
        self.floor = reply.placement;
        self.applied = reply.applied.max(if new_epoch { 0 } else { self.applied });
        self.denied = denied;
        let raw = reply.sent.sent.0 + reply.duration;
        let usable = raw.saturating_sub(self.parameters.lost);
        let due = usable / self.parameters.quantum * self.parameters.quantum;
        let usable = !denied && reply.applied >= required && due > self.host;
        if denied
            || (changed && self.physical.state != VmState::Stopped)
            || (!usable && self.physical.state == VmState::Running)
            || (usable && self.armed.is_some_and(|old| due < old.authority.due))
        {
            self.require_halt();
        } else if usable && !self.asleep {
            self.may_start = Some(match self.armed {
                Some(arm) if self.physical.state == VmState::Paused && due >= arm.authority.due => {
                    arm.authority
                }
                _ => Authority { reply, due },
            });
            self.fenced = false;
        }
    }

    fn require_halt(&mut self) {
        self.gate();
        self.halt_required = matches!(self.physical.state, VmState::Running | VmState::Paused);
    }

    fn check_boundary(&self) -> Result<(), &'static str> {
        if self.halt_required && self.physical.state == VmState::Running && !self.missing_helper {
            return Err("guest kept executing after the scripted authority was revoked");
        }
        self.check_evidence()
    }

    /// Every reported fact must hold for the run the report names, checked
    /// against that run's own physical ledger. A mismatch is never skipped.
    fn check_evidence(&self) -> Result<(), &'static str> {
        let report = self.machine.report();
        let inventory = report.inventory;
        if inventory.state() == VmState::Stopped && self.physical.state != VmState::Stopped {
            return Err("report claims a halt while a run exists");
        }
        if report.superseded.is_empty() == self.unresolved {
            return Err("superseded run diverged from the driver's stale refusals");
        }
        for superseded in report.superseded {
            if superseded.state() == VmState::Stopped
                || superseded
                    .generation()
                    .is_none_or(|run| !self.refused.contains(&run))
            {
                return Err("superseded value is not an unresolved, refused run");
            }
            if superseded.generation() == inventory.generation() {
                return Err("superseded run's evidence moved to the current run");
            }
            self.check_run(superseded)?;
        }
        self.check_run(inventory)
    }

    fn check_run(&self, inventory: Inventory) -> Result<(), &'static str> {
        let bound = inventory.last_execution_by();
        let completed = inventory.stop_completed();
        let Some(run) = inventory.generation() else {
            if inventory.paused_at().is_some()
                || inventory.stop_initiated_at().is_some()
                || bound.is_some()
                || completed.is_some()
            {
                return Err("run evidence reported without a run");
            }
            return Ok(());
        };
        let ledger = self
            .runs
            .get(&run)
            .ok_or("report names a run that never existed")?;
        let current = self.physical.generation == Some(run);
        if [
            inventory.observed_at(),
            inventory.paused_at(),
            inventory.stop_initiated_at(),
            bound,
            completed,
        ]
        .into_iter()
        .flatten()
        .any(|at| at.0 < ledger.created)
        {
            return Err("evidence predates the run it names");
        }
        if let Some(bound) = bound {
            if current && self.physical.state == VmState::Running {
                return Err("last-execution bound reported for a running guest");
            }
            if ledger.last_ran.is_some_and(|at| at > bound.0) {
                return Err("last-execution bound precedes the guest's execution");
            }
        }
        if let Some(completed) = completed {
            if current && self.physical.state != VmState::Stopped {
                return Err("stop completion reported for a live run");
            }
            if ledger.halted.is_none_or(|at| at > completed.0) {
                return Err("stop completion precedes the run's halt");
            }
        }
        if inventory.state() == VmState::Stopped {
            let mutated = self.mutated.get(&run).copied().unwrap_or(0);
            for at in [inventory.observed_at(), completed].into_iter().flatten() {
                if at.0 < mutated {
                    return Err("halt time precedes the operation that proved it");
                }
                if ledger.halted.is_none_or(|halted| at.0 < halted) {
                    return Err("halt time precedes the run's halt");
                }
            }
        }
        Ok(())
    }

    fn reconciled(&mut self) {
        let previous = self.machine.report().inventory;
        if self.physical.generation.is_some()
            && previous.generation().is_some()
            && previous.generation() != self.physical.generation
            && previous.state() != VmState::Stopped
        {
            self.refused.insert(previous.generation().unwrap());
            self.unresolved = true;
        }
    }

    fn mutate(&mut self, run: Uuid) {
        if self.physical.generation == Some(run) && self.physical.state != VmState::Stopped {
            self.mutated.insert(run, self.host);
        }
    }

    /// The driver refuses a mutation of a run that is no longer current.
    fn stale(&mut self, run: Uuid) -> Option<Completion> {
        if self.physical.generation == Some(run) || !self.replaced.contains(&run) {
            return None;
        }
        self.refused.insert(run);
        self.refused_here.insert(run);
        Some(Completion::StaleRun)
    }

    /// What the binding persists before it dispatches a start or resume.
    fn check_dispatch(&self, command: Command) -> Result<(), &'static str> {
        let inventory = self.machine.report().inventory;
        match command {
            Command::StartPaused
                if inventory.state() == VmState::Stopped || inventory.generation().is_some() =>
            {
                Err("report before a start still names the previous run")
            }
            Command::Resume(_)
                if inventory.state() == VmState::Paused
                    || inventory.last_execution_by().is_some() =>
            {
                Err("report before a resume still bounds execution")
            }
            _ => Ok(()),
        }
    }

    fn note_execution(&mut self) {
        if self.physical.state == VmState::Running {
            if let Some(run) = self.physical.generation {
                let host = self.host;
                if let Some(ledger) = self.runs.get_mut(&run) {
                    ledger.last_ran = Some(host);
                }
            }
        }
    }

    fn halt(&mut self) {
        self.physical.state = VmState::Stopped;
        self.execution = None;
        if let Some(run) = self.physical.generation {
            let host = self.host;
            if let Some(ledger) = self.runs.get_mut(&run) {
                ledger.halted.get_or_insert(host);
            }
        }
    }

    fn advance(&mut self, host: u64, physical: u64) -> Result<(), &'static str> {
        self.host += host;
        self.elapsed += physical;
        self.note_execution();
        // The modeled watchdog only drives physical state. The command oracle
        // below runs with it disabled in a second variant.
        if self.interlocks
            && !self.timer_blocked
            && self.armed.is_some_and(|arm| {
                self.host >= arm.authority.due + self.parameters.local_latency() + S
            })
        {
            self.halt();
        }
        if self.interlocks && self.physical.state == VmState::Running {
            if self.asleep {
                return Err("physical execution while asleep");
            }
            let run = self
                .execution
                .ok_or("execution started without a validated resume")?;
            if self.physical.generation != Some(run.run) {
                return Err("execution acquired a different run's budget");
            }
            if !self.timer_blocked && self.elapsed > run.physical_limit {
                return Err("execution exceeded the independently derived bound");
            }
        }
        Ok(())
    }

    fn execute(&mut self, mut decision: Decision, pause_delay: u64) -> Result<bool, &'static str> {
        let mut issued_stop = false;
        let mut refused = false;
        while let Some(command) = decision.command {
            self.check_dispatch(command)?;
            if std::mem::take(&mut refused) && command != Command::Observe {
                return Err("stale refusal was not reconciled against a fresh observation");
            }
            let named = match command {
                Command::ForceStop(run) | Command::Pause(run) | Command::Resume(run) => Some(run),
                Command::Arm { generation, .. } => Some(generation),
                _ => None,
            };
            if named.is_some_and(|run| self.refused_here.contains(&run)) {
                return Err("supervisor retried a run the driver refused as stale");
            }
            if let Some(run) = named {
                if let Some(completion) = self.stale(run) {
                    refused = true;
                    self.unresolved = true;
                    decision = self.machine.complete(Instant(self.host), completion);
                    continue;
                }
                self.mutate(run);
            }
            let completion = match command {
                Command::Persist => {
                    if std::mem::take(&mut self.fail_write) {
                        self.failed = true;
                        self.require_halt();
                        Completion::Failed
                    } else {
                        self.record = self
                            .machine
                            .record_to_commit()
                            .ok_or("no staged authority")?;
                        if std::mem::take(&mut self.crash_write) {
                            self.crashed = true;
                            return Ok(issued_stop);
                        }
                        Completion::Persisted
                    }
                }
                Command::Observe if std::mem::take(&mut self.fail_observe) => {
                    // A failed reconciliation waits for the next observation.
                    self.gate();
                    Completion::Failed
                }
                Command::Observe if self.missing_helper => {
                    self.reconciled();
                    self.unknown_inventory = true;
                    self.launch_uncertain = false;
                    self.gate();
                    Completion::Observed(Observation::new(
                        VmState::ExitedUnverified,
                        self.physical.generation,
                    ))
                }
                Command::Observe => {
                    self.reconciled();
                    self.unknown_inventory = false;
                    self.launch_uncertain = false;
                    if self.physical.state == VmState::Stopped {
                        self.armed = None;
                    }
                    Completion::Observed(self.physical)
                }
                Command::StartPaused => {
                    self.require_authority()?;
                    if self.physical.state != VmState::Stopped {
                        return Err("new generation started before physical halt");
                    }
                    self.next_run += 1;
                    let generation = Uuid::from_u128(self.next_run);
                    self.mutated.insert(generation, self.host);
                    self.physical = Observation::new(VmState::Paused, Some(generation));
                    self.runs.insert(
                        generation,
                        Ledger {
                            created: self.host,
                            last_ran: None,
                            halted: None,
                        },
                    );
                    self.armed = None;
                    self.execution = None;
                    if std::mem::take(&mut self.lose_start_reply) {
                        // The run exists, but the supervisor cannot name it
                        // until an observation succeeds.
                        self.gate();
                        self.launch_uncertain = true;
                        self.reconcile_required = true;
                        Completion::Failed
                    } else {
                        Completion::Started(generation)
                    }
                }
                Command::Arm {
                    generation,
                    epoch,
                    deadline,
                    ..
                } => {
                    let authority = self.require_authority()?;
                    if self.physical.generation != Some(generation)
                        || epoch != authority.reply.placement.epoch
                        || deadline.due.0 != authority.due
                        || deadline.sent != authority.reply.sent.sent
                        || deadline.initiate_by.0 != authority.due + self.parameters.local_latency()
                        || deadline.complete_by.0
                            != authority.due + self.parameters.local_latency() + S
                        || self.expired()
                    {
                        return Err("invalid or late watchdog arm");
                    }
                    if self.execution.is_some_and(|run| {
                        run.authority.reply.placement != authority.reply.placement
                    }) {
                        return Err("old execution acquired the newer placement's horizon");
                    }
                    let run = Execution {
                        run: generation,
                        authority,
                        physical_limit: authority.reply.sent.sent.0
                            + self.parameters.lost
                            + (authority.due - authority.reply.sent.sent.0)
                            + self.parameters.local_latency()
                            + S,
                    };
                    self.armed = Some(run);
                    if self.physical.state == VmState::Running {
                        self.execution = Some(run);
                    }
                    Completion::Acknowledged
                }
                Command::Resume(generation) => {
                    let authority = self.require_authority()?;
                    let arm = self.armed.ok_or("resume without a watchdog arm")?;
                    if self.physical.state != VmState::Paused
                        || self.physical.generation != Some(generation)
                        || arm.run != generation
                        || arm.authority.reply.placement != authority.reply.placement
                        || arm.authority.due != authority.due
                    {
                        return Err("resume reused an unrelated run or placement's timer");
                    }
                    self.physical.state = VmState::Running;
                    self.execution = Some(arm);
                    self.note_execution();
                    if self.resume_ack_lost {
                        Completion::Failed
                    } else {
                        Completion::Acknowledged
                    }
                }
                Command::Pause(generation) => {
                    if self.physical.generation != Some(generation) {
                        return Err("pause for foreign run");
                    }
                    self.advance(pause_delay, pause_delay)?;
                    if self.physical.state == VmState::Stopped {
                        Completion::Failed
                    } else {
                        self.physical.state = VmState::Paused;
                        self.execution = None;
                        Completion::Acknowledged
                    }
                }
                Command::ForceStop(generation) => {
                    issued_stop = true;
                    self.gate();
                    if self.physical.generation != Some(generation) {
                        return Err("stop for foreign run");
                    }
                    if std::mem::take(&mut self.stop_times_out) {
                        // The wait budget elapses with the stop unanswered.
                        self.advance(STEP, STEP)?;
                        self.failed = true;
                        decision = self.machine.driver_timed_out();
                        continue;
                    }
                    self.unknown_inventory = self.missing_helper;
                    if self.missing_helper {
                        Completion::Stopped(StopOutcome::ExitedUnverified)
                    } else {
                        self.halt();
                        self.armed = None;
                        Completion::Stopped(StopOutcome::Stopped)
                    }
                }
                Command::EmergencyStop(named) => {
                    self.failed = true;
                    self.gate();
                    // The worker observes first and stops the current run.
                    let run = self.physical.generation.or(named);
                    let result = match run {
                        None => EmergencyStopResult::GenerationUnknown,
                        Some(_) if self.missing_helper => {
                            EmergencyStopResult::Driver(StopOutcome::ExitedUnverified)
                        }
                        Some(run) => {
                            self.mutate(run);
                            self.halt();
                            self.armed = None;
                            EmergencyStopResult::Driver(StopOutcome::Stopped)
                        }
                    };
                    if run.is_some()
                        && self
                            .machine
                            .report()
                            .inventory
                            .generation()
                            .is_some_and(|known| {
                                Some(known) != run
                                    && self.machine.report().inventory.state() != VmState::Stopped
                            })
                    {
                        // The worker names another current run: the named
                        // one is kept apart as unresolved.
                        let known = self.machine.report().inventory.generation().unwrap();
                        self.refused.insert(known);
                        self.unresolved = true;
                    }
                    let clock_valid =
                        self.machine.report().condition != Some(Condition::ClockUncertain);
                    self.machine.emergency_result(run, result, clock_valid);
                    return Ok(true);
                }
            };
            decision = self.machine.complete(Instant(self.host), completion);
            if self.mutate_denial_stop && self.denied && command == Command::Persist {
                decision.command = None;
            }
        }
        Ok(issued_stop)
    }

    fn require_authority(&self) -> Result<Authority, &'static str> {
        self.may_start
            .filter(|grant| self.host < grant.due && !self.fenced && !self.asleep && !self.failed)
            .ok_or("execution command crossed a closed authority gate")
    }

    fn restart(&mut self, reboot: bool) -> Result<(), &'static str> {
        self.gate();
        self.asleep = false;
        self.sleep_requested = false;
        self.failed = false;
        self.process += 1;
        self.request_number = 0;
        if reboot {
            self.config.boot = Uuid::from_u128(self.config.boot.as_u128() + 1);
            self.host = 0;
            self.elapsed = 0;
            self.missing = 0;
            // A previous boot's generation is stopped, so nothing it held
            // stays unresolved, and the new clock origin restarts dispatch times.
            self.unresolved = false;
            self.mutated.clear();
            // The reboot halts the surviving run, which keeps its identity.
            self.physical = Observation::new(VmState::Stopped, self.physical.generation);
            // Everything every run did precedes the new boot's clock origin.
            for ledger in self.runs.values_mut() {
                ledger.created = 0;
                ledger.last_ran = ledger.last_ran.map(|_| 0);
                ledger.halted = Some(0);
            }
            self.execution = None;
            self.armed = None;
        } else if self.interlocks && self.physical.state == VmState::Running {
            // The service-level supervisor-loss interlock. Driver control
            // loss alone leaves the guest running, as the mode without
            // interlocks models.
            self.physical.state = VmState::Paused;
            self.execution = None;
        }
        // This process has not been refused anything, and only a run the
        // durable report kept apart on this boot stays unresolved.
        self.refused_here.clear();
        self.unresolved = self.record.last_report.as_ref().is_some_and(|report| {
            report.origin.boot == self.config.boot && !report.superseded.is_empty()
        });
        self.machine = Machine::recover(self.config, Instant(self.host), Some(&self.record));
        self.record = self.machine.startup_record().unwrap();
        self.machine.startup_committed();
        self.require_halt();
        // A pending observation fault applies to the next ordinary event.
        let fail_observe = std::mem::take(&mut self.fail_observe);
        let result = self.event(Event::Tick, 0);
        self.fail_observe |= fail_observe;
        result
    }

    fn event(&mut self, event: Event<'_>, delay: u64) -> Result<(), &'static str> {
        let must_stop = self.halt_required
            || (self.reconcile_required
                && event == Event::Tick
                && self.physical.state != VmState::Stopped)
            || (self.expired()
                && !self.unknown_inventory
                && self.physical.state != VmState::Stopped
                && matches!(
                    event,
                    Event::Tick
                        | Event::Wake
                        | Event::PrepareSleep
                        | Event::Start
                        | Event::Authority(_)
                ));
        let decision = self.machine.step(Instant(self.host), event);
        let stopped = self.execute(decision, delay)?;
        if self.crashed {
            return Ok(());
        }
        self.check_boundary()?;
        // Only a run the supervisor cannot name may outlive a required stop,
        // and the next tick that observes it must stop it.
        if must_stop
            && !stopped
            && self.physical.state != VmState::Stopped
            && !self.launch_uncertain
        {
            return Err("supervisor omitted a required fencing command");
        }
        self.reconcile_required = (self.reconcile_required || self.halt_required || stopped)
            && self.physical.state != VmState::Stopped;
        self.halt_required = false;
        Ok(())
    }

    fn apply(&mut self, action: Action) -> Result<(), &'static str> {
        match action {
            Action::Request {
                field,
                epoch,
                ticks,
                applied,
                admitted,
            } => {
                let can_send = !self.failed
                    && !self.sleep_requested
                    && !self.expired()
                    && !self.unknown_inventory
                    && !self.launch_uncertain
                    && !self.unresolved;
                let prepared = self.machine.prepare_request(Instant(self.host));
                if prepared.is_ok() != can_send {
                    return Err("request issuance diverged from the scripted inventory and clock");
                }
                if let Ok(staged) = prepared {
                    if std::mem::take(&mut self.fail_write) {
                        // Model the adapter refusing the request and driving
                        // containment on a failed request write.
                        self.gate();
                        self.failed = true;
                        let decision = self.machine.persistence_failed();
                        self.execute(decision, 0)?;
                        return Ok(());
                    }
                    self.record = staged.clone();
                    self.request_number += 1;
                    let sent = Request {
                        origin: ClockOrigin {
                            boot: self.config.boot,
                            supervisor: self.process,
                        },
                        challenge: self.request_number,
                        sent: Instant(self.host),
                    };
                    if self.machine.request_committed(staged) != sent {
                        return Err("challenge lost its send stamp or process counter");
                    }
                    let mut placement = self.floor;
                    match field {
                        0 => placement.epoch = epoch,
                        1 => placement.incarnation = epoch,
                        _ => placement.generation = epoch,
                    }
                    let duration = ticks * STEP;
                    let wire = envelope(sent, placement, duration, applied, 4, admitted);
                    self.replies.push(Reply {
                        wire,
                        sent,
                        placement,
                        duration,
                        applied,
                        admitted,
                    });
                    self.outstanding = Some(sent);
                }
            }
            Action::Reply(depth) => {
                if let Some(reply) = self.replies.iter().rev().nth(depth).copied() {
                    self.authority(reply);
                    self.event(Event::Authority(&reply.wire), 0)?;
                }
            }
            Action::Advance(ticks) => {
                for _ in 0..ticks {
                    let host = STEP * u64::from(self.parameters.fast) / 1_000_000;
                    self.advance(host, host)?;
                }
            }
            Action::LostTime(ticks) => {
                let lost = (ticks * 73).min(self.parameters.lost - self.missing);
                self.missing += lost;
                self.advance(STEP, STEP + lost)?;
            }
            Action::Start => self.event(Event::Start, 0)?,
            Action::Poll => self.event(Event::Tick, 0)?,
            Action::Sleep(ticks) => {
                self.gate();
                self.event(Event::PrepareSleep, ticks * STEP)?;
                self.sleep_requested = true;
                self.asleep = self.physical.state != VmState::Running;
            }
            Action::Wake => {
                if self.interlocks && self.physical.state == VmState::Running {
                    self.physical.state = VmState::Paused;
                    self.execution = None;
                }
                if self.sleep_requested {
                    self.gate();
                } else {
                    self.require_halt();
                }
                self.asleep = false;
                self.sleep_requested = false;
                self.event(Event::Wake, 0)?;
            }
            Action::Restart => self.restart(false)?,
            Action::Reboot => self.restart(true)?,
            Action::FailWrite => self.fail_write = true,
            Action::CrashAfterWrite => self.crash_write = true,
            Action::Regress(ticks) if self.host > 0 => {
                // The tick may time out a stop and let host time pass that the
                // machine never read, so regress from the machine's last reading.
                let read = self.host;
                self.event(Event::Tick, 0)?;
                self.require_halt();
                self.failed = true;
                let decision = self
                    .machine
                    .step(Instant(read.saturating_sub(ticks)), Event::Tick);
                if !self.execute(decision, 0)? {
                    return Err("supervisor omitted emergency stop on clock regression");
                }
                self.check_boundary()?;
                self.halt_required = false;
            }
            Action::Regress(_) => {}
            Action::HelperMissing(missing) => self.missing_helper = missing,
            Action::TimerBlocked(blocked) => self.timer_blocked = blocked,
            Action::ResumeAckLost(lost) => self.resume_ack_lost = lost,
            Action::LoseStartReply => self.lose_start_reply = true,
            Action::FailObserve => self.fail_observe = true,
            Action::StopTimesOut => self.stop_times_out = true,
            Action::Supersede => {
                if let Some(old) = self.physical.generation {
                    if self.physical.state != VmState::Stopped {
                        self.halt();
                    }
                    // The supervisor keeps the old arm until it observes.
                    self.next_run += 1;
                    let generation = Uuid::from_u128(self.next_run);
                    self.runs.insert(
                        generation,
                        Ledger {
                            created: self.host,
                            last_ran: None,
                            halted: Some(self.host),
                        },
                    );
                    self.physical = Observation::new(VmState::Stopped, Some(generation));
                    // Mutations of the old run are refused before they run,
                    // so placement authority itself is unaffected.
                    self.replaced.insert(old);
                }
            }
        }
        if self.crashed {
            self.crashed = false;
            self.restart(false)?;
        }
        self.advance(0, 0)
    }
}

fn history(seed: u64) -> (Parameters, Vec<Action>) {
    let mut entropy = seed;
    let mut number = || {
        entropy = entropy
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        entropy >> 32
    };
    let parameters = Parameters {
        lost: number() % 741,
        quantum: number() % 983 + 1,
        fast: 1_000_000 + (number() % 30_000) as u32,
    };
    let mut actions = vec![
        Action::Request {
            field: 0,
            epoch: 2,
            ticks: 10,
            applied: 4,
            admitted: true,
        },
        Action::Reply(0),
        Action::Start,
    ];
    actions.extend((0..110).map(|_| match number() % 34 {
        0..=4 => Action::Request {
            field: (number() % 3) as u8,
            epoch: 2 + number() % 4,
            ticks: number() % 14 + 1,
            applied: 3 + number() % 5,
            admitted: number() % 6 != 0,
        },
        5..=7 => Action::Reply(0),
        8 => Action::Reply((number() % 8 + 1) as usize),
        9..=11 => Action::Start,
        12..=14 => Action::Advance(number() % 22 + 1),
        15 => Action::Poll,
        16 => Action::Sleep(number() % 4),
        17 => Action::Wake,
        18 => Action::Restart,
        19 => Action::Reboot,
        20 => Action::FailWrite,
        21 => Action::CrashAfterWrite,
        22 => Action::Regress(number() % 99 + 1),
        23 => Action::HelperMissing(true),
        24 => Action::HelperMissing(false),
        25 => Action::TimerBlocked(true),
        26 => Action::TimerBlocked(false),
        27 => Action::ResumeAckLost(true),
        28 => Action::ResumeAckLost(false),
        29 => Action::LoseStartReply,
        30 => Action::FailObserve,
        31 => Action::StopTimesOut,
        32 => Action::Supersede,
        _ => Action::LostTime(number() % 8 + 1),
    }));
    (parameters, actions)
}

fn run(parameters: Parameters, interlocks: bool, actions: &[Action]) -> Result<(), &'static str> {
    let mut scenario = Scenario::new(parameters, interlocks);
    scenario.event(Event::Tick, 0)?;
    for &action in actions {
        scenario.apply(action)?;
    }
    for _ in 0..120 {
        scenario.advance(STEP, STEP)?;
    }
    scenario.event(Event::Tick, 0)
}

#[test]
fn generated_histories_validate_physical_runs_and_commands_without_interlocks() {
    for interlocks in [false, true] {
        for seed in 1..=192 {
            eprintln!("supervisor sequence seed {seed}, interlocks {interlocks}");
            let (parameters, mut trace) = history(seed);
            let fails = |actions: &[Action]| run(parameters, interlocks, actions).is_err();
            if !fails(&trace) {
                let mut failed = None;
                'boundaries: for boundary in 0..=trace.len() {
                    for restart in [Action::Restart, Action::Reboot] {
                        let mut candidate = trace.clone();
                        candidate.insert(boundary, restart);
                        if fails(&candidate) {
                            failed = Some(candidate);
                            break 'boundaries;
                        }
                    }
                }
                let Some(candidate) = failed else {
                    continue;
                };
                trace = candidate;
            }
            let mut chunk = trace.len() / 2;
            while chunk > 0 {
                let mut offset = 0;
                while offset < trace.len() {
                    let end = (offset + chunk).min(trace.len());
                    let candidate: Vec<_> = trace[..offset]
                        .iter()
                        .chain(&trace[end..])
                        .copied()
                        .collect();
                    if fails(&candidate) {
                        trace = candidate;
                    } else {
                        offset += chunk;
                    }
                }
                chunk /= 2;
            }
            for index in 0..trace.len() {
                while let Some(smaller) = trace[index].smaller() {
                    let old = std::mem::replace(&mut trace[index], smaller);
                    if !fails(&trace) {
                        trace[index] = old;
                        break;
                    }
                }
            }
            panic!("seed {seed}, interlocks {interlocks}, parameters {parameters:?}: {:?}\nminimal trace: {trace:#?}", run(parameters, interlocks, &trace));
        }
    }
}

#[test]
fn oracle_rejects_a_machine_that_omits_stop_after_admission_denial() {
    let parameters = Parameters {
        lost: 0,
        quantum: 1,
        fast: 1_000_000,
    };
    for interlocks in [false, true] {
        let start = [
            Action::Poll,
            Action::Request {
                field: 0,
                epoch: 2,
                ticks: 10,
                applied: 4,
                admitted: true,
            },
            Action::Reply(0),
            Action::Start,
            Action::Request {
                field: 0,
                epoch: 2,
                ticks: 10,
                applied: 4,
                admitted: false,
            },
        ];
        for mutate in [false, true] {
            let mut scenario = Scenario::new(parameters, interlocks);
            for action in start {
                scenario.apply(action).unwrap();
            }
            assert_eq!(scenario.physical.state, VmState::Running);
            scenario.mutate_denial_stop = mutate;
            let outcome = scenario.apply(Action::Reply(0));
            if mutate {
                assert_eq!(
                    outcome,
                    Err("guest kept executing after the scripted authority was revoked")
                );
            } else {
                outcome.unwrap();
                assert_eq!(scenario.physical.state, VmState::Stopped);
            }
        }
    }
}

#[test]
fn oracle_checks_the_bound_after_a_resume_whose_reply_is_lost() {
    let parameters = Parameters {
        lost: 0,
        quantum: 1,
        fast: 1_000_000,
    };
    let request = Action::Request {
        field: 0,
        epoch: 2,
        ticks: 20,
        applied: 4,
        admitted: true,
    };
    let trace = [
        Action::Poll,
        request,
        Action::Reply(0),
        Action::Start,
        Action::Sleep(0),
        Action::Wake,
        Action::Advance(1),
        request,
        Action::Reply(0),
        Action::ResumeAckLost(true),
        Action::Advance(1),
        Action::Start,
        Action::Poll,
    ];
    // Generated histories rarely pause, resume and lose the reply in order.
    for interlocks in [false, true] {
        assert_eq!(run(parameters, interlocks, &trace), Ok(()));
    }
}

#[test]
fn oracle_covers_a_lost_start_reply_and_a_failed_observation() {
    let parameters = Parameters {
        lost: 0,
        quantum: 1,
        fast: 1_000_000,
    };
    let request = |applied, admitted| Action::Request {
        field: 0,
        epoch: 2,
        ticks: 20,
        applied,
        admitted,
    };
    // Stop the first run, then start another whose reply and following
    // observation are both lost before the next tick reconciles it.
    let trace = [
        Action::Poll,
        request(4, true),
        Action::Reply(0),
        Action::Start,
        request(4, false),
        Action::Reply(0),
        request(5, true),
        Action::Reply(0),
        Action::LoseStartReply,
        Action::FailObserve,
        Action::Start,
        request(5, true),
        Action::Poll,
        Action::Advance(1),
        Action::Poll,
    ];
    for interlocks in [false, true] {
        let mut scenario = Scenario::new(parameters, interlocks);
        scenario.event(Event::Tick, 0).unwrap();
        for action in &trace[..11] {
            scenario.apply(*action).unwrap();
        }
        assert!(scenario.launch_uncertain);
        assert_eq!(scenario.physical.state, VmState::Paused);
        assert_ne!(
            scenario.machine.report().inventory.state(),
            VmState::Stopped
        );
        assert_eq!(run(parameters, interlocks, &trace), Ok(()));
    }
}

#[test]
fn oracle_dates_an_escalated_halt_no_earlier_than_the_escalation() {
    let parameters = Parameters {
        lost: 0,
        quantum: 1,
        fast: 1_000_000,
    };
    let request = |admitted| Action::Request {
        field: 0,
        epoch: 2,
        ticks: 20,
        applied: 4,
        admitted,
    };
    // A denial forces a stop that times out. The escalation proves the halt
    // a wait budget later and has no clock reading of its own.
    let trace = [
        Action::Poll,
        request(true),
        Action::Reply(0),
        Action::Start,
        Action::StopTimesOut,
        request(true),
        request(false),
        Action::Reply(0),
    ];
    for interlocks in [false, true] {
        let mut scenario = Scenario::new(parameters, interlocks);
        scenario.event(Event::Tick, 0).unwrap();
        for action in trace {
            scenario.apply(action).unwrap();
        }
        let report = scenario.machine.report();
        assert_eq!(report.inventory.state(), VmState::Stopped);
        assert_eq!(report.inventory.observed_at(), None);
        assert_eq!(report.inventory.stop_completed(), None);
        assert!(report.inventory.stop_initiated_at().is_some());
        assert_eq!(
            report.emergency_stop,
            Some(EmergencyStopResult::Driver(StopOutcome::Stopped))
        );
        let mut trace = trace.to_vec();
        trace.extend([Action::Advance(1), Action::Poll]);
        assert_eq!(run(parameters, interlocks, &trace), Ok(()));
    }
}

#[test]
fn oracle_requires_progress_after_a_stale_generation_refusal() {
    let parameters = Parameters {
        lost: 0,
        quantum: 1,
        fast: 1_000_000,
    };
    let request = Action::Request {
        field: 0,
        epoch: 2,
        ticks: 20,
        applied: 4,
        admitted: true,
    };
    // The run is replaced outside the supervisor. Its stop is refused as
    // stale, and later ticks must neither retry it nor admit a new start.
    let trace = [
        Action::Poll,
        request,
        Action::Reply(0),
        Action::Start,
        Action::Supersede,
        Action::FailObserve,
        Action::Poll,
        Action::Advance(1),
        Action::Poll,
        Action::Poll,
        request,
        Action::Start,
    ];
    for interlocks in [false, true] {
        let mut scenario = Scenario::new(parameters, interlocks);
        scenario.event(Event::Tick, 0).unwrap();
        for action in &trace[..4] {
            scenario.apply(*action).unwrap();
        }
        let first = scenario.physical.generation;
        for action in &trace[4..] {
            scenario.apply(*action).unwrap();
        }
        assert_eq!(scenario.refused.len(), 1);
        assert!(scenario.unresolved);
        let report = scenario.machine.report();
        assert_eq!(
            report.superseded.first().map(|run| run.generation()),
            Some(first)
        );
        assert_eq!(report.condition, Some(Condition::RunSuperseded));
        assert_eq!(report.inventory.state(), VmState::Stopped);
        assert_ne!(report.inventory.generation(), first);
        assert_eq!(run(parameters, interlocks, &trace), Ok(()));
    }
}
