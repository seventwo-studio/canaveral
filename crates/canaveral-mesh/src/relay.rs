use crate::{
    admits, valid_endpoint, Adapter, AppliedRevision, ContinuousClock, Gate, Mesh, MeshError,
    NodeId, PeerIdentity, RevisionStore, Scope, Tick, MAX_PEERS,
};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

pub const MAX_DATAGRAM_BYTES: usize = 2048;
pub const MAX_REGISTRATION_TTL: Duration = Duration::from_secs(60);
pub const MAX_REGISTRATIONS: usize = MAX_PEERS;
pub const MAX_SOURCES: usize = 2048;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Pair([PeerIdentity; 2]);

impl Pair {
    /// The order of the returned peers is canonical and determines endpoint indices.
    pub fn new(first: PeerIdentity, second: PeerIdentity) -> Option<Self> {
        (first.node != second.node).then(|| Self([first.min(second), first.max(second)]))
    }

    pub fn peers(self) -> [PeerIdentity; 2] {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    FirstToSecond,
    SecondToFirst,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Registration {
    pub scope: Scope,
    pub relay: NodeId,
    pub revision: u64,
    pub pair: Pair,
    pub sequence: u64,
    pub listener: SocketAddr,
    pub endpoints: [SocketAddr; 2],
    pub deadline: Tick,
}

/// Implemented by the trusted control transport. Registration proof must
/// authorize the entire registration and demonstrate UDP return routability
/// for both endpoints from the specified listener. Endpoints must not be relay
/// listeners, including listeners on other relays. See the mesh contract.
pub trait RelayAuthority {
    type RegistrationProof;
    type RevocationProof;

    fn authorize_registration(
        &self,
        registration: &Registration,
        proof: &Self::RegistrationProof,
        now: Tick,
    ) -> bool;
    fn authorize_revoke(
        &self,
        relay: NodeId,
        scope: Scope,
        revision: u64,
        pair: Pair,
        proof: &Self::RevocationProof,
    ) -> bool;
}

/// One relay datagram as `Mesh::receive_relay` read it: the listener, the
/// source from receive metadata, its length in the caller's buffer, and the
/// adapter's admission generation at the read. Only the mesh makes one, and
/// `Relay::forward` consumes it, so a payload cannot be forwarded after the
/// admission it was read under has ended.
#[derive(Debug, Eq, PartialEq)]
pub struct RelayReceipt {
    pub(crate) listener: SocketAddr,
    pub(crate) source: SocketAddr,
    pub(crate) size: usize,
    pub(crate) admission: u64,
}

impl RelayReceipt {
    pub fn listener(&self) -> SocketAddr {
        self.listener
    }

    pub fn source(&self) -> SocketAddr {
        self.source
    }

    /// The payload's length at the start of the receive buffer.
    pub fn size(&self) -> usize {
        self.size
    }
}

/// One opaque datagram handed to native egress. The adapter checks both the
/// gate and this authorization again at the actual release boundary.
pub struct RelayDatagram<'a> {
    pub registration: Registration,
    pub enforced: AppliedRevision,
    pub gate: Gate,
    pub direction: Direction,
    pub destination: SocketAddr,
    pub payload: &'a [u8],
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Quota {
    pub packets: u32,
    pub bytes: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RelayLimits {
    pub per_pair: Quota,
    pub per_source: Quota,
    pub registrations: usize,
    pub sources: usize,
}

impl Default for RelayLimits {
    fn default() -> Self {
        Self {
            per_pair: Quota {
                packets: 512,
                bytes: 512 * 1024,
            },
            per_source: Quota {
                packets: 1024,
                bytes: 1024 * 1024,
            },
            registrations: MAX_REGISTRATIONS,
            sources: MAX_SOURCES,
        }
    }
}

#[derive(Debug)]
pub enum RelayError {
    Unauthorized,
    InvalidRegistration,
    StaleRegistration,
    Capacity,
    Mesh(MeshError),
}

impl std::fmt::Display for RelayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unauthorized => "relay control request is unauthorized",
            Self::InvalidRegistration => "relay registration is invalid",
            Self::StaleRegistration => "relay registration is stale or revoked",
            Self::Capacity => "relay registration capacity is exhausted",
            Self::Mesh(_) => "mesh adapter failed",
        })
    }
}

impl std::error::Error for RelayError {}

pub struct Relay<T> {
    authority: T,
    limits: RelayLimits,
    version: Option<(Scope, NodeId, AppliedRevision)>,
    registrations: BTreeMap<Pair, Binding>,
    listeners: BTreeMap<SocketAddr, Pair>,
    window: Option<u64>,
    by_pair: BTreeMap<Pair, Quota>,
    by_source: BTreeMap<IpAddr, Quota>,
}

