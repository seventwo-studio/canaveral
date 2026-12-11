use std::time::Duration;
use tokio::time::Instant;

pub(crate) struct Lifetime {
    idle: Duration,
    idle_until: Instant,
    absolute: Instant,
}

impl Lifetime {
    pub fn new(idle_ms: u32, absolute_ms: u32) -> Self {
        let now = Instant::now();
        let idle = Duration::from_millis(idle_ms.into());
        Self {
            idle,
            idle_until: now + idle,
            absolute: now + Duration::from_millis(absolute_ms.into()),
        }
    }

    pub fn touch(&mut self) {
        self.idle_until = Instant::now() + self.idle;
    }

    pub fn check_absolute(&self) -> canaveral_capability::Result<()> {
        if Instant::now() >= self.absolute {
            return Err(canaveral_capability::Error::DeadlineExceeded);
        }
        Ok(())
    }

    pub fn live(&self, now: Instant) -> bool {
        now < self.idle_until && now < self.absolute
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn activity_extends_idle_deadline_without_extending_absolute() {
        let mut active = Lifetime::new(100, 250);
        let idle = Lifetime::new(100, 250);
        for _ in 0..3 {
            tokio::time::advance(Duration::from_millis(80)).await;
            assert!(active.live(Instant::now()));
            active.touch();
        }
        assert!(!idle.live(Instant::now()));
        tokio::time::advance(Duration::from_millis(10)).await;
        assert!(!active.live(Instant::now()));
    }
}
