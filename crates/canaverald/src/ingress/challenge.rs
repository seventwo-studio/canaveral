use super::*;
use canaveral_domain::{
    canonical_hostname, HostnameChallengeGrant, Version, HOSTNAME_CHALLENGE_FRESH_SECONDS,
    MAX_HOSTNAME_ORDERS_PER_DAY,
};
use hyper::{http::uri::Authority, Method};
use std::net::IpAddr;

const PATH_PREFIX: &str = "/.well-known/acme-challenge/";

/// The port-80 adapter supplies the recipient, local boot clock and independent
/// ingress lease. Clear this state on explicit fencing or identity changes.
#[derive(Clone)]
pub struct ChallengeResponder {
    boot: Uuid,
    sent: u64,
    until: u64,
    revision: Version,
    challenges: BTreeMap<String, HostnameChallengeGrant>,
}

impl ChallengeResponder {
    pub(super) fn same_grants(&self, other: &Self) -> bool {
        self.challenges == other.challenges
    }

    pub(super) fn all_addresses(&self, bound: impl Fn(&IpAddr) -> bool) -> bool {
        self.challenges
            .values()
            .flat_map(|grant| &grant.addresses)
            .all(bound)
    }

    pub fn from_projection(
        node: NodeActor,
        clock: &dyn Clock,
        horizon: Horizon,
        projection: &IngressProjection,
    ) -> Option<Self> {
        let headroom = projection.grant_deadline.checked_sub(projection.clock)?;
        let lifetime = headroom.checked_sub(INGRESS_ACTIVATION_MARGIN_SECONDS)?;
        let until = horizon
            .sent_nanos
            .checked_add(nanos(Duration::from_secs(
                lifetime.min(HOSTNAME_CHALLENGE_FRESH_SECONDS),
            )))?
            .min(horizon.lease_deadline_nanos);
        if projection.node != node
            || projection.version != INGRESS_PROJECTION_VERSION
            || projection.revision == 0
            || headroom > INGRESS_GRANT_SECONDS + 10
            || projection.hostname_challenges.len() > usize::from(MAX_HOSTNAME_ORDERS_PER_DAY)
        {
            return None;
        }
        let mut responder = Self {
            boot: horizon.boot,
            sent: horizon.sent_nanos,
            until,
            revision: projection.revision,
            challenges: BTreeMap::new(),
        };
        if !responder.live(clock) {
            return None;
        }
        for grant in &projection.hostname_challenges {
            if canonical_hostname(&grant.hostname).as_deref() != Ok(&grant.hostname)
                || grant.attempt_id.is_nil()
                || grant.listener.generation == 0
                || projection.withdrawals.contains(&grant.listener)
                || grant.addresses.is_empty()
                || grant.addresses.len() > MAX_INGRESS_BINDS
                || !grant.response.is_valid()
                || responder
                    .challenges
                    .insert(grant.hostname.clone(), grant.clone())
                    .is_some()
            {
                return None;
            }
        }
        Some(responder)
    }

    fn live(&self, clock: &dyn Clock) -> bool {
        clock
            .sample()
            .is_some_and(|(boot, now)| boot == self.boot && now >= self.sent && now < self.until)
    }

    /// The caller sends this on its next authenticated refresh after installing
    /// the complete responder table. A port-80 listener can use the same table.
    pub fn acknowledgement(&self, clock: &dyn Clock) -> Option<Version> {
        (!self.challenges.is_empty() && self.live(clock)).then_some(self.revision)
    }

