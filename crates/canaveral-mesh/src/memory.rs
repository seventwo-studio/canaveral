//! Deterministic adapter for portable simulations. A handle represents its
//! independently running data plane, including while the controller applies.
use crate::{
    admits, Adapter, AdapterCapabilities, AppliedRevision, ContinuousClock, Enforcement, Gate,
    InterfaceConfig, NodeId, Pair, Path, PeerIdentity, PeerStats, PublicKey, RelayDatagram,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::rc::Rc;

pub enum Fault {
    Reject,
    ReadBackMismatch,
    Slow(Box<dyn FnOnce()>),
    CrashBetweenPeers,
    PartialSuccess(Box<dyn FnOnce()>),
    CloseGate,
    SetPath,
    RevokeRelay,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OverlayPacket {
    pub revision: AppliedRevision,
    pub peer: PeerIdentity,
    pub address: IpAddr,
    pub bytes: u64,
    pub ingress: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueuedOverlayPacket {
    packet: OverlayPacket,
    admitted_under: Gate,
    generation: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RelayedPacket {
    pub listener: SocketAddr,
    pub destination: SocketAddr,
    pub payload: Vec<u8>,
}

#[derive(Default)]
struct State {
    native: Option<Enforcement>,
    gate: Option<Gate>,
    generation: u64,
    paths: BTreeMap<NodeId, (PublicKey, Path)>,
    listeners: BTreeSet<SocketAddr>,
    overlap_disabled: bool,
    stats: BTreeMap<PublicKey, PeerStats>,
    fault: Option<Fault>,
    last_relay: Option<RelayedPacket>,
    /// Datagrams waiting at bound relay listeners: listener, source, bytes.
    relay_inbox: std::collections::VecDeque<(SocketAddr, SocketAddr, Vec<u8>)>,
    bad_readback: bool,
    route_drift: bool,
    host_drift: bool,
    installs: u64,
}

pub struct MemoryAdapter<C> {
    handle: MemoryHandle<C>,
}

#[derive(Clone)]
pub struct MemoryHandle<C> {
    state: Rc<RefCell<State>>,
    clock: C,
}

impl<C: ContinuousClock + Clone> MemoryAdapter<C> {
    pub fn new(clock: C) -> (Self, MemoryHandle<C>) {
        let handle = MemoryHandle {
            state: Rc::default(),
            clock,
        };
        (
            Self {
                handle: handle.clone(),
            },
            handle,
        )
    }
}

impl<C: ContinuousClock + Clone> MemoryHandle<C> {
    pub fn inject(&self, fault: Fault) {
        self.state.borrow_mut().fault = Some(fault);
    }

    pub fn snapshot(&self) -> Option<Enforcement> {
        self.state.borrow().native.clone()
    }

    pub fn edit_native(&self, edit: impl FnOnce(&mut Enforcement)) {
        if let Some(native) = &mut self.state.borrow_mut().native {
            edit(native);
        }
    }

    pub fn drift_routes(&self) {
        self.state.borrow_mut().route_drift = true;
    }

    /// Simulate host configuration only an operator can restore, such as a
    /// changed listen port, until cleared.
    pub fn drift_host(&self, drifted: bool) {
        self.state.borrow_mut().host_drift = drifted;
    }

    /// How many projection installs the adapter has attempted.
    pub fn installs(&self) -> u64 {
        self.state.borrow().installs
    }

    pub fn reconnect(&self) -> MemoryAdapter<C> {
        MemoryAdapter {
            handle: self.clone(),
        }
    }

    pub fn path(&self, node: NodeId) -> Option<Path> {
        self.state.borrow().paths.get(&node).map(|(_, path)| *path)
    }

    pub fn disable_receive_overlap(&self) {
        self.state.borrow_mut().overlap_disabled = true;
    }

    pub fn release_overlay(&self, packet: OverlayPacket) -> bool {
        let now = self.clock.now();
        let mut state = self.state.borrow_mut();
        let Some(native) = &state.native else {
            return false;
        };
        if packet.revision != native.stamp || !admits(now, Some(native.stamp), state.gate) {
            return false;
        }
        let key = packet.peer.public_key;
        let Some((&primary, _)) = native.peers.iter().find(|(primary, peer)| {
            (peer.allowed_addresses.contains(&packet.address)
                || peer
                    .project_prefixes
                    .iter()
                    .any(|prefix| prefix.contains(packet.address)))
                && (**primary == key
                    || (packet.ingress
                        && peer.grace.is_some_and(|grace| {
                            grace.previous_key == key && now < grace.deadline
                        })))
        }) else {
            return false;
        };
        let stats = state.stats.entry(primary).or_default();
        let counter = if packet.ingress {
            &mut stats.received_bytes
        } else {
            &mut stats.sent_bytes
        };
        *counter = counter.saturating_add(packet.bytes);
        true
    }

    pub fn queue_overlay(&self, packet: OverlayPacket) -> Option<QueuedOverlayPacket> {
        let state = self.state.borrow();
        let gate = state.gate?;
        let enforced = state.native.as_ref().map(|native| native.stamp);
        (enforced == Some(packet.revision) && admits(self.clock.now(), enforced, Some(gate)))
            .then_some(QueuedOverlayPacket {
                packet,
                admitted_under: gate,
                generation: state.generation,
            })
    }

    pub fn release_queued(&self, queued: QueuedOverlayPacket) -> bool {
        let current_generation = self.state.borrow().generation;
        queued.generation == current_generation
            && admits(
                self.clock.now(),
                Some(queued.packet.revision),
                Some(queued.admitted_under),
            )
            && self.release_overlay(queued.packet)
    }

    /// A datagram arrives at a relay listener. Nothing listens on an
    /// unbound address, so the datagram is lost there.
    pub fn deliver_relay(&self, listener: SocketAddr, source: SocketAddr, payload: &[u8]) {
        let mut state = self.state.borrow_mut();
        if state.listeners.contains(&listener) {
            state
                .relay_inbox
                .push_back((listener, source, payload.to_vec()));
        }
    }

    pub fn take_relay(&self) -> Option<RelayedPacket> {
        self.state.borrow_mut().last_relay.take()
    }
}

impl<C: ContinuousClock> Adapter for MemoryAdapter<C> {
    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            receive_only_key_overlap: !self.handle.state.borrow().overlap_disabled,
            deadline_in_kernel: false,
        }
    }

    fn configure(&mut self, _config: &InterfaceConfig) -> io::Result<()> {
        self.set_gate(None)
    }

    fn set_gate(&mut self, gate: Option<Gate>) -> io::Result<()> {
        let mut state = self.handle.state.borrow_mut();
        let stamp = state.native.as_ref().map(|state| state.stamp);
        if !crate::continuous_grant(self.handle.clock.now(), stamp, state.gate, gate) {
            state.generation += 1;
        }
        state.gate = gate;
        if gate.is_none() && matches!(state.fault, Some(Fault::CloseGate)) {
            state.fault = None;
            return Err(io::Error::other(
                "injected gate close failure with traffic isolated",
            ));
        }
        Ok(())
    }

    fn install(&mut self, native: &Enforcement) -> io::Result<()> {
        self.handle.state.borrow_mut().installs += 1;
        let fault = {
            let mut state = self.handle.state.borrow_mut();
            match state.fault {
                Some(Fault::CloseGate | Fault::SetPath | Fault::RevokeRelay) => None,
                _ => state.fault.take(),
            }
        };
        if let Some(Fault::Slow(advance)) = fault {
            advance();
            return self.commit(native.clone(), false);
        }
        if let Some(Fault::PartialSuccess(observe)) = fault {
            let mut partial = native.clone();
            partial.peers.pop_last();
            self.commit(partial, false)?;
            observe();
            return Ok(());
        }
        if matches!(fault, Some(Fault::Reject)) {
            return Err(io::Error::other("injected mesh apply failure"));
        }
        if matches!(fault, Some(Fault::CrashBetweenPeers)) {
            // Stage the first peer without publishing any part of the revision.
            let mut staged = BTreeMap::new();
            for (&key, peer) in &native.peers {
                staged.insert(key, peer.clone());
                if staged.len() == 1 {
                    return Err(io::Error::other("injected crash during peer staging"));
                }
            }
            return Err(io::Error::other("injected crash before empty peer commit"));
        }
        self.commit(
            native.clone(),
            matches!(fault, Some(Fault::ReadBackMismatch)),
        )
    }

    fn read_back(&self) -> io::Result<Option<Enforcement>> {
        let state = self.handle.state.borrow();
        if state.host_drift {
            return Err(host_drift());
        }
        if state.route_drift {
            return Err(io::Error::other("simulated route drift"));
        }
        let mut native = state.native.clone();
        if state.bad_readback {
            if let Some(native) = &mut native {
                native.stamp.revision ^= 1;
            }
        }
        Ok(native)
    }

    fn check_host(&self) -> io::Result<()> {
        if self.handle.state.borrow().host_drift {
            return Err(host_drift());
        }
        Ok(())
    }

    fn peer_stats(&self, peer: PeerIdentity) -> io::Result<Option<PeerStats>> {
        let state = self.handle.state.borrow();
        Ok(state
            .native
            .as_ref()
            .and_then(|native| native.peers.get(&peer.public_key))
            .map(|_| {
                state
                    .stats
                    .get(&peer.public_key)
                    .copied()
                    .unwrap_or_default()
            }))
    }

    fn set_path(&mut self, peer: PeerIdentity, path: Option<Path>) -> io::Result<()> {
        let mut state = self.handle.state.borrow_mut();
        if matches!(state.fault, Some(Fault::SetPath)) {
            state.fault = None;
            return Err(io::Error::other("injected path failure"));
        }
        if !state
            .native
            .as_ref()
            .is_some_and(|native| native.peers.contains_key(&peer.public_key))
        {
            return Err(io::Error::other("peer path is outside the enforced plan"));
        }
        if let Some(path) = path {
            state.paths.insert(peer.node, (peer.public_key, path));
        } else {
            state.paths.remove(&peer.node);
        }
        Ok(())
    }

    fn kernel_endpoints(&self) -> io::Result<BTreeMap<PublicKey, Option<SocketAddr>>> {
        let state = self.handle.state.borrow();
        let mut endpoints: BTreeMap<_, _> = state
            .native
            .iter()
            .flat_map(|enforcement| enforcement.peers.keys().map(|&key| (key, None)))
            .collect();
        for &(key, path) in state.paths.values() {
            let endpoint = match path {
                Path::Direct(endpoint) | Path::Relay { endpoint, .. } => endpoint,
            };
            endpoints.insert(key, Some(endpoint));
        }
        Ok(endpoints)
    }

    fn bind_relay(&mut self, listener: SocketAddr) -> io::Result<()> {
        self.handle.state.borrow_mut().listeners.insert(listener);
        Ok(())
    }

    fn receive_relay(
        &self,
        listener: SocketAddr,
        buffer: &mut [u8],
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        let mut state = self.handle.state.borrow_mut();
        if buffer.len() <= crate::MAX_DATAGRAM_BYTES || !state.listeners.contains(&listener) {
            return Err(io::Error::other("invalid simulated relay receive"));
        }
        let Some(position) = state
            .relay_inbox
            .iter()
            .position(|(to, _, _)| *to == listener)
        else {
            return Ok(None);
        };
        let (_, source, payload) = state.relay_inbox.remove(position).unwrap();
        // Empty and oversized datagrams are read and dropped, as from a socket.
        if !(1..=crate::MAX_DATAGRAM_BYTES).contains(&payload.len()) {
            return Ok(None);
        }
        buffer[..payload.len()].copy_from_slice(&payload);
        Ok(Some((payload.len(), source)))
    }

    fn admission(&self) -> u64 {
        self.handle.state.borrow().generation
    }

    fn uninstall(&mut self) -> io::Result<()> {
        self.set_gate(None)?;
        let mut state = self.handle.state.borrow_mut();
        state.native = None;
        state.paths.clear();
        state.listeners.clear();
        state.relay_inbox.clear();
        state.stats.clear();
        state.last_relay = None;
        Ok(())
    }

    fn revoke_relay(&mut self, _pair: Pair) -> io::Result<()> {
        let mut state = self.handle.state.borrow_mut();
        if matches!(state.fault, Some(Fault::RevokeRelay)) {
            state.fault = None;
            return Err(io::Error::other("injected relay revoke failure"));
        }
        // This adapter emits synchronously and has no pending relay egress.
        Ok(())
    }

    fn send_relay(&mut self, packet: RelayDatagram<'_>) -> io::Result<bool> {
        let now = self.handle.clock.now();
        let mut state = self.handle.state.borrow_mut();
        let stamp = state.native.as_ref().map(|native| native.stamp);
        if now >= packet.registration.deadline
            || stamp != Some(packet.enforced)
            || !state.native.as_ref().is_some_and(|native| {
                packet
                    .registration
                    .pair
                    .peers()
                    .into_iter()
                    .all(|peer| native.peers.contains_key(&peer.public_key))
            })
            || !admits(now, stamp, state.gate)
            || !admits(now, stamp, Some(packet.gate))
        {
            return Ok(false);
        }
        state.last_relay = Some(RelayedPacket {
            listener: packet.registration.listener,
            destination: packet.destination,
            payload: packet.payload.to_vec(),
        });
        Ok(true)
    }
}

impl<C> MemoryAdapter<C> {
    fn commit(&mut self, native: Enforcement, bad_readback: bool) -> io::Result<()> {
        let mut state = self.handle.state.borrow_mut();
        if state.gate.is_some() {
            return Err(io::Error::other("peer install requires a closed gate"));
        }
        state.native = Some(native);
        state.paths.clear();
        state.stats.clear();
        state.bad_readback = bad_readback;
        state.route_drift = false;
        Ok(())
    }
}

fn host_drift() -> io::Error {
    crate::NeedsOperator::error(io::ErrorKind::Other, "simulated host drift")
}