struct Binding {
    generations: [u64; 2],
    registration: Option<Registration>,
}

impl<T: RelayAuthority> Relay<T> {
    pub fn new(authority: T, mut limits: RelayLimits) -> Self {
        limits.registrations = limits.registrations.min(MAX_REGISTRATIONS);
        limits.sources = limits.sources.min(MAX_SOURCES);
        Self {
            authority,
            limits,
            version: None,
            registrations: BTreeMap::new(),
            listeners: BTreeMap::new(),
            window: None,
            by_pair: BTreeMap::new(),
            by_source: BTreeMap::new(),
        }
    }

    pub fn register<A: Adapter, C: ContinuousClock, S: RevisionStore>(
        &mut self,
        mesh: &mut Mesh<A, C, S>,
        registration: Registration,
        proof: &T::RegistrationProof,
    ) -> Result<(), RelayError> {
        let now = mesh.clock.now();
        if registration.scope != mesh.scope
            || registration.relay != mesh.node
            || mesh.enforced().map(|stamp| stamp.revision) != Some(registration.revision)
            || registration.deadline <= now
            || registration.deadline - now > MAX_REGISTRATION_TTL
            || !valid_endpoint(registration.listener)
            || !registration.endpoints.into_iter().all(valid_endpoint)
            || same_destination(registration.endpoints[0], registration.endpoints[1])
            || registration
                .endpoints
                .into_iter()
                .any(|endpoint| same_destination(endpoint, registration.listener))
        {
            return Err(RelayError::InvalidRegistration);
        }
        let generations = mesh
            .relay_binding(registration.pair)
            .ok_or(RelayError::InvalidRegistration)?;
        if !self
            .authority
            .authorize_registration(&registration, proof, now)
        {
            return Err(RelayError::Unauthorized);
        }
        self.update_revision(mesh);
        if registration.endpoints.iter().any(|endpoint| {
            (mesh.listen.port() == endpoint.port()
                && (mesh.listen.ip().is_unspecified() || mesh.listen.ip() == endpoint.ip()))
                || self
                    .listeners
                    .keys()
                    .any(|listener| same_destination(*endpoint, *listener))
        }) || self
            .registrations
            .values()
            .filter_map(|binding| binding.registration)
            .any(|active| {
                active
                    .endpoints
                    .into_iter()
                    .any(|endpoint| same_destination(endpoint, registration.listener))
            })
        {
            return Err(RelayError::InvalidRegistration);
        }
        let pair = registration.pair;
        let old = match self
            .registrations
            .get(&pair)
            .map(|binding| binding.registration)
        {
            Some(Some(old)) if old.sequence < registration.sequence => Some(old),
            Some(_) => return Err(RelayError::StaleRegistration),
            None if self.registrations.len() >= self.limits.registrations => {
                return Err(RelayError::Capacity)
            }
            None => None,
        };
        if self
            .listeners
            .get(&registration.listener)
            .is_some_and(|&bound| bound != pair)
        {
            return Err(RelayError::InvalidRegistration);
        }
        if let Some(old) = old {
            Self::drop_egress(mesh, pair)?;
            self.listeners.remove(&old.listener);
        }
        self.listeners.insert(registration.listener, pair);
        self.registrations.insert(
            pair,
            Binding {
                generations,
                registration: Some(registration),
            },
        );
        Ok(())
    }

    pub fn revoke<A: Adapter, C: ContinuousClock, S: RevisionStore>(
        &mut self,
        mesh: &mut Mesh<A, C, S>,
        pair: Pair,
        proof: &T::RevocationProof,
    ) -> Result<(), RelayError> {
        let stamp = mesh.enforced().ok_or(RelayError::StaleRegistration)?;
        if !self
            .authority
            .authorize_revoke(mesh.node, mesh.scope, stamp.revision, pair, proof)
        {
            return Err(RelayError::Unauthorized);
        }
        self.update_revision(mesh);
        let generations = mesh
            .relay_binding(pair)
            .ok_or(RelayError::StaleRegistration)?;
        if let Some(old) = self
            .registrations
            .get(&pair)
            .and_then(|binding| binding.registration)
        {
            self.listeners.remove(&old.listener);
        }
        if !self.registrations.contains_key(&pair)
            && self.registrations.len() >= self.limits.registrations
        {
            return Err(RelayError::Capacity);
        }
        self.registrations.insert(
            pair,
            Binding {
                generations,
                registration: None,
            },
        );
        Self::drop_egress(mesh, pair)
    }

