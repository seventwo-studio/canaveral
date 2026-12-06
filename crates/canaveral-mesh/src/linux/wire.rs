//! Native-endian Linux Netlink UAPI. Socket addresses preserve network order.
use crate::{EnforcedPeer, PeerStats, PublicKey};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::time::Duration;

pub const REQUEST: u16 = 1;
pub const ACK: u16 = 4;
pub const DUMP: u16 = 0x300;
pub const CREATE_EXCLUSIVE: u16 = 0x600;
pub const ERROR: u16 = 2;
pub const DONE: u16 = 3;
pub const INTERRUPTED: u16 = 0x10;
pub const GENL_CONTROL: u16 = 0x10;
pub const NEW_LINK: u16 = 16;
pub const DEL_LINK: u16 = 17;
pub const GET_LINK: u16 = 18;
pub const NEW_ADDR: u16 = 20;
pub const DEL_ADDR: u16 = 21;
pub const GET_ADDR: u16 = 22;
pub const NEW_ROUTE: u16 = 24;
pub const DEL_ROUTE: u16 = 25;
pub const GET_ROUTE: u16 = 26;
const NESTED: u16 = 0x8000;
const INET: u16 = 2;
const INET6: u16 = 10;
const WG_REPLACE_PEERS: u32 = 1;
const WG_REMOVE_PEER: u32 = 1;
const WG_REPLACE_ALLOWED: u32 = 2;
const WG_UPDATE_ONLY: u32 = 4;

pub fn malformed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Linux netlink response")
}

pub fn u16_at(bytes: &[u8], offset: usize) -> io::Result<u16> {
    Ok(u16::from_ne_bytes(fixed(bytes, offset)?))
}

pub fn u32_at(bytes: &[u8], offset: usize) -> io::Result<u32> {
    Ok(u32::from_ne_bytes(fixed(bytes, offset)?))
}

pub fn u64_at(bytes: &[u8], offset: usize) -> io::Result<u64> {
    Ok(u64::from_ne_bytes(fixed(bytes, offset)?))
}

fn fixed<const N: usize>(bytes: &[u8], offset: usize) -> io::Result<[u8; N]> {
    bytes
        .get(offset..offset + N)
        .ok_or_else(malformed)?
        .try_into()
        .map_err(|_| malformed())
}

#[derive(Clone, Copy)]
pub struct Attr<'a>(pub u16, pub &'a [u8]);

pub fn attrs(mut bytes: &[u8]) -> io::Result<Vec<Attr<'_>>> {
    let mut result = Vec::new();
    while !bytes.is_empty() {
        let len = usize::from(u16_at(bytes, 0)?);
        if len < 4 || len.next_multiple_of(4) > bytes.len() {
            return Err(malformed());
        }
        result.push(Attr(u16_at(bytes, 2)? & 0x3fff, &bytes[4..len]));
        bytes = &bytes[len.next_multiple_of(4)..];
    }
    Ok(result)
}

pub fn attr(out: &mut Vec<u8>, kind: u16, value: &[u8]) {
    let len = u16::try_from(value.len() + 4).expect("bounded netlink attribute");
    out.extend(len.to_ne_bytes());
    out.extend(kind.to_ne_bytes());
    out.extend(value);
    out.resize(out.len().next_multiple_of(4), 0);
}

fn nested(out: &mut Vec<u8>, kind: u16, values: &[u8]) {
    attr(out, kind | NESTED, values);
}

fn string(out: &mut Vec<u8>, kind: u16, value: &str) {
    let mut value = value.as_bytes().to_vec();
    value.push(0);
    attr(out, kind, &value);
}

pub fn text(bytes: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(bytes.strip_suffix(&[0]).ok_or_else(malformed)?).map_err(|_| malformed())
}

pub struct Message<'a> {
    pub kind: u16,
    pub flags: u16,
    pub sequence: u32,
    pub data: &'a [u8],
}

pub fn messages(mut data: &[u8]) -> io::Result<Vec<Message<'_>>> {
    let mut result = Vec::new();
    while !data.is_empty() {
        let len = u32_at(data, 0)? as usize;
        if len < 16 || len.next_multiple_of(4) > data.len() {
            return Err(malformed());
        }
        result.push(Message {
            kind: u16_at(data, 4)?,
            flags: u16_at(data, 6)?,
            sequence: u32_at(data, 8)?,
            data: &data[16..len],
        });
        data = &data[len.next_multiple_of(4)..];
    }
    Ok(result)
}

