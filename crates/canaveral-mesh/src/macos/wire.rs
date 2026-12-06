use super::{invalid, Routes};
use crate::{PeerStats, PublicKey, Tick};
use gotatun::noise::{
    handshake::parse_handshake_anon, index_table::IndexTable, rate_limiter::RateLimiter, Tunn,
    TunnResult,
};
use gotatun::packet::{Packet, WgKind};
use gotatun::x25519;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

pub(super) const MTU: usize = 1280;
pub(super) const WIRE_LIMIT: usize = MTU + 32;

pub(super) enum Output {
    Network(SocketAddr, Packet),
    Tunnel(Packet),
}

struct Peer {
    tunnel: Tunn,
    endpoint: Option<SocketAddr>,
}

pub(super) struct Wire {
    secret: x25519::StaticSecret,
    public: x25519::PublicKey,
    rate: Arc<RateLimiter>,
    indices: IndexTable,
    received_by: BTreeMap<u32, PublicKey>,
    peers: BTreeMap<PublicKey, Peer>,
    routes: Routes,
    local: BTreeSet<IpAddr>,
}

impl Wire {
    pub fn new(private: [u8; 32], local: BTreeSet<IpAddr>) -> Self {
        let secret = x25519::StaticSecret::from(private);
        let public = x25519::PublicKey::from(&secret);
        let rate = Arc::new(RateLimiter::new(&public, 100));
        Self {
            secret,
            public,
            rate,
            indices: IndexTable::from_os_rng(),
            received_by: BTreeMap::new(),
            peers: BTreeMap::new(),
            routes: BTreeMap::new(),
            local,
        }
    }

    fn accepts_key(&self, key: PublicKey) -> bool {
        self.secret
            .diffie_hellman(&x25519::PublicKey::from(key))
            .was_contributory()
    }

    fn new_peer(&self, key: PublicKey, endpoint: Option<SocketAddr>) -> Peer {
        Peer {
            tunnel: Tunn::new(
                self.secret.clone(),
                x25519::PublicKey::from(key),
                None,
                None,
                self.indices.clone(),
                Arc::clone(&self.rate),
            ),
            endpoint,
        }
    }

    pub fn replace(
        &mut self,
        keys: impl IntoIterator<Item = PublicKey>,
        routes: Routes,
    ) -> io::Result<()> {
        let mut peers = BTreeMap::new();
        for key in keys {
            if key == *self.public.as_bytes() || !self.accepts_key(key) {
                return Err(invalid("invalid native WireGuard public key"));
            }
            peers.insert(key, self.new_peer(key, None));
        }
        self.peers = peers;
        self.routes = routes;
        self.received_by.clear();
        Ok(())
    }

    pub fn clear_sessions(&mut self) {
        self.peers = self
            .peers
            .iter()
            .map(|(&key, peer)| (key, self.new_peer(key, peer.endpoint)))
            .collect();
        self.received_by.clear();
    }

    pub fn set_endpoint(&mut self, key: PublicKey, endpoint: Option<SocketAddr>) -> io::Result<()> {
        let peer = self
            .peers
            .get_mut(&key)
            .ok_or_else(|| invalid("unknown WireGuard peer"))?;
        if endpoint.is_none() {
            self.peers.insert(key, self.new_peer(key, None));
            self.received_by.retain(|_, owner| *owner != key);
        } else {
            peer.endpoint = endpoint;
        }
        Ok(())
    }

