//! The membership liveness invariant, explored with seeded random faults.
//!
//! Each seed runs one transition of a random shape on the in-memory network
//! with paused time. Faults land at random points: members that miss the
//! joint entry or the notice of its commit, leader loss before, during and
//! after the call, loss of a target follower, stops, restarts, partitions and
//! dropped, delayed, duplicated and reordered frames. Then the network heals
//! to a random state with a majority of the old set and of the target set
//! online, and the test checks, through the public API only:
//!
//! - a leader emerges and the transition completes, re-targeted to the
//!   online target voters when an offline one holds it back;
//! - every online member's own committed configuration matches the cluster's,
//!   so none believes itself a voter where the cluster has it a learner;
//! - no write or read was served by a node that was not a voter of every set
//!   of the latest committed configuration;
//! - every acknowledged write is committed on every voter of the final set.
//!
//! `CANAVERAL_LIVENESS_SEED` runs from that seed, and
//! `CANAVERAL_LIVENESS_SEEDS` sets how many seeds run; otherwise the run
//! starts from a time-derived seed and stops after its time budget. A failure
//! prints the seed and the shape.
//!
//! Each seed runs on its own paused-time runtime and thread, under a
//! wall-clock bound as well as the paused-time one. Paused time advances only
//! while the runtime is idle, so a busy loop or a blocked thread would hold
//! the paused-time bound off forever. The wall-clock bound then writes the
//! seed and the last recorded progress to stderr and ends the test process,
//! so the stalled seed cannot keep spinning or hold its database files while
//! other tests run.

use super::*;
use canaveral_domain::Applied;
use std::{
    panic::AssertUnwindSafe,
    sync::{
        mpsc::{self as channel, RecvTimeoutError},
        Mutex,
    },
    time::Instant as WallClock,
};

/// The wall-clock budget of one run in CI.
const BUDGET: Duration = Duration::from_secs(40);
/// Seeds each run covers at least, one per shape.
const MIN_SEEDS: u64 = 6;
/// The paused-time bound on one seed.
const SEED_TIMEOUT: Duration = Duration::from_secs(600);
/// The wall-clock bound on one seed, which takes one or two seconds.
const SEED_WALL_LIMIT: Duration = Duration::from_secs(90);
/// The wall-clock bound on a seed's worker starting, and on its runtime
/// shutting down after the run.
const WORKER_LIMIT: Duration = Duration::from_secs(30);
/// The exit code of a test process ended by a stalled seed.
const STALL_EXIT: i32 = 70;
/// Set for the child process of the stall test.
const STALL_CHILD: &str = "CANAVERAL_LIVENESS_STALL_CHILD";
/// The paused-time bound on completing the transition after healing.
const COMPLETION: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug)]
enum Shape {
    Add,
    Remove,
    ReplaceOne,
    Disjoint,
    Grow,
    Shrink,
}

const SHAPES: [Shape; 6] = [
    Shape::Add,
    Shape::Remove,
    Shape::ReplaceOne,
    Shape::Disjoint,
    Shape::Grow,
    Shape::Shrink,
];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        mix(self.0)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn chance(&mut self, numerator: u64, denominator: u64) -> bool {
        self.next() % denominator < numerator
    }

    fn millis(&mut self, max: u64) -> Duration {
        Duration::from_millis(self.next() % (max + 1))
    }

    fn pick(&mut self, from: &[usize]) -> Option<usize> {
        (!from.is_empty()).then(|| from[self.below(from.len())])
    }

    /// A random subset of `from` with at least `minimum` members.
    fn subset(&mut self, from: &[usize], minimum: usize) -> Vec<usize> {
        let mut pool = from.to_vec();
        let mut chosen = Vec::new();
        while !pool.is_empty() && (chosen.len() < minimum || self.chance(1, 2)) {
            chosen.push(pool.swap_remove(self.below(pool.len())));
        }
        chosen.sort_unstable();
        chosen
    }

    /// Exactly `count` members of `from`, at random.
    fn choose(&mut self, from: &[usize], count: usize) -> Vec<usize> {
        let mut pool = from.to_vec();
        let mut chosen: Vec<usize> = (0..count.min(pool.len()))
            .map(|_| pool.swap_remove(self.below(pool.len())))
            .collect();
        chosen.sort_unstable();
        chosen
    }
}

