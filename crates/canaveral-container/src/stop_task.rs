use crate::Error;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Task {
    Gone,
    Exited,
    Running,
    Created,
    Going,
}

impl Task {
    fn terminal(self) -> Option<Self> {
        matches!(self, Self::Gone | Self::Exited).then_some(self)
    }
}

async fn wait_for<T>(
    mut observe: impl AsyncFnMut() -> Result<Option<T>, Error>,
    budget: Duration,
) -> Option<T> {
    tokio::time::timeout(budget, async {
        let mut poll = tokio::time::interval(Duration::from_millis(25));
        loop {
            poll.tick().await;
            if let Ok(Some(value)) = observe().await {
                return value;
            }
        }
    })
    .await
    .ok()
}

/// Requests can race shim teardown. Only fresh task and cgroup inventory
/// completes stop, independently of signal and delete replies.
pub(crate) async fn stop(
    mut inspect: impl AsyncFnMut() -> Result<Task, Error>,
    mut signal: impl AsyncFnMut(u32, bool),
    mut delete: impl AsyncFnMut(),
    empty: impl Fn() -> Result<bool, Error>,
) -> Result<(), Error> {
    let mut terminal = None;
    for (number, all, seconds) in [(15, false, 2), (9, true, 5)] {
        match inspect().await? {
            state @ (Task::Gone | Task::Exited) => {
                terminal = Some(state);
                break;
            }
            Task::Running => signal(number, all).await,
            Task::Created if all => signal(number, all).await,
            Task::Created => continue,
            Task::Going => {}
        }
        terminal = wait_for(
            async || Ok(inspect().await?.terminal()),
            Duration::from_secs(seconds),
        )
        .await;
        if terminal.is_some() {
            break;
        }
    }
    match terminal {
        Some(Task::Exited) => delete().await,
        Some(Task::Gone) => {}
        _ => return Err(Error::EngineUnavailable),
    }
    if wait_for(
        async || Ok((inspect().await? == Task::Gone && empty()?).then_some(())),
        Duration::from_secs(2),
    )
    .await
    .is_some()
    {
        Ok(())
    } else {
        Err(Error::EngineUnavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::VecDeque};

    #[tokio::test(start_paused = true)]
    async fn fenced_task_can_disappear_while_its_shim_is_exiting() {
        let events = RefCell::new(VecDeque::from([
            Ok(Task::Going), // Get still names the former PID, but the cgroup is empty.
            Err(Error::EngineUnavailable), // The shim disconnects.
            Ok(Task::Gone),  // Fresh Get confirms absence.
            Ok(Task::Gone),
        ]));
        stop(
            async || events.borrow_mut().pop_front().unwrap_or(Ok(Task::Gone)),
            async |_, _| panic!("must not signal the former PID"),
            async || panic!("must not delete an absent task"),
            || Ok(true),
        )
        .await
        .unwrap();

        // A task can disappear after Get reported its terminal record and
        // before Delete gets a reply. Only the final inventory proves stop.
        let events = RefCell::new(VecDeque::from([
            Ok(Task::Exited),
            Err(Error::EngineUnavailable),
            Ok(Task::Gone),
        ]));
        let deleted = std::cell::Cell::new(false);
        stop(
            async || events.borrow_mut().pop_front().unwrap_or(Ok(Task::Gone)),
            async |_, _| panic!("must not signal an exited task"),
            async || deleted.set(true),
            || Ok(true),
        )
        .await
        .unwrap();
        assert!(deleted.get());
    }

    #[tokio::test(start_paused = true)]
    async fn stop_signals_only_tasks_that_are_still_owned() {
        for (initial, signal) in [(Task::Created, (9, true)), (Task::Running, (15, false))] {
            let task = std::cell::Cell::new(initial);
            stop(
                async || Ok(task.get()),
                async |number, all| {
                    assert_eq!((number, all), signal);
                    task.set(Task::Exited);
                },
                async || task.set(Task::Gone),
                || Ok(true),
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stop_needs_task_absence_and_an_empty_cgroup() {
        assert!(stop(
            async || Ok(Task::Going),
            async |_, _| panic!("must not signal an unconfirmed task"),
            async || panic!("must not delete an unconfirmed task"),
            || Ok(true),
        )
        .await
        .is_err());
        assert!(stop(
            async || Ok(Task::Gone),
            async |_, _| {},
            async || {},
            || Ok(false)
        )
        .await
        .is_err());
    }
}
