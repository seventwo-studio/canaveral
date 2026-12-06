use super::*;
use canaveral_vm::{Observation, StopOutcome};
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
    wire: VerifiedEnvelope,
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
    fenced: bool,
    failed: bool,
    fail_write: bool,
    crash_write: bool,
    crashed: bool,
    missing_helper: bool,
    timer_blocked: bool,
    interlocks: bool,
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
            fenced: false,
            failed: false,
            fail_write: false,
            crash_write: false,
            crashed: false,
            missing_helper: false,
            timer_blocked: false,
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
            self.gate();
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
        let Some(usable) = raw.checked_sub(self.parameters.lost) else {
            return;
        };
        let due = usable / self.parameters.quantum * self.parameters.quantum;
        if !denied
            && reply.applied >= required
            && due > self.host
            && !self.asleep
            && (!changed || self.physical.state == VmState::Stopped)
            && self.armed.is_none_or(|old| due >= old.authority.due)
        {
            self.may_start = Some(Authority { reply, due });
            self.fenced = false;
        }
    }

    fn advance(&mut self, host: u64, physical: u64) -> Result<(), &'static str> {
        self.host += host;
        self.elapsed += physical;
        // The modeled watchdog only drives physical state. The command oracle
        // below runs with it disabled in a second variant.
        if self.interlocks
            && !self.timer_blocked
            && self.armed.is_some_and(|arm| {
                self.host >= arm.authority.due + self.parameters.local_latency() + S
            })
        {
            self.physical.state = VmState::Stopped;
            self.execution = None;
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
        while let Some(command) = decision.command {
            let completion = match command {
                Command::Persist => {
                    if std::mem::take(&mut self.fail_write) {
                        self.failed = true;
                        self.gate();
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
                Command::Observe if self.missing_helper => {
                    self.gate();
                    Completion::Observed(Observation::new(
                        VmState::ExitedUnverified,
                        self.physical.generation,
                    ))
                }
                Command::Observe => Completion::Observed(self.physical),
                Command::StartPaused => {
                    self.require_authority()?;
                    if self.physical.state != VmState::Stopped {
                        return Err("new generation started before physical halt");
                    }
                    self.next_run += 1;
                    let generation = Uuid::from_u128(self.next_run);
                    self.physical = Observation::new(VmState::Paused, Some(generation));
                    self.armed = None;
                    self.execution = None;
                    Completion::Started(generation)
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
                    Completion::Acknowledged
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
                    if self.missing_helper {
                        Completion::Stopped(StopOutcome::ExitedUnverified)
                    } else {
                        self.physical.state = VmState::Stopped;
                        self.execution = None;
                        self.armed = None;
                        Completion::Stopped(StopOutcome::Stopped)
                    }
                }
                Command::EmergencyStop(_) => {
                    self.failed = true;
                    self.gate();
                    if !self.missing_helper {
                        self.physical.state = VmState::Stopped;
                        self.execution = None;
                        self.armed = None;
                    }
                    return Ok(true);
                }
            };
            decision = self.machine.complete(Instant(self.host), completion);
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
        self.failed = false;
        if reboot {
            self.config.boot = Uuid::from_u128(self.config.boot.as_u128() + 1);
            self.host = 0;
            self.elapsed = 0;
            self.missing = 0;
            self.physical = Observation::new(VmState::Stopped, None);
            self.execution = None;
            self.armed = None;
        } else if self.interlocks && self.physical.state == VmState::Running {
            self.physical.state = VmState::Paused;
            self.execution = None;
        }
        self.machine = Machine::recover(self.config, Instant(self.host), Some(&self.record));
        self.record = self.machine.startup_record().unwrap();
        self.machine.startup_committed();
        self.event(Event::Tick, 0)
    }

    fn event(&mut self, event: Event<'_>, delay: u64) -> Result<(), &'static str> {
        let live_overdue = self.expired() && self.physical.state == VmState::Running;
        let decision = self.machine.step(Instant(self.host), event);
        let stopped = self.execute(decision, delay)?;
        if live_overdue
            && matches!(event, Event::Tick | Event::Wake | Event::PrepareSleep)
            && !stopped
            && self.physical.state == VmState::Running
        {
            return Err("supervisor failed to ask for stop on an overdue live run");
        }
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
                if let Ok(staged) = self.machine.prepare_request(Instant(self.host)) {
                    if std::mem::take(&mut self.fail_write) {
                        // Model the adapter refusing the request and driving
                        // containment on a failed request write.
                        self.gate();
                        self.failed = true;
                        let decision = self.machine.persistence_failed();
                        self.execute(decision, 0)?;
                        return Ok(());
                    }
                    self.record = staged;
                    let sent = self.machine.request_committed(staged);
                    if sent.sent != Instant(self.host)
                        || sent.origin.supervisor != self.record.process_counter
                    {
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
                    self.advance(STEP, STEP)?;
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
                self.asleep = self.physical.state != VmState::Running;
            }
            Action::Wake => {
                if self.interlocks && self.physical.state == VmState::Running {
                    self.physical.state = VmState::Paused;
                    self.execution = None;
                }
                self.gate();
                self.asleep = false;
                self.event(Event::Wake, 0)?;
            }
            Action::Restart => self.restart(false)?,
            Action::Reboot => self.restart(true)?,
            Action::FailWrite => self.fail_write = true,
            Action::CrashAfterWrite => self.crash_write = true,
            Action::Regress(ticks) if self.host > 0 => {
                self.gate();
                let decision = self
                    .machine
                    .step(Instant(self.host.saturating_sub(ticks)), Event::Tick);
                self.execute(decision, 0)?;
            }
            Action::Regress(_) => {}
            Action::HelperMissing(missing) => self.missing_helper = missing,
            Action::TimerBlocked(blocked) => self.timer_blocked = blocked,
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
    actions.extend((0..110).map(|_| match number() % 28 {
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
                continue;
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
