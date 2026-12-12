//! Platform-neutral peer admission, path selection and opaque relay forwarding.
#![deny(unsafe_code)]

mod file_lock;
mod journal;
#[cfg(any(target_os = "linux", test))]
pub mod linux;
#[cfg(not(any(target_os = "linux", test)))]
pub mod linux {}
#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), test))]
pub mod macos;
#[cfg(not(any(all(target_os = "macos", target_arch = "aarch64"), test)))]
pub mod macos {}
pub mod memory;
mod path;
mod relay;

pub use journal::{FileRevisionStore, RevisionState, RevisionStore, RotationRecord};
pub use path::{Path, PathEvidence, DIRECT_FRESHNESS, PATH_HOLD_DOWN};
pub use relay::{
    Direction, Pair, Quota, Registration, Relay, RelayAuthority, RelayDatagram, RelayError,
    RelayLimits, RelayReceipt, MAX_DATAGRAM_BYTES, MAX_REGISTRATIONS, MAX_REGISTRATION_TTL,
    MAX_SOURCES,
};

use serde::{Deserialize, Serialize};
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
/// Project slices one peer may route.
pub const MAX_PROJECT_PREFIXES: usize = 8;
pub const MAX_ENDPOINTS: usize = 16;
pub const MAX_ROTATION_OVERLAP: Duration = Duration::from_secs(30);
/// Inner packet MTU of the overlay interface on every platform, so a packet one
/// node accepts fits every peer. It is the IPv6 minimum. The encrypted datagram
/// is at most 80 bytes larger over an IPv6 underlay, so any underlay path of
/// 1,360 bytes or more carries it. Adapters set it and refuse to grant
/// admission while their interface reports another value.
pub const MESH_MTU: u16 = 1280;

/// Time since this machine booted, including suspend. Deadlines are local to
/// this clock and must be discarded on reboot.
pub trait ContinuousClock {
    fn now(&self) -> Tick;
    /// Stable across daemon restarts within this boot and distinct on every reboot.
    fn boot_id(&self) -> Uuid;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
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

#[cfg(any(test, target_os = "linux"))]
fn live_gate_readback(
    now: Tick,
    expected_stamp: Option<AppliedRevision>,
    expected: Gate,
    stamp: Option<AppliedRevision>,
    observed: Gate,
) -> bool {
    stamp == expected_stamp && observed == expected && admits(now, stamp, Some(observed))
}

#[test]
fn live_gate_readback_refuses_closed_expired_or_changed_kernel_state() {
    let stamp = Some(AppliedRevision {
        epoch: 2,
        revision: 3,
    });
    let gate = Gate {
        deadline: Tick::from_secs(20),
        epoch: 2,
        required_revision: 3,
    };
    let now = Tick::from_secs(10);
    assert!(live_gate_readback(now, stamp, gate, stamp, gate));
    assert!(!live_gate_readback(gate.deadline, stamp, gate, stamp, gate));
    assert!(!live_gate_readback(now, stamp, gate, None, gate));
    for changed in [
        Gate {
            deadline: Tick::ZERO,
            ..gate
        },
        Gate {
            deadline: Tick::from_secs(21),
            ..gate
        },
        Gate { epoch: 1, ..gate },
        Gate {
            required_revision: 2,
            ..gate
        },
    ] {
        assert!(!live_gate_readback(now, stamp, gate, stamp, changed));
    }
}

pub(crate) fn continuous_grant(
    now: Tick,
    stamp: Option<AppliedRevision>,
    previous: Option<Gate>,
    next: Option<Gate>,
) -> bool {
    admits(now, stamp, previous) && admits(now, stamp, next)
}

/// A WireGuard private key that is overwritten with zeroes when dropped. It
/// has no `Copy`, `Clone` or revealing `Debug`, so the configuration
/// holds the one copy the caller handed over.
pub struct PrivateKey(zeroize::Zeroizing<[u8; 32]>);

impl PrivateKey {
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(zeroize::Zeroizing::new(bytes))
    }

    /// Borrow the key bytes. Adapters pass them to the native tunnel only.
    pub fn expose(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for PrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PrivateKey(redacted)")
    }
}