pub fn request(kind: u16, flags: u16, sequence: u32, body: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(16 + body.len());
    bytes.extend(((16 + body.len()) as u32).to_ne_bytes());
    bytes.extend(kind.to_ne_bytes());
    bytes.extend((REQUEST | flags).to_ne_bytes());
    bytes.extend(sequence.to_ne_bytes());
    bytes.extend([0; 4]);
    bytes.extend(body);
    bytes
}

#[derive(Default)]
pub struct Link {
    pub index: u32,
    pub name: String,
    pub owner: String,
    pub kind: String,
    pub peer: Option<u32>,
    pub namespace: Option<u32>,
    pub master: Option<u32>,
}

pub fn link(data: &[u8]) -> io::Result<Link> {
    let mut result = Link {
        index: u32_at(data, 4)?,
        ..Link::default()
    };
    for Attr(kind, value) in attrs(data.get(16..).ok_or_else(malformed)?)? {
        match kind {
            3 => result.name = text(value)?.to_owned(),
            5 => result.peer = Some(u32_at(value, 0)?),
            10 => result.master = Some(u32_at(value, 0)?),
            18 => {
                for Attr(kind, value) in attrs(value)? {
                    if kind == 1 {
                        result.kind = text(value)?.to_owned();
                    }
                }
            }
            20 => result.owner = text(value)?.to_owned(),
            37 => result.namespace = Some(u32_at(value, 0)?),
            _ => {}
        }
    }
    Ok(result)
}

pub fn link_request(index: u32, up: Option<bool>) -> Vec<u8> {
    let mut bytes = vec![0; 16];
    bytes[4..8].copy_from_slice(&index.to_ne_bytes());
    if let Some(up) = up {
        bytes[8..12].copy_from_slice(&u32::from(up).to_ne_bytes());
        bytes[12..16].copy_from_slice(&1u32.to_ne_bytes());
    }
    bytes
}

pub fn named_link(name: &str) -> Vec<u8> {
    let mut bytes = link_request(0, None);
    string(&mut bytes, 3, name);
    bytes
}

pub fn create_link(name: &str) -> Vec<u8> {
    let mut bytes = named_link(name);
    let mut info = Vec::new();
    string(&mut info, 1, "wireguard");
    nested(&mut bytes, 18, &info);
    bytes
}

pub fn set_link_alias(index: u32, owner: &str) -> Vec<u8> {
    let mut bytes = link_request(index, None);
    string(&mut bytes, 20, owner);
    bytes
}

pub fn owned_wireguard(link: Option<Link>, name: &str, owner: &str) -> io::Result<Option<u32>> {
    let Some(link) = link.filter(|link| link.name == name) else {
        return Ok(None);
    };
    if link.index == 0 || link.kind != "wireguard" || link.owner != owner {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "foreign Linux mesh interface",
        ));
    }
    Ok(Some(link.index))
}

pub fn prefix(ip: IpAddr) -> (u16, u8, Vec<u8>) {
    match ip {
        IpAddr::V4(ip) => (INET, 32, ip.octets().to_vec()),
        IpAddr::V6(ip) => (INET6, 128, ip.octets().to_vec()),
    }
}

fn ip(family: u16, bytes: &[u8]) -> io::Result<IpAddr> {
    match family {
        INET if bytes.len() == 4 => Ok(Ipv4Addr::from(fixed(bytes, 0)?).into()),
        INET6 if bytes.len() == 16 => Ok(Ipv6Addr::from(fixed(bytes, 0)?).into()),
        _ => Err(malformed()),
    }
}

pub fn address_request(index: u32, address: IpAddr) -> Vec<u8> {
    let (family, length, value) = prefix(address);
    let mut bytes = vec![family as u8, length, 0, 0];
    bytes.extend(index.to_ne_bytes());
    attr(&mut bytes, 1, &value);
    attr(&mut bytes, 2, &value);
    bytes
}

