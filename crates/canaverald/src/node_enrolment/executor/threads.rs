//! Threads the host executor starts beside its supervision loops. They are
//! plain OS threads with no ambient Tokio context: anything async enters the
//! shared runtime through [`bounded`], which builds its timer inside it.

use super::*;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

/// The runtime every executor thread shares for control requests.
pub(super) fn io_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
}

/// Run `future` on `io`, bounded by `bound`. The timeout is created inside
/// the runtime: `tokio::time::timeout` built on a plain thread panics.
pub(super) fn bounded<T>(
    io: &tokio::runtime::Runtime,
    bound: Duration,
    future: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    io.block_on(async move { tokio::time::timeout(bound, future).await })
        .map_err(|_| Failure::Network)?
}

/// Spawn a named executor thread. A panic is reported by name at error
/// level, and the handle then yields `None` so its owner can act on it.
pub(super) fn spawn<T: Send + 'static>(
    name: &'static str,
    body: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<JoinHandle<Option<T>>> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(
            move || match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
                Ok(value) => Some(value),
                Err(panic) => {
                    let message = panic
                        .downcast_ref::<&str>()
                        .map(|message| (*message).to_owned())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_default();
                    tracing::error!(
                        thread = name,
                        condition = "host_executor_thread_panicked",
                        %message,
                        "host executor thread panicked"
                    );
                    None
                }
            },
        )
}

/// Read every `period` until `apply` reports the publication gone. `read`
/// builds each request on this thread, with the context its answer needs,
/// and the request runs on `io` under `bound`. A request still unanswered
/// at `bound` failed in transit: `apply` gets its context with
/// `Failure::Network`, as for any other read control never answered.
/// The thread ends only through `apply` or a panic; its owner treats any
/// other end as a failure.
pub(super) fn spawn_reads<C, T, F>(
    io: Arc<tokio::runtime::Runtime>,
    bound: Duration,
    period: Duration,
    mut read: impl FnMut() -> Result<(C, F), Failure> + Send + 'static,
    mut apply: impl FnMut(Result<(C, Result<T, Failure>), Failure>) -> bool + Send + 'static,
) -> std::io::Result<JoinHandle<Option<()>>>
where
    F: Future<Output = Result<T, Failure>>,
{
    spawn("host-endpoint-reads", move || loop {
        let next = std::time::Instant::now() + period;
        let result = read().map(|(context, request)| (context, bounded(&io, bound, request)));
        if !apply(result) {
            return;
        }
        std::thread::sleep(next.saturating_duration_since(std::time::Instant::now()));
    })
}

/// A polling thread: its name, period and the conditions it reports.
pub(super) struct Poller {
    name: &'static str,
    period: Duration,
    /// A pause between polls longer than this is reported.
    gap: Duration,
    gap_condition: &'static str,
    restarted_condition: &'static str,
    unavailable_condition: &'static str,
}

/// Project DNS, polled every 20 ms.
pub(super) const DNS: Poller = Poller {
    name: "host-project-dns",
    period: Duration::from_millis(20),
    gap: Duration::from_millis(500),
    gap_condition: "host_executor_dns_poll_gap",
    restarted_condition: "host_executor_dns_thread_restarted",
    unavailable_condition: "host_executor_dns_thread_unavailable",
};

/// The mesh's installed project prefixes, re-read every 250 ms on a routed
/// host, beside DNS so a slow read never delays a lookup.
pub(super) const MESH_PREFIXES: Poller = Poller {
    name: "host-mesh-prefixes",
    period: Duration::from_millis(250),
    gap: Duration::from_millis(1000),
    gap_condition: "host_executor_mesh_prefix_poll_gap",
    restarted_condition: "host_executor_mesh_prefix_thread_restarted",
    unavailable_condition: "host_executor_mesh_prefix_thread_unavailable",
};

/// How long a read of the mesh prefixes may be used: four periods, so a
/// stalled or ended refresh thread stops remote answers within a second.
pub(super) const MESH_PREFIX_FRESHNESS: Duration = Duration::from_secs(1);

const RESTART: Duration = Duration::from_secs(1);

/// A poll repeated on a thread of its own. A thread that ends while the
/// executor runs is reported at error level and restarted at most once a
/// second: it keeps no state of its own. Dropping this stops the thread.
pub(super) struct Polling {
    poller: &'static Poller,
    poll: Arc<dyn Fn() + Send + Sync>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Option<()>>>,
    started: std::time::Instant,
}

