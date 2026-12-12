use super::{
    invalid, mix, refused, unavailable, wire, Channel, Clock, Peer, PeerIdentity, ReceiveFrames,
    SendFrames, Task, Transport, MAX_FRAME_BYTES, MAX_IN_FLIGHT, MAX_PEERS,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;
use uuid::Uuid;

type Direction = (Uuid, Uuid);
const MAX_RULES: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FaultAction {
    Drop,
    Delay(Duration),
    Reorder,
    Duplicate,
    CutSnapshot,
    DropProposalReply,
    DropAppendReply,
}

struct Gate {
    seed: u64,
    clock: Arc<dyn Clock>,
    network: Mutex<Links>,
}

#[derive(Default)]
struct Links {
    nodes: HashMap<Uuid, (PeerIdentity, mpsc::Sender<Channel>)>,
    cuts: HashSet<Direction>,
    rules: HashMap<Direction, VecDeque<FaultAction>>,
    noisy: bool,
    #[cfg(test)]
    observed: FaultCounts,
    #[cfg(test)]
    active_leaf_pins: HashMap<Uuid, Vec<u8>>,
    #[cfg(test)]
    replay_append_prefix: HashMap<Direction, Vec<crate::raft::Entry>>,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct FaultCounts {
    pub drop: usize,
    pub delay: usize,
    pub duplicate: usize,
    pub reorder: usize,
    pub partition: usize,
}

/// An isolated in-memory network with directional, seeded frame faults.
#[derive(Clone)]
pub struct MemoryNetwork(Arc<Gate>);

impl MemoryNetwork {
    pub fn new(seed: u64, clock: Arc<dyn Clock>) -> Self {
        Self(Arc::new(Gate {
            seed,
            clock,
            network: Mutex::default(),
        }))
    }

    pub fn attach(&self, identity: PeerIdentity) -> io::Result<Arc<dyn Transport>> {
        let (sender, receiver) = mpsc::channel(MAX_PEERS);
        let mut network = self.0.network.lock().unwrap();
        if network.nodes.len() >= MAX_PEERS || network.nodes.contains_key(&identity.node_id) {
            return Err(unavailable());
        }
        network.nodes.insert(identity.node_id, (identity, sender));
        Ok(Arc::new(Endpoint {
            identity,
            network: self.clone(),
            receiver: tokio::sync::Mutex::new(receiver),
        }))
    }

    pub fn cut(&self, from: Uuid, to: Uuid, cut: bool) {
        let mut network = self.0.network.lock().unwrap();
        if cut {
            if network.nodes.contains_key(&from) && network.nodes.contains_key(&to) {
                network.cuts.insert((from, to));
            }
        } else {
            network.cuts.remove(&(from, to));
        }
    }

    pub fn fault_next(&self, from: Uuid, to: Uuid, fault: FaultAction) -> io::Result<()> {
        let mut network = self.0.network.lock().unwrap();
        if !network.nodes.contains_key(&from) || !network.nodes.contains_key(&to) {
            return Err(unavailable());
        }
        let rules = network.rules.entry((from, to)).or_default();
        if rules.len() >= MAX_RULES {
            return Err(unavailable());
        }
        rules.push_back(fault);
        Ok(())
    }

    pub fn set_seeded_faults(&self, enabled: bool) {
        self.0.network.lock().unwrap().noisy = enabled;
    }

    #[cfg(test)]
    pub(super) fn replay_append_prefix(
        &self,
        from: Uuid,
        to: Uuid,
        prefix: Vec<crate::raft::Entry>,
    ) {
        self.0
            .network
            .lock()
            .unwrap()
            .replay_append_prefix
            .insert((from, to), prefix);
    }

    #[cfg(test)]
    pub(super) fn prefix_was_replayed(&self, from: Uuid, to: Uuid) -> bool {
        !self
            .0
            .network
            .lock()
            .unwrap()
            .replay_append_prefix
            .contains_key(&(from, to))
    }

    #[cfg(test)]
    pub(super) fn set_active_leaf_pin(&self, node: Uuid, pin: Vec<u8>) {
        self.0
            .network
            .lock()
            .unwrap()
            .active_leaf_pins
            .insert(node, pin);
    }

    #[cfg(test)]
    pub(super) fn pending_faults(&self, from: Uuid, to: Uuid) -> usize {
        self.0
            .network
            .lock()
            .unwrap()
            .rules
            .get(&(from, to))
            .map_or(0, VecDeque::len)
    }

    #[cfg(test)]
    pub(super) fn clear_faults(&self, from: Uuid, to: Uuid) {
        self.0.network.lock().unwrap().rules.remove(&(from, to));
    }

    #[cfg(test)]
    pub(super) fn observed(&self) -> FaultCounts {
        self.0.network.lock().unwrap().observed
    }
}

struct Endpoint {
    identity: PeerIdentity,
    network: MemoryNetwork,
    receiver: tokio::sync::Mutex<mpsc::Receiver<Channel>>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let mut network = self.network.0.network.lock().unwrap();
        let node = self.identity.node_id;
        network.nodes.remove(&node);
        network
            .cuts
            .retain(|(source, target)| *source != node && *target != node);
        network
            .rules
            .retain(|(source, target), _| *source != node && *target != node);
    }
}

impl Transport for Endpoint {
    #[cfg(test)]
    fn active_leaf_pin(&self) -> Option<Vec<u8>> {
        self.network
            .0
            .network
            .lock()
            .unwrap()
            .active_leaf_pins
            .get(&self.identity.node_id)
            .cloned()
    }

    fn identity(&self) -> PeerIdentity {
        self.identity
    }

    fn open<'a>(&'a self, peer: &'a Peer) -> Task<'a, io::Result<Channel>> {
        Box::pin(async move {
            let from = self.identity.node_id;
            let to = peer.identity.node_id;
            let network = self.network.0.network.lock().unwrap();
            let (identity, listener) = network.nodes.get(&to).ok_or_else(unavailable)?;
            if *identity != peer.identity {
                return Err(refused());
            }
            let (ct, sr) = mpsc::channel(MAX_IN_FLIGHT);
            let (st, cr) = mpsc::channel(MAX_IN_FLIGHT);
            let channel = |peer, from, to, sender, receiver| Channel {
                peer,
                send: Box::new(SendMemory {
                    network: self.network.clone(),
                    direction: (from, to),
                    sender,
                    ordinal: 0,
                    held: None,
                }),
                receive: Box::new(ReceiveMemory(receiver)),
            };
            listener
                .try_send(channel(self.identity, to, from, st, sr))
                .map_err(|_| unavailable())?;
            Ok(channel(*identity, from, to, ct, cr))
        })
    }

    fn accept(&self) -> Task<'_, io::Result<Channel>> {
        Box::pin(async move {
            self.receiver
                .lock()
                .await
                .recv()
                .await
                .ok_or_else(unavailable)
        })
    }
}