/// Node count, initial voter count (nodes `0..voters`) and target.
fn plan(shape: Shape, rng: &mut Rng) -> (usize, usize, Vec<usize>) {
    match shape {
        Shape::Add => (4, 3, vec![0, 1, 2, 3]),
        Shape::Remove => {
            let gone = rng.below(4);
            (4, 4, (0..4).filter(|index| *index != gone).collect())
        }
        Shape::ReplaceOne => {
            let gone = rng.below(3);
            let mut target: Vec<_> = (0..3).filter(|index| *index != gone).collect();
            target.push(3);
            (4, 3, target)
        }
        Shape::Disjoint => (6, 3, vec![3, 4, 5]),
        Shape::Grow => (5, 3, vec![0, 1, 2, 3, 4]),
        Shape::Shrink => (5, 5, rng.choose(&[0, 1, 2, 3, 4], 3)),
    }
}

fn majority(set: &[usize]) -> usize {
    set.len() / 2 + 1
}

#[test]
fn membership_transitions_stay_live_under_random_faults() {
    let pinned = std::env::var("CANAVERAL_LIVENESS_SEED")
        .ok()
        .map(|seed| seed.parse::<u64>().expect("a u64 liveness seed"));
    let count = std::env::var("CANAVERAL_LIVENESS_SEEDS")
        .ok()
        .map(|count| count.parse::<u64>().expect("a seed count"));
    let first = pinned.unwrap_or_else(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        // Leave room above the seeds of the other tests' installations.
        1_000_000 + now.as_secs() % 1_000_000 * 64
    });
    println!("membership liveness: first seed {first}");
    let started = WallClock::now();
    let mut seed = first;
    loop {
        let done = seed - first;
        let enough = match count {
            Some(count) => done >= count,
            None if pinned.is_some() => done >= 1,
            None => done >= MIN_SEEDS && started.elapsed() >= BUDGET,
        };
        if enough {
            break;
        }
        let shape = SHAPES[(seed % SHAPES.len() as u64) as usize];
        let reporter = Reporter { seed, shape };
        println!("membership liveness: seed {seed} {shape:?} starts");
        let ran = WallClock::now();
        run_bounded(seed, shape, SEED_WALL_LIMIT);
        println!(
            "membership liveness: seed {seed} {shape:?} passed in {:?}",
            ran.elapsed()
        );
        drop(reporter);
        seed += 1;
    }
    println!(
        "membership liveness: {} seeds in {:?}",
        seed - first,
        started.elapsed()
    );
}

/// The last step a seed reached, with the membership it last observed.
type Progress = Arc<Mutex<String>>;

/// Runs one seed on its own paused-time runtime and thread.
fn run_bounded(seed: u64, shape: Shape, wall_limit: Duration) {
    bounded(
        &format!("seed {seed} {shape:?}"),
        &format!("; rerun with CANAVERAL_LIVENESS_SEED={seed}"),
        wall_limit,
        move |progress| run(seed, shape, progress),
    );
}

enum Report {
    /// The future exists and its runtime is about to run it.
    Started,
    Finished(std::thread::Result<Result<(), tokio::time::error::Elapsed>>),
}