    /// Return the exact HTTP-01 response body for this listener and request.
    /// Pass the raw path and query so escaped paths and queries cannot alias it.
    pub fn answer(
        &self,
        clock: &dyn Clock,
        local_ip: IpAddr,
        method: &Method,
        host: &Authority,
        path_and_query: &str,
    ) -> Option<&str> {
        if *method != Method::GET
            || !self.live(clock)
            || host
                .as_str()
                .split_once(':')
                .is_some_and(|(_, port)| port != "80")
            || host.as_str().contains('@')
        {
            return None;
        }
        let token = path_and_query.strip_prefix(PATH_PREFIX)?;
        let name = canonical_hostname(host.host()).ok()?;
        let grant = self.challenges.get(&name)?;
        (grant.addresses.contains(&local_ip) && grant.response.token() == token)
            .then(|| grant.response.key_authorization())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_domain::HostnameChallengeResponse;

    struct FakeClock(Uuid, u64);
    impl Clock for FakeClock {
        fn sample(&self) -> Option<(Uuid, u64)> {
            Some((self.0, self.1))
        }
    }

    #[test]
    fn challenge_responder_binds_host_address_path_and_live_lease() {
        let boot = Uuid::from_u128(1);
        let node = NodeActor {
            node_id: Uuid::from_u128(2),
            incarnation: 1,
        };
        let address: IpAddr = "192.0.2.1".parse().unwrap();
        let response = HostnameChallengeResponse::new(
            "A".repeat(22),
            format!("{}.{}", "A".repeat(22), "B".repeat(43)),
        )
        .unwrap();
        let projection = IngressProjection {
            version: INGRESS_PROJECTION_VERSION,
            node,
            revision: 1,
            clock: 10,
            grant_deadline: 45,
            limits: Default::default(),
            publications: Vec::new(),
            preparations: Vec::new(),
            withdrawals: Vec::new(),
            hostname_challenges: vec![HostnameChallengeGrant {
                listener: IngressRetirement {
                    route: Object {
                        collection: Collection::Permanent {
                            project: ProjectScope {
                                organisation_id: Uuid::from_u128(3),
                                project_id: Uuid::from_u128(4),
                            },
                            resource_kind: PermanentKind::Route,
                        },
                        id: Uuid::from_u128(5),
                    },
                    generation: 1,
                },
                attempt_id: Uuid::from_u128(6),
                hostname: "app.example.com".into(),
                addresses: vec![address],
                response: response.clone(),
            }],
            hostname_http: Vec::new(),
            hostname_https: Vec::new(),
        };
        let clock = FakeClock(boot, 0);
        let horizon = Horizon {
            boot,
            sent_nanos: 0,
            lease_deadline_nanos: 2_000_000_000,
        };
        let responder =
            ChallengeResponder::from_projection(node, &clock, horizon, &projection).unwrap();
        let path = format!("{PATH_PREFIX}{}", response.token());
        let host = "App.Example.com:80".parse().unwrap();
        assert_eq!(responder.acknowledgement(&clock), Some(1));
        assert_eq!(
            responder.answer(&clock, address, &Method::GET, &host, &path),
            Some(response.key_authorization())
        );
        for (addr, method, authority, path) in [
            (address, &Method::GET, "other.example.com", path.clone()),
            (address, &Method::GET, "app.example.com:81", path.clone()),
            (address, &Method::POST, "app.example.com", path.clone()),
            (
                address,
                &Method::GET,
                "app.example.com",
                format!("{path}?x=1"),
            ),
            (address, &Method::GET, "app.example.com", format!("{path}/")),
            (
                "192.0.2.2".parse().unwrap(),
                &Method::GET,
                "app.example.com",
                path.clone(),
            ),
        ] {
            assert!(responder
                .answer(&clock, addr, method, &authority.parse().unwrap(), &path)
                .is_none());
        }
        for expired in [
            FakeClock(boot, horizon.lease_deadline_nanos),
            FakeClock(Uuid::from_u128(7), 0),
        ] {
            assert_eq!(responder.acknowledgement(&expired), None);
            assert_eq!(
                responder.answer(&expired, address, &Method::GET, &host, &path),
                None
            );
        }
        assert!(ChallengeResponder::from_projection(
            NodeActor {
                incarnation: 2,
                ..node
            },
            &clock,
            horizon,
            &projection
        )
        .is_none());
        assert!(!format!("{projection:?}").contains(response.key_authorization()));
    }
}
