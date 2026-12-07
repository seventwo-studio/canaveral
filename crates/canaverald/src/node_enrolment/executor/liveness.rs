//! Portable decisions for the loop that supervises one running execution.
use super::*;

/// The old attachment deadline must still cover a renewal's preflight and
/// dispatch window. This matches the project network's own renewal margin.
pub(super) const DEADLINE_RETRY_MARGIN_NS: u64 = 4_000_000_000;
/// How long a `Started` receipt outlives the sample that wrote it.
pub(super) const RECEIPT_NS: u64 = 3_000_000_000;

/// What the loop does after the attachment deadline was not replaced.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DeadlineRenewal {
    /// Keep the installed deadline and try again on the next iteration.
    Retry,
    /// End the execution.
    Lost,
    /// This execution's own assignment is in the local fence floor: end it
    /// as fenced, whatever the refusal says.
    Fenced,
}

/// Fencing one execution holds the shared project controller until that
/// execution's own cleanup fences its endpoint. Another execution's renewal
/// then sees `Held` or `Stale`. That is transient while its installed
/// deadline still covers the renewal margin; anything else ends it. `Held`
/// cannot tell another execution's fence from this one's, so the local fence
/// floor is checked first.
pub(super) fn after_unconfirmed_renewal(
    fenced_here: bool,
    transient: bool,
    cutoff: Instant,
    now: Instant,
) -> DeadlineRenewal {
    if fenced_here {
        DeadlineRenewal::Fenced
    } else if transient && cutoff.0.saturating_sub(now.0) >= DEADLINE_RETRY_MARGIN_NS {
        DeadlineRenewal::Retry
    } else {
        DeadlineRenewal::Lost
    }
}

/// Whether this execution's assignment is fenced. The local floor is
/// consulted first, so a failed refresh from control never hides a fence
/// already recorded here; `refresh` returns whether the refreshed floor
/// contains it, or `None` when it could not be refreshed.
pub(super) fn assignment_fenced(local: bool, refresh: impl FnOnce() -> Option<bool>) -> bool {
    local || refresh() == Some(true)
}

/// The validity of a `Started` receipt written at `now`, right before a call
/// that can block for `blocking`. It counts from `observed_at`, the last tick
/// that saw the task running, not from `now`, so waiting for the runtime or
/// chaining several calls never asserts `Started` for a task nobody looked
/// at. It never extends past the lease or the attachment cutoff, and `None`
/// means nothing covers `now` any more.
pub(super) fn started_until(
    observed_at: Instant,
    now: Instant,
    lease_due: Instant,
    cutoff: Instant,
    blocking: Duration,
) -> Option<Instant> {
    let blocking = u64::try_from(blocking.as_nanos()).unwrap_or(u64::MAX);
    let until = lease_due.min(cutoff).min(Instant(
        observed_at
            .0
            .saturating_add(RECEIPT_NS)
            .saturating_add(blocking),
    ));
    (now < until).then_some(until)
}

/// When the tick that saw the task running observed it: the supervisor's
/// observation time, never later than a clock sample taken before the tick.
pub(super) fn observation_anchor(reported: Option<Instant>, sampled_before: Instant) -> Instant {
    reported.map_or(sampled_before, |reported| reported.min(sampled_before))
}

/// What one supervisor tick says about a running execution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TickVerdict {
    /// The lease is armed and current until this due time and the task runs.
    Running(Instant),
    /// The lease is missing, recorded as expired or past due.
    LeaseExpired,
    /// The task stopped under a current lease, such as a natural exit. This
    /// is not a loss of authority; cleanup decides the result.
    TaskNotRunning,
}

/// Names the tick's outcome. A lease that is missing, that the supervisor
/// recorded as expired for this execution, or whose due time is not after a
/// clock sample taken before the tick, expired. Only a current lease lets a
/// stopped task count as stopped rather than expired.
pub(super) fn after_tick(
    armed_due: Option<Instant>,
    recorded_expired: bool,
    running: bool,
    sampled_before: Instant,
) -> TickVerdict {
    match armed_due {
        None => TickVerdict::LeaseExpired,
        Some(due) if recorded_expired || due <= sampled_before => TickVerdict::LeaseExpired,
        Some(_) if !running => TickVerdict::TaskNotRunning,
        Some(due) => TickVerdict::Running(due),
    }
}

