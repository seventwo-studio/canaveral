use super::*;
use std::collections::{BTreeMap, VecDeque};

pub(super) const READ_BOUND: Duration = Duration::from_secs(2);
pub(super) const READ_PERIOD: Duration = Duration::from_millis(700);
const READ_NS: u64 = READ_PERIOD.as_nanos() as u64;
const WITHDRAW_NS: u64 = 3_000_000_000;
const WINDOW_NS: u64 = 5_000_000_000;
const REQUESTS: usize = 64;

/// Every execution can initiate a read, but all executions share one
/// schedule per project and one rolling send budget per host.
#[derive(Default)]
pub(super) struct Projects {
    boot: Option<Uuid>,
    sent: VecDeque<(Instant, ProjectScope)>,
    pub(super) by_project: BTreeMap<ProjectScope, Evidence>,
}

impl Projects {
    pub(super) fn begin(&mut self, project: ProjectScope, boot: Uuid, now: Instant) -> bool {
        if self.boot != Some(boot) {
            *self = Self {
                boot: Some(boot),
                ..Self::default()
            };
        }
        self.sent
            .retain(|(sent, _)| now.0.saturating_sub(sent.0) < WINDOW_NS);
        if self.sent.len() == REQUESTS
            || self
                .sent
                .iter()
                .any(|(sent, scope)| *scope == project && now.0.saturating_sub(sent.0) < READ_NS)
        {
            return false;
        }
        self.sent.push_back((now, project));
        true
    }
}

/// A refusal of the current consumer must never mute other members of
/// the project. Clock and snapshot integrity refusals remain project-wide.
pub(super) fn consumer_refused(error: &Failure) -> bool {
    matches!(
        error,
        Failure::Api(
            ErrorCode::NotFound | ErrorCode::PermanentReportAuthority | ErrorCode::StaleIncarnation
        )
    )
}

#[derive(Default)]
pub(super) struct Evidence {
    // A reply from an older in-flight request never invalidates fresh evidence.
    sent: Option<Instant>,
    floor: Option<(Cursor, Timestamp)>,
    sampled: Option<Instant>,
    clock_seen: Option<Instant>,
    until: Option<Instant>,
    page: Option<ProjectEndpointSnapshot>,
}

impl Evidence {
    pub(super) fn set(&mut self, page: ProjectEndpointSnapshot, sent: Instant, received: Instant) {
        if self.sent.is_some_and(|previous| sent <= previous) {
            return;
        }
        self.sent = Some(sent);
        let version = (page.revision, page.clock);
        if self
            .floor
            .is_some_and(|(revision, clock)| revision > page.revision || clock > page.clock)
            || received.0.saturating_sub(sent.0) > READ_BOUND.as_nanos() as u64
        {
            self.until = None;
            self.page = None;
            return;
        }
        let Some((revision, clock)) = self.floor.replace(version) else {
            // Require a sample that proves the logical clock advances.
            self.clock_seen = Some(sent);
            return;
        };
        if page.clock > clock {
            let previous = self.clock_seen.replace(sent).unwrap_or(sent);
            let elapsed = sent.0.saturating_sub(previous.0);
            let clock_bound = page
                .clock
                .saturating_sub(clock)
                .saturating_add(u64::from(CLOCK_TICK_CAP))
                .saturating_mul(1_000_000_000);
            if elapsed > clock_bound {
                self.until = None;
                self.page = None;
                return;
            }
        }
        let Some(progress) = self.clock_seen else {
            return;
        };
        let until = Instant(
            sent.0
                .saturating_add(WITHDRAW_NS)
                .min(progress.0.saturating_add(WINDOW_NS)),
        );
        self.until = if version == (revision, clock) {
            self.until.map(|previous| previous.min(until))
        } else {
            self.sampled = Some(sent);
            Some(until)
        };
        self.page = Some(page);
    }

