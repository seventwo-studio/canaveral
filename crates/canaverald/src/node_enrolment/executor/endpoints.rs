use super::*;

// Use elapsed boot time from before the first read. The cap bounds how long
// a missing page can be mistaken for an authoritative empty answer, and so
// how long a committed withdrawal takes to reach the resolver.
const CACHE_NANOS: u64 = 3_000_000_000;
pub(super) const READ_BOUND: Duration = Duration::from_secs(2);
/// How often each publication reads its own endpoint row, on its own timer:
/// a read that is lost in transit still leaves two more inside the cache.
pub(super) const READ_PERIOD: Duration = Duration::from_millis(700);
// Counting from the read's send time, this stops before control can reach
// `valid_until` on its committed clock. It must not also subtract evidence
// age: control already set the lifetime from commit, and doing it twice
// leaves a healthy replica unresolvable between reports.
const MARGIN_SECONDS: u64 = canaveral_domain::SERVICE_ENDPOINT_CONSUMER_MARGIN_SECONDS;

/// The resolver's answer for a name of a service this host runs: the
/// current endpoint handles, or `None` for SERVFAIL while none is current.
/// An existing service never gets NXDOMAIN: clients treat it as final, give
/// up without retrying and may cache it, while a replica that is unready or
/// whose evidence lapsed can be back within seconds.
pub(super) fn answer<T>(handles: Vec<T>) -> Option<Vec<T>> {
    (!handles.is_empty()).then_some(handles)
}

#[derive(Default)]
pub(super) struct Evidence {
    floor: Option<(Cursor, Timestamp)>,
    clock_seen: Option<Instant>,
    until: Option<Instant>,
    present: bool,
    /// The supervision loop's own bound: the last tick that saw the task
    /// running, or its last passing probes, plus their lifetimes. Kept apart
    /// from read evidence so reads on their own timer never extend it.
    local: Option<Instant>,
}

impl Evidence {
    pub(super) fn set(
        &mut self,
        work: PermanentWork,
        page: &ServiceEndpointPage,
        sent: Instant,
        received: Instant,
    ) {
        let version = (page.revision, page.clock);
        if self
            .floor
            .is_some_and(|(revision, clock)| revision > page.revision || clock > page.clock)
            || received.0.saturating_sub(sent.0) > READ_BOUND.as_nanos() as u64
        {
            tracing::debug!(
                permit = work.permit.id,
                revision = ?page.revision,
                clock = page.clock,
                read_ms = received.0.saturating_sub(sent.0) / 1_000_000,
                "endpoint evidence withdrawn: older page or slow read"
            );
            self.withdraw();
            return;
        }
        let Some(previous @ (_, previous_clock)) = self.floor.replace(version) else {
            // A readable clock may still have been stalled before the first
            // request. Require observed progress before publishing anything.
            self.clock_seen = Some(sent);
            tracing::debug!(
                permit = work.permit.id,
                clock = page.clock,
                "endpoint evidence waits for committed clock progress"
            );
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
                tracing::debug!(
                    permit = work.permit.id,
                    clock = page.clock,
                    elapsed_ms = elapsed / 1_000_000,
                    bound_ms = bound / 1_000_000,
                    "endpoint evidence withdrawn: committed clock stalled"
                );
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
        tracing::debug!(
            permit = work.permit.id,
            revision = ?page.revision,
            clock = page.clock,
            present = self.present,
            same_version,
            read_ms = received.0.saturating_sub(sent.0) / 1_000_000,
            valid_ms = self.until.map(|until| until.0.saturating_sub(received.0) / 1_000_000),
            "endpoint evidence"
        );
    }

    pub(super) fn withdraw(&mut self) {
        self.until = None;
    }

    /// A read that failed in transit cannot extend anything, but the last
    /// answer still holds until its own bounded expiry, so one lost read
    /// does not interrupt resolution. Any refusal from control, including
    /// an unavailable committed clock, withdraws at once.
    pub(super) fn failed(&mut self, error: &Failure) {
        if !matches!(
            error,
            Failure::Network
                | Failure::Api(
                    ErrorCode::ControlLeaderRequired
                        | ErrorCode::Unavailable
                        | ErrorCode::RateLimited
                )
        ) {
            self.withdraw();
        }
    }

    /// Sets the supervision loop's bound, or withdraws it with `None`.
    pub(super) fn local(&mut self, until: Option<Instant>) {
        self.local = until;
    }

    /// `None` while no read is current, otherwise whether the row is present
    /// and the supervision loop's own bound still covers `now`.
    pub(super) fn current(&self, now: Instant) -> Option<bool> {
        self.until
            .filter(|until| now < *until)
            .map(|_| self.present && self.local.is_some_and(|local| now < local))
    }
}

/// Where a host's read of its own endpoints starts: right after the last row
/// of the replica before its own. Rows are ordered by replica, then port, and
/// a service has at most as many ports as a page holds, so the first page
/// carries every row of this replica in one request whatever the service's
/// size. The cursor is the existing wire field; nothing new is sent.
pub(super) fn own_rows_after(replica: u16) -> Option<ServiceEndpointCursor> {
    replica.checked_sub(1).map(|replica| ServiceEndpointCursor {
        replica,
        port: u16::MAX,
    })
}

/// Whether a page read from [`own_rows_after`] holds every row of `replica`.
/// Only a replica with more ports than a page can fail this.
pub(super) fn own_rows_complete(page: &ServiceEndpointPage, replica: u16, ports: usize) -> bool {
    page.next_after.is_none_or(|next| next.replica != replica)
        || page
            .items
            .iter()
            .filter(|item| item.execution.replica == replica)
            .count()
            >= ports
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: u64 = 1_000_000_000;
    const MS: u64 = 1_000_000;
    /// When the simulated withdrawal happens, after four healthy minutes.
    const EVENT: u64 = 240 * SEC;

    #[derive(Clone, Copy, Debug)]
    enum Event {
        Healthy,
        ProbeFailed,
        LeaseLost,
        Fenced,
        ClockStopped,
        /// Reports stop while reads continue, and later the committed clock
        /// charges two capped ticks at once: an in-flight tick and one
        /// accumulated while the leader was slow.
        ReportsStoppedClockCharged,
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut x = self.0;
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (x ^ (x >> 31)) % bound
        }
    }