pub fn address(data: &[u8], index: u32) -> io::Result<Option<IpAddr>> {
    if u32_at(data, 4)? != index {
        return Ok(None);
    }
    let family = data[0].into();
    let raw = attrs(&data[8..])?;
    raw.iter()
        .find(|field| field.0 == 2)
        .or_else(|| raw.iter().find(|field| field.0 == 1))
        .map(|field| ip(family, field.1))
        .transpose()
}

pub fn route_request(index: u32, address: IpAddr) -> Vec<u8> {
    let (family, length, value) = prefix(address);
    // Main table, Canaveral-owned protocol (99), link scope, unicast.
    let mut bytes = vec![family as u8, length, 0, 0, 254, 99, 253, 1, 0, 0, 0, 0];
    attr(&mut bytes, 1, &value);
    attr(&mut bytes, 4, &index.to_ne_bytes());
    bytes
}

pub fn route(data: &[u8], index: u32) -> io::Result<Option<IpAddr>> {
    let header = data.get(..12).ok_or_else(malformed)?;
    if header[4..8] != [254, 99, 253, 1] {
        return Ok(None);
    }
    let attrs = attrs(&data[12..])?;
    if !attrs
        .iter()
        .any(|field| field.0 == 4 && u32_at(field.1, 0).ok() == Some(index))
    {
        return Ok(None);
    }
    attrs
        .iter()
        .find(|field| field.0 == 1)
        .map(|field| {
            let address = ip(header[0].into(), field.1)?;
            crate::require_host_prefix(address, header[1])?;
            Ok(address)
        })
        .transpose()
}

pub fn family_request() -> Vec<u8> {
    let mut bytes = vec![3, 2, 0, 0];
    string(&mut bytes, 2, "wireguard");
    bytes
}

pub fn family(data: &[u8]) -> io::Result<u16> {
    for Attr(kind, value) in attrs(data.get(4..).ok_or_else(malformed)?)? {
        if kind == 1 {
            return u16_at(value, 0);
        }
    }
    Err(malformed())
}

fn wg_request(command: u8, index: u32) -> Vec<u8> {
    let mut bytes = vec![command, 1, 0, 0];
    attr(&mut bytes, 1, &index.to_ne_bytes());
    bytes
}

pub fn get_peers(index: u32) -> Vec<u8> {
    wg_request(0, index)
}

pub fn set_device(index: u32, private: &PublicKey, port: u16) -> Vec<u8> {
    let mut bytes = wg_request(1, index);
    attr(&mut bytes, 3, private);
    attr(&mut bytes, 6, &port.to_ne_bytes());
    bytes
}

pub fn clear_peers(index: u32) -> Vec<u8> {
    let mut bytes = wg_request(1, index);
    attr(&mut bytes, 5, &WG_REPLACE_PEERS.to_ne_bytes());
    bytes
}

pub fn set_peer(
    index: u32,
    key: &PublicKey,
    addresses: &BTreeSet<IpAddr>,
    endpoint: Option<SocketAddr>,
) -> Vec<u8> {
    peer_request(index, key, WG_REPLACE_ALLOWED, Some(addresses), endpoint)
}

pub fn remove_peer(index: u32, key: &PublicKey) -> Vec<u8> {
    peer_request(index, key, WG_REMOVE_PEER | WG_UPDATE_ONLY, None, None)
}

pub fn set_endpoint(index: u32, key: &PublicKey, endpoint: SocketAddr) -> Vec<u8> {
    peer_request(index, key, WG_UPDATE_ONLY, None, Some(endpoint))
}

fn peer_request(
    index: u32,
    key: &PublicKey,
    flags: u32,
    addresses: Option<&BTreeSet<IpAddr>>,
    endpoint: Option<SocketAddr>,
) -> Vec<u8> {
    let mut bytes = wg_request(1, index);
    let mut fields = Vec::new();
    attr(&mut fields, 1, key);
    attr(&mut fields, 3, &flags.to_ne_bytes());
    if let Some(endpoint) = endpoint {
        attr(&mut fields, 4, &socket_address(endpoint));
    }
    if let Some(addresses) = addresses {
        let mut allowed = Vec::new();
        for address in addresses {
            let (family, length, bytes) = prefix(*address);
            let mut field = Vec::new();
            attr(&mut field, 1, &family.to_ne_bytes());
            attr(&mut field, 2, &bytes);
            attr(&mut field, 3, &[length]);
            nested(&mut allowed, 0, &field);
        }
        nested(&mut fields, 9, &allowed);
    }
    let mut peers = Vec::new();
    nested(&mut peers, 0, &fields);
    nested(&mut bytes, 8, &peers);
    bytes
}

