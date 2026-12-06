use super::{invalid, Routes};
use crate::{PeerStats, PrivateKey, PublicKey, Tick};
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

pub(super) const MTU: usize = crate::MESH_MTU as usize;
/// The largest transport datagram: a 16-byte header, the padded payload and
/// a 16-byte tag. Anything longer is not one of ours and is dropped.
pub(super) const WIRE_LIMIT: usize = MTU + 32;
/// How often the driver runs WireGuard timers and resets handshake rate
/// counters, independently of packet arrival.
pub(super) const TIMER_PERIOD: std::time::Duration = std::time::Duration::from_millis(250);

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
    /// Number of peers pinned to each endpoint, so an unknown source is
    /// dropped without scanning every peer.
    endpoints: BTreeMap<SocketAddr, usize>,
    routes: Routes,
    local: BTreeSet<IpAddr>,
}

impl Wire {
    pub fn new(private: &PrivateKey, local: BTreeSet<IpAddr>) -> Self {
        let secret = x25519::StaticSecret::from(*zeroize::Zeroizing::new(*private.expose()));
        let public = x25519::PublicKey::from(&secret);
        let rate = Arc::new(RateLimiter::new(&public, 100));
        Self {
            secret,
            public,
            rate,
            indices: IndexTable::from_os_rng(),
            received_by: BTreeMap::new(),
            peers: BTreeMap::new(),
            endpoints: BTreeMap::new(),
            routes: BTreeMap::new(),
            local,
        }
    }