pub struct InterfaceConfig {
    pub scope: Scope,
    pub node: NodeId,
    pub private_key: PrivateKey,
    pub overlay_addresses: BTreeSet<IpAddr>,
    pub listen: SocketAddr,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct PeerIdentity {
    pub node: NodeId,
    pub incarnation: u64,
    pub public_key: PublicKey,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rotation {
    /// Committed revision that introduced this rotation.
    pub id: u64,
    pub previous_key: PublicKey,
    pub max_overlap: Duration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Grace {
    pub previous_key: PublicKey,
    pub deadline: Tick,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EnforcedPeer {
    pub allowed_addresses: BTreeSet<IpAddr>,
    pub project_prefixes: BTreeSet<ProjectPrefix>,
    pub grace: Option<Grace>,
}

/// Observable native state. Keys and addresses are read from the tunnel, and
/// stamp and grace from the enforcement gate and its configured exceptions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Enforcement {
    pub stamp: AppliedRevision,
    pub peers: BTreeMap<PublicKey, EnforcedPeer>,
}

/// A /26 committed project slice. This type carries only routable bases
/// in the installation's dedicated project pool.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "std::net::Ipv4Addr", into = "std::net::Ipv4Addr")]
pub struct ProjectPrefix(std::net::Ipv4Addr);

impl ProjectPrefix {
    pub const LENGTH: u8 = 26;

    pub fn contains(self, address: IpAddr) -> bool {
        matches!(address, IpAddr::V4(address) if u32::from(address) & !63 == u32::from(self.0))
    }
}

impl TryFrom<std::net::Ipv4Addr> for ProjectPrefix {
    type Error = &'static str;

    fn try_from(address: std::net::Ipv4Addr) -> Result<Self, Self::Error> {
        let base = u32::from(address);
        if base & 63 != 0 || !(0x0a80_0000..0x0a90_0000).contains(&base) {
            return Err("not an aligned project prefix");
        }
        Ok(Self(address))
    }
}

impl From<ProjectPrefix> for std::net::Ipv4Addr {
    fn from(prefix: ProjectPrefix) -> Self {
        prefix.0
    }
}

/// Validate before projecting a native prefix to an exact overlay address.
pub fn require_host_prefix(address: IpAddr, prefix_len: u8) -> io::Result<()> {
    let expected = if address.is_ipv4() { 32 } else { 128 };
    if prefix_len != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "native overlay entry is not a host prefix",
        ));
    }
    Ok(())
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
    pub project_prefixes: BTreeMap<NodeId, BTreeSet<ProjectPrefix>>,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdapterCapabilities {
    pub receive_only_key_overlap: bool,
    /// True when the kernel enforces the grant deadline at the last release
    /// point without the daemon, so a stalled or dead daemon cannot send
    /// after it. When false, the userspace packet driver checks the deadline
    /// before each send: a driver that is not scheduled sends nothing, but a
    /// stall between that check and the send syscall can let one datagram per
    /// in-flight send leave after the deadline. Receivers that have applied
    /// the revocation reject it. For such a node, the lease model's network
    /// exclusion therefore rests on every other node having applied the
    /// revocation or run out of lease, never on this node's own deadline.
    pub deadline_in_kernel: bool,
}

/// A running userspace packet thread started by [`Adapter::packet_driver`].
/// Dropping the handle stops the thread and waits for it.
pub struct PacketDriver {
    stop: Option<Box<dyn FnOnce() + Send>>,
    thread: Option<std::thread::JoinHandle<io::Result<()>>>,
}

impl PacketDriver {
    /// Run `run` on a new named thread. `stop` must make `run` return promptly.
    pub fn spawn(
        name: &str,
        stop: impl FnOnce() + Send + 'static,
        run: impl FnOnce() -> io::Result<()> + Send + 'static,
    ) -> io::Result<Self> {
        let thread = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(run)?;
        Ok(Self {
            stop: Some(Box::new(stop)),
            thread: Some(thread),
        })
    }

    /// True once the thread has returned, after an error or a panic included.
    pub fn is_finished(&self) -> bool {
        self.thread
            .as_ref()
            .is_none_or(std::thread::JoinHandle::is_finished)
    }