    pub(super) fn failed(&mut self, sent: Instant, error: &Failure) {
        if self.sent.is_some_and(|previous| sent <= previous) {
            return;
        }
        if !consumer_refused(error)
            && !matches!(
                error,
                Failure::Network
                    | Failure::ControlLeader(_)
                    | Failure::Api(ErrorCode::Unavailable | ErrorCode::RateLimited)
            )
        {
            self.sent = Some(sent);
            self.until = None;
            self.page = None;
        }
    }

    pub(super) fn snapshot(&self, now: Instant) -> Option<&ProjectEndpointSnapshot> {
        (now < self.until?).then_some(self.page.as_ref()?)
    }

    pub(super) fn live(
        &self,
        now: Instant,
        service: Uuid,
        replica: Option<u16>,
    ) -> impl Iterator<Item = &ProjectEndpoint> {
        let page = self.snapshot(now);
        page.into_iter().flat_map(move |page| {
            let sent = self.sampled.unwrap_or(now).0;
            let first = page
                .endpoints
                .partition_point(|row| row.service_id < service);
            page.endpoints[first..]
                .iter()
                .take_while(move |row| row.service_id == service)
                .filter(move |row| {
                    let name_matches = replica.is_none_or(|replica| row.replica == replica);
                    let seconds = row
                        .valid_until
                        .saturating_sub(page.clock)
                        .saturating_sub(SERVICE_ENDPOINT_CONSUMER_MARGIN_SECONDS);
                    name_matches
                        && now.0 < sent.saturating_add(seconds.saturating_mul(1_000_000_000))
                })
        })
    }
}

/// The wire result is authenticated by placement TLS and nonce. Keep the
/// prefix projection unambiguous before using it for routes or DNS.
pub(super) fn valid(snapshot: &ProjectEndpointSnapshot) -> bool {
    let slices_valid = snapshot.slices.iter().enumerate().all(|(index, slice)| {
        let base = u32::from(slice.base);
        slice.prefix == 26
            && base & 63 == 0
            && !slice.empty
            && slice.generation != 0
            && snapshot.slices[..index]
                .iter()
                .all(|known| known.base != slice.base && known.node.node_id != slice.node.node_id)
    });
    let mut addresses = std::collections::BTreeSet::new();
    slices_valid
        && snapshot.endpoints.windows(2).all(|pair| {
            (pair[0].service_id, pair[0].replica) < (pair[1].service_id, pair[1].replica)
        })
        && snapshot.endpoints.iter().all(|row| {
            row.replica < MAX_SERVICE_REPLICAS
                && row.permit != 0
                && addresses.insert(row.address)
                && snapshot.slices.iter().any(|slice| owns(slice, row.address))
        })
}