/// Runs `make`'s future on a paused-time runtime of its own thread, timing
/// `wall_limit` from when that thread reports the future started. Panics
/// with `label` and the last progress when the future panics, exceeds the
/// paused-time bound or its thread ends without a result. When the thread
/// holds no result after `wall_limit`, it has stalled: this writes the
/// diagnostics and ends the process.
fn bounded<F, Run>(label: &str, hint: &str, wall_limit: Duration, make: F)
where
    F: FnOnce(Progress) -> Run + Send + 'static,
    Run: std::future::Future<Output = ()>,
{
    let progress = Progress::default();
    let (report, result) = channel::channel();
    let note = progress.clone();
    let worker = std::thread::Builder::new()
        .name(format!("liveness {label}"))
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            let run = make(note);
            let _ = report.send(Report::Started);
            let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
                runtime.block_on(async { tokio::time::timeout(SEED_TIMEOUT, run).await })
            }));
            // Release the run's tasks and files before reporting.
            runtime.shutdown_timeout(WORKER_LIMIT);
            let _ = report.send(Report::Finished(outcome));
        })
        .unwrap();
    let last = || {
        progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    };
    // A timeout is a stall; a disconnect means the worker ended early.
    let receive = |limit: Duration, what: &str| match result.recv_timeout(limit) {
        Ok(report) => Some(report),
        Err(RecvTimeoutError::Timeout) => stalled(&format!(
            "{label}: {what} after {limit:?} of wall time, so paused time has stopped \
             advancing (a busy loop or a blocked thread); last progress: {}{hint}",
            last()
        )),
        Err(RecvTimeoutError::Disconnected) => None,
    };
    let finished = match receive(WORKER_LIMIT, "the worker did not start") {
        Some(Report::Started) => receive(wall_limit, "no result"),
        other => other,
    };
    let Some(Report::Finished(outcome)) = finished else {
        let cause = worker
            .join()
            .err()
            .and_then(|payload| panic_message(payload.as_ref()))
            .map_or_else(String::new, |message| format!(": {message}"));
        panic!(
            "{label}: the worker thread ended without a result{cause}; \
             last progress: {}{hint}",
            last()
        )
    };
    // The worker sends its result as its last step.
    let _ = worker.join();
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(_)) => panic!(
            "{label}: the run did not finish in {SEED_TIMEOUT:?} of paused time; \
             last progress: {}{hint}",
            last()
        ),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// The message of a panic, when it has one.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> Option<String> {
    payload.downcast_ref::<String>().cloned().or_else(|| {
        payload
            .downcast_ref::<&str>()
            .map(|text| (*text).to_owned())
    })
}

/// Ends the test process after a stall. The stalled thread cannot be
/// stopped, and would keep spinning and holding the seed's database files
/// while other tests run. The message goes straight to stderr, which libtest
/// does not capture, so it shows in CI output.
fn stalled(message: &str) -> ! {
    use std::io::Write;
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(
        stderr,
        "\nmembership liveness stalled: {message}\nEnding the test process."
    );
    let _ = stderr.flush();
    std::process::exit(STALL_EXIT);
}

/// Seeds 7001003 and 7002086 restart node 0 while a task of its stopped
/// store still holds its transport in a timed wait of 20 to 30 ms. The
/// harness waited for the transport with a yield loop, which kept paused
/// time from advancing, so the wait never ended and neither did its timeout.
#[test]
fn a_restart_waits_out_a_stopped_nodes_timed_transport_hold() {
    for seed in [7_001_003, 7_002_086] {
        let shape = SHAPES[(seed % SHAPES.len() as u64) as usize];
        run_bounded(seed, shape, SEED_WALL_LIMIT);
    }
}

/// A run that keeps the runtime busy holds paused time still. The wall-clock
/// bound ends the process that runs it, here a child, with its progress.
#[test]
fn a_stalled_run_ends_its_process_with_its_progress() {
    use std::{io::Read, process::Stdio};
    let started = WallClock::now();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "replication::tests::liveness::stalled_run_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(STALL_CHILD, "1")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > TEST_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the stalled child did not end within {TEST_TIMEOUT:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stderr = reader.join().unwrap();
    assert_eq!(status.code(), Some(STALL_EXIT), "{stderr}");
    assert!(
        stderr.contains("stall: no result after 500ms of wall time")
            && stderr.contains("last progress: spinning"),
        "{stderr}"
    );
}

/// The child of the stall test; does nothing unless that test started it.
/// Its run records its progress before the worker reports it started, so
/// the wall-clock bound times only the spin.
#[test]
fn stalled_run_child() {
    if std::env::var_os(STALL_CHILD).is_none() {
        return;
    }
    bounded("stall", "", Duration::from_millis(500), |progress| {
        *progress.lock().unwrap() = "spinning".into();
        async {
            loop {
                tokio::task::yield_now().await;
            }
        }
    });
    unreachable!("the stall bound ends the process");
}