    /// Stop the thread and report how it ended. A panic is reported as an error.
    pub fn stop(mut self) -> io::Result<()> {
        self.finish()
    }

    fn finish(&mut self) -> io::Result<()> {
        if let Some(stop) = self.stop.take() {
            stop();
        }
        match self.thread.take().map(std::thread::JoinHandle::join) {
            None => Ok(()),
            Some(Ok(result)) => result,
            Some(Err(_)) => Err(io::Error::other("mesh packet driver panicked")),
        }
    }
}

impl Drop for PacketDriver {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

/// The native adapter owns the interface, packet gate and final relay egress.
/// It must implement the failure, queue and read-back semantics in the mesh contract.
pub trait Adapter {
    fn capabilities(&self) -> AdapterCapabilities;
    fn configure(&mut self, config: &InterfaceConfig) -> io::Result<()>;
    /// Renew a still-admitting grant for the installed stamp in place. A closed
    /// or expired grant must invalidate queued admissions before opening again.
    fn set_gate(&mut self, gate: Option<Gate>) -> io::Result<()>;
    fn install(&mut self, enforcement: &Enforcement) -> io::Result<()>;
    /// Read the native projection, including the exact overlay and project routes.
    fn read_back(&self) -> io::Result<Option<Enforcement>>;
    /// Check, read-only, the host configuration the adapter depends on but
    /// does not install. An error [`NeedsOperator::is`] marks cannot be
    /// repaired by reinstalling the projection.
    fn check_host(&self) -> io::Result<()> {
        Ok(())
    }
    fn peer_stats(&self, peer: PeerIdentity) -> io::Result<Option<PeerStats>>;
    fn kernel_endpoints(&self) -> io::Result<BTreeMap<PublicKey, Option<SocketAddr>>>;
    fn set_path(&mut self, peer: PeerIdentity, path: Option<Path>) -> io::Result<()>;
    fn bind_relay(&mut self, listener: SocketAddr) -> io::Result<()>;
    fn receive_relay(
        &self,
        listener: SocketAddr,
        buffer: &mut [u8],
    ) -> io::Result<Option<(usize, SocketAddr)>>;
    fn revoke_relay(&mut self, pair: Pair) -> io::Result<()>;
    fn send_relay(&mut self, packet: RelayDatagram<'_>) -> io::Result<bool>;
    /// The admission generation: it changes whenever admission closes or a
    /// fresh admission opens, and never on an in-place renewal. A relay
    /// receipt carries the value from its read.
    fn admission(&self) -> u64;
    /// Close admission and remove owned native resources, including after a
    /// prior teardown was interrupted.
    fn uninstall(&mut self) -> io::Result<()>;
    /// Start the thread that moves packets when the adapter does so in
    /// userspace. Encryption and release happen only on that thread. Returns
    /// `None` when the kernel moves packets. A driver that fails or panics
    /// closes admission before it returns.
    fn packet_driver(&mut self) -> io::Result<Option<PacketDriver>> {
        Ok(None)
    }
}

#[derive(Debug)]
pub enum MeshError {
    WrongScope,
    StaleRevision,
    InvalidPlan,
    UnsupportedPlan,
    InvalidEvidence,
    ReadBackMismatch,
    Adapter(io::Error),
    Journal(io::Error),
    /// Host configuration changed in a way only an operator can restore.
    NeedsOperator(io::Error),
}

/// Host configuration the adapter depends on but does not own changed, such
/// as the WireGuard listen port or mark or an unrecognised route through the
/// tunnel. Reinstalling the projection cannot restore it and would rewrite
/// peers and routes on every attempt; an operator has to.
#[derive(Debug)]
pub struct NeedsOperator(pub String);

impl NeedsOperator {
    pub fn error(kind: io::ErrorKind, message: impl Into<String>) -> io::Error {
        io::Error::new(kind, Self(message.into()))
    }