    /// Forward the datagram `receipt` describes, from the buffer
    /// `Mesh::receive_relay` filled. Sends at most one unchanged datagram
    /// and returns false for a dropped packet. A receipt from an admission
    /// that has since ended (closed, or replaced by a fresh admission) is
    /// dropped: its generation no longer matches the adapter's.
    pub fn forward<A: Adapter, C: ContinuousClock, S: RevisionStore>(
        &mut self,
        mesh: &mut Mesh<A, C, S>,
        receipt: RelayReceipt,
        buffer: &[u8],
    ) -> Result<bool, RelayError> {
        self.update_revision(mesh);
        if receipt.admission != mesh.adapter.admission() {
            return Ok(false);
        }
        let RelayReceipt {
            listener, source, ..
        } = receipt;
        let Some(payload) = buffer.get(..receipt.size) else {
            return Ok(false);
        };
        let now = mesh.clock.now();
        let (Some(gate), Some(enforced)) = (mesh.gate, mesh.enforced()) else {
            return Ok(false);
        };
        if payload.is_empty()
            || payload.len() > MAX_DATAGRAM_BYTES
            || !admits(now, Some(enforced), Some(gate))
        {
            return Ok(false);
        }
        let Some(registration) = self
            .listeners
            .get(&listener)
            .and_then(|pair| self.registrations.get(pair))
            .and_then(|binding| binding.registration)
            .filter(|registration| now < registration.deadline)
        else {
            return Ok(false);
        };
        let [first, second] = registration.endpoints;
        let (direction, destination) = if source == first {
            (Direction::FirstToSecond, second)
        } else if source == second {
            (Direction::SecondToFirst, first)
        } else {
            return Ok(false);
        };
        if !self.charge(now, registration.pair, source.ip(), payload.len() as u32) {
            return Ok(false);
        }
        mesh.adapter
            .send_relay(RelayDatagram {
                registration,
                enforced,
                gate,
                direction,
                destination,
                payload,
            })
            .map_err(|error| RelayError::Mesh(MeshError::Adapter(error)))
    }

    fn update_revision<A: Adapter, C: ContinuousClock, S: RevisionStore>(
        &mut self,
        mesh: &Mesh<A, C, S>,
    ) {
        let version = mesh.enforced().map(|stamp| (mesh.scope, mesh.node, stamp));
        if self.version == version {
            return;
        }
        let same_mesh = self
            .version
            .zip(version)
            .is_some_and(|(previous, next)| (previous.0, previous.1) == (next.0, next.1));
        if same_mesh {
            self.registrations
                .retain(|pair, binding| mesh.relay_binding(*pair) == Some(binding.generations));
            self.listeners
                .retain(|_, pair| self.registrations.contains_key(pair));
        } else {
            self.registrations.clear();
            self.listeners.clear();
        }
        self.version = version;
    }

    fn drop_egress<A: Adapter, C: ContinuousClock, S: RevisionStore>(
        mesh: &mut Mesh<A, C, S>,
        pair: Pair,
    ) -> Result<(), RelayError> {
        if let Err(error) = mesh.adapter.revoke_relay(pair) {
            // An uncertain native revoke must never be followed by reopening
            // the old revision's gate.
            mesh.invalidate().map_err(RelayError::Mesh)?;
            return Err(RelayError::Mesh(MeshError::Adapter(error)));
        }
        Ok(())
    }

    fn charge(&mut self, now: Tick, pair: Pair, source: IpAddr, bytes: u32) -> bool {
        let window = now.as_secs();
        if self.window != Some(window) {
            self.by_pair.clear();
            self.by_source.clear();
            self.window = Some(window);
        }
        if (self.by_pair.len() >= self.limits.registrations && !self.by_pair.contains_key(&pair))
            || (self.by_source.len() >= self.limits.sources
                && !self.by_source.contains_key(&source))
        {
            return false;
        }
        let pair_usage = self.by_pair.get(&pair).copied().unwrap_or_default();
        let source_usage = self.by_source.get(&source).copied().unwrap_or_default();
        let Some(pair_next) = increment(pair_usage, self.limits.per_pair, bytes) else {
            return false;
        };
        let Some(source_next) = increment(source_usage, self.limits.per_source, bytes) else {
            return false;
        };
        self.by_pair.insert(pair, pair_next);
        self.by_source.insert(source, source_next);
        true
    }
}

fn increment(used: Quota, limit: Quota, bytes: u32) -> Option<Quota> {
    let packets = used.packets.checked_add(1)?;
    let bytes = used.bytes.checked_add(bytes)?;
    (packets <= limit.packets && bytes <= limit.bytes).then_some(Quota { packets, bytes })
}

fn same_destination(left: SocketAddr, right: SocketAddr) -> bool {
    left.ip() == right.ip() && left.port() == right.port()
}