/// A worker that ends without a result, here because building its run
/// panics, is reported as such and not as a stall.
#[test]
fn a_worker_ending_without_a_result_is_not_a_stall() {
    let failure = std::panic::catch_unwind(|| {
        bounded(
            "broken",
            "",
            SEED_WALL_LIMIT,
            |_| -> std::future::Ready<()> { panic!("no run to build") },
        );
    })
    .expect_err("the worker ends without a result");
    let message = failure
        .downcast_ref::<String>()
        .expect("a formatted panic message");
    assert!(
        message.contains("broken: the worker thread ended without a result: no run to build"),
        "{message}"
    );
}

/// Prints how to reproduce a failing seed.
struct Reporter {
    seed: u64,
    shape: Shape,
}

impl Drop for Reporter {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "membership liveness failed: seed {} shape {:?}; rerun with \
                 CANAVERAL_LIVENESS_SEED={}",
                self.seed, self.shape, self.seed
            );
        }
    }
}

struct Run {
    group: Group,
    rng: Rng,
    old: Vec<usize>,
    target: Vec<usize>,
    acknowledged: Vec<u64>,
    next_write: u64,
    /// The index of the configuration before the transition.
    initial: u64,
    progress: Progress,
}

async fn run(seed: u64, shape: Shape, progress: Progress) {
    let mut rng = Rng(seed);
    let (count, voters, target) = plan(shape, &mut rng);
    *progress.lock().unwrap() = format!("starting {count} nodes, {voters} voters");
    let group = Group::start_members(seed, count, voters, GateMode::Test).await;
    let initial = group.revision(0).await.index;
    let mut run = Run {
        group,
        rng,
        old: (0..voters).collect(),
        target,
        acknowledged: Vec::new(),
        next_write: 1_000,
        initial,
        progress,
    };
    run.note("faults and the first call");
    run.faults_and_call().await;
    run.chaos().await;
    run.note("healing");
    let online = run.heal().await;
    run.note(&format!("completing with {online:?} online"));
    let finished = run.complete(&online).await;
    run.note(&format!("checking final voters {finished:?}"));
    run.check(&online, &finished).await;
    run.note("closing");
    run.group.close().await;
}

impl Run {
    /// Records the step the run reached, with the old and target sets and
    /// which nodes are up, for a stall report.
    fn note(&self, step: &str) {
        *self.progress.lock().unwrap() = format!(
            "{step}; old {:?}, target {:?}, live {:?}, stopped {:?}",
            self.old,
            self.target,
            self.live(),
            self.stopped()
        );
    }

    fn live(&self) -> Vec<usize> {
        (0..self.group.nodes.len())
            .filter(|index| self.group.nodes[*index].is_some())
            .collect()
    }

    fn stopped(&self) -> Vec<usize> {
        (0..self.group.nodes.len())
            .filter(|index| self.group.nodes[*index].is_none())
            .collect()
    }

    fn involved(&self) -> Vec<usize> {
        let mut all: BTreeSet<usize> = self.old.iter().copied().collect();
        all.extend(self.target.iter().copied());
        all.into_iter().collect()
    }

    fn isolate(&self, index: usize, cut: bool) {
        for other in 0..self.group.nodes.len() {
            if other != index {
                self.group
                    .network
                    .cut(self.group.id(index), self.group.id(other), cut);
                self.group
                    .network
                    .cut(self.group.id(other), self.group.id(index), cut);
            }
        }
    }

    fn heal_network(&self) {
        self.group.network.set_seeded_faults(false);
        for from in 0..self.group.nodes.len() {
            for to in 0..self.group.nodes.len() {
                if from != to {
                    self.group
                        .network
                        .cut(self.group.id(from), self.group.id(to), false);
                    self.group
                        .network
                        .clear_faults(self.group.id(from), self.group.id(to));
                }
            }
        }
    }

    fn clear_gate(&self, index: usize) {
        let gate = &self.group.gates[index];
        gate.postpone_joint.store(false, Ordering::Release);
        gate.withhold_commit.store(0, Ordering::Release);
    }