    /// Control as the host sees it through endpoint pages. The committed
    /// clock ticks once a second at a seeded phase. Each report commit grants
    /// the running lifetime plus the issuer margin from its commit second,
    /// which is what a probe report or a running sample grants (the probe
    /// lifetime is never shorter). A withdrawal empties the page and
    /// advances the revision.
    struct Control {
        phase: u64,
        commits: Vec<(u64, u64)>,
        withdrawn: Option<u64>,
        stalled: Option<u64>,
        charged: Option<u64>,
    }

    impl Control {
        fn clock(&self, at: u64) -> u64 {
            let charge = if self.charged.is_some_and(|since| at >= since) {
                2 * u64::from(CLOCK_TICK_CAP)
            } else {
                0
            };
            100 + (self.stalled.map_or(at, |stop| stop.min(at)) + self.phase) / SEC + charge
        }

        /// The latest committed grant: control lists the row while its
        /// clock is below this.
        fn valid_until(&self, at: u64) -> Option<u64> {
            self.commits
                .iter()
                .rev()
                .find(|(real, _)| *real <= at)
                .map(|(_, second)| {
                    second
                        + canaveral_domain::SERVICE_OBSERVATION_STALE_SECONDS
                        + 2 * u64::from(CLOCK_TICK_CAP)
                })
        }

        fn page(&self, work: PermanentWork, at: u64) -> ServiceEndpointPage {
            let clock = self.clock(at);
            let withdrawn = self.withdrawn.is_some_and(|since| at >= since);
            let mut page = published_page(work, clock, 1 + u64::from(withdrawn));
            match self.valid_until(at) {
                Some(valid_until) if !withdrawn && valid_until > clock => {
                    page.items[0].valid_until = valid_until;
                }
                _ => page.items.clear(),
            }
            page
        }
    }