fn socket_address(address: SocketAddr) -> Vec<u8> {
    let mut bytes = Vec::new();
    match address {
        SocketAddr::V4(address) => {
            bytes.extend(INET.to_ne_bytes());
            bytes.extend(address.port().to_be_bytes());
            bytes.extend(address.ip().octets());
            bytes.extend([0; 8]);
        }
        SocketAddr::V6(address) => {
            bytes.extend(INET6.to_ne_bytes());
            bytes.extend(address.port().to_be_bytes());
            bytes.extend(address.flowinfo().to_be_bytes());
            bytes.extend(address.ip().octets());
            bytes.extend(address.scope_id().to_ne_bytes());
        }
    }
    bytes
}

fn endpoint(bytes: &[u8]) -> io::Result<SocketAddr> {
    let port = u16::from_be_bytes(fixed(bytes, 2)?);
    match u16_at(bytes, 0)? {
        INET if bytes.len() == 16 => Ok((Ipv4Addr::from(fixed(bytes, 4)?), port).into()),
        INET6 if bytes.len() == 28 => Ok(SocketAddrV6::new(
            Ipv6Addr::from(fixed(bytes, 8)?),
            port,
            u32::from_be_bytes(fixed(bytes, 4)?),
            u32_at(bytes, 24)?,
        )
        .into()),
        _ => Err(malformed()),
    }
}

#[derive(Default)]
pub struct KernelPeer {
    pub addresses: BTreeSet<IpAddr>,
    pub endpoint: Option<SocketAddr>,
    pub stats: PeerStats,
    pub handshake_wall: Option<Duration>,
}

impl KernelPeer {
    pub fn projection(self) -> EnforcedPeer {
        EnforcedPeer {
            allowed_addresses: self.addresses,
            grace: None,
        }
    }
}

