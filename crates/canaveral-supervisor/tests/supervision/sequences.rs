use super::*;

const STEP: u64 = SECOND / 5;

#[derive(Clone, Copy, Debug)]
enum Action {
    Request {
        placement_field: u8,
        value: u64,
        ticks: u64,
        applies_revocation: bool,
    },
    Latest,
    Previous,
    Advance(u64),
    Start,
    Poll,
    Sleep,
    Wake,
    FrozenWake(u64),
    SupervisorRestart,
    MachineRestart,
    StopTimesOut,
    InventoryBusy,
    Promise,
}

#[derive(Clone, Copy)]
struct Reply {
    wire: VerifiedEnvelope,
    request: Request,
    placement: Placement,
    duration: u64,
    caught_up: bool,
}

#[derive(Default)]
struct Oracle {
    tracked_request: Option<Request>,
    floor: Option<Placement>,
    // Absolute physical execution limit derived only from host sends and
    // valid replies in the script. It is never read from a supervisor report.
    execution_limit: Option<u64>,
    may_start: bool,
}

impl Oracle {
    fn deliver(
        &mut self,
        now: u64,
        reply: Reply,
        outcome: Option<Outcome>,
    ) -> Result<(), &'static str> {
        let accepted = matches!(outcome, Some(Outcome::Accepted(_)));
        if !matches!(
            outcome,
            Some(Outcome::Accepted(_) | Outcome::RevocationsMissing | Outcome::NonForwardDeadline)
        ) {
            return Ok(());
        }
        if self.tracked_request != Some(reply.request) {
            return Err("supervisor admitted a reply without a matching challenge");
        }
        let p = reply.placement;
        if let Some(old) = self.floor {
            if p.epoch < old.epoch
                || p.incarnation < old.incarnation
                || p.generation < old.generation
            {
                return Err("supervisor rolled placement backwards");
            }
        }
        self.tracked_request = None;
        self.floor = Some(p);
        let due = reply.request.sent.0 + reply.duration;
        if accepted && (!reply.caught_up || now >= due) {
            return Err("supervisor admitted expired or revocation-stale authority");
        }
        self.may_start = accepted;
        if self.may_start {
            self.execution_limit = Some(self.execution_limit.unwrap_or(0).max(due + PAD));
        }
        Ok(())
    }

    fn gate(&mut self) {
        self.may_start = false;
        self.tracked_request = None;
    }

    fn check(&self, vm: &TestVm, asleep: bool) -> Result<(), &'static str> {
        if vm.physical().state == VmState::Running {
            if asleep {
                return Err("guest executed across the wake gate");
            }
            if self.execution_limit.is_none_or(|limit| vm.now().0 > limit) {
                return Err("guest executed beyond independently calculated stop horizon");
            }
        }
        Ok(())
    }
}

fn actions(seed: u64) -> Vec<Action> {
    let mut entropy = seed;
    let mut number = || {
        entropy = entropy
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        entropy >> 32
    };
    (0..100)
        .map(|_| match number() % 24 {
            0..=4 => Action::Request {
                placement_field: (number() % 5) as u8,
                value: number() % 5,
                ticks: number() % 14 + 1,
                applies_revocation: number() % 5 != 0,
            },
            5..=7 => Action::Latest,
            8 => Action::Previous,
            9..=11 => Action::Start,
            12..=14 => Action::Advance(number() % 22 + 1),
            15 => Action::Poll,
            16 => Action::Sleep,
            17 => Action::Wake,
            18 => Action::FrozenWake(number() % 20 + 1),
            19 => Action::SupervisorRestart,
            20 => Action::MachineRestart,
            21 => Action::StopTimesOut,
            22 => Action::InventoryBusy,
            _ => Action::Promise,
        })
        .collect()
}