struct SendMemory {
    network: MemoryNetwork,
    direction: Direction,
    sender: mpsc::Sender<Vec<u8>>,
    ordinal: u64,
    held: Option<Vec<u8>>,
}

impl SendMemory {
    fn fault(&mut self, frame: &[u8]) -> Option<FaultAction> {
        let mut links = self.network.0.network.lock().unwrap();
        self.ordinal += 1;
        if links.cuts.contains(&self.direction) {
            return Some(FaultAction::Drop);
        }
        if let Some(rules) = links.rules.get_mut(&self.direction) {
            if let Some(next) = rules.front().copied() {
                let matches = match next {
                    FaultAction::CutSnapshot => wire::is_later_snapshot_chunk(frame),
                    FaultAction::DropProposalReply => wire::is_reply_to(frame, b"Outcome"),
                    FaultAction::DropAppendReply => wire::is_reply_to(frame, b"Append"),
                    _ => true,
                };
                if matches {
                    return rules.pop_front();
                }
            }
        }
        let link_seed = self.network.0.seed
            ^ self.direction.0.as_u128() as u64
            ^ (self.direction.1.as_u128() as u64).rotate_left(17);
        // A seeded directional burst drops a whole run of frames, separately
        // from the occasional one-frame drop and manually scripted cuts.
        if links.noisy && mix(link_seed ^ (self.ordinal / 6).rotate_left(31)).is_multiple_of(47) {
            #[cfg(test)]
            {
                links.observed.partition += 1;
            }
            return Some(FaultAction::Drop);
        }
        let seed = link_seed ^ self.ordinal;
        let action = if links.noisy {
            match mix(seed) % 53 {
                0 => Some(FaultAction::Drop),
                1 => Some(FaultAction::Duplicate),
                2 => Some(FaultAction::Reorder),
                3..=5 => Some(FaultAction::Delay(Duration::from_millis(1 + seed % 50))),
                _ => None,
            }
        } else {
            None
        };
        #[cfg(test)]
        if links.noisy {
            links.observed.record(action);
        }
        action
    }

    #[cfg(test)]
    fn with_replayed_prefix(&self, frame: Vec<u8>) -> Vec<u8> {
        let mut links = self.network.0.network.lock().unwrap();
        let Some(prefix) = links.replay_append_prefix.get(&self.direction) else {
            return frame;
        };
        let Ok(envelope) = wire::Envelope::parse(&frame) else {
            return frame;
        };
        let Ok(wire::Request::Append(mut append, learner)) = envelope.request(frame.clone()) else {
            return frame;
        };
        if append.entries.is_empty() {
            return frame;
        }
        let Some(previous) = prefix
            .iter()
            .position(|entry| Some(entry.log_id) == append.prev_log_id)
        else {
            return frame;
        };
        append
            .entries
            .splice(..0, prefix[..=previous].iter().cloned());
        append.prev_log_id = None;
        let frame = wire::Envelope::encode_request(
            envelope.id,
            envelope.source,
            envelope.destination,
            wire::Request::Append(append, learner),
        )
        .expect("the fixture must fit in one append");
        links.replay_append_prefix.remove(&self.direction);
        frame
    }