pub fn peers(
    index: u32,
    fragments: impl IntoIterator<Item = impl AsRef<[u8]>>,
) -> io::Result<BTreeMap<PublicKey, KernelPeer>> {
    let mut peers = BTreeMap::<PublicKey, KernelPeer>::new();
    let mut saw_index = false;
    for fragment in fragments {
        let fragment = fragment.as_ref();
        for Attr(kind, value) in attrs(fragment.get(4..).ok_or_else(malformed)?)? {
            match kind {
                1 => {
                    if u32_at(value, 0)? != index {
                        return Err(malformed());
                    }
                    saw_index = true;
                }
                8 => {
                    for Attr(_, value) in attrs(value)? {
                        let fields = attrs(value)?;
                        let key = fields
                            .iter()
                            .find(|field| field.0 == 1)
                            .ok_or_else(malformed)?;
                        let key = PublicKey::try_from(key.1).map_err(|_| malformed())?;
                        let peer = peers.entry(key).or_default();
                        for Attr(kind, value) in fields {
                            match kind {
                                4 => peer.endpoint = Some(endpoint(value)?),
                                6 => {
                                    let sec = u64_at(value, 0)?;
                                    let ns = u64_at(value, 8)?;
                                    if ns >= 1_000_000_000 {
                                        return Err(malformed());
                                    }
                                    peer.handshake_wall = (sec != 0 || ns != 0)
                                        .then(|| Duration::new(sec, ns as u32));
                                }
                                7 => peer.stats.received_bytes = u64_at(value, 0)?,
                                8 => peer.stats.sent_bytes = u64_at(value, 0)?,
                                9 => {
                                    for Attr(_, nested) in attrs(value)? {
                                        let fields = attrs(nested)?;
                                        let field = |id| {
                                            fields
                                                .iter()
                                                .find(|field| field.0 == id)
                                                .map(|field| field.1)
                                                .ok_or_else(malformed)
                                        };
                                        let address = ip(u16_at(field(1)?, 0)?, field(2)?)?;
                                        let length = <[u8; 1]>::try_from(field(3)?)
                                            .map_err(|_| malformed())?[0];
                                        crate::require_host_prefix(address, length)?;
                                        peer.addresses.insert(address);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if !saw_index {
        return Err(malformed());
    }
    Ok(peers)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixed little-endian fixture for WG_CMD_GET_DEVICE, including a scoped
    // IPv6 endpoint, a public-key fixture and one allowed IPv4 host address.
    // The privileged suite also validates live dumps through this decoder.
    #[test]
    #[cfg(target_endian = "little")]
    fn decodes_wireguard_dump_and_rejects_wider_native_prefix() {
        let mut reply = [
            0, 1, 0, 0, 8, 0, 1, 0, 7, 0, 0, 0, 108, 0, 8, 128, 104, 0, 0, 128, 36, 0, 1, 0, 2, 2,
            2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
            2, 32, 0, 4, 0, 10, 0, 202, 108, 0, 0, 0, 0, 0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 2, 4, 0, 0, 0, 32, 0, 9, 128, 28, 0, 0, 128, 6, 0, 1, 0, 2, 0, 0, 0, 8, 0, 2,
            0, 10, 0, 0, 2, 5, 0, 3, 0, 32, 0, 0, 0,
        ];
        let native = peers(7, [&reply]).unwrap();
        let peer = &native[&[2; 32]];
        assert_eq!(
            peer.addresses,
            BTreeSet::from(["10.0.0.2".parse().unwrap()])
        );
        assert_eq!(peer.endpoint.unwrap().to_string(), "[fe80::2%4]:51820");
        let length = reply.len();
        reply[length - 4] = 24;
        assert_eq!(
            peers(7, [&reply]).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(peers(7, [&reply[..reply.len() - 1]]).is_err());
    }

    #[test]
    fn encodes_exclusive_owned_link_and_validates_frames() {
        let body = create_link("cnv0");
        let frame = request(NEW_LINK, ACK | CREATE_EXCLUSIVE, 9, &body);
        let reply = messages(&frame).unwrap();
        assert_eq!(reply[0].kind, NEW_LINK);
        assert_eq!(reply[0].flags, REQUEST | ACK | CREATE_EXCLUSIVE);
        assert_eq!(reply[0].sequence, 9);
        let link = link(reply[0].data).unwrap();
        assert_eq!(
            (link.name.as_str(), link.kind.as_str(), link.owner.as_str()),
            ("cnv0", "wireguard", "")
        );
        let alias = super::link(&set_link_alias(7, "canaveral/fixture")).unwrap();
        assert_eq!(
            (alias.index, alias.owner.as_str()),
            (7, "canaveral/fixture")
        );
        assert!(messages(&frame[..frame.len() - 1]).is_err());
    }

    #[test]
    fn wireguard_ownership_distinguishes_existing_and_unmarked_links() {
        // Reduced RTM_NEWLINK reply fixtures. The live namespace suite also
        // reads the kernel's links after creation and when refusing adoption.
        let fixture = |name, owner| {
            let mut bytes = create_link(name);
            bytes[4..8].copy_from_slice(&7u32.to_ne_bytes());
            if let Some(owner) = owner {
                string(&mut bytes, 20, owner);
            }
            link(&bytes).unwrap()
        };
        let owner = "canaveral/fixture";
        assert_eq!(owned_wireguard(None, "mesh-wg", owner).unwrap(), None);
        assert_eq!(
            owned_wireguard(Some(fixture("mesh-wg", Some(owner))), "mesh-wg", owner).unwrap(),
            Some(7)
        );
        for alias in [None, Some("another-vpn")] {
            assert_eq!(
                owned_wireguard(Some(fixture("mesh-wg", alias)), "mesh-wg", owner)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
        }
        assert_eq!(
            owned_wireguard(
                Some(fixture("other-wg", Some("another-vpn"))),
                "mesh-wg",
                owner
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn portable_endpoint_and_route_round_trips() {
        for endpoint_address in ["192.0.2.1:51820", "[fe80::2%9]:51820"] {
            let addr = endpoint_address.parse().unwrap();
            assert_eq!(endpoint(&socket_address(addr)).unwrap(), addr);
            assert_eq!(
                route(&route_request(2, addr.ip()), 2).unwrap(),
                Some(addr.ip())
            );
        }
    }
}
