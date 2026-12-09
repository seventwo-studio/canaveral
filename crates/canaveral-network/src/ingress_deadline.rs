use std::time::Duration;

/// nft accepts whole epoch seconds. Round down only after adding the
/// remaining time so the rule never extends authority or loses two fractions.
pub(super) fn wall_cutoff(wall: Duration, remaining_millis: u64) -> Option<u64> {
    Some(
        wall.checked_add(Duration::from_millis(remaining_millis))?
            .as_secs(),
    )
}

/// Translate the installed wall cutoff back to milliseconds in the local
/// boot clock. Sample the boot clock before the wall clock for a conservative bound.
pub(super) fn boot_cutoff(boot_millis: u64, wall: Duration, cutoff: u64) -> u64 {
    let remaining = Duration::from_secs(cutoff).saturating_sub(wall);
    boot_millis.saturating_add(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ingress_cutoff_remains_live_after_a_readback_crosses_the_second_boundary() {
        let start = Duration::from_millis(15_907);
        let cutoff = wall_cutoff(start, 1_940).unwrap();
        assert_eq!(cutoff, 17);
        let finish = Duration::from_millis(16_025);
        assert!(finish < Duration::from_secs(cutoff));
        assert_eq!(boot_cutoff(10_118, finish, cutoff), 11_093);
        assert!(boot_cutoff(10_118, finish, cutoff) <= 11_940);
        assert_eq!(boot_cutoff(12_000, Duration::from_secs(18), cutoff), 12_000);
    }
}