    pub fn is(error: &io::Error) -> bool {
        error.get_ref().is_some_and(|inner| inner.is::<Self>())
    }
}

impl std::fmt::Display for NeedsOperator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NeedsOperator {}

impl std::fmt::Display for MeshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::WrongScope => "mesh scope differs",
            Self::StaleRevision => "mesh revision is stale",
            Self::InvalidPlan => "mesh plan is invalid",
            Self::UnsupportedPlan => "mesh adapter cannot enforce the requested plan",
            Self::InvalidEvidence => "mesh path evidence is invalid",
            Self::ReadBackMismatch => "mesh adapter read-back differs",
            Self::Adapter(_) => "mesh adapter failed",
            Self::Journal(_) => "mesh revision store failed",
            Self::NeedsOperator(_) => "mesh host configuration needs an operator",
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
    listen: SocketAddr,
    local_addresses: BTreeSet<IpAddr>,
    state: RevisionState,
    verified: Option<PeerPlan>,
    repair: Option<Repair>,
    relay_generations: BTreeMap<NodeId, u64>,
    gate: Option<Gate>,
    paths: BTreeMap<NodeId, path::Selection>,
}

struct Repair {
    plan: PeerPlan,
    cause: Option<MeshError>,
}

impl<A: Adapter, C: ContinuousClock, S: RevisionStore> Mesh<A, C, S> {
    pub fn new(
        mut adapter: A,
        clock: C,
        open_store: impl FnOnce() -> io::Result<S>,
        config: InterfaceConfig,
    ) -> Result<Self, MeshError> {
        adapter.set_gate(None).map_err(MeshError::Adapter)?;
        let mut store = open_store().map_err(MeshError::Journal)?;
        let mut state = store.load().map_err(MeshError::Journal)?;
        state.validate().map_err(MeshError::Journal)?;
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
            store.save(state.clone()).map_err(MeshError::Journal)?;
        }
        adapter.configure(&config).map_err(MeshError::Adapter)?;
        Ok(Self {
            adapter,
            clock,
            store,
            scope: config.scope,
            node: config.node,
            listen: config.listen,
            local_addresses: config.overlay_addresses,
            state,
            verified: None,
            repair: None,
            relay_generations: BTreeMap::new(),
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
        let (enforcement, rotations) = self.project(&plan)?;
        self.check_host()?;
        let gate = self.gate.take();
        // Take live authority away before any mutation whose outcome could be uncertain.
        let previous = self.verified.take();
        self.repair = None;
        let paths = std::mem::take(&mut self.paths);
        self.adapter.set_gate(None).map_err(MeshError::Adapter)?;
        self.state.floor = Some(plan.revision);
        self.state.rotations = rotations;
        self.state.projection = Some(journal::Projection {
            peers: enforcement
                .peers
                .iter()
                .map(|(&key, peer)| (key, peer.clone()))
                .collect(),
            repairing: false,
        });
        // Keep the reservation in memory on an uncertain save as well.
        self.store
            .save(self.state.clone())
            .map_err(MeshError::Journal)?;
        self.install_projection(&enforcement)?;
        self.state.applied = Some(plan.revision);
        self.store
            .save(self.state.clone())
            .map_err(MeshError::Journal)?;
        // Native install clears path selection. Restore only paths whose bindings
        // still validate against the confirmed plan, while the gate is closed.
        let mut retained = BTreeMap::new();
        if let Some(previous) = &previous {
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
        self.relay_generations = plan
            .peers
            .values()
            .filter(|peer| peer.may_relay)
            .map(|peer| {
                let node = peer.identity.node;
                let generation = previous
                    .as_ref()
                    .and_then(|previous| previous.peers.get(&node))
                    .filter(|old| old.identity == peer.identity && old.may_relay)
                    .and_then(|_| self.relay_generations.get(&node).copied())
                    .unwrap_or(stamp.revision);
                (node, generation)
            })
            .collect();
        self.verified = Some(plan);
        self.paths = retained;
        self.gate = gate;
        Ok(stamp)
    }

    fn check_projection(&self, expected: &Enforcement) -> Result<(), MeshError> {
        if self
            .adapter
            .read_back()
            .map_err(MeshError::Adapter)?
            .as_ref()
            == Some(expected)
        {
            Ok(())
        } else {
            Err(MeshError::ReadBackMismatch)
        }
    }

    fn install_projection(&mut self, enforcement: &Enforcement) -> Result<(), MeshError> {
        self.adapter
            .install(enforcement)
            .map_err(MeshError::Adapter)?;
        self.check_projection(enforcement)
    }

    fn recorded_projection(&self, stamp: AppliedRevision) -> Result<Enforcement, MeshError> {
        let projection = self
            .state
            .projection
            .as_ref()
            .filter(|_| {
                self.state.floor == Some(stamp.revision) && self.state.applied == self.state.floor
            })
            .ok_or(MeshError::ReadBackMismatch)?;
        Ok(Enforcement {
            stamp,
            peers: projection.peers.iter().cloned().collect(),
        })
    }

    fn check_live_projection(&self) -> Result<(), MeshError> {
        self.verified.as_ref().map_or(Ok(()), |plan| {
            self.check_projection(&self.recorded_projection(plan.stamp())?)
        })
    }

    fn check_host(&self) -> Result<(), MeshError> {
        match self.adapter.check_host() {
            Err(error) if NeedsOperator::is(&error) => Err(MeshError::NeedsOperator(error)),
            // Anything else surfaces in the install that follows.
            _ => Ok(()),
        }
    }

    fn begin_repair(&mut self, cause: MeshError) {
        if let Some(plan) = self.verified.take() {
            self.repair = Some(Repair {
                plan,
                cause: Some(cause),
            });
        }
        self.gate = None;
        self.paths.clear();
    }

    /// Repair the last confirmed projection of this running instance.
    /// The caller must obtain a fresh grant before restoring admission.
    pub fn reconcile(&mut self, diverged: impl FnOnce(&MeshError)) -> Result<bool, MeshError> {
        if let Err(cause) = self.check_live_projection() {
            self.begin_repair(cause);
        }
        let Some(repair) = &mut self.repair else {
            return Ok(false);
        };
        let stamp = repair.plan.stamp();
        let fenced = self.adapter.set_gate(None).map_err(MeshError::Adapter);
        if let Some(cause) = repair.cause.take() {
            diverged(&cause);
        }
        fenced?;
        let enforcement = self.recorded_projection(stamp)?;
        // Drift only an operator can restore would be rewritten on every
        // attempt. The repair stays pending and the gate fenced.
        self.check_host()?;
        self.save_repair(true)?;
        self.install_projection(&enforcement)?;
        self.save_repair(false)?;
        self.verified = self.repair.take().map(|repair| repair.plan);
        Ok(true)
    }

    fn save_repair(&mut self, repairing: bool) -> Result<(), MeshError> {
        let projection = self.state.projection.as_mut().expect("recorded projection");
        if projection.repairing != repairing {
            projection.repairing = repairing;
            if let Err(error) = self.store.save(self.state.clone()) {
                // A failed journal write requires authority above the floor.
                self.repair = None;
                return Err(MeshError::Journal(error));
            }
        }
        Ok(())
    }

    pub fn set_gate(&mut self, gate: Option<Gate>) -> Result<(), MeshError> {
        if gate.is_some_and(|gate| gate.epoch != self.scope.epoch) {
            return Err(MeshError::WrongScope);
        }
        self.gate = None;
        if let Err(error) = self
            .adapter
            .set_gate(gate.filter(|_| self.verified.is_some()))
        {
            self.invalidate_native();
            return Err(MeshError::Adapter(error));
        }
        self.gate = gate.filter(|_| self.repair.is_none());
        Ok(())
    }

    pub fn enforced(&self) -> Option<AppliedRevision> {
        self.verified.as_ref().map(PeerPlan::stamp)
    }

    pub fn capabilities(&self) -> AdapterCapabilities {
        self.adapter.capabilities()
    }

    pub fn kernel_endpoints(&self) -> Result<BTreeMap<PublicKey, Option<SocketAddr>>, MeshError> {
        self.adapter.kernel_endpoints().map_err(MeshError::Adapter)
    }

    pub fn bind_relay(&mut self, listener: SocketAddr) -> Result<(), MeshError> {
        self.adapter
            .bind_relay(listener)
            .map_err(MeshError::Adapter)
    }

    /// Read one relay datagram into `buffer`, admitted under the current
    /// grant. The receipt names the admission it was read under;
    /// `Relay::forward` drops it once that admission has ended.
    pub fn receive_relay(
        &self,
        listener: SocketAddr,
        buffer: &mut [u8],
    ) -> Result<Option<RelayReceipt>, MeshError> {
        let admission = self.adapter.admission();
        let read = self
            .adapter
            .receive_relay(listener, buffer)
            .map_err(MeshError::Adapter)?;
        Ok(read.map(|(size, source)| RelayReceipt {
            listener,
            source,
            size,
            admission,
        }))
    }

    /// Start the adapter's userspace packet thread, if it has one. The daemon
    /// holds the handle for as long as the mesh runs.
    pub fn packet_driver(&mut self) -> Result<Option<PacketDriver>, MeshError> {
        self.adapter.packet_driver().map_err(MeshError::Adapter)
    }

    pub fn uninstall(&mut self) -> Result<(), MeshError> {
        self.verified = None;
        self.repair = None;
        self.gate = None;
        self.paths.clear();
        self.adapter.uninstall().map_err(MeshError::Adapter)
    }

    pub fn peer(&self, peer: NodeId) -> Option<&Peer> {
        self.verified.as_ref()?.peers.get(&peer)
    }

    fn relay_binding(&self, pair: Pair) -> Option<[u64; 2]> {
        let generation = |identity: PeerIdentity| {
            self.peer(identity.node)
                .filter(|peer| peer.identity == identity && peer.may_relay)?;
            self.relay_generations.get(&identity.node).copied()
        };
        let [first, second] = pair.peers();
        Some([generation(first)?, generation(second)?])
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

    /// Stage an exact committed candidate to send an authenticated direct
    /// probe. The caller must keep workloads out until it verifies the path.
    /// This does not select a path or supply evidence for one.
    pub fn stage_direct_probe(
        &mut self,
        node: NodeId,
        endpoint: SocketAddr,
    ) -> Result<(), MeshError> {
        let plan = self.verified.as_ref().ok_or(MeshError::InvalidEvidence)?;
        let peer = plan.peers.get(&node).ok_or(MeshError::InvalidEvidence)?;
        if !admits(self.clock.now(), Some(plan.stamp()), self.gate)
            || !peer.candidate_endpoints.contains(&endpoint)
        {
            return Err(MeshError::InvalidEvidence);
        }
        let path = Path::Direct(endpoint);
        match self.paths.get(&node).and_then(path::Selection::current) {
            Some(current) if current == path => Ok(()),
            Some(_) => Err(MeshError::InvalidEvidence),
            None => {
                if let Err(error) = self.adapter.set_path(peer.identity, Some(path)) {
                    self.fence_failed_path()?;
                    return Err(MeshError::Adapter(error));
                }
                Ok(())
            }
        }
    }

    pub fn selected_path(&self, node: NodeId) -> Option<Path> {
        self.paths.get(&node).and_then(path::Selection::current)
    }

    pub fn refresh_path(&mut self, node: NodeId) -> Result<Option<Path>, MeshError> {
        let identity = self.peer(node).ok_or(MeshError::InvalidEvidence)?.identity;
        let selection = self.paths.entry(node).or_default();
        let now = self.clock.now();
        let path = selection.choose(now);
        if path != selection.current() {
            if let Err(error) = self.adapter.set_path(identity, path) {
                self.fence_failed_path()?;
                return Err(MeshError::Adapter(error));
            }
            selection.commit(now, path);
        }
        Ok(path)
    }

    fn project(
        &self,
        plan: &PeerPlan,
    ) -> Result<(Enforcement, BTreeMap<NodeId, RotationRecord>), MeshError> {
        if plan.peers.len() > MAX_PEERS {
            return Err(MeshError::InvalidPlan);
        }
        let now = self.clock.now();
        let mut addresses = self.local_addresses.clone();
        let mut keys = BTreeSet::new();
        let mut prefixes = BTreeSet::new();
        for (node, slices) in &plan.project_prefixes {
            if !plan.peers.contains_key(node)
                || slices.len() > MAX_PROJECT_PREFIXES
                || slices.iter().any(|slice| !prefixes.insert(*slice))
            {
                return Err(MeshError::InvalidPlan);
            }
        }
        let mut enforcement = Enforcement {
            stamp: plan.stamp(),
            peers: BTreeMap::new(),
        };
        let mut rotations = BTreeMap::new();
        let boot_id = self.clock.boot_id();
        let supports_overlap = self.capabilities().receive_only_key_overlap;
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
            if self
                .state
                .rotations
                .get(&node)
                .is_some_and(|record| record.previous_key == identity.public_key)
                || old.is_some_and(|old| {
                    old.identity.incarnation > identity.incarnation
                        || (old.identity.incarnation != identity.incarnation
                            && old.identity.public_key == identity.public_key)
                        || old
                            .rotation
                            .is_some_and(|rotation| rotation.previous_key == identity.public_key)
                })
            {
                return Err(MeshError::InvalidPlan);
            }
            let mut grace = None;
            if let Some(rotation) = peer.rotation {
                if rotation.id > plan.revision
                    || rotation.max_overlap > MAX_ROTATION_OVERLAP
                    || rotation.previous_key == [0; 32]
                    || !keys.insert(rotation.previous_key)
                {
                    return Err(MeshError::InvalidPlan);
                }
                if !supports_overlap && !rotation.max_overlap.is_zero() {
                    return Err(MeshError::UnsupportedPlan);
                }
                let record = if let Some(record) = self
                    .state
                    .rotations
                    .get(&node)
                    .filter(|record| record.id == rotation.id)
                {
                    if record.peer != identity
                        || record.previous_key != rotation.previous_key
                        || record.addresses != peer.overlay_addresses
                    {
                        return Err(MeshError::InvalidPlan);
                    }
                    let mut record = record.clone();
                    record.deadline = record
                        .deadline
                        .min(record.accepted_at.saturating_add(rotation.max_overlap));
                    Some(record)
                } else if rotation.id == plan.revision
                    && old.is_some_and(|old| {
                        old.identity.incarnation == identity.incarnation
                            && old.overlay_addresses == peer.overlay_addresses
                            && old.identity.public_key == rotation.previous_key
                    })
                {
                    Some(RotationRecord {
                        id: rotation.id,
                        boot_id,
                        accepted_at: now,
                        deadline: now.saturating_add(rotation.max_overlap),
                        peer: identity,
                        previous_key: rotation.previous_key,
                        addresses: peer.overlay_addresses.clone(),
                    })
                } else {
                    // This node missed the first acceptance or already retired
                    // the rotation. Apply the primary key without grace.
                    None
                };
                if let Some(record) = record {
                    if record.boot_id == boot_id && now < record.deadline {
                        grace = Some(Grace {
                            previous_key: record.previous_key,
                            deadline: record.deadline,
                        });
                    }
                    rotations.insert(node, record);
                }
            }
            enforcement.peers.insert(
                identity.public_key,
                EnforcedPeer {
                    allowed_addresses: peer.overlay_addresses.clone(),
                    project_prefixes: plan
                        .project_prefixes
                        .get(&node)
                        .cloned()
                        .unwrap_or_default(),
                    grace,
                },
            );
        }
        if addresses
            .iter()
            .any(|&address| prefixes.iter().any(|prefix| prefix.contains(address)))
        {
            return Err(MeshError::InvalidPlan);
        }
        Ok((enforcement, rotations))
    }

    fn fence_failed_path(&mut self) -> Result<(), MeshError> {
        self.set_gate(None)?;
        self.invalidate_native();
        Ok(())
    }

    fn invalidate_native(&mut self) {
        if let Err(cause) = self.check_live_projection() {
            self.begin_repair(cause);
        } else {
            self.verified = None;
            self.paths.clear();
        }
    }

    fn invalidate(&mut self) -> Result<(), MeshError> {
        self.verified = None;
        self.repair = None;
        self.paths.clear();
        self.set_gate(None)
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
