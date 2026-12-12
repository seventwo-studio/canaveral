use serde::{Deserialize, Serialize};

/// Nanoseconds on one host clock that continues across suspend.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Instant(pub u64);

const NOMINAL: u32 = 1_000_000;

#[derive(Clone, Copy, Debug)]
pub struct TimingLimits {
    pub fast_rate_ppm: u32,
    pub max_duration_ns: u64,
    pub initiation_real_ns: u64,
    pub completion_host_ns: u64,
    /// Maximum cumulative missing host time over the supported lease hold.
    pub lost_host_ns: u64,
    pub timer_quantum_ns: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidTiming;

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    limits: TimingLimits,
    initiation_host_ns: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Deadline {
    pub sent: Instant,
    pub duration_ns: u64,
    pub due: Instant,
    pub initiate_by: Instant,
    pub complete_by: Instant,
}

impl Deadline {
    pub(crate) fn valid(self) -> bool {
        self.sent < self.due
            && self.due <= self.initiate_by
            && self.initiate_by < self.complete_by
            && self.due.0 - self.sent.0 <= self.duration_ns
    }
}

impl Timing {
    pub fn new(limits: TimingLimits) -> Result<Self, InvalidTiming> {
        let TimingLimits {
            fast_rate_ppm: b,
            max_duration_ns,
            initiation_real_ns,
            completion_host_ns,
            lost_host_ns,
            timer_quantum_ns,
        } = limits;
        if b < NOMINAL
            || timer_quantum_ns == 0
            || max_duration_ns <= lost_host_ns
            || completion_host_ns == 0
        {
            return Err(InvalidTiming);
        }

        // Upper host-clock bound for the real initiation latency.
        let initiation_host =
            (u128::from(b) * u128::from(initiation_real_ns)).div_ceil(u128::from(NOMINAL));
        Ok(Self {
            limits,
            initiation_host_ns: u64::try_from(initiation_host).map_err(|_| InvalidTiming)?,
        })
    }

    pub(crate) fn initiation_host_ns(self) -> u64 {
        self.initiation_host_ns
    }

    pub(crate) fn storage_poll_interval(self) -> std::time::Duration {
        std::time::Duration::from_nanos((self.limits.initiation_real_ns / 4).max(1))
    }

    pub fn completion_host_ns(self) -> u64 {
        self.limits.completion_host_ns
    }

    pub fn deadline(self, sent: Instant, duration_ns: u64) -> Option<Deadline> {
        if duration_ns > self.limits.max_duration_ns {
            return None;
        }
        let usable = duration_ns.checked_sub(self.limits.lost_host_ns)?;
        let unrounded = sent.0.checked_add(usable)?;
        let due = unrounded - unrounded % self.limits.timer_quantum_ns;
        if due <= sent.0 {
            return None;
        }
        let initiate_by = due.checked_add(self.initiation_host_ns)?;
        let complete_by = initiate_by.checked_add(self.limits.completion_host_ns)?;
        Some(Deadline {
            sent,
            duration_ns,
            due: Instant(due),
            initiate_by: Instant(initiate_by),
            complete_by: Instant(complete_by),
        })
    }
}
