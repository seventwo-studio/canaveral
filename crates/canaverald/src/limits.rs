use std::time::Duration;

/// Transport and stream budgets for one control process.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub connections: usize,
    pub connections_per_prefix: usize,
    pub watch_streams: usize,
    pub watches_per_principal: usize,
    pub watch_ping_interval: Duration,
    pub watch_missed_pongs: u32,
    pub header_timeout: Duration,
    pub body_timeout: Duration,
    pub request_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 512,
            connections_per_prefix: 64,
            watch_streams: 128,
            watches_per_principal: 8,
            watch_ping_interval: Duration::from_secs(30),
            watch_missed_pongs: 2,
            header_timeout: Duration::from_secs(10),
            body_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(15),
        }
    }
}

impl Limits {
    pub(crate) fn valid(self) -> bool {
        (1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&self.connections)
            && (1..=self.connections).contains(&self.watch_streams)
            && (1..=self.watch_streams).contains(&self.watches_per_principal)
            && self.connections_per_prefix > 0
            && !self.watch_ping_interval.is_zero()
            && self.watch_missed_pongs > 0
            && !self.header_timeout.is_zero()
            && !self.body_timeout.is_zero()
            && self.request_timeout >= self.body_timeout
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_reject_zero_and_inconsistent_budgets() {
        let defaults = Limits::default();
        assert!(defaults.valid());
        for invalid in [
            Limits {
                connections: 0,
                ..defaults
            },
            Limits {
                connections: tokio::sync::Semaphore::MAX_PERMITS + 1,
                ..defaults
            },
            Limits {
                connections_per_prefix: 0,
                ..defaults
            },
            Limits {
                watch_streams: defaults.connections + 1,
                ..defaults
            },
            Limits {
                watch_streams: 0,
                ..defaults
            },
            Limits {
                watches_per_principal: defaults.watch_streams + 1,
                ..defaults
            },
            Limits {
                watches_per_principal: 0,
                ..defaults
            },
            Limits {
                watch_ping_interval: Duration::ZERO,
                ..defaults
            },
            Limits {
                watch_missed_pongs: 0,
                ..defaults
            },
            Limits {
                header_timeout: Duration::ZERO,
                ..defaults
            },
            Limits {
                body_timeout: Duration::ZERO,
                ..defaults
            },
            Limits {
                request_timeout: defaults.body_timeout - Duration::from_secs(1),
                ..defaults
            },
        ] {
            assert!(!invalid.valid(), "{invalid:?}");
        }
        assert!(Limits {
            request_timeout: defaults.body_timeout,
            ..defaults
        }
        .valid());
    }
}
