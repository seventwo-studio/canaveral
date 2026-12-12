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
/// builds each request on this thread and it runs on `io` under `bound`.
/// The thread ends only through `apply` or a panic; its owner treats any
/// other end as a failure.
pub(super) fn spawn_reads<T, F>(
    io: Arc<tokio::runtime::Runtime>,
    bound: Duration,
    period: Duration,
    mut read: impl FnMut() -> Result<F, Failure> + Send + 'static,
    mut apply: impl FnMut(Result<T, Failure>) -> bool + Send + 'static,
) -> std::io::Result<JoinHandle<Option<()>>>
where
    F: Future<Output = Result<T, Failure>>,
{
    spawn("host-endpoint-reads", move || {
        let mut next = std::time::Instant::now();
        loop {
            let result = read().and_then(|request| bounded(&io, bound, request));
            if !apply(result) {
                return;
            }
            next += period;
            let now = std::time::Instant::now();
            if next < now {
                next = now;
            }
            std::thread::sleep(next - now);
        }
    })
}

const DNS_THREAD: &str = "host-project-dns";
const DNS_PERIOD: Duration = Duration::from_millis(20);
const DNS_RESTART: Duration = Duration::from_secs(1);

/// Project DNS polled every 20 ms on a thread of its own. A thread that
/// ends while the executor runs is reported at error level and restarted at
/// most once a second: it keeps no state, and every execution's DNS
/// depends on it. Dropping this stops the thread.
pub(super) struct DnsPolling {
    poll: Arc<dyn Fn() + Send + Sync>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Option<()>>>,
    started: std::time::Instant,
}

impl DnsPolling {
    pub(super) fn start(poll: impl Fn() + Send + Sync + 'static) -> std::io::Result<Self> {
        let mut polling = Self {
            poll: Arc::new(poll),
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            started: std::time::Instant::now(),
        };
        polling.launch()?;
        Ok(polling)
    }

    fn launch(&mut self) -> std::io::Result<()> {
        let (poll, stop) = (self.poll.clone(), self.stop.clone());
        self.started = std::time::Instant::now();
        self.thread = Some(spawn(DNS_THREAD, move || {
            let mut polled = std::time::Instant::now();
            while !stop.load(Ordering::Acquire) {
                let gap = polled.elapsed();
                if gap > Duration::from_millis(500) {
                    tracing::warn!(
                        thread = DNS_THREAD,
                        condition = "host_executor_dns_poll_gap",
                        gap_ms = gap.as_millis() as u64,
                        "project DNS was not polled"
                    );
                }
                polled = std::time::Instant::now();
                poll();
                std::thread::sleep(DNS_PERIOD);
            }
        })?);
        Ok(())
    }

    /// Restart the thread if it has ended. Returns whether it did.
    pub(super) fn check(&mut self) -> bool {
        if !self.thread.as_ref().is_some_and(JoinHandle::is_finished)
            || self.started.elapsed() < DNS_RESTART
        {
            return false;
        }
        let _ = self.thread.take().map(JoinHandle::join);
        tracing::error!(
            thread = DNS_THREAD,
            condition = "host_executor_dns_thread_restarted",
            "project DNS thread ended; restarting it"
        );
        if let Err(error) = self.launch() {
            tracing::error!(
                thread = DNS_THREAD,
                condition = "host_executor_dns_thread_unavailable",
                %error,
                "project DNS thread could not restart"
            );
        }
        true
    }
}

impl Drop for DnsPolling {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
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
    /// never completes. A read past its bound is a network failure.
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
                Ok(async move {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    Ok(read)
                })
            },
            move |result: Result<u32, Failure>| {
                sent.send(result.ok()).unwrap();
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
            || Ok(std::future::pending::<Result<(), Failure>>()),
            move |result| {
                sent.send(matches!(result, Err(Failure::Network))).unwrap();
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
            || -> Result<std::future::Ready<Result<(), Failure>>, Failure> {
                panic!("read failed")
            },
            |_| true,
        )
        .unwrap();
        assert_eq!(thread.join().unwrap(), None);
    }

    /// The DNS thread polls on a plain thread and comes back, once a
    /// second at most, after a poll panics.
    #[test]
    fn dns_polling_runs_on_a_plain_thread_and_restarts_after_a_panic() {
        let polls = Arc::new(AtomicUsize::new(0));
        let counted = polls.clone();
        let mut dns = DnsPolling::start(move || {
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
