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
}

/// Fencing one execution holds the shared project controller until that
/// execution's own cleanup fences its endpoint. Another execution's renewal
/// then sees `Held` or `Stale`. That is transient while its installed
/// deadline still covers the renewal margin; anything else ends it.
pub(super) fn after_unconfirmed_renewal(
    transient: bool,
    cutoff: Instant,
    now: Instant,
) -> DeadlineRenewal {
    if transient && cutoff.0.saturating_sub(now.0) >= DEADLINE_RETRY_MARGIN_NS {
        DeadlineRenewal::Retry
    } else {
        DeadlineRenewal::Lost
    }
}

/// The validity of a `Started` receipt written right before a call that can
/// block for `blocking`. It never extends past the lease or the attachment
/// cutoff, and `None` means neither covers `now` any more.
pub(super) fn started_until(
    now: Instant,
    lease_due: Instant,
    cutoff: Instant,
    blocking: Duration,
) -> Option<Instant> {
    let blocking = u64::try_from(blocking.as_nanos()).unwrap_or(u64::MAX);
    let until = lease_due.min(cutoff).min(Instant(
        now.0.saturating_add(RECEIPT_NS).saturating_add(blocking),
    ));
    (now < until).then_some(until)
}

/// Why a running execution lost its authority to keep running.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AuthorityLoss {
    /// The supervisor confirmed expiry of this execution's lease.
    LeaseExpired,
    /// The supervisor lost running evidence without confirming lease expiry.
    TaskNotRunning,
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
            Self::TaskNotRunning => "host_executor_task_not_running",
            Self::AttachmentCutoff => "host_executor_attachment_cutoff_reached",
            Self::AttachmentRenewalUnconfirmed => "host_executor_attachment_renewal_unconfirmed",
            Self::AssignmentFenced => "host_executor_assignment_fenced",
            Self::ClockUnavailable => "host_executor_boot_clock_unavailable",
        }
    }
}

/// Classify why the loop ended after an observation that cannot continue
/// running. Positive natural-exit evidence survives a later supervisor stop.
pub(super) fn observation_loss(expired: bool, natural_exit: bool) -> Option<AuthorityLoss> {
    if natural_exit {
        None
    } else if expired {
        Some(AuthorityLoss::LeaseExpired)
    } else {
        Some(AuthorityLoss::TaskNotRunning)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: u64 = 1_000_000_000;

    #[test]
    fn natural_exit_during_renewal_is_not_authority_loss() {
        assert_eq!(observation_loss(false, true), None);
        assert_eq!(observation_loss(true, true), None);
        assert_eq!(
            observation_loss(false, false),
            Some(AuthorityLoss::TaskNotRunning)
        );
        assert_eq!(
            observation_loss(true, false),
            Some(AuthorityLoss::LeaseExpired)
        );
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
                after_unconfirmed_renewal(transient, cutoff, now),
                expected,
                "transient {transient} at {now:?}"
            );
        }
    }

    #[test]
    fn started_receipt_covers_blocking_calls_but_never_the_lease_or_cutoff() {
        let now = Instant(10 * SEC);
        let far = Instant(100 * SEC);
        let blocking = Duration::from_secs(8);
        assert_eq!(
            started_until(now, far, far, Duration::ZERO),
            Some(Instant(13 * SEC))
        );
        assert_eq!(
            started_until(now, far, far, blocking),
            Some(Instant(21 * SEC))
        );
        assert_eq!(
            started_until(now, Instant(15 * SEC), far, blocking),
            Some(Instant(15 * SEC))
        );
        assert_eq!(
            started_until(now, far, Instant(12 * SEC), blocking),
            Some(Instant(12 * SEC))
        );
        assert_eq!(started_until(now, now, far, blocking), None);
        assert_eq!(started_until(now, far, Instant(SEC), blocking), None);
    }
}