    pub fn endpoints(&self) -> impl Iterator<Item = (PublicKey, Option<SocketAddr>)> + '_ {
        self.peers.iter().map(|(&key, peer)| (key, peer.endpoint))
    }

    pub fn routes(&self) -> &Routes {
        &self.routes
    }

    pub fn stats(&self, key: PublicKey, now: Tick) -> Option<PeerStats> {
        let (handshake_age, sent, received, _, _) = self.peers.get(&key)?.tunnel.stats();
        Some(PeerStats {
            sent_bytes: sent as u64,
            received_bytes: received as u64,
            last_handshake: handshake_age.and_then(|age| now.checked_sub(age)),
        })
    }

    pub fn outgoing(&mut self, bytes: &[u8]) -> Option<Output> {
        let (source, destination) = addresses(bytes)?;
        if !self.local.contains(&source) {
            return None;
        }
        let key = *self.routes.get(&destination)?;
        let peer = self.peers.get_mut(&key)?;
        let endpoint = peer.endpoint?;
        // Never put plaintext in GotaTun's handshake retry queue. The caller
        // can retry application data once the handshake has completed.
        let packet = match peer
            .tunnel
            .encapsulate_with_session(Packet::copy_from(bytes))
        {
            Ok(encrypted) => encrypted.into(),
            Err(_) => peer.tunnel.format_handshake_initiation(false)?.into(),
        };
        Some(self.network(key, endpoint, packet))
    }

    pub fn incoming(&mut self, source: SocketAddr, bytes: &[u8]) -> Option<Output> {
        if !self
            .peers
            .values()
            .any(|peer| peer.endpoint == Some(source))
        {
            return None;
        }
        let packet = match self.rate.verify_packet(source, Packet::copy_from(bytes)) {
            Ok(packet) => packet,
            Err(TunnResult::WriteToNetwork(packet)) => {
                return Some(Output::Network(source, packet.into()));
            }
            Err(_) => return None,
        };
        let key = match &packet {
            WgKind::HandshakeInit(packet) => {
                if !self.accepts_key(packet.unencrypted_ephemeral) {
                    return None;
                }
                parse_handshake_anon(&self.secret, &self.public, packet)
                    .ok()?
                    .peer_static_public
            }
            WgKind::HandshakeResp(packet) => {
                if !self.accepts_key(packet.unencrypted_ephemeral) {
                    return None;
                }
                *self.received_by.get(&packet.receiver_idx.get())?
            }
            WgKind::CookieReply(packet) => *self.received_by.get(&packet.receiver_idx.get())?,
            WgKind::Data(packet) => *self.received_by.get(&packet.header.receiver_idx.get())?,
        };
        let peer = self.peers.get_mut(&key)?;
        if peer.endpoint != Some(source) {
            return None;
        }
        match peer.tunnel.handle_incoming_packet(packet) {
            TunnResult::WriteToNetwork(packet) => Some(self.network(key, source, packet)),
            TunnResult::WriteToTunnel(packet) => {
                let (from, to) = addresses(packet.as_ref())?;
                (self.routes.get(&from) == Some(&key) && self.local.contains(&to))
                    .then_some(Output::Tunnel(packet))
            }
            _ => None,
        }
    }

    pub fn timer(&mut self, key: PublicKey) -> Option<Output> {
        let peer = self.peers.get_mut(&key)?;
        let endpoint = peer.endpoint?;
        let packet = peer.tunnel.update_timers().ok()??;
        Some(self.network(key, endpoint, packet))
    }

    fn network(&mut self, key: PublicKey, endpoint: SocketAddr, packet: WgKind) -> Output {
        let sender = match &packet {
            WgKind::HandshakeInit(packet) => Some(packet.sender_idx.get()),
            WgKind::HandshakeResp(packet) => Some(packet.sender_idx.get()),
            _ => None,
        };
        if let Some(sender) = sender {
            self.received_by
                .retain(|index, _| self.indices.in_use(*index));
            self.received_by.insert(sender, key);
        }
        Output::Network(endpoint, packet.into())
    }
}