    /// Drive one execution's evidence for five minutes in 100 ms steps: a
    /// report commit every two to seven seconds, an endpoint read every
    /// 700 ms on its own timer with occasional single lost reads, the
    /// supervision loop's local bound refreshed every 200 ms, and `event` at
    /// four minutes. Resolution must never lapse before the event and the
    /// host must never answer once control's own clock has passed the
    /// row's `validUntil`; returns how long after the event the answer was
    /// withdrawn.
    fn simulate(seed: u64, event: Event) -> Option<u64> {
        eprintln!("endpoint evidence seed {seed} event {event:?}");
        let (_, dispatch) = super::super::tests::fixture();
        let work = dispatch.work;
        let mut rng = Rng(seed);
        let mut control = Control {
            phase: rng.below(SEC),
            commits: Vec::new(),
            withdrawn: None,
            stalled: None,
            charged: None,
        };
        let charge_after = rng.below(25 * SEC) / (100 * MS) * (100 * MS);
        let mut evidence = Evidence::default();
        let (mut next_report, mut next_read, mut lost) =
            (0, rng.below(READ_PERIOD.as_nanos() as u64), false);
        let mut withdrawn_after = None;
        for at in (0..300 * SEC).step_by(100 * MS as usize) {
            if at == EVENT {
                match event {
                    Event::ProbeFailed => control.withdrawn = Some(at),
                    Event::ClockStopped => control.stalled = Some(at),
                    Event::ReportsStoppedClockCharged => {
                        next_report = u64::MAX;
                        control.charged = Some(at + charge_after);
                    }
                    Event::Healthy | Event::LeaseLost | Event::Fenced => {}
                }
            }
            if at >= next_report {
                control.commits.push((at, control.clock(at)));
                next_report = at + 2 * SEC + rng.below(5 * SEC + 1);
            }
            // A lost lease ends the supervision loop, which stops refreshing
            // its local bound. Reads go on until cleanup removes the row.
            let alive = !matches!(event, Event::LeaseLost) || at < EVENT;
            if alive && at % (200 * MS) == 0 {
                evidence.local(Some(Instant(at + 3 * SEC)));
            }
            if at >= next_read {
                lost = !lost && rng.below(10) == 0;
                if lost {
                    evidence.failed(&Failure::Network);
                } else if matches!(event, Event::Fenced) && at >= EVENT {
                    // A fenced consumer permit is no longer runnable.
                    evidence.failed(&Failure::Api(ErrorCode::NotFound));
                } else {
                    let page = control.page(work, at);
                    evidence.set(work, &page, Instant(at), Instant(at + 5 * MS));
                }
                next_read = at + READ_PERIOD.as_nanos() as u64;
            }
            let resolvable = evidence.current(Instant(at)) == Some(true);
            if resolvable {
                let (clock, valid_until) = (control.clock(at), control.valid_until(at));
                assert!(
                    valid_until.is_some_and(|valid_until| clock < valid_until),
                    "seed {seed}: answered at {at} ns with control at {clock}, \
                     past validUntil {valid_until:?}"
                );
            }
            let healthy = matches!(event, Event::Healthy) || at < EVENT;
            if healthy && at >= 30 * SEC {
                assert!(
                    resolvable,
                    "seed {seed}: healthy replica unresolvable at {at} ns"
                );
            }
            if at >= EVENT && !resolvable && withdrawn_after.is_none() {
                withdrawn_after = Some(at - EVENT);
            }
            if withdrawn_after.is_some() && at >= EVENT {
                assert!(
                    !resolvable,
                    "seed {seed}: answer returned at {at} ns after {event:?}"
                );
            }
        }
        withdrawn_after
    }

    #[test]
    fn a_healthy_replica_resolves_continuously_and_withdraws_within_bounds() {
        for seed in 0..16 {
            assert_eq!(simulate(seed, Event::Healthy), None);
            // A committed failure reaches the resolver within the read cache.
            assert!(simulate(seed, Event::ProbeFailed).unwrap() <= CACHE_NANOS);
            // Without a supervision loop its local bound expires on its own.
            assert!(simulate(seed, Event::LeaseLost).unwrap() <= CACHE_NANOS);
            // The next delivered read refuses the fenced consumer and
            // withdraws at once; one read before it may have been lost.
            assert!(simulate(seed, Event::Fenced).unwrap() <= 1_500 * MS);
            // A committed clock that stops advancing expires one tick cap
            // after the last read that saw it advance.
            assert!(
                simulate(seed, Event::ClockStopped).unwrap()
                    <= (u64::from(CLOCK_TICK_CAP) + 1) * SEC
            );
        }
    }