impl Polling {
    pub(super) fn start(
        poller: &'static Poller,
        poll: impl Fn() + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let mut polling = Self {
            poller,
            poll: Arc::new(poll),
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            started: std::time::Instant::now(),
        };
        polling.launch()?;
        Ok(polling)
    }

    fn launch(&mut self) -> std::io::Result<()> {
        let (poller, poll, stop) = (self.poller, self.poll.clone(), self.stop.clone());
        self.started = std::time::Instant::now();
        self.thread = Some(spawn(poller.name, move || {
            let mut polled = std::time::Instant::now();
            while !stop.load(Ordering::Acquire) {
                let gap = polled.elapsed();
                if gap > poller.gap {
                    tracing::warn!(
                        thread = poller.name,
                        condition = poller.gap_condition,
                        gap_ms = gap.as_millis() as u64,
                        "executor thread was not polled"
                    );
                }
                polled = std::time::Instant::now();
                poll();
                std::thread::sleep(poller.period);
            }
        })?);
        Ok(())
    }

    /// Restart the thread if it has ended. Returns whether it did.
    pub(super) fn check(&mut self) -> bool {
        if !self.thread.as_ref().is_some_and(JoinHandle::is_finished)
            || self.started.elapsed() < RESTART
        {
            return false;
        }
        let _ = self.thread.take().map(JoinHandle::join);
        tracing::error!(
            thread = self.poller.name,
            condition = self.poller.restarted_condition,
            "executor thread ended; restarting it"
        );
        if let Err(error) = self.launch() {
            tracing::error!(
                thread = self.poller.name,
                condition = self.poller.unavailable_condition,
                %error,
                "executor thread could not restart"
            );
        }
        true
    }
}

impl Drop for Polling {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A value a polling thread keeps current. Readers see it only while its
/// last refresh is recent, so a stalled or ended thread fails closed.
pub(super) struct Fresh<T> {
    within: Duration,
    value: std::sync::Mutex<Option<(std::time::Instant, T)>>,
}

impl<T> Fresh<T> {
    pub(super) fn new(within: Duration) -> Self {
        Self {
            within,
            value: std::sync::Mutex::new(None),
        }
    }

    fn set(&self, at: std::time::Instant, value: T) {
        if let Ok(mut held) = self.value.lock() {
            *held = Some((at, value));
        }
    }