    async fn transmit(&self, frame: Vec<u8>) -> io::Result<()> {
        self.sender.send(frame).await.map_err(|_| unavailable())
    }
}

#[cfg(test)]
impl FaultCounts {
    fn record(&mut self, action: Option<FaultAction>) {
        match action {
            Some(FaultAction::Drop) => self.drop += 1,
            Some(FaultAction::Delay(_)) => self.delay += 1,
            Some(FaultAction::Duplicate) => self.duplicate += 1,
            Some(FaultAction::Reorder) => self.reorder += 1,
            _ => {}
        }
    }
}

impl SendFrames for SendMemory {
    fn send(&mut self, frame: Vec<u8>) -> Task<'_, io::Result<()>> {
        Box::pin(async move {
            #[cfg(test)]
            let frame = self.with_replayed_prefix(frame);
            if frame.len() > MAX_FRAME_BYTES {
                return Err(invalid());
            }
            match self.fault(&frame) {
                Some(
                    FaultAction::Drop
                    | FaultAction::DropProposalReply
                    | FaultAction::DropAppendReply,
                ) => return Ok(()),
                Some(FaultAction::CutSnapshot) => return Err(unavailable()),
                Some(FaultAction::Reorder) if self.held.is_none() => {
                    self.held = Some(frame);
                    return Ok(());
                }
                Some(FaultAction::Delay(duration)) => self.network.0.clock.sleep(duration).await,
                Some(FaultAction::Duplicate) => self.transmit(frame.clone()).await?,
                _ => {}
            }
            self.transmit(frame).await?;
            if let Some(held) = self.held.take() {
                self.transmit(held).await?;
            }
            Ok(())
        })
    }
}

struct ReceiveMemory(mpsc::Receiver<Vec<u8>>);

impl ReceiveFrames for ReceiveMemory {
    fn receive(&mut self) -> Task<'_, io::Result<Vec<u8>>> {
        Box::pin(async move { self.0.recv().await.ok_or_else(unavailable) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replication::TokioClock;

    #[tokio::test(start_paused = true)]
    async fn directional_faults_are_ordered_and_seeded() {
        let seed = 57;
        let network = MemoryNetwork::new(seed, Arc::new(TokioClock));
        let identity = |id| PeerIdentity {
            node_id: Uuid::from_u128(id),
            installation_id: Uuid::from_u128(123),
            incarnation: 1,
            epoch: 1,
        };
        let a = network.attach(identity(1)).unwrap();
        let b = network.attach(identity(2)).unwrap();
        let from = a.identity().node_id;
        let to = b.identity().node_id;
        let mut outbound = a
            .open(&Peer {
                identity: b.identity(),
                addresses: Vec::new(),
            })
            .await
            .unwrap();
        let mut incoming = b.accept().await.unwrap();

        network.fault_next(from, to, FaultAction::Reorder).unwrap();
        outbound.send.send(vec![1]).await.unwrap();
        outbound.send.send(vec![2]).await.unwrap();
        assert_eq!(
            incoming.receive.receive().await.unwrap(),
            [2],
            "seed {seed}"
        );
        assert_eq!(
            incoming.receive.receive().await.unwrap(),
            [1],
            "seed {seed}"
        );

        network
            .fault_next(from, to, FaultAction::Duplicate)
            .unwrap();
        outbound.send.send(vec![3]).await.unwrap();
        for _ in 0..2 {
            assert_eq!(
                incoming.receive.receive().await.unwrap(),
                [3],
                "seed {seed}"
            );
        }
        let delay = Duration::from_millis(70);
        network
            .fault_next(from, to, FaultAction::Delay(delay))
            .unwrap();
        let before = network.0.clock.now();
        outbound.send.send(vec![4]).await.unwrap();
        assert!(
            network.0.clock.now().duration_since(before) >= delay,
            "seed {seed}"
        );
        assert_eq!(
            incoming.receive.receive().await.unwrap(),
            [4],
            "seed {seed}"
        );

        network.cut(from, to, true);
        outbound.send.send(vec![5]).await.unwrap();
        incoming.send.send(vec![6]).await.unwrap();
        assert_eq!(
            outbound.receive.receive().await.unwrap(),
            [6],
            "seed {seed}"
        );
        assert!(
            tokio::time::timeout(delay, incoming.receive.receive())
                .await
                .is_err(),
            "seed {seed}"
        );
        network.cut(from, to, false);

        let sample = |seed| {
            let network = MemoryNetwork::new(seed, Arc::new(TokioClock));
            network.set_seeded_faults(true);
            let mut sender = SendMemory {
                network,
                direction: (from, to),
                ordinal: 0,
                held: None,
                sender: mpsc::channel(1).0,
            };
            (0..256).map(|_| sender.fault(&[0])).collect::<Vec<_>>()
        };
        assert_eq!(sample(seed), sample(seed), "seed {seed}");
        assert_ne!(sample(seed), sample(seed + 1), "seed {seed}");
    }
}
