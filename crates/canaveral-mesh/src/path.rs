use crate::{valid_endpoint, Peer, PeerIdentity, PeerPlan, Scope, Tick};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

pub const PATH_HOLD_DOWN: Duration = Duration::from_secs(5);
pub const DIRECT_FRESHNESS: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Path {
    Direct(SocketAddr),
    Relay {
        relay: PeerIdentity,
        endpoint: SocketAddr,
    },
}

/// A trusted transport's result of a fresh, bidirectional authenticated probe
/// for `peer`, bound to the exact path and plan. For a relay path this includes
/// proof that the pair is registered on that relay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PathEvidence {
    pub scope: Scope,
    pub revision: u64,
    pub peer: PeerIdentity,
    pub path: Path,
    pub sent_at: Tick,
}

pub(crate) fn is_candidate(peer: &Peer, plan: &PeerPlan, path: Path) -> bool {
    match path {
        Path::Direct(endpoint) => peer.candidate_endpoints.contains(&endpoint),
        Path::Relay { relay, endpoint } => {
            peer.may_relay
                && peer.identity.node != relay.node
                && valid_endpoint(endpoint)
                && plan
                    .peers
                    .get(&relay.node)
                    .is_some_and(|candidate| candidate.identity == relay)
        }
    }
}

#[derive(Default)]
pub(crate) struct Selection {
    direct: BTreeMap<SocketAddr, Tick>,
    relay: Option<(Path, Tick)>,
    current: Option<Path>,
    changed_at: Option<Tick>,
}

impl Selection {
    pub fn current(&self) -> Option<Path> {
        self.current
    }

    pub fn retain_candidates(&mut self, peer: &Peer, plan: &PeerPlan) {
        self.direct
            .retain(|endpoint, _| is_candidate(peer, plan, Path::Direct(*endpoint)));
        // A live relay registration is bound to the old revision.
        self.relay = None;
        self.current = self
            .current
            .filter(|path| matches!(path, Path::Direct(_)) && is_candidate(peer, plan, *path));
    }

    pub fn observe(&mut self, path: Path, sent_at: Tick) {
        match path {
            Path::Direct(endpoint) => {
                let seen = self.direct.entry(endpoint).or_default();
                *seen = (*seen).max(sent_at);
            }
            Path::Relay { .. } => {
                if self.relay.is_none_or(|(_, seen)| sent_at > seen) {
                    self.relay = Some((path, sent_at));
                }
            }
        }
    }

    pub fn choose(&self, now: Tick) -> Option<Path> {
        if self
            .changed_at
            .is_some_and(|then| now.saturating_sub(then) < PATH_HOLD_DOWN)
        {
            return self.current;
        }
        let fresh = |seen| now.saturating_sub(seen) < DIRECT_FRESHNESS;
        if let Some(Path::Direct(endpoint)) = self.current {
            if self.direct.get(&endpoint).copied().is_some_and(fresh) {
                return self.current;
            }
        }
        self.direct
            .iter()
            .find(|(_, seen)| fresh(**seen))
            .map(|(&endpoint, _)| Path::Direct(endpoint))
            .or_else(|| {
                self.relay
                    .filter(|(_, seen)| fresh(*seen))
                    .map(|(path, _)| path)
            })
    }

    pub fn commit(&mut self, now: Tick, path: Option<Path>) {
        self.changed_at = Some(now);
        self.current = path;
    }
}