    /// Run `read` on the value if it was refreshed within the window
    /// before `now`, and on `None` otherwise.
    pub(super) fn read<R>(&self, now: std::time::Instant, read: impl FnOnce(Option<&T>) -> R) -> R {
        let held = self.value.lock().ok();
        read(held.as_ref().and_then(|held| {
            held.as_ref()
                .filter(|(at, _)| now.saturating_duration_since(*at) < self.within)
                .map(|(_, value)| value)
        }))
    }
}

/// Keep `target` current from `read` on its own polling thread.
pub(super) fn refreshing<T: Send + 'static>(
    poller: &'static Poller,
    target: Arc<Fresh<T>>,
    read: impl Fn() -> T + Send + Sync + 'static,
) -> std::io::Result<Polling> {
    Polling::start(poller, move || {
        // Stamped before the read, so the value never looks newer than it is.
        let at = std::time::Instant::now();
        target.set(at, read());
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    fn outside_runtime() {
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "executor threads have no ambient runtime"
        );
    }

    /// The worker's endpoint-read thread, started as the worker starts it:
    /// a plain OS thread and the shared runtime built by `io_runtime`. Each
    /// read sleeps on the runtime's timer under the read bound, so a timer
    /// or timeout built outside the runtime panics the thread and the read
    /// never completes. A read past its bound is a network failure that
    /// keeps its context, so its owner can record it as failed in transit.
    #[test]
    fn endpoint_reads_complete_on_a_plain_thread_under_their_bound() {
        outside_runtime();
        let io = Arc::new(io_runtime().unwrap());
        let (sent, results) = mpsc::channel();
        let mut reads = 0;
        let thread = spawn_reads(
            io.clone(),
            endpoints::READ_BOUND,
            Duration::from_millis(10),
            move || {
                outside_runtime();
                reads += 1;
                let read = reads;
                Ok(((), async move {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    Ok(read)
                }))
            },
            move |result: Result<((), Result<u32, Failure>), Failure>| {
                sent.send(result.ok().and_then(|(_, read)| read.ok()))
                    .unwrap();
                false
            },
        )
        .unwrap();
        assert_eq!(
            results.recv_timeout(Duration::from_secs(10)).unwrap(),
            Some(1)
        );
        assert_eq!(thread.join().unwrap(), Some(()), "the read thread panicked");

        let (sent, results) = mpsc::channel();
        let thread = spawn_reads(
            io,
            Duration::from_millis(50),
            Duration::from_millis(10),
            || Ok((7_u8, std::future::pending::<Result<(), Failure>>())),
            move |result| {
                sent.send(matches!(result, Ok((7, Err(Failure::Network)))))
                    .unwrap();
                false
            },
        )
        .unwrap();
        assert!(results.recv_timeout(Duration::from_secs(10)).unwrap());
        assert_eq!(thread.join().unwrap(), Some(()));
    }

    /// A read thread that panics yields `None` to its owner, which fails
    /// the execution instead of resolving on stale evidence.
    #[test]
    fn a_panicking_read_thread_is_reported_to_its_owner() {
        let io = Arc::new(io_runtime().unwrap());
        let thread = spawn_reads(
            io,
            endpoints::READ_BOUND,
            Duration::from_millis(10),
            || -> Result<((), std::future::Ready<Result<(), Failure>>), Failure> {
                panic!("read failed")
            },
            |_| true,
        )
        .unwrap();
        assert_eq!(thread.join().unwrap(), None);
    }

    /// The mesh-prefix thread keeps re-reading on its period, and readers
    /// stop seeing its value once refreshes stop.
    #[test]
    fn refreshing_repeats_on_its_period_and_goes_stale_when_stopped() {
        let within = MESH_PREFIX_FRESHNESS;
        // One late refresh must not make the value stale.
        assert!(MESH_PREFIXES.period * 4 <= within);
        let target = Arc::new(Fresh::new(within));
        assert_eq!(
            target.read(std::time::Instant::now(), |value| value.copied()),
            None
        );
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let started = std::time::Instant::now();
        let polling = refreshing(&MESH_PREFIXES, target.clone(), move || {
            outside_runtime();
            counted.fetch_add(1, Ordering::AcqRel) + 1
        })
        .unwrap();
        let deadline = started + Duration::from_secs(10);
        loop {
            let seen = target.read(std::time::Instant::now(), |value| value.copied());
            if seen.is_some_and(|seen| seen >= 3) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "refresh stopped at {seen:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // The third read follows two full periods.
        assert!(started.elapsed() >= MESH_PREFIXES.period * 2);
        drop(polling);
        let stopped = reads.load(Ordering::Acquire);
        let now = std::time::Instant::now();
        assert_eq!(target.read(now, |value| value.copied()), Some(stopped));
        assert_eq!(target.read(now + within, |value| value.copied()), None);
    }

    /// A read that panics never publishes a value.
    #[test]
    fn a_failing_refresh_leaves_no_value() {
        let target = Arc::new(Fresh::<u32>::new(Duration::from_secs(1)));
        let polling = refreshing(&MESH_PREFIXES, target.clone(), || panic!("read failed")).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !polling.thread.as_ref().is_some_and(JoinHandle::is_finished) {
            assert!(std::time::Instant::now() < deadline, "the read did not run");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            target.read(std::time::Instant::now(), |value| value.copied()),
            None
        );
    }

    /// The DNS thread polls on a plain thread and comes back, once a
    /// second at most, after a poll panics.
    #[test]
    fn dns_polling_runs_on_a_plain_thread_and_restarts_after_a_panic() {
        let polls = Arc::new(AtomicUsize::new(0));
        let counted = polls.clone();
        let mut dns = Polling::start(&DNS, move || {
            outside_runtime();
            if counted.fetch_add(1, Ordering::AcqRel) == 2 {
                panic!("poll failed");
            }
        })
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut restarted = false;
        while polls.load(Ordering::Acquire) < 6 {
            assert!(std::time::Instant::now() < deadline, "DNS polling stalled");
            restarted |= dns.check();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(restarted, "the thread was not restarted");
        drop(dns);
        let stopped = polls.load(Ordering::Acquire);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(polls.load(Ordering::Acquire), stopped, "drop stops polling");
    }
}