    /// Faults placed around the first `transition` call on node 0, the
    /// initial leader.
    async fn faults_and_call(&mut self) {
        let seed = self.group.seed;
        let involved = self.involved();
        let others: Vec<usize> = involved.iter().copied().filter(|i| *i != 0).collect();
        // Members that miss the joint entry, and members that store it but
        // miss the notice that it committed.
        let tail = self
            .group
            .node(0)
            .raft
            .with_raft_state(|state| state.log_ids.last().map(|id| id.index))
            .await
            .unwrap()
            .unwrap_or(0);
        for _ in 0..self.rng.below(3) {
            if let Some(index) = self.rng.pick(&others) {
                self.group.gates[index]
                    .postpone_joint
                    .store(true, Ordering::Release);
            }
        }
        if self.rng.chance(1, 2) {
            if let Some(index) = self.rng.pick(&others) {
                self.group.gates[index]
                    .withhold_commit
                    .store(tail + 1, Ordering::Release);
            }
        }
        if self.rng.chance(1, 2) {
            self.group.network.set_seeded_faults(true);
        }
        let revision = self.group.revision(0).await;
        // A member that is down for the whole change, such as the voter it
        // replaces, and comes back later.
        if self.rng.chance(1, 3) {
            if let Some(index) = self.rng.pick(&others) {
                self.group.stop(index).await;
            }
        }
        let target = self.group.ids(&self.target);
        // Leader loss before, during or after the call, and loss of a
        // target follower during it, by isolation; stopped afterwards.
        let leader_loss = self.rng.below(4);
        if leader_loss == 0 {
            self.group.stop(0).await;
            return;
        }
        let mut isolations = Vec::new();
        if leader_loss == 1 {
            isolations.push((self.rng.millis(400), 0));
        }
        let followers: Vec<usize> = self.target.iter().copied().filter(|i| *i != 0).collect();
        if self.rng.chance(1, 2) {
            if let Some(index) = self.rng.pick(&followers) {
                isolations.push((self.rng.millis(400), index));
            }
        }
        isolations.sort();
        let call = self.group.node(0).transition(vec![target], revision);
        let faults = async {
            let mut elapsed = Duration::ZERO;
            for (at, index) in &isolations {
                tokio::time::sleep(at.saturating_sub(elapsed)).await;
                elapsed = *at;
                self.isolate(*index, true);
            }
        };
        let (result, ()) = tokio::join!(call, faults);
        println!("seed {seed}: first call {result:?}, isolated {isolations:?}");
        for (_, index) in isolations {
            self.isolate(index, false);
            if self.group.nodes[index].is_some() && self.rng.chance(2, 3) {
                self.group.stop(index).await;
            }
        }
        if leader_loss == 2 && self.group.nodes[0].is_some() {
            self.group.stop(0).await;
        }
    }

    async fn chaos(&mut self) {
        let steps = 4 + self.rng.below(8);
        for step in 0..steps {
            let action = self.rng.below(9);
            self.note(&format!("chaos step {step} of {steps}, action {action}"));
            match action {
                0 => {
                    if let Some(index) = self.rng.pick(&self.live()) {
                        self.group.stop(index).await;
                    }
                }
                1 => {
                    if let Some(index) = self.rng.pick(&self.stopped()) {
                        self.group.restart(index).await;
                    }
                }
                2 => {
                    if let Some(index) = self.rng.pick(&self.live()) {
                        self.isolate(index, true);
                    }
                }
                3 => {
                    let all: Vec<usize> = (0..self.group.nodes.len()).collect();
                    if let (Some(from), Some(to)) = (self.rng.pick(&all), self.rng.pick(&all)) {
                        if from != to {
                            self.group
                                .network
                                .cut(self.group.id(from), self.group.id(to), true);
                            self.group
                                .network
                                .cut(self.group.id(to), self.group.id(from), true);
                        }
                    }
                }
                4 => self.heal_network(),
                5 => {
                    if let Some(index) = self.rng.pick(&self.involved()) {
                        self.clear_gate(index);
                    }
                }
                6 => self.attempt().await,
                7 => self.write().await,
                _ => self.read().await,
            }
            tokio::time::sleep(self.rng.millis(1_500)).await;
        }
    }