    /// The consumer margin: with reports stopped, the host keeps reading a
    /// row whose `validUntil` no longer moves, and the committed clock can
    /// charge two capped ticks between two reads. `simulate` asserts at
    /// every step that the host has stopped answering before control's own
    /// clock reaches `validUntil`, whenever the charge lands.
    #[test]
    fn the_host_withdraws_before_control_expires_the_row_after_a_double_tick() {
        for seed in 0..64 {
            let withdrawn = simulate(seed, Event::ReportsStoppedClockCharged);
            // The last grant ran 25 s from its commit; reads keep the answer
            // at most until the margin and never past the grant.
            assert!(
                withdrawn.is_some_and(|after| after <= 25 * SEC),
                "seed {seed}"
            );
        }
    }

    /// The host's read starts at its own replica. Every row of an earlier
    /// replica sorts at or before the cursor and every row of this replica
    /// after it, and a page ending inside this replica is incomplete only
    /// when the service has more ports than a page holds.
    #[test]
    fn one_page_from_the_own_replica_cursor_holds_every_own_row() {
        assert_eq!(own_rows_after(0), None);
        let ports = usize::from(placement::ENDPOINT_PAGE_SIZE);
        for replica in [0_u16, 1, 17, canaveral_domain::MAX_SERVICE_REPLICAS - 1] {
            let after = own_rows_after(replica);
            for port in [1, 80, u16::MAX] {
                let own = ServiceEndpointCursor { replica, port };
                assert!(Some(own) > after, "replica {replica} port {port}");
                if replica > 0 {
                    let earlier = ServiceEndpointCursor {
                        replica: replica - 1,
                        port,
                    };
                    assert!(Some(earlier) <= after, "replica {replica} port {port}");
                }
            }
        }
        let (_, dispatch) = super::super::tests::fixture();
        let work = dispatch.work;
        let mut page = published_page(work, 10, 0);
        page.items = vec![page.items[0].clone(); ports];
        page.next_after = Some(ServiceEndpointCursor {
            replica: work.replica,
            port: 80,
        });
        assert!(own_rows_complete(&page, work.replica, ports));
        assert!(!own_rows_complete(&page, work.replica, ports + 1));
        page.next_after = Some(ServiceEndpointCursor {
            replica: work.replica + 1,
            port: 80,
        });
        assert!(own_rows_complete(&page, work.replica, ports + 1));
        page.next_after = None;
        assert!(own_rows_complete(&page, work.replica, ports + 1));
    }

    #[test]
    fn an_existing_name_without_a_current_endpoint_is_unavailable_not_absent() {
        assert_eq!(answer(Vec::<u8>::new()), None);
        assert_eq!(answer(vec![1]), Some(vec![1]));
    }

