//! Deterministic adapter for portable simulations. A handle represents its
//! independently running data plane, including while the controller applies.
use crate::{
    admits, Adapter, AppliedRevision, ContinuousClock, Gate, InterfaceConfig, NodeId, Pair, Path,
    PeerIdentity, PeerPlan, PeerStats, RelayDatagram,
};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::rc::Rc;

pub enum Fault {
    Reject,
    ReadBackMismatch,
    Slow(Box<dyn FnOnce()>),
    CrashBetweenPeers,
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
    plan: Option<PeerPlan>,
    gate: Option<Gate>,
    generation: u64,
    paths: BTreeMap<NodeId, Path>,
    stats: BTreeMap<NodeId, PeerStats>,
    fault: Option<Fault>,
    last_relay: Option<RelayedPacket>,
    bad_readback: bool,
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

impl<C: ContinuousClock> MemoryHandle<C> {
    pub fn inject(&self, fault: Fault) {
        self.state.borrow_mut().fault = Some(fault);
    }

    pub fn snapshot(&self) -> Option<PeerPlan> {
        self.state.borrow().plan.clone()
    }

    pub fn path(&self, node: NodeId) -> Option<Path> {
        self.state.borrow().paths.get(&node).copied()
    }

    pub fn release_overlay(&self, packet: OverlayPacket) -> bool {
        let now = self.clock.now();
        let mut state = self.state.borrow_mut();
        let Some(plan) = &state.plan else {
            return false;
        };
        if packet.revision != plan.stamp() || !admits(now, Some(plan.stamp()), state.gate) {
            return false;
        }
        let Some(peer) = plan.peers.get(&packet.peer.node) else {
            return false;
        };
        if !peer.overlay_addresses.contains(&packet.address)
            || peer.identity.incarnation != packet.peer.incarnation
        {
            return false;
        }
        let primary = peer.identity == packet.peer;
        let grace = packet.ingress
            && peer.rotation.is_some_and(|rotation| {
                rotation.previous_key == packet.peer.public_key && now < rotation.deadline
            });
        if !(primary || grace) {
            return false;
        }
        let stats = state.stats.entry(packet.peer.node).or_default();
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
        let enforced = state.plan.as_ref().map(PeerPlan::stamp);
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

    pub fn take_relay(&self) -> Option<RelayedPacket> {
        self.state.borrow_mut().last_relay.take()
    }
}

impl<C: ContinuousClock> Adapter for MemoryAdapter<C> {
    fn configure(&mut self, _config: &InterfaceConfig) -> io::Result<()> {
        self.set_gate(None)
    }

    fn set_gate(&mut self, gate: Option<Gate>) -> io::Result<()> {
        let mut state = self.handle.state.borrow_mut();
        if gate.is_none() {
            state.generation += 1;
        }
        state.gate = gate;
        Ok(())
    }

    fn install(&mut self, plan: &PeerPlan) -> io::Result<()> {
        let fault = self.handle.state.borrow_mut().fault.take();
        if let Some(Fault::Slow(advance)) = fault {
            advance();
            return self.commit(plan, false);
        }
        if matches!(fault, Some(Fault::Reject)) {
            return Err(io::Error::other("injected mesh apply failure"));
        }
        if matches!(fault, Some(Fault::CrashBetweenPeers)) {
            // Stage the first peer without publishing any part of the revision.
            let mut staged = BTreeMap::new();
            for (&node, peer) in &plan.peers {
                staged.insert(node, peer.clone());
                if staged.len() == 1 {
                    return Err(io::Error::other("injected crash during peer staging"));
                }
            }
            return Err(io::Error::other("injected crash before empty peer commit"));
        }
        self.commit(plan, matches!(fault, Some(Fault::ReadBackMismatch)))
    }

    fn read_back(&self) -> io::Result<Option<PeerPlan>> {
        let state = self.handle.state.borrow();
        let mut plan = state.plan.clone();
        if state.bad_readback {
            if let Some(plan) = &mut plan {
                plan.revision ^= 1;
            }
        }
        Ok(plan)
    }

    fn peer_stats(&self, peer: PeerIdentity) -> io::Result<Option<PeerStats>> {
        let state = self.handle.state.borrow();
        Ok(state
            .plan
            .as_ref()
            .and_then(|plan| plan.peers.get(&peer.node))
            .filter(|enforced| enforced.identity == peer)
            .map(|_| state.stats.get(&peer.node).copied().unwrap_or_default()))
    }

    fn set_path(&mut self, peer: PeerIdentity, path: Option<Path>) -> io::Result<()> {
        let mut state = self.handle.state.borrow_mut();
        if !state
            .plan
            .as_ref()
            .and_then(|plan| plan.peers.get(&peer.node))
            .is_some_and(|enforced| enforced.identity == peer)
        {
            return Err(io::Error::other("peer path is outside the enforced plan"));
        }
        if let Some(path) = path {
            state.paths.insert(peer.node, path);
        } else {
            state.paths.remove(&peer.node);
        }
        Ok(())
    }

    fn revoke_relay(&mut self, _pair: Pair) -> io::Result<()> {
        // This adapter emits synchronously and has no pending relay egress.
        Ok(())
    }

    fn send_relay(&mut self, packet: RelayDatagram<'_>) -> io::Result<bool> {
        let now = self.handle.clock.now();
        let mut state = self.handle.state.borrow_mut();
        let stamp = state.plan.as_ref().map(PeerPlan::stamp);
        let scope = packet.registration.scope;
        if now >= packet.registration.deadline
            || stamp
                != Some(AppliedRevision {
                    epoch: scope.epoch,
                    revision: packet.registration.revision,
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
    fn commit(&mut self, plan: &PeerPlan, bad_readback: bool) -> io::Result<()> {
        let mut state = self.handle.state.borrow_mut();
        if state.gate.is_some() {
            return Err(io::Error::other("peer install requires a closed gate"));
        }
        state.plan = Some(plan.clone());
        state.paths.clear();
        state.stats.clear();
        state.bad_readback = bad_readback;
        Ok(())
    }
}