fn run(actions: &[Action]) -> Result<(), &'static str> {
    let mut vm = TestVm::new();
    let mut store = MemoryStore::default();
    let mut process = 1;
    let mut boot = 8;
    let mut oracle = Oracle::default();
    let mut asleep = false;
    let mut replies = Vec::<Reply>::new();
    let mut remaining = actions.iter().copied();
    loop {
        let restored = store.record;
        let recovery = restored
            .as_ref()
            .map(Recovery::Restored)
            .unwrap_or(Recovery::Provision);
        let restart = {
            let mut supervisor =
                binding(&vm, &mut store, origin(boot, process), true, true, recovery);
            supervisor.dispatch(Event::Tick);
            let mut restart = None;
            for action in remaining.by_ref() {
                let before = vm.physical().state;
                match action {
                    Action::Request {
                        placement_field,
                        value,
                        ticks,
                        applies_revocation,
                    } => {
                        if let Ok(request) = supervisor.record_request() {
                            let mut placement = oracle.floor.unwrap_or(PLACEMENT);
                            match placement_field {
                                0 => placement.epoch = value,
                                1 => placement.incarnation = value,
                                2 => placement.generation = value,
                                _ => {}
                            }
                            let duration = ticks * STEP;
                            let wire = envelope(
                                request,
                                placement,
                                duration,
                                if applies_revocation { 4 } else { 3 },
                                4,
                                true,
                            );
                            replies.push(Reply {
                                wire,
                                request,
                                placement,
                                duration,
                                caught_up: applies_revocation,
                            });
                            oracle.tracked_request = Some(request);
                        }
                    }
                    Action::Latest | Action::Previous => {
                        let index = if matches!(action, Action::Latest) {
                            0
                        } else {
                            1
                        };
                        if let Some(reply) = replies.iter().rev().nth(index).copied() {
                            let result = supervisor.dispatch(Event::Authority(&reply.wire));
                            oracle.deliver(vm.now().0, reply, result.outcome)?;
                        }
                    }
                    Action::Advance(ticks) => {
                        for _ in 0..ticks {
                            vm.advance(STEP);
                            oracle.check(&vm, asleep)?;
                        }
                    }
                    Action::Start => {
                        supervisor.dispatch(Event::Start);
                        if before != VmState::Running
                            && vm.physical().state == VmState::Running
                            && !oracle.may_start
                        {
                            return Err("guest started without an eligible grant");
                        }
                    }
                    Action::Poll => {
                        supervisor.dispatch(Event::Tick);
                    }
                    Action::Sleep => {
                        supervisor.dispatch(Event::PrepareSleep);
                        // Sleep is allowed only after physical pause or stop.
                        asleep = vm.physical().state != VmState::Running;
                        oracle.gate();
                    }
                    Action::Wake | Action::FrozenWake(_) => {
                        // A simulated independent platform gate owns the
                        // interval before the supervisor runs on wake.
                        vm.interlock_before_wake();
                        oracle.gate();
                        if let Action::FrozenWake(ticks) = action {
                            for _ in 0..ticks {
                                vm.advance(STEP);
                                oracle.check(&vm, true)?;
                            }
                        }
                        supervisor.dispatch(Event::Wake);
                        oracle.check(&vm, true)?;
                        asleep = false;
                    }
                    Action::SupervisorRestart | Action::MachineRestart => {
                        restart = Some(action);
                        break;
                    }
                    Action::StopTimesOut => vm.memory.inject(
                        Operation::ForceStop,
                        Injection::Before,
                        DriverError::OutcomeUnknown(ErrorCode::StopTimedOut),
                    ),
                    Action::InventoryBusy => {
                        vm.observe_busy.store(true, Relaxed);
                        supervisor.dispatch(Event::Tick);
                    }
                    Action::Promise => {
                        supervisor.dispatch(Event::Unsupported(UnsupportedAuthority::Promise));
                    }
                }
                oracle.check(&vm, asleep)?;
                if supervisor.report().inventory.state == VmState::Unknown
                    || (before == VmState::Running && vm.physical().state != VmState::Running)
                {
                    oracle.gate();
                }
            }
            restart
        };
        match restart {
            Some(Action::MachineRestart) => {
                vm = TestVm::new();
                boot += 1;
                oracle.execution_limit = None;
            }
            Some(Action::SupervisorRestart) => vm.interlock_before_wake(),
            _ => break,
        }
        oracle.gate();
        asleep = false;
        process += 1;
    }
    // Always exercise the last armed watchdog, even when the sequence ends
    // before expiry and the supervisor never gets another instruction.
    for _ in 0..120 {
        vm.advance(STEP);
        oracle.check(&vm, asleep)?;
    }
    Ok(())
}

#[test]
fn generated_histories_do_not_execute_past_the_send_time_stop_bound() {
    for seed in 1..=192 {
        eprintln!("supervisor sequence seed {seed}");
        let mut trace = actions(seed);
        if run(&trace).is_ok() {
            continue;
        }
        // Delta debugging: drop progressively smaller contiguous ranges.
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
                if run(&candidate).is_err() {
                    trace = candidate;
                } else {
                    offset += chunk;
                }
            }
            chunk /= 2;
        }
        panic!("seed {seed}: {:?}\nminimal trace: {trace:#?}", run(&trace));
    }
}