    #[test]
    fn only_a_failure_in_transit_keeps_the_last_bounded_answer() {
        let (_, dispatch) = super::super::tests::fixture();
        let work = dispatch.work;
        let local = Some(Instant(u64::MAX));
        for (error, kept) in [
            (Failure::Network, true),
            (Failure::Api(ErrorCode::Unavailable), true),
            (Failure::Api(ErrorCode::RateLimited), true),
            (Failure::Api(ErrorCode::NotFound), false),
            (Failure::Api(ErrorCode::ServiceClockUnavailable), false),
            (Failure::Local("host_executor_enrolment_changed"), false),
        ] {
            let mut evidence = Evidence::default();
            evidence.local(local);
            evidence.set(work, &published_page(work, 9, 0), Instant(0), Instant(0));
            evidence.set(
                work,
                &published_page(work, 10, 1),
                Instant(SEC),
                Instant(SEC),
            );
            evidence.failed(&error);
            assert_eq!(
                evidence.current(Instant(SEC + 2 * SEC)),
                kept.then_some(true),
                "{error:?}"
            );
            assert_eq!(evidence.current(Instant(SEC + CACHE_NANOS)), None);
        }
    }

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
        evidence.local(local);
        let prior = ServiceEndpointPage {
            clock: 9,
            revision: Cursor(0),
            ..page.clone()
        };
        evidence.set(work, &prior, Instant(0), Instant(0));
        assert_eq!(evidence.current(Instant(0)), None);
        evidence.set(work, &page, Instant(sec), Instant(sec));
        assert_eq!(evidence.current(Instant(2 * sec)), Some(true));
        page.items[0].valid_until += 10;
        evidence.set(work, &page, Instant(3 * sec), Instant(3 * sec));
        assert_eq!(evidence.current(Instant(4 * sec)), None);
        page.revision = Cursor(2);
        page.items[0].execution.permit.id += 1;
        evidence.set(work, &page, Instant(4 * sec), Instant(4 * sec));
        assert_eq!(evidence.current(Instant(4 * sec)), Some(false));
        // A succession of other commits does not restart the stalled-clock bound.
        page.revision = Cursor(3);
        evidence.set(work, &page, Instant(6 * sec), Instant(6 * sec));
        assert_eq!(evidence.current(Instant(6 * sec)), None);
        page.clock += 1;
        page.items[0].execution = work;
        evidence.set(work, &page, Instant(6 * sec), Instant(6 * sec));
        assert_eq!(evidence.current(Instant(6 * sec)), Some(true));
        page.clock += 1;
        evidence.local(Some(Instant(8 * sec)));
        evidence.set(work, &page, Instant(7 * sec), Instant(7 * sec));
        assert_eq!(evidence.current(Instant(7 * sec)), Some(true));
        // The supervision loop's own bound ends the answer, not the read.
        assert_eq!(evidence.current(Instant(8 * sec)), Some(false));
        evidence.withdraw();
        evidence.set(work, &page, Instant(7 * sec), Instant(7 * sec));
        assert_eq!(evidence.current(Instant(7 * sec)), None);
    }

    fn published_page(work: PermanentWork, clock: u64, revision: u64) -> ServiceEndpointPage {
        ServiceEndpointPage {
            revision: Cursor(revision),
            clock,
            items: vec![ServiceEndpoint {
                service_id: work.object.id,
                service_name: format!("svc-{}", work.object.id),
                replica_name: format!("svc-{}-{}", work.object.id, work.replica),
                port_name: "http".into(),
                port: 80,
                assignment_id: permanent_assignment(work.object, work.replica),
                execution: work,
                valid_until: clock + MARGIN_SECONDS + 10,
            }],
            next_after: None,
        }
    }

    #[test]
    fn a_read_slower_than_its_bound_is_not_published() {
        let (_, dispatch) = super::super::tests::fixture();
        let work = dispatch.work;
        let sec = 1_000_000_000;
        let bound = READ_BOUND.as_nanos() as u64;
        let local = Some(Instant(u64::MAX));
        for (received, published) in [(sec + bound, Some(true)), (sec + bound + 1, None)] {
            let mut evidence = Evidence::default();
            evidence.local(local);
            evidence.set(work, &published_page(work, 9, 0), Instant(0), Instant(0));
            evidence.set(
                work,
                &published_page(work, 10, 1),
                Instant(sec),
                Instant(received),
            );
            assert_eq!(
                evidence.current(Instant(sec)),
                published,
                "received {received}"
            );
        }
    }

    #[test]
    fn a_committed_clock_that_advanced_too_slowly_withdraws_evidence() {
        let (_, dispatch) = super::super::tests::fixture();
        let work = dispatch.work;
        let sec = 1_000_000_000;
        let local = Some(Instant(u64::MAX));
        // One committed tick may take at most 1 + CLOCK_TICK_CAP seconds.
        let limit = (1 + u64::from(CLOCK_TICK_CAP)) * sec;
        for (sent, published) in [(limit, Some(true)), (limit + 1, None)] {
            let mut evidence = Evidence::default();
            evidence.local(local);
            evidence.set(work, &published_page(work, 9, 0), Instant(0), Instant(0));
            evidence.set(
                work,
                &published_page(work, 10, 1),
                Instant(sent),
                Instant(sent),
            );
            assert_eq!(evidence.current(Instant(sent)), published, "sent {sent}");
        }
    }
}