fn addresses(bytes: &[u8]) -> Option<(IpAddr, IpAddr)> {
    if bytes.len() > MTU {
        return None;
    }
    match (bytes.first()? >> 4, bytes.len()) {
        (4, len) if len >= 20 => {
            let header_len = usize::from(bytes[0] & 15) * 4;
            if header_len < 20
                || header_len > len
                || usize::from(u16::from_be_bytes([bytes[2], bytes[3]])) != len
            {
                return None;
            }
            let source: [u8; 4] = bytes[12..16].try_into().ok()?;
            let destination: [u8; 4] = bytes[16..20].try_into().ok()?;
            Some((source.into(), destination.into()))
        }
        (6, len) if len >= 40 => {
            if 40 + usize::from(u16::from_be_bytes([bytes[4], bytes[5]])) != len {
                return None;
            }
            let source: [u8; 16] = bytes[8..24].try_into().ok()?;
            let destination: [u8; 16] = bytes[24..40].try_into().ok()?;
            Some((source.into(), destination.into()))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn public(private: u8) -> PublicKey {
        *x25519::PublicKey::from(&x25519::StaticSecret::from([private; 32])).as_bytes()
    }

    fn ip(node: u8) -> IpAddr {
        [10, 42, 0, node].into()
    }

    fn endpoint(node: u8) -> SocketAddr {
        ([192, 0, 2, node], 51820).into()
    }

    fn packet(source: u8, destination: u8) -> [u8; 21] {
        let mut bytes = [0; 21];
        bytes[0] = 0x45;
        bytes[3] = 21;
        bytes[8] = 64;
        bytes[9] = 253;
        bytes[12..16].copy_from_slice(&[10, 42, 0, source]);
        bytes[16..20].copy_from_slice(&[10, 42, 0, destination]);
        bytes[20] = 27;
        bytes
    }

    fn configured(private: u8, node: u8, remote_private: u8, remote: u8) -> Wire {
        let mut wire = Wire::new([private; 32], [ip(node)].into());
        connect(&mut wire, remote_private, remote);
        wire
    }

    fn connect(wire: &mut Wire, remote_private: u8, remote: u8) {
        let key = public(remote_private);
        wire.replace([key], [(ip(remote), key)].into()).unwrap();
        wire.set_endpoint(key, Some(endpoint(remote))).unwrap();
    }

    fn network(output: Option<Output>, destination: u8, kind: u8) -> Vec<u8> {
        let Some(Output::Network(endpoint_used, packet)) = output else {
            panic!("expected WireGuard network output");
        };
        assert_eq!(endpoint_used, endpoint(destination));
        assert_eq!(packet.as_ref()[..4], [kind, 0, 0, 0]);
        packet.as_ref().to_vec()
    }

    fn handshake(a: &mut Wire, b: &mut Wire) {
        let init = network(a.outgoing(&packet(1, 2)), 2, 1);
        assert!(b.incoming(endpoint(3), &init).is_none());
        let reply = network(b.incoming(endpoint(1), &init), 1, 2);
        let confirm = network(a.incoming(endpoint(2), &reply), 2, 4);
        assert!(b.incoming(endpoint(1), &confirm).is_none());
    }

    #[test]
    fn linux_capture_decodes_with_matching_handshake_and_transport_indices() {
        let capture = include_bytes!("fixtures/linux-wireguard.bin");
        let (init, rest) = capture.split_at(148);
        let (response, data) = rest.split_at(92);
        let WgKind::HandshakeInit(init) = Packet::copy_from(init).try_into_wg().unwrap() else {
            panic!("expected Linux handshake initiation");
        };
        let WgKind::HandshakeResp(response) = Packet::copy_from(response).try_into_wg().unwrap()
        else {
            panic!("expected Linux handshake response");
        };
        let WgKind::Data(data) = Packet::copy_from(data).try_into_wg().unwrap() else {
            panic!("expected Linux transport packet");
        };
        assert_eq!(init.sender_idx.get(), response.receiver_idx.get());
        assert_eq!(response.sender_idx.get(), data.header.receiver_idx.get());
    }

    #[test]
    fn encrypted_pipe_checks_identity_removal_rotation_and_source() {
        let mut a = configured(11, 1, 22, 2);
        let mut b = configured(22, 2, 11, 1);
        handshake(&mut a, &mut b);
        let original = packet(1, 2);
        let encrypted = network(a.outgoing(&original), 2, 4);
        assert_ne!(encrypted, original);
        let Some(Output::Tunnel(clear)) = b.incoming(endpoint(1), &encrypted) else {
            panic!("expected authenticated overlay packet");
        };
        assert_eq!(clear.as_ref(), original);
        assert!(b.incoming(endpoint(1), &encrypted).is_none());
        assert!(a.outgoing(&packet(3, 2)).is_none());

        // With the session authenticated, an incorrect inner source still
        // has no address authorization on the receiving side.
        let key = public(22);
        let peer = a.peers.get_mut(&key).unwrap();
        let forged_source = peer
            .tunnel
            .encapsulate_with_session(Packet::copy_from(&packet(3, 2)[..]))
            .unwrap();
        assert!(b
            .incoming(endpoint(1), forged_source.into_bytes().as_ref())
            .is_none());

        let delayed = network(b.outgoing(&packet(2, 1)), 1, 4);
        a.replace([], BTreeMap::new()).unwrap();
        assert!(a.incoming(endpoint(2), &delayed).is_none());
        assert!(a.outgoing(&original).is_none());
        connect(&mut a, 33, 2);
        assert!(a.incoming(endpoint(2), &delayed).is_none());

        let mut rotated = configured(33, 2, 11, 1);
        handshake(&mut a, &mut rotated);
        let response = packet(2, 1);
        let encrypted = network(rotated.outgoing(&response), 1, 4);
        let Some(Output::Tunnel(clear)) = a.incoming(endpoint(2), &encrypted) else {
            panic!("expected traffic from the rotated key");
        };
        assert_eq!(clear.as_ref(), response);

        a.clear_sessions();
        let delayed = network(rotated.outgoing(&response), 1, 4);
        assert!(a.incoming(endpoint(2), &delayed).is_none());
    }
}