/// Logged when a task stops under a current lease. It is not an authority
/// loss and is never recorded in the receipt.
pub(super) const TASK_NOT_RUNNING: &str = "host_executor_task_not_running";

/// Why a running execution lost its authority to keep running.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AuthorityLoss {
    /// The supervisor lease is missing, recorded as expired or past due.
    LeaseExpired,
    /// The installed network attachment deadline passed.
    AttachmentCutoff,
    /// The attachment deadline could not be replaced in time.
    AttachmentRenewalUnconfirmed,
    /// Control committed a fence for this execution.
    AssignmentFenced,
    /// The boot clock can no longer be sampled.
    ClockUnavailable,
}

impl AuthorityLoss {
    pub(super) fn condition(self) -> &'static str {
        match self {
            Self::LeaseExpired => "host_executor_lease_expired",
            Self::AttachmentCutoff => "host_executor_attachment_cutoff_reached",
            Self::AttachmentRenewalUnconfirmed => "host_executor_attachment_renewal_unconfirmed",
            Self::AssignmentFenced => "host_executor_assignment_fenced",
            Self::ClockUnavailable => "host_executor_boot_clock_unavailable",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: u64 = 1_000_000_000;

    #[test]
    fn an_own_fence_ends_the_execution_as_fenced_before_any_retry() {
        let cutoff = Instant(20 * SEC);
        for transient in [true, false] {
            for now in [Instant(10 * SEC), Instant(25 * SEC)] {
                assert_eq!(
                    after_unconfirmed_renewal(true, transient, cutoff, now),
                    DeadlineRenewal::Fenced
                );
            }
        }
        let mut refreshed = false;
        assert!(assignment_fenced(true, || {
            refreshed = true;
            None
        }));
        assert!(!refreshed, "a local fence needs no refresh");
        assert!(assignment_fenced(false, || Some(true)));
        assert!(!assignment_fenced(false, || Some(false)));
        assert!(!assignment_fenced(false, || None));
    }

    #[test]
    fn held_or_stale_renewal_retries_only_while_the_installed_margin_remains() {
        let cutoff = Instant(20 * SEC);
        for (transient, now, expected) in [
            (true, Instant(10 * SEC), DeadlineRenewal::Retry),
            (true, Instant(16 * SEC), DeadlineRenewal::Retry),
            (true, Instant(16 * SEC + 1), DeadlineRenewal::Lost),
            (true, Instant(25 * SEC), DeadlineRenewal::Lost),
            (false, Instant(10 * SEC), DeadlineRenewal::Lost),
        ] {
            assert_eq!(
                after_unconfirmed_renewal(false, transient, cutoff, now),
                expected,
                "transient {transient} at {now:?}"
            );
        }
    }

    #[test]
    fn condition_names_are_pinned() {
        for (loss, name) in [
            (AuthorityLoss::LeaseExpired, "host_executor_lease_expired"),
            (
                AuthorityLoss::AttachmentCutoff,
                "host_executor_attachment_cutoff_reached",
            ),
            (
                AuthorityLoss::AttachmentRenewalUnconfirmed,
                "host_executor_attachment_renewal_unconfirmed",
            ),
            (
                AuthorityLoss::AssignmentFenced,
                "host_executor_assignment_fenced",
            ),
            (
                AuthorityLoss::ClockUnavailable,
                "host_executor_boot_clock_unavailable",
            ),
        ] {
            assert_eq!(loss.condition(), name);
        }
        assert_eq!(TASK_NOT_RUNNING, "host_executor_task_not_running");
    }

    /// Every executor condition the runbook names exists as that exact
    /// literal in the executor's sources, so renaming one in code alone fails.
    #[test]
    fn documented_condition_names_exist_in_the_executor() {
        let runbook = include_str!("../../../../../docs/core/containers.md");
        let sources = [
            include_str!("../executor.rs"),
            include_str!("worker.rs"),
            include_str!("liveness.rs"),
            include_str!("recovery.rs"),
            include_str!("../host_executor_native.rs"),
            include_str!("../member.rs"),
        ];
        // Only production code counts, not the literals these tests pin.
        let sources = sources.map(|source| source.split("mod tests {").next().unwrap());
        let mut names = std::collections::BTreeSet::new();
        let mut rest = runbook;
        while let Some(start) = rest.find("host_executor_") {
            let tail = &rest[start..];
            let end = tail
                .find(|c: char| !(c.is_ascii_lowercase() || c == '_'))
                .unwrap_or(tail.len());
            names.insert(&tail[..end]);
            rest = &tail[end..];
        }
        assert!(names.len() >= 20, "{names:?}");
        for name in names {
            let literal = format!("\"{name}\"");
            assert!(
                sources.iter().any(|source| source.contains(&literal)),
                "{name} is documented but not used"
            );
        }
    }

    #[test]
    fn a_stopped_task_under_a_current_lease_is_not_a_lease_expiry() {
        let before = Instant(10 * SEC);
        let current = Some(Instant(20 * SEC));
        assert_eq!(
            after_tick(current, false, true, before),
            TickVerdict::Running(Instant(20 * SEC))
        );
        assert_eq!(
            after_tick(current, false, false, before),
            TickVerdict::TaskNotRunning
        );
        for running in [true, false] {
            assert_eq!(
                after_tick(None, false, running, before),
                TickVerdict::LeaseExpired
            );
            assert_eq!(
                after_tick(current, true, running, before),
                TickVerdict::LeaseExpired
            );
            assert_eq!(
                after_tick(Some(before), false, running, before),
                TickVerdict::LeaseExpired
            );
        }
    }

    #[test]
    fn started_receipt_covers_blocking_calls_but_never_the_lease_or_cutoff() {
        let now = Instant(10 * SEC);
        let far = Instant(100 * SEC);
        let blocking = Duration::from_secs(8);
        assert_eq!(
            started_until(now, now, far, far, Duration::ZERO),
            Some(Instant(13 * SEC))
        );
        assert_eq!(
            started_until(now, now, far, far, blocking),
            Some(Instant(21 * SEC))
        );
        assert_eq!(
            started_until(now, now, Instant(15 * SEC), far, blocking),
            Some(Instant(15 * SEC))
        );
        assert_eq!(
            started_until(now, now, far, Instant(12 * SEC), blocking),
            Some(Instant(12 * SEC))
        );
        assert_eq!(started_until(now, now, now, far, blocking), None);
        assert_eq!(started_until(now, now, far, Instant(SEC), blocking), None);
    }

    #[test]
    fn started_receipt_counts_from_the_last_observation_not_the_write() {
        let observed = Instant(10 * SEC);
        let far = Instant(100 * SEC);
        // Waiting for the runtime lock passes no extension: the receipt
        // lapses three seconds after the last tick, however often it is
        // rewritten.
        for now in [10 * SEC, 11 * SEC, 12 * SEC + SEC / 2] {
            assert_eq!(
                started_until(observed, Instant(now), far, far, Duration::ZERO),
                Some(Instant(13 * SEC))
            );
        }
        assert_eq!(
            started_until(observed, Instant(13 * SEC), far, far, Duration::ZERO),
            None
        );
        assert_eq!(
            started_until(observed, Instant(40 * SEC), far, far, Duration::ZERO),
            None
        );
        // Chained calls each count from the same observation.
        let read = Duration::from_secs(2);
        let heartbeat = Duration::from_secs(5);
        assert_eq!(
            started_until(observed, Instant(14 * SEC), far, far, read),
            Some(Instant(15 * SEC))
        );
        assert_eq!(
            started_until(observed, Instant(17 * SEC), far, far, heartbeat),
            Some(Instant(18 * SEC))
        );
        assert_eq!(
            started_until(observed, Instant(18 * SEC), far, far, heartbeat),
            None
        );
    }

    #[test]
    fn observation_anchor_never_follows_the_tick() {
        let before = Instant(10 * SEC);
        assert_eq!(
            observation_anchor(Some(Instant(8 * SEC)), before),
            Instant(8 * SEC)
        );
        assert_eq!(observation_anchor(Some(Instant(12 * SEC)), before), before);
        assert_eq!(observation_anchor(None, before), before);
    }
}
