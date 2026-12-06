use std::time::Duration;

/// Transport and stream budgets for one control process.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub connections: usize,
    pub watch_streams: usize,
    pub watches_per_principal: usize,
    pub body_timeout: Duration,
    pub request_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 512,
            watch_streams: 128,
            watches_per_principal: 8,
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
            && !self.body_timeout.is_zero()
            && self.request_timeout >= self.body_timeout
    }
}
