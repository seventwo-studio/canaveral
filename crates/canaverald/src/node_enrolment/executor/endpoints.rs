use super::*;

// Use elapsed boot time from before the first read. The cap bounds how long
// a missing page can be mistaken for an authoritative empty answer.
const CACHE_NANOS: u64 = 3_000_000_000;
pub(super) const READ_BOUND: Duration = Duration::from_secs(2);
const MARGIN_SECONDS: u64 = 1 + 3 * CLOCK_TICK_CAP as u64 + 3;

#[derive(Default)]
pub(super) struct Evidence {
    floor: Option<(Cursor, Timestamp)>,
    clock_seen: Option<Instant>,
    until: Option<Instant>,
    present: bool,
}

impl Evidence {
    pub(super) fn set(
        &mut self,
        work: PermanentWork,
        page: &ServiceEndpointPage,
        sent: Instant,
        received: Instant,
        local_until: Option<Instant>,
    ) {
        let version = (page.revision, page.clock);
        if self
            .floor
            .is_some_and(|(revision, clock)| revision > page.revision || clock > page.clock)
            || received.0.saturating_sub(sent.0) > READ_BOUND.as_nanos() as u64
        {
            self.withdraw();
            return;
        }
        let Some(previous @ (_, previous_clock)) = self.floor.replace(version) else {
            // A readable clock may still have been stalled before the first
            // request. Require observed progress before publishing anything.
            self.clock_seen = Some(sent);
            return;
        };
        let same_version = previous == version;
        if previous_clock < page.clock {
            let previous_sent = self.clock_seen.replace(sent).unwrap_or(sent);
            let elapsed = sent.0.saturating_sub(previous_sent.0);
            let bound = page
                .clock
                .saturating_sub(previous_clock)
                .saturating_add(u64::from(CLOCK_TICK_CAP))
                .saturating_mul(1_000_000_000);
            if elapsed > bound {
                self.withdraw();
                return;
            }
        }
        // Even a revision advance cannot extend a stalled committed clock.
        let mut until = sent.0.saturating_add(CACHE_NANOS).min(
            self.clock_seen
                .unwrap_or(sent)
                .0
                .saturating_add(u64::from(CLOCK_TICK_CAP) * 1_000_000_000),
        );
        let valid_until = page
            .items
            .iter()
            .filter(|item| {
                item.execution == work
                    && item.assignment_id == permanent_assignment(work.object, work.replica)
                    && item.service_id == work.object.id
                    && item.service_name == format!("svc-{}", work.object.id)
                    && item.replica_name == format!("svc-{}-{}", work.object.id, work.replica)
            })
            .map(|item| item.valid_until)
            .min();
        self.present = valid_until.is_some();
        if let Some(valid_until) = valid_until {
            until = until.min(local_until.unwrap_or(sent).0);
            let remaining = valid_until
                .saturating_sub(page.clock)
                .saturating_sub(MARGIN_SECONDS);
            until = until.min(
                sent.0
                    .saturating_add(remaining.saturating_mul(1_000_000_000)),
            );
        }
        self.until = if same_version {
            self.until.map(|previous| previous.min(Instant(until)))
        } else {
            Some(Instant(until))
        };
    }

    pub(super) fn withdraw(&mut self) {
        self.until = None;
    }

    pub(super) fn current(&self, now: Instant) -> Option<bool> {
        self.until
            .filter(|until| now < *until)
            .map(|_| self.present)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_cannot_extend_dns_and_another_permit_never_publishes() {
        let (_, dispatch) = super::super::tests::fixture();
        let work = dispatch.work;
        let mut page = ServiceEndpointPage {
            revision: Cursor(1),
            clock: 10,
            items: vec![ServiceEndpoint {
                service_id: work.object.id,
                service_name: format!("svc-{}", work.object.id),
                replica_name: format!("svc-{}-0", work.object.id),
                port_name: "http".into(),
                port: 80,
                assignment_id: dispatch.assignment_id,
                execution: work,
                valid_until: 35,
            }],
            next_after: None,
        };
        let sec = 1_000_000_000;
        let mut evidence = Evidence::default();
        let local = Some(Instant(u64::MAX));
        let prior = ServiceEndpointPage {
            clock: 9,
            revision: Cursor(0),
            ..page.clone()
        };
        evidence.set(work, &prior, Instant(0), Instant(0), local);
        assert_eq!(evidence.current(Instant(0)), None);
        evidence.set(work, &page, Instant(sec), Instant(sec), local);
        assert_eq!(evidence.current(Instant(2 * sec)), Some(true));
        page.items[0].valid_until += 10;
        evidence.set(work, &page, Instant(3 * sec), Instant(3 * sec), local);
        assert_eq!(evidence.current(Instant(4 * sec)), None);
        page.revision = Cursor(2);
        page.items[0].execution.permit.id += 1;
        evidence.set(work, &page, Instant(4 * sec), Instant(4 * sec), local);
        assert_eq!(evidence.current(Instant(4 * sec)), Some(false));
        // A succession of other commits does not restart the stalled-clock bound.
        page.revision = Cursor(3);
        evidence.set(work, &page, Instant(6 * sec), Instant(6 * sec), local);
        assert_eq!(evidence.current(Instant(6 * sec)), None);
        page.clock += 1;
        page.items[0].execution = work;
        evidence.set(work, &page, Instant(6 * sec), Instant(6 * sec), local);
        assert_eq!(evidence.current(Instant(6 * sec)), Some(true));
        page.clock += 1;
        evidence.set(
            work,
            &page,
            Instant(7 * sec),
            Instant(7 * sec),
            Some(Instant(8 * sec)),
        );
        assert_eq!(evidence.current(Instant(8 * sec)), None);
        evidence.withdraw();
        evidence.set(work, &page, Instant(7 * sec), Instant(7 * sec), local);
        assert_eq!(evidence.current(Instant(7 * sec)), None);
    }
}