    /// One public-API attempt to resume the pending transition, or to start
    /// it if nothing is pending, on a random live node.
    async fn attempt(&mut self) {
        let Some(index) = self.rng.pick(&self.live()) else {
            return;
        };
        let store = self.group.node(index);
        let Ok(view) = store.view().await else {
            return;
        };
        let target = self.group.ids(&self.target);
        let revision = match &view.pending {
            Some(pending) => pending.revision,
            None => match view.committed.revision {
                Some(revision) => revision,
                None => return,
            },
        };
        let target = view.pending.map_or(target, |pending| pending.target);
        let _ =
            tokio::time::timeout(RPC_TIMEOUT * 2, store.transition(vec![target], revision)).await;
    }

    /// The voter sets of the latest committed configuration any live node
    /// reports.
    async fn latest_committed(&self) -> Option<(u64, Vec<BTreeSet<Uuid>>)> {
        let mut latest: Option<(u64, Vec<BTreeSet<Uuid>>)> = None;
        for store in self.group.nodes.iter().flatten() {
            if let Ok(view) = store.view().await {
                if let Some(revision) = view.committed.revision {
                    if latest
                        .as_ref()
                        .is_none_or(|(index, _)| revision.index > *index)
                    {
                        latest = Some((revision.index, view.committed.voter_sets));
                    }
                }
            }
        }
        latest
    }

    /// Checks that a node that served a client was a voter of every set of
    /// the latest committed configuration, when that did not change
    /// meanwhile.
    fn authority(
        &self,
        index: usize,
        before: &Option<(u64, Vec<BTreeSet<Uuid>>)>,
        after: &Option<(u64, Vec<BTreeSet<Uuid>>)>,
        what: &str,
    ) {
        if let (Some(before), Some(after)) = (before, after) {
            if before.0 == after.0 {
                let id = self.group.id(index);
                assert!(
                    before.1.iter().all(|voters| voters.contains(&id)),
                    "seed {}: node {index} served a {what} without voter authority in {:?}",
                    self.group.seed,
                    before.1
                );
            }
        }
    }

    async fn write(&mut self) {
        let Some(index) = self.rng.pick(&self.live()) else {
            return;
        };
        let seq = self.next_write;
        self.next_write += 1;
        let before = self.latest_committed().await;
        let result = tokio::time::timeout(
            RPC_TIMEOUT * 2,
            self.group.node(index).propose(sign_in_command(seq)),
        )
        .await;
        if matches!(result, Ok(Ok(Outcome::V1(Applied::Session(_))))) {
            let after = self.latest_committed().await;
            self.authority(index, &before, &after, "write");
            self.acknowledged.push(seq);
        }
    }

    async fn read(&mut self) {
        let Some(index) = self.rng.pick(&self.live()) else {
            return;
        };
        let before = self.latest_committed().await;
        let result = tokio::time::timeout(RPC_TIMEOUT * 2, async {
            self.group.node(index).read(installation_query()).await
        })
        .await;
        if matches!(result, Ok(Ok(Ok(_)))) {
            let after = self.latest_committed().await;
            self.authority(index, &before, &after, "read");
        }
    }

    /// Clears every fault and brings a random majority of the old set and
    /// of the target set online, stopping the other involved nodes at
    /// random. Returns the online nodes.
    async fn heal(&mut self) -> BTreeSet<usize> {
        self.heal_network();
        for index in 0..self.group.nodes.len() {
            self.clear_gate(index);
        }
        let mut online: BTreeSet<usize> = BTreeSet::new();
        let old = self.old.clone();
        let target = self.target.clone();
        // Bare majorities most of the time, so that every online member,
        // stale or not, is needed.
        let bare = self.rng.chance(2, 3);
        let majority_of = |rng: &mut Rng, set: &[usize]| {
            if bare {
                rng.choose(set, majority(set))
            } else {
                rng.subset(set, majority(set))
            }
        };
        online.extend(majority_of(&mut self.rng, &old));
        online.extend(majority_of(&mut self.rng, &target));
        for index in 0..self.group.nodes.len() {
            let keep = online.contains(&index) || (!bare && self.rng.chance(1, 3));
            match (keep, self.group.nodes[index].is_some()) {
                (true, false) => self.group.restart(index).await,
                (false, true) => self.group.stop(index).await,
                _ => {}
            }
            if keep {
                online.insert(index);
            }
        }
        println!(
            "seed {}: healed with {online:?} online, old {:?}, target {:?}",
            self.group.seed, self.old, self.target
        );
        online
    }

