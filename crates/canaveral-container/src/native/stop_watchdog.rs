use super::cgroup;
use crate::{Error, Execution};
use rustix::time::{clock_gettime, ClockId};
use std::{
    fs::File,
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};
use uuid::Uuid;

const RECHECK: Duration = Duration::from_millis(25);

/// A generation-bound cgroup fence with its own deadline worker. Use from a
/// dedicated supervisor process outside the controller's service lifetime.
pub struct StopWatchdog {
    shared: Arc<Shared>,
    worker: Option<std::thread::JoinHandle<()>>,
}

struct Shared {
    group: File,
    root: Uuid,
    execution: Execution,
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    deadline: u64,
    fenced: bool,
    shutdown: bool,
}

fn now() -> Option<u64> {
    let value = clock_gettime(ClockId::Boottime);
    u64::try_from(value.tv_sec)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(u64::try_from(value.tv_nsec).ok()?)
}

impl StopWatchdog {
    pub(super) fn arm(
        group: File,
        root: Uuid,
        execution: Execution,
        deadline: u64,
    ) -> Result<Self, Error> {
        // Check the kernel interfaces and initial ownership before any
        // start can consume the guard.
        if !cgroup::empty(&group)?
            || cgroup::read(&group, "cgroup.freeze")?.trim() != "0"
            || now().is_none_or(|now| now >= deadline)
        {
            return Err(Error::NoEffect);
        }
        cgroup::write(&group, "cgroup.kill", "1")?;
        let shared = Arc::new(Shared {
            group,
            root,
            execution,
            state: Mutex::new(State {
                deadline,
                fenced: false,
                shutdown: false,
            }),
            changed: Condvar::new(),
        });
        let local = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name("container-stop".into())
            .spawn(move || local.watch())?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// Install a new certified boot-clock cutoff while the old cutoff is live.
    pub fn renew(&self, deadline: u64) -> Result<(), Error> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| Error::EngineUnavailable)?;
        if state.fenced || now().is_none_or(|now| now >= state.deadline || now >= deadline) {
            state.fenced = true;
            self.shared.changed.notify_one();
            return Err(Error::NoEffect);
        }
        state.deadline = deadline;
        self.shared.changed.notify_one();
        Ok(())
    }

    /// Irreversibly close the release gate and request forced containment.
    pub fn fence(&self) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.fenced = true;
        self.shared.changed.notify_one();
    }

    /// Fence this exact replica and remember which member cgroups were
    /// already empty before the kill. The watchdog may have fenced first.
    pub fn fence_with_exit_cutoff(&self) -> cgroup::ExitCutoffs {
        let mut cutoffs = cgroup::ExitCutoffs::default();
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !state.fenced && now().is_some_and(|now| now < state.deadline) {
            let (_, live) = cgroup::contain_with_exit_cutoff(&self.shared.group);
            cutoffs.record(
                cgroup::Cgroups::replica(self.shared.root, self.shared.execution),
                live,
            );
        }
        state.fenced = true;
        self.shared.changed.notify_one();
        cutoffs
    }

    /// Kernel evidence only. The caller also waits for pending engine calls
    /// and reconciles task inventory before it may report a definitive stop.
    pub fn frozen_and_empty(&self) -> Result<bool, Error> {
        self.shared.frozen_and_empty()
    }

    pub(super) fn release_group(&self, root: Uuid, execution: Execution) -> Result<&File, Error> {
        let state = self
            .shared
            .state
            .lock()
            .map_err(|_| Error::EngineUnavailable)?;
        if self.shared.root != root
            || self.shared.execution != execution
            || state.fenced
            || now().is_none_or(|now| now >= state.deadline)
        {
            return Err(Error::NoEffect);
        }
        Ok(&self.shared.group)
    }
}

impl Drop for StopWatchdog {
    fn drop(&mut self) {
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.fenced = true;
            state.shutdown = true;
            self.shared.changed.notify_one();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Shared {
    fn frozen_and_empty(&self) -> Result<bool, Error> {
        cgroup::frozen_and_empty(&self.group)
    }

    fn watch(&self) {
        loop {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if now().is_none_or(|now| now >= state.deadline) {
                state.fenced = true;
            }
            if state.fenced {
                let shutdown = state.shutdown;
                drop(state);
                // Freeze is sticky for late tasks. Kill independently of
                // containerd and recheck while this handle owns the group.
                if !matches!(self.frozen_and_empty(), Ok(true)) {
                    let _ = cgroup::write(&self.group, "cgroup.freeze", "1");
                    let _ = cgroup::write(&self.group, "cgroup.kill", "1");
                }
                if shutdown {
                    return;
                }
                state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            }
            let _ = self.changed.wait_timeout(state, RECHECK);
        }
    }
}