    fn index_endpoints(&mut self) {
        self.endpoints.clear();
        for endpoint in self.peers.values().filter_map(|peer| peer.endpoint) {
            *self.endpoints.entry(endpoint).or_default() += 1;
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
        self.index_endpoints();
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
        self.index_endpoints();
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
        // Endpoints are pinned strictly: WireGuard roaming is not used.
        if !self.endpoints.contains_key(&source) {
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

    /// Run every peer's WireGuard timers and reset the handshake rate
    /// counters. The driver calls this on its own schedule (`TIMER_PERIOD`),
    /// not per packet. Returns the handshakes and keepalives to send.
    pub fn timers(&mut self) -> Vec<Output> {
        // GotaTun also resets from each peer's `update_timers`, but only for
        // peers with an endpoint. Resetting here, as GotaTun's own device
        // loop does, keeps the reset independent of peer state.
        self.rate.try_reset_count();
        let due: Vec<_> = self
            .peers
            .iter_mut()
            .filter_map(|(&key, peer)| {
                let endpoint = peer.endpoint?;
                let packet = peer.tunnel.update_timers().ok()??;
                Some((key, endpoint, packet))
            })
            .collect();
        due.into_iter()
            .map(|(key, endpoint, packet)| self.network(key, endpoint, packet))
            .collect()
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
        let mut wire = Wire::new(&PrivateKey::new([private; 32]), [ip(node)].into());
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

    #[test]
    fn transport_from_another_pinned_peers_endpoint_is_dropped() {
        // Peer 11 is pinned at endpoint 1 and peer 33 at endpoint 3, so
        // endpoint 3 passes the known-endpoint check. Only the per-peer match
        // stops 11's traffic arriving from there.
        let mut a = configured(11, 1, 22, 2);
        let mut b = Wire::new(&PrivateKey::new([22; 32]), [ip(2)].into());
        b.replace(
            [public(11), public(33)],
            [(ip(1), public(11)), (ip(3), public(33))].into(),
        )
        .unwrap();
        b.set_endpoint(public(11), Some(endpoint(1))).unwrap();
        b.set_endpoint(public(33), Some(endpoint(3))).unwrap();
        handshake(&mut a, &mut b);

        let original = packet(1, 2);
        let encrypted = network(a.outgoing(&original), 2, 4);
        assert!(b.incoming(endpoint(3), &encrypted).is_none());
        // The control: the same datagram from 11's own endpoint is accepted,
        // which also shows the drop above did not consume its counter.
        let Some(Output::Tunnel(clear)) = b.incoming(endpoint(1), &encrypted) else {
            panic!("expected the packet from the pinned endpoint");
        };
        assert_eq!(clear.as_ref(), original);
    }

    fn sized(source: u8, destination: u8, len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        bytes[..21].copy_from_slice(&packet(source, destination));
        bytes[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        bytes
    }

    #[test]
    fn mesh_mtu_bounds_overlay_packets_in_both_directions() {
        assert_eq!(MTU, 1280);
        let mut a = configured(11, 1, 22, 2);
        let mut b = configured(22, 2, 11, 1);
        handshake(&mut a, &mut b);
        let largest = sized(1, 2, MTU);
        let encrypted = network(a.outgoing(&largest), 2, 4);
        assert!(encrypted.len() <= WIRE_LIMIT);
        let Some(Output::Tunnel(clear)) = b.incoming(endpoint(1), &encrypted) else {
            panic!("expected a full-MTU overlay packet");
        };
        assert_eq!(clear.as_ref(), largest);
        assert!(a.outgoing(&sized(1, 2, MTU + 1)).is_none());
        assert!(b.outgoing(&sized(2, 1, MTU + 1)).is_none());
        // A peer that encrypts an oversized inner packet still cannot deliver it.
        let key = public(22);
        let oversized = a
            .peers
            .get_mut(&key)
            .unwrap()
            .tunnel
            .encapsulate_with_session(Packet::copy_from(&sized(1, 2, MTU + 1)[..]))
            .unwrap();
        assert!(b
            .incoming(endpoint(1), oversized.into_bytes().as_ref())
            .is_none());
    }

    #[test]
    fn handshake_rate_counters_reset_on_the_timer_schedule() {
        let mut b = configured(22, 2, 11, 1);
        let answer = |b: &mut Wire| {
            let mut a = configured(11, 1, 22, 2);
            let init = network(a.outgoing(&packet(1, 2)), 2, 1);
            match b.incoming(endpoint(1), &init) {
                Some(Output::Network(_, reply)) => reply.as_ref()[0],
                _ => panic!("expected a handshake response or cookie reply"),
            }
        };
        let replies: Vec<_> = (0..105).map(|_| answer(&mut b)).collect();
        assert!(replies[..100].iter().all(|&kind| kind == 2));
        assert_eq!(replies[100..], [3; 5]);
        // GotaTun clears the counters only after its one-second period, and
        // only when asked. `Tunn::update_timers` also asks, but only for a
        // peer with an endpoint. Unpin the peer while the timers run so the
        // reset cannot depend on peer timers. Poll rather than sleep once.
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            b.set_endpoint(public(11), None).unwrap();
            assert!(b.timers().is_empty());
            b.set_endpoint(public(11), Some(endpoint(1))).unwrap();
            if answer(&mut b) == 2 {
                break;
            }
            assert!(
                std::time::Instant::now() < limit,
                "handshake rate counters were never reset"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    // Static and ephemeral keys published with Wireshark's WireGuard
    // decryption tests for the same capture (test/suite_decryption.py).
    const RESPONDER_STATIC: &str = "cFIxTUyBs1Qil414hBwEgvasEax8CKJ5IS5ZougplWs=";
    const RESPONDER_PUBLIC: &str = "YDCttCs9e1J52/g9vEnwJJa+2x6RqaayAYMpSVQfGEY=";
    const INITIATOR_PUBLIC: &str = "Igge9KzRytKNwrgkzDE/8hrLu6Ly0OqVdvOPWhA5KR4=";
    const RESPONDER_EPHEMERAL: &str = "QC4/FZKhFf0b/eXEcCecmZNt6V6PXmRa4EWG1PIYTU4=";

    fn key32(text: &str) -> [u8; 32] {
        let mut bits = 0u32;
        let mut count = 0;
        let mut out = Vec::new();
        for byte in text.bytes().take_while(|&byte| byte != b'=') {
            let value = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => panic!("invalid base64"),
            };
            bits = bits << 6 | u32::from(value);
            count += 6;
            if count >= 8 {
                count -= 8;
                out.push((bits >> count) as u8);
            }
        }
        out.try_into().unwrap()
    }

    fn hash(parts: &[&[u8]]) -> [u8; 32] {
        use blake2::Digest;
        let mut hasher = blake2::Blake2s256::new();
        for part in parts {
            hasher.update(part);
        }
        hasher.finalize().into()
    }

    fn hmac(key: &[u8; 32], data: &[u8]) -> [u8; 32] {
        let mut inner = [0x36; 64];
        let mut outer = [0x5c; 64];
        for (index, byte) in key.iter().enumerate() {
            inner[index] ^= byte;
            outer[index] ^= byte;
        }
        hash(&[&outer, &hash(&[&inner, data])])
    }

    fn kdf<const N: usize>(key: &[u8; 32], input: &[u8]) -> [[u8; 32]; N] {
        let secret = hmac(key, input);
        let mut out = [[0; 32]; N];
        let mut previous = Vec::new();
        for (index, slot) in out.iter_mut().enumerate() {
            previous.push(index as u8 + 1);
            *slot = hmac(&secret, &previous);
            previous = slot.to_vec();
        }
        out
    }

    fn open(key: &[u8; 32], counter: u64, aad: &[u8], sealed: &[u8]) -> Vec<u8> {
        use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
        let key = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).unwrap());
        let mut nonce = [0; 12];
        nonce[4..].copy_from_slice(&counter.to_le_bytes());
        let mut buffer = sealed.to_vec();
        key.open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad),
            &mut buffer,
        )
        .expect("authenticated decryption")
        .to_vec()
    }

    fn dh(private: [u8; 32], public: &[u8]) -> [u8; 32] {
        let public: [u8; 32] = public.try_into().unwrap();
        x25519::StaticSecret::from(private)
            .diffie_hellman(&x25519::PublicKey::from(public))
            .to_bytes()
    }

    #[test]
    fn linux_initiation_is_answered_and_its_transport_decrypts_with_the_key_log() {
        let capture = include_bytes!("fixtures/linux-wireguard.bin");
        let (init, rest) = capture.split_at(148);
        let (response, data) = rest.split_at(92);
        let responder = key32(RESPONDER_STATIC);
        let initiator = key32(INITIATOR_PUBLIC);
        assert_eq!(
            *x25519::PublicKey::from(&x25519::StaticSecret::from(responder)).as_bytes(),
            key32(RESPONDER_PUBLIC)
        );

        // The responder's Wire verifies MAC1, decrypts the static key and
        // timestamp of the Linux initiation, and answers it.
        let source: SocketAddr = ([192, 0, 2, 9], 51820).into();
        let mut wire = Wire::new(&PrivateKey::new(responder), [ip(2)].into());
        wire.replace([initiator], BTreeMap::new()).unwrap();
        wire.set_endpoint(initiator, Some(source)).unwrap();
        let Some(Output::Network(to, reply)) = wire.incoming(source, init) else {
            panic!("Wire did not answer the recorded Linux initiation");
        };
        assert_eq!(to, source);
        assert_eq!(reply.as_ref()[0], 2);
        assert_eq!(reply.as_ref()[8..12], init[4..8]);

        // Independent Noise IKpsk2 derivation from the published key log.
        let mut chain = hash(&[b"Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s"]);
        let mut transcript = hash(&[&chain, b"WireGuard v1 zx2c4 Jason@zx2c4.com"]);
        transcript = hash(&[&transcript, &key32(RESPONDER_PUBLIC)]);
        let ephemeral = &init[8..40];
        [chain] = kdf(&chain, ephemeral);
        transcript = hash(&[&transcript, ephemeral]);
        let [next, key] = kdf(&chain, &dh(responder, ephemeral));
        chain = next;
        assert_eq!(open(&key, 0, &transcript, &init[40..88]), initiator);
        transcript = hash(&[&transcript, &init[40..88]]);
        let [next, key] = kdf(&chain, &dh(responder, &initiator));
        chain = next;
        let stamp = open(&key, 0, &transcript, &init[88..116]);
        assert_eq!(
            u32::from_be_bytes(stamp[8..12].try_into().unwrap()),
            356_537_872
        );
        transcript = hash(&[&transcript, &init[88..116]]);

        let ephemeral_private = key32(RESPONDER_EPHEMERAL);
        let responder_ephemeral = &response[12..44];
        assert_eq!(
            x25519::PublicKey::from(&x25519::StaticSecret::from(ephemeral_private)).as_bytes(),
            responder_ephemeral
        );
        [chain] = kdf(&chain, responder_ephemeral);
        transcript = hash(&[&transcript, responder_ephemeral]);
        [chain] = kdf(&chain, &dh(ephemeral_private, ephemeral));
        [chain] = kdf(&chain, &dh(ephemeral_private, &initiator));
        let [next, tau, key] = kdf(&chain, &[0; 32]);
        chain = next;
        transcript = hash(&[&transcript, &tau]);
        assert!(open(&key, 0, &transcript, &response[44..60]).is_empty());
        let [initiator_send, _] = kdf(&chain, &[]);

        assert_eq!(data[0], 4);
        let counter = u64::from_le_bytes(data[8..16].try_into().unwrap());
        let plain = open(&initiator_send, counter, &[], &data[16..]);
        let total = usize::from(u16::from_be_bytes([plain[2], plain[3]]));
        assert!(plain.len().is_multiple_of(16) && total <= plain.len());
        let inner = &plain[..total];
        assert!(
            addresses(inner).is_some(),
            "Wire cannot parse the inner packet"
        );
        let header = usize::from(inner[0] & 15) * 4;
        assert_eq!((inner[0] >> 4, inner[9], inner[header]), (4, 1, 8));
    }
}