    /// Completes the transition through the public API: resumes it, starts
    /// it if it never began, and re-targets it to the online target voters
    /// when an offline one holds it back. Returns the final voter set.
    async fn complete(&mut self, online: &BTreeSet<usize>) -> BTreeSet<Uuid> {
        let seed = self.group.seed;
        let ids: BTreeSet<Uuid> = online.iter().map(|index| self.group.id(*index)).collect();
        let target = self.group.ids(&self.target);
        let initial = self.initial;
        let trace = std::sync::Mutex::new(String::new());
        let online_target = |set: &BTreeSet<Uuid>| -> BTreeSet<Uuid> {
            // A target voter that is offline can neither pass the learner
            // progress check nor store the joint entry; the operator moves
            // to the online ones instead.
            set.intersection(&ids).copied().collect()
        };
        let finished = tokio::time::timeout(COMPLETION, async {
            loop {
                let mut views = Vec::new();
                for &index in online {
                    if let Ok(view) = self.group.node(index).view().await {
                        views.push((index, view));
                    }
                }
                // The configuration furthest along, preferring the leader's
                // report, which names lagging voters.
                views.sort_by_key(|(_, view)| {
                    (
                        view.committed.revision.map(|revision| revision.index),
                        view.effective.revision.map(|revision| revision.index),
                        view.pending.as_ref().is_some_and(|p| p.lagging.is_some()),
                    )
                });
                if let Some((_, view)) = views.last() {
                    // A re-target to the online target voters can end at the
                    // old set when every joining voter is offline.
                    let finished = view.pending.is_none()
                        && view.committed.voter_sets.len() == 1
                        && view.committed.revision.is_some_and(|r| r.index > initial)
                        && (view.committed.voter_sets[0].is_subset(&target)
                            || view.committed.voter_sets[0] == self.group.ids(&self.old));
                    // With every joining voter offline and nothing pending,
                    // the online target is the current set: nothing to do.
                    let unchanged = view.pending.is_none()
                        && view.committed.voter_sets == [online_target(&target)];
                    if finished || unchanged {
                        return view.committed.voter_sets[0].clone();
                    }
                    let (revision, desired) = match &view.pending {
                        Some(pending) => (pending.revision, online_target(&pending.target)),
                        None => (view.committed.revision.unwrap(), online_target(&target)),
                    };
                    let mut results = Vec::new();
                    for &index in online {
                        let call = self
                            .group
                            .node(index)
                            .transition(vec![desired.clone()], revision);
                        let result = tokio::time::timeout(RPC_TIMEOUT * 2, call).await;
                        results.push((index, result));
                        if let Some((_, Ok(Ok(_)))) = results.last() {
                            break;
                        }
                    }
                    *trace.lock().unwrap() = format!(
                        "views {views:#?}\ndesired {desired:?} at {revision:?}: {results:?}"
                    );
                    *self.progress.lock().unwrap() = format!(
                        "completing with {online:?} online, old {:?}, target {:?}\n{}",
                        self.old,
                        self.target,
                        trace.lock().unwrap()
                    );
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
        .await;
        finished.unwrap_or_else(|_| {
            panic!(
                "seed {seed}: the transition did not complete after healing\n{}",
                trace.lock().unwrap()
            )
        })
    }

    async fn check(&mut self, online: &BTreeSet<usize>, finished: &BTreeSet<Uuid>) {
        let seed = self.group.seed;
        // The leader of the final set; a removed leader steps down after
        // committing its removal.
        let candidates: Vec<usize> = online
            .iter()
            .copied()
            .filter(|index| finished.contains(&self.group.id(*index)))
            .collect();
        // A leader cut off before healing can still report itself in an
        // older term until it hears the current one: take only a leader
        // whose term no other online final voter has passed.
        let leader = tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                let metrics: Vec<_> = candidates
                    .iter()
                    .map(|&index| {
                        let metrics = self
                            .group
                            .node(index)
                            .raft
                            .metrics()
                            .borrow_watched()
                            .clone();
                        (index, metrics)
                    })
                    .collect();
                let term = metrics
                    .iter()
                    .map(|(_, metrics)| metrics.current_term)
                    .max();
                for (index, metrics) in &metrics {
                    if metrics.state == ServerState::Leader
                        && Some(metrics.current_term) == term
                        && metrics.last_applied.is_some_and(|applied| {
                            applied.committed_leader_id().term() == metrics.current_term
                        })
                    {
                        return *index;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("seed {seed}: no leader among the final voters"));
        let committed = self
            .group
            .node(leader)
            .view()
            .await
            .unwrap_or_else(|error| panic!("seed {seed}: leader view {error:?}"))
            .committed;
        assert_eq!(committed.voter_sets, vec![finished.clone()], "seed {seed}");
        let voters: Vec<usize> = online
            .iter()
            .copied()
            .filter(|index| finished.contains(&self.group.id(*index)))
            .collect();
        // Every online member follows to the cluster's configuration, in the
        // role the cluster gives it.
        for &index in online {
            let id = self.group.id(index);
            let member = finished.contains(&id) || committed.learners.contains_key(&id);
            if member {
                self.group
                    .await_view(index, |view| {
                        view.committed.revision == committed.revision
                            && view.committed.voter_sets == committed.voter_sets
                    })
                    .await;
            }
        }
        self.group.serves_clients(&voters).await;
        // Nodes outside the final voter set serve no client.
        for &index in online.iter().filter(|index| !voters.contains(index)) {
            let seq = self.next_write;
            self.next_write += 1;
            let result = self.group.node(index).propose(sign_in_command(seq)).await;
            assert!(
                !matches!(result, Ok(Outcome::V1(Applied::Session(_)))),
                "seed {seed}: node {index} outside the final voters served a write"
            );
            let read = self.group.node(index).read(installation_query()).await;
            assert!(
                !matches!(read, Ok(Ok(_))),
                "seed {seed}: node {index} outside the final voters served a read"
            );
        }
        // Every acknowledged write is committed on every final voter.
        let position = self
            .group
            .node(leader)
            .health()
            .await
            .unwrap()
            .last_applied
            .unwrap();
        for &index in &voters {
            self.group.applied(index, position).await;
            let mut reader = crate::raft::Backend(self.group.node(index).database.clone());
            let operations: BTreeSet<Uuid> = reader
                .try_get_log_entries(..=position)
                .await
                .unwrap()
                .into_iter()
                .filter_map(|entry| match entry.payload {
                    crate::raft::Payload::Normal(Prepared::Command { command, .. }) => {
                        let Command::V2(command) = *command;
                        command.operation.map(|operation| operation.id)
                    }
                    _ => None,
                })
                .collect();
            for seq in &self.acknowledged {
                assert!(
                    operations.contains(&Uuid::from_u128(u128::from(*seq))),
                    "seed {seed}: acknowledged write {seq} missing on node {index}"
                );
            }
            // A read can meet a leader change; it must succeed in time.
            let store = self.group.node(index);
            let mut last = None;
            let read = tokio::time::timeout(TEST_TIMEOUT, async {
                loop {
                    match store.read(installation_query()).await {
                        Ok(Ok(_)) => return,
                        other => last = Some(format!("{other:?}")),
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await;
            assert!(
                read.is_ok(),
                "seed {seed}: node {index} cannot read: {last:?}"
            );
        }
    }
}

fn installation_query() -> canaveral_domain::Query {
    use canaveral_domain::{Query, QueryKind, Subject};
    let Command::V2(command) = edit(1);
    Query {
        actor: command.actor,
        at: command.at,
        kind: QueryKind::Get(Subject::Installation),
    }
}