pub(super) fn owns(slice: &ProjectNetworkSlice, address: std::net::Ipv4Addr) -> bool {
    u32::from(address)
        .checked_sub(u32::from(slice.base))
        .is_some_and(|offset| (2..63).contains(&offset))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn project(index: u128) -> ProjectScope {
        ProjectScope {
            organisation_id: Uuid::from_u128(1),
            project_id: Uuid::from_u128(index),
        }
    }

    fn page(clock: u64, revision: u64, valid_until: u64) -> ProjectEndpointSnapshot {
        ProjectEndpointSnapshot {
            version: 1,
            project: project(1),
            revision: Cursor(revision),
            clock,
            slices: vec![ProjectNetworkSlice {
                node: NodeActor {
                    node_id: Uuid::from_u128(2),
                    incarnation: 1,
                },
                generation: 1,
                base: Ipv4Addr::new(10, 128, 0, 0),
                prefix: 26,
                empty: false,
                routed: true,
            }],
            endpoints: vec![ProjectEndpoint {
                service_id: Uuid::from_u128(3),
                replica: 0,
                permit: 3,
                address: Ipv4Addr::new(10, 128, 0, 2),
                valid_until,
            }],
        }
    }

    fn time(ms: u64) -> Instant {
        Instant(ms * 1_000_000)
    }

    #[test]
    fn project_evidence_never_extends_a_stalled_or_replayed_snapshot() {
        let mut evidence = Evidence::default();
        let name = Uuid::from_u128(3);
        evidence.set(page(10, 1, 25), time(0), time(0));
        assert_eq!(evidence.live(time(0), name, None).count(), 0);
        // Only a second of authority remains after the consumer margin.
        evidence.set(page(11, 2, 23), time(700), time(701));
        assert_eq!(evidence.live(time(1699), name, None).count(), 1);
        evidence.set(page(11, 2, 23), time(1400), time(1401));
        assert_eq!(evidence.live(time(1700), name, None).count(), 0);
        evidence.set(page(12, 3, 37), time(2100), time(2101));
        evidence.failed(time(1400), &Failure::Api(ErrorCode::NotFound));
        evidence.failed(time(2800), &Failure::Api(ErrorCode::NotFound));
        evidence.failed(time(3500), &Failure::Network);
        assert_eq!(evidence.live(time(5099), name, None).count(), 1);
        assert_eq!(evidence.live(time(5100), name, None).count(), 0);
        for (tick, send) in [(4, 4200), (5, 4900), (6, 5600), (7, 6300)] {
            evidence.set(page(12, tick, 37), time(send), time(send + 1));
        }
        assert_eq!(evidence.live(time(7099), name, None).count(), 1);
        assert_eq!(evidence.live(time(7100), name, None).count(), 0);
        evidence.set(page(13, 8, 38), time(7000), time(7001));
        evidence.failed(
            time(7700),
            &Failure::Api(ErrorCode::ServiceClockUnavailable),
        );
        assert_eq!(evidence.live(time(7800), name, None).count(), 0);
    }

    /// With `validUntil` far away, the snapshot's own bound is what limits
    /// it: a replay of the same revision and clock keeps the earlier bound
    /// instead of starting a new three seconds from its own send time.
    #[test]
    fn a_replayed_snapshot_keeps_its_first_bound() {
        let mut evidence = Evidence::default();
        evidence.set(page(10, 1, 1000), time(0), time(0));
        evidence.set(page(11, 2, 1000), time(700), time(701));
        evidence.set(page(11, 2, 1000), time(1400), time(1401));
        assert!(evidence.snapshot(time(3699)).is_some());
        assert!(evidence.snapshot(time(3700)).is_none());
    }

    #[test]
    fn duplicate_replicas_and_ambiguous_slices_fail_closed() {
        let mut page = page(10, 1, 35);
        assert!(valid(&page));
        let row = page.endpoints[0];
        page.endpoints.push(row);
        assert!(!valid(&page));
        page.endpoints.pop();
        // Two replicas answered with one address.
        page.endpoints.push(ProjectEndpoint { replica: 1, ..row });
        assert!(!valid(&page));
        page.endpoints.pop();
        let slice = page.slices[0];
        page.slices.push(slice);
        assert!(!valid(&page));
        page.slices.pop();
        page.endpoints[0].address = Ipv4Addr::new(10, 128, 0, 64);
        assert!(!valid(&page));
    }

    #[test]
    fn budget_is_shared_across_execution_handover_and_project_churn() {
        let mut projects = Projects::default();
        projects.by_project.insert(project(1), Evidence::default());
        assert_eq!(projects.by_project.len(), 1);
        let boot = Uuid::from_u128(7);
        for step in 0..8 {
            for id in 1..=8 {
                let now = time(step * 700);
                assert!(projects.begin(project(id), boot, now));
                assert!(!projects.begin(project(id), boot, now));
            }
        }
        assert!(!projects.begin(project(9), boot, time(4999)));
        assert!(projects.begin(project(9), boot, time(5000)));
        assert!(!projects.begin(project(9), boot, time(5699)));
        assert!(projects.begin(project(9), boot, time(5700)));
    }
}
