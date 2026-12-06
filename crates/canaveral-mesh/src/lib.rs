//! Platform-neutral peer admission, path selection and opaque relay forwarding.
#![forbid(unsafe_code)]

mod journal;
pub mod memory;
mod path;
mod relay;

pub use journal::{FileRevisionStore, RevisionState, RevisionStore};
pub use path::{Path, PathEvidence, DIRECT_FRESHNESS, PATH_HOLD_DOWN};
pub use relay::{
    Direction, Pair, Quota, Registration, Relay, RelayAuthority, RelayDatagram, RelayError,
    RelayLimits, MAX_DATAGRAM_BYTES, MAX_REGISTRATIONS, MAX_REGISTRATION_TTL, MAX_SOURCES,
};

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use uuid::Uuid;

pub type NodeId = Uuid;
pub type InstallationId = Uuid;
pub type PublicKey = [u8; 32];
pub type Tick = Duration;

pub const MAX_PEERS: usize = 1024;
pub const MAX_ADDRESSES: usize = 32;
pub const MAX_ENDPOINTS: usize = 16;
pub const MAX_ROTATION_OVERLAP: Duration = Duration::from_secs(30);

/// Time since this machine booted, including suspend. Deadlines are local to
/// this clock and must be discarded on reboot.
pub trait ContinuousClock {
    fn now(&self) -> Tick;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Scope {
    pub installation: InstallationId,
    pub epoch: u64,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AppliedRevision {
    pub epoch: u64,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Gate {
    pub deadline: Tick,
    pub required_revision: u64,
    pub epoch: u64,
}

pub fn admits(now: Tick, enforced: Option<AppliedRevision>, gate: Option<Gate>) -> bool {
    gate.zip(enforced).is_some_and(|(gate, enforced)| {
        now < gate.deadline
            && enforced.epoch == gate.epoch
            && enforced.revision >= gate.required_revision
    })
}

pub struct InterfaceConfig {
    pub scope: Scope,
    pub node: NodeId,
    pub private_key: [u8; 32],
    pub overlay_addresses: BTreeSet<IpAddr>,
    pub listen: SocketAddr,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PeerIdentity {
    pub node: NodeId,
    pub incarnation: u64,
    pub public_key: PublicKey,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rotation {
    pub previous_key: PublicKey,
    pub deadline: Tick,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Peer {
    pub identity: PeerIdentity,
    pub overlay_addresses: BTreeSet<IpAddr>,
    pub candidate_endpoints: BTreeSet<SocketAddr>,
    pub may_relay: bool,
    pub rotation: Option<Rotation>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerPlan {
    pub installation: InstallationId,
    pub epoch: u64,
    pub revision: u64,
    pub peers: BTreeMap<NodeId, Peer>,
}

impl PeerPlan {
    pub fn stamp(&self) -> AppliedRevision {
        AppliedRevision {
            epoch: self.epoch,
            revision: self.revision,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PeerStats {
    pub received_bytes: u64,
    pub sent_bytes: u64,
    pub last_handshake: Option<Tick>,
}

/// The native adapter owns the interface, packet gate and final relay egress.
/// It must implement the failure, queue and read-back semantics in the mesh contract.
pub trait Adapter {
    fn configure(&mut self, config: &InterfaceConfig) -> io::Result<()>;
    fn set_gate(&mut self, gate: Option<Gate>) -> io::Result<()>;
    fn install(&mut self, plan: &PeerPlan) -> io::Result<()>;
    fn read_back(&self) -> io::Result<Option<PeerPlan>>;
    fn peer_stats(&self, peer: PeerIdentity) -> io::Result<Option<PeerStats>>;
    fn set_path(&mut self, peer: PeerIdentity, path: Option<Path>) -> io::Result<()>;
    fn revoke_relay(&mut self, pair: Pair) -> io::Result<()>;
    fn send_relay(&mut self, packet: RelayDatagram<'_>) -> io::Result<bool>;
}

#[derive(Debug)]
pub enum MeshError {
    WrongScope,
    StaleRevision,
    InvalidPlan,
    InvalidEvidence,
    ReadBackMismatch,
    Adapter(io::Error),
    Journal(io::Error),
}

impl std::fmt::Display for MeshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::WrongScope => "mesh scope differs",
            Self::StaleRevision => "mesh revision is stale",
            Self::InvalidPlan => "mesh plan is invalid",
            Self::InvalidEvidence => "mesh path evidence is invalid",
            Self::ReadBackMismatch => "mesh adapter read-back differs",
            Self::Adapter(_) => "mesh adapter failed",
            Self::Journal(_) => "mesh revision store failed",
        })
    }
}

impl std::error::Error for MeshError {}

pub struct Mesh<A, C, S> {
    adapter: A,
    clock: C,
    store: S,
    scope: Scope,
    node: NodeId,
    local_addresses: BTreeSet<IpAddr>,
    state: RevisionState,
    verified: Option<PeerPlan>,
    gate: Option<Gate>,
    paths: BTreeMap<NodeId, path::Selection>,
}

impl<A: Adapter, C: ContinuousClock, S: RevisionStore> Mesh<A, C, S> {
    pub fn new(
        mut adapter: A,
        clock: C,
        mut store: S,
        config: InterfaceConfig,
    ) -> Result<Self, MeshError> {
        adapter.set_gate(None).map_err(MeshError::Adapter)?;
        let mut state = store
            .load()
            .and_then(RevisionState::validate)
            .map_err(MeshError::Journal)?;
        if state.scope.installation != config.scope.installation
            || state.node != config.node
            || state.scope.epoch > config.scope.epoch
        {
            return Err(MeshError::WrongScope);
        }
        if config.overlay_addresses.is_empty()
            || config.overlay_addresses.len() > MAX_ADDRESSES
            || config.overlay_addresses.iter().any(|&ip| !valid_ip(ip))
        {
            return Err(MeshError::InvalidPlan);
        }
        if state.scope.epoch < config.scope.epoch {
            state = RevisionState::empty(config.scope, config.node);
            store.save(state).map_err(MeshError::Journal)?;
        }
        adapter.configure(&config).map_err(MeshError::Adapter)?;
        Ok(Self {
            adapter,
            clock,
            store,
            scope: config.scope,
            node: config.node,
            local_addresses: config.overlay_addresses,
            state,
            verified: None,
            gate: None,
            paths: BTreeMap::new(),
        })
    }

    pub fn apply(&mut self, plan: PeerPlan) -> Result<AppliedRevision, MeshError> {
        if plan.installation != self.scope.installation || plan.epoch != self.scope.epoch {
            return Err(MeshError::WrongScope);
        }
        if self.state.floor.is_some_and(|floor| plan.revision <= floor) {
            return Err(MeshError::StaleRevision);
        }
        self.validate(&plan)?;
        let gate = self.gate.take();
        // Take live authority away before any mutation whose outcome could be uncertain.
        let previous = self.verified.take();
        let paths = std::mem::take(&mut self.paths);
        self.adapter.set_gate(None).map_err(MeshError::Adapter)?;
        self.state.floor = Some(plan.revision);
        self.store.save(self.state).map_err(MeshError::Journal)?;
        self.adapter.install(&plan).map_err(MeshError::Adapter)?;
        if self
            .adapter
            .read_back()
            .map_err(MeshError::Adapter)?
            .as_ref()
            != Some(&plan)
        {
            return Err(MeshError::ReadBackMismatch);
        }
        self.state.applied = Some(plan.revision);
        self.store.save(self.state).map_err(MeshError::Journal)?;
        // Native install clears path selection. Restore only paths whose bindings
        // still validate against the confirmed plan, while the gate is closed.
        let mut retained = BTreeMap::new();
        if let Some(previous) = previous {
            for (id, mut selection) in paths {
                if let Some(peer) = plan.peers.get(&id).filter(|peer| {
                    previous
                        .peers
                        .get(&id)
                        .is_some_and(|old| peer.identity == old.identity)
                }) {
                    selection.retain_candidates(peer, &plan);
                    self.adapter
                        .set_path(peer.identity, selection.current())
                        .map_err(MeshError::Adapter)?;
                    retained.insert(id, selection);
                }
            }
        }
        let gate = gate.filter(|gate| self.clock.now() < gate.deadline);
        self.adapter.set_gate(gate).map_err(MeshError::Adapter)?;
        let stamp = plan.stamp();
        self.verified = Some(plan);
        self.paths = retained;
        self.gate = gate;
        Ok(stamp)
    }

    pub fn set_gate(&mut self, gate: Option<Gate>) -> Result<(), MeshError> {
        if gate.is_some_and(|gate| gate.epoch != self.scope.epoch) {
            return Err(MeshError::WrongScope);
        }
        self.gate = None;
        self.adapter
            .set_gate(gate.filter(|_| self.verified.is_some()))
            .map_err(MeshError::Adapter)?;
        self.gate = gate;
        Ok(())
    }

    pub fn enforced(&self) -> Option<AppliedRevision> {
        self.verified.as_ref().map(PeerPlan::stamp)
    }

    pub fn peer(&self, peer: NodeId) -> Option<&Peer> {
        self.verified.as_ref()?.peers.get(&peer)
    }

    pub fn peer_stats(&self, peer: NodeId) -> Result<Option<PeerStats>, MeshError> {
        match self.peer(peer) {
            Some(peer) => self
                .adapter
                .peer_stats(peer.identity)
                .map_err(MeshError::Adapter),
            None => Ok(None),
        }
    }

    pub fn observe_path(&mut self, evidence: PathEvidence) -> Result<(), MeshError> {
        let plan = self.verified.as_ref().ok_or(MeshError::InvalidEvidence)?;
        let peer = plan
            .peers
            .get(&evidence.peer.node)
            .ok_or(MeshError::InvalidEvidence)?;
        let now = self.clock.now();
        if evidence.scope != self.scope
            || evidence.revision != plan.revision
            || evidence.peer != peer.identity
            || evidence.sent_at > now
            || now - evidence.sent_at >= DIRECT_FRESHNESS
            || !path::is_candidate(peer, plan, evidence.path)
        {
            return Err(MeshError::InvalidEvidence);
        }
        self.paths
            .entry(peer.identity.node)
            .or_default()
            .observe(evidence.path, evidence.sent_at);
        self.refresh_path(peer.identity.node)?;
        Ok(())
    }

    pub fn refresh_path(&mut self, node: NodeId) -> Result<Option<Path>, MeshError> {
        let identity = self.peer(node).ok_or(MeshError::InvalidEvidence)?.identity;
        let selection = self.paths.entry(node).or_default();
        let now = self.clock.now();
        let path = selection.choose(now);
        if path != selection.current() {
            if let Err(error) = self.adapter.set_path(identity, path) {
                self.set_gate(None)?;
                return Err(MeshError::Adapter(error));
            }
            selection.commit(now, path);
        }
        Ok(path)
    }

    fn validate(&self, plan: &PeerPlan) -> Result<(), MeshError> {
        if plan.peers.len() > MAX_PEERS {
            return Err(MeshError::InvalidPlan);
        }
        let now = self.clock.now();
        let mut addresses = self.local_addresses.clone();
        let mut keys = BTreeSet::new();
        for (&node, peer) in &plan.peers {
            let identity = peer.identity;
            if identity.node != node
                || node == self.node
                || identity.public_key == [0; 32]
                || !keys.insert(identity.public_key)
                || peer.overlay_addresses.is_empty()
                || peer.overlay_addresses.len() > MAX_ADDRESSES
                || peer.candidate_endpoints.len() > MAX_ENDPOINTS
                || peer
                    .overlay_addresses
                    .iter()
                    .any(|&ip| !valid_ip(ip) || !addresses.insert(ip))
                || peer
                    .candidate_endpoints
                    .iter()
                    .any(|&endpoint| !valid_endpoint(endpoint))
            {
                return Err(MeshError::InvalidPlan);
            }
            let old = self.peer(node);
            if old.is_some_and(|old| {
                old.identity.incarnation > identity.incarnation
                    || (old.identity.incarnation != identity.incarnation
                        && old.identity.public_key == identity.public_key)
                    || old
                        .rotation
                        .is_some_and(|rotation| rotation.previous_key == identity.public_key)
            }) {
                return Err(MeshError::InvalidPlan);
            }
            if let Some(rotation) = peer.rotation {
                let fresh = old.is_some_and(|old| {
                    old.identity.incarnation == identity.incarnation
                        && old.overlay_addresses == peer.overlay_addresses
                        && old.identity.public_key == rotation.previous_key
                        && rotation.previous_key != identity.public_key
                        && now < rotation.deadline
                        && rotation.deadline - now <= MAX_ROTATION_OVERLAP
                });
                let carried = old.is_some_and(|old| {
                    old.identity == identity
                        && old.overlay_addresses == peer.overlay_addresses
                        && old.rotation.is_some_and(|old| {
                            old.previous_key == rotation.previous_key
                                && old.deadline >= rotation.deadline
                        })
                });
                if !keys.insert(rotation.previous_key) || !(fresh || carried) {
                    return Err(MeshError::InvalidPlan);
                }
            }
        }
        Ok(())
    }
}

fn valid_ip(ip: IpAddr) -> bool {
    !ip.is_unspecified()
        && !ip.is_multicast()
        && !matches!(ip, IpAddr::V4(ip) if ip.is_broadcast())
        && !matches!(ip, IpAddr::V6(ip) if ip.to_ipv4_mapped().is_some())
}

fn valid_endpoint(endpoint: SocketAddr) -> bool {
    valid_ip(endpoint.ip()) && endpoint.port() != 0
}
