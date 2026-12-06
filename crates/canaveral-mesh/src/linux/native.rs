#![allow(unsafe_code)]

use super::gate::KernelGate;
use super::{context, netlink, program, wire};
use crate::{
    Adapter, AppliedRevision, ContinuousClock, Enforcement, Gate, InterfaceConfig, NodeId, Pair,
    Path, PeerIdentity, PeerStats, PublicKey, RelayDatagram, Scope, Tick, MAX_REGISTRATIONS,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub struct LinuxClock {
    boot: Uuid,
}

impl LinuxClock {
    pub fn open() -> io::Result<Self> {
        let boot = context(
            fs::read_to_string("/proc/sys/kernel/random/boot_id"),
            "read Linux boot ID from /proc/sys/kernel/random/boot_id",
        )?;
        let boot = boot
            .trim()
            .parse()
            .map_err(|_| invalid("invalid Linux boot ID"))?;
        context(boot_time(), "read CLOCK_BOOTTIME")?;
        Ok(Self { boot })
    }
}

impl ContinuousClock for LinuxClock {
    fn now(&self) -> Tick {
        // A clock failure must age out all permissions.
        boot_time().unwrap_or(Tick::MAX)
    }

    fn boot_id(&self) -> Uuid {
        self.boot
    }
}

fn boot_time() -> io::Result<Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: time is writable and the clock does not need external state.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Duration::new(time.tv_sec as u64, time.tv_nsec as u32))
}

pub struct LinuxConfig {
    pub scope: Scope,
    pub node: NodeId,
    pub wireguard: String,
    /// Two owned, reciprocal veth devices in this network namespace.
    pub inside: String,
    pub outside: String,
    /// L3 device on the inside segment. Relay socket, address and routing are
    /// confined to this segment by provisioning.
    pub underlay: String,
    /// Private, pre-provisioned bpffs root. Pins are scoped by installation/node.
    pub bpffs: PathBuf,
    /// Private, pre-provisioned regular directory for the adapter lock.
    pub runtime: PathBuf,
}

impl LinuxConfig {
    pub fn ownership_marker(&self) -> String {
        format!("canaveral/{}/{}", self.scope.installation, self.node)
    }

    pub fn owner_directory(&self) -> String {
        format!("{}-{}", self.scope.installation, self.node)
    }
}

struct RelaySocket {
    socket: UdpSocket,
    permit: Option<(Pair, u32, AppliedRevision, u64, u32)>,
}

pub struct LinuxAdapter {
    config: LinuxConfig,
    owner: String,
    _lock: File,
    gate: KernelGate,
    wireguard: Option<u32>,
    family: u16,
    clock: LinuxClock,
    grant: Option<Gate>,
    expected: Option<Enforcement>,
    needs_flush: bool,
    inside: u32,
    outside: u32,
    outside_bridge: u32,
    relay_sockets: BTreeMap<SocketAddr, RelaySocket>,
    mark_sequence: u32,
}

impl LinuxAdapter {
    /// Open inside the dedicated mesh network namespace. The underlay topology
    /// is provisioned before this call and has no path around the veth pair.
    pub fn open(config: LinuxConfig) -> io::Result<Self> {
        for name in [
            &config.wireguard,
            &config.inside,
            &config.outside,
            &config.underlay,
        ] {
            if name.is_empty()
                || name.len() >= 16
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            {
                return Err(invalid("invalid Linux mesh interface name"));
            }
        }
        let lock_path = config.runtime.join(config.owner_directory());
        let lock = context(
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&lock_path),
            format_args!("open Linux mesh lock {}", lock_path.display()),
        )?;
        context(
            lock.try_lock().map_err(io::Error::from),
            format_args!("acquire Linux mesh lock {}", lock_path.display()),
        )?;
        let owner = config.ownership_marker();
        let wireguard = wire::owned_wireguard(
            context(
                netlink::link(&config.wireguard),
                format_args!("look up WireGuard interface {}", config.wireguard),
            )?,
            &config.wireguard,
            &owner,
        )?;
        let inside = owned_link(&config.inside, &owner, "veth")?;
        let outside = owned_link(&config.outside, &owner, "veth")?;
        if inside.index == outside.index
            || inside.peer != Some(outside.index)
            || outside.peer != Some(inside.index)
            || inside.namespace.is_some()
            || outside.namespace.is_some()
        {
            return Err(invalid(
                "mesh boundary requires a same-namespace reciprocal veth pair",
            ));
        }
        let underlay = owned_link(&config.underlay, &owner, "bridge")?;
        let outside_bridge = context(
            check_bridge(&inside, &outside, &underlay),
            format_args!("inspect Linux mesh bridge topology for {}", config.underlay),
        )?;
        let pin_dir = config.bpffs.join(config.owner_directory());
        let mut gate = context(
            KernelGate::open(&pin_dir),
            format_args!("open mesh gate bpffs directory {}", pin_dir.display()),
        )?;
        gate.protect(
            "from-inside",
            inside.index,
            program::EGRESS,
            program::Mode::Tag {
                accepts_relay: true,
            },
        )?;
        gate.protect(
            "to-outside",
            outside.index,
            program::INGRESS,
            program::Mode::Release,
        )?;
        gate.protect(
            "from-outside",
            outside.index,
            program::EGRESS,
            program::Mode::Tag {
                accepts_relay: false,
            },
        )?;
        gate.protect(
            "to-inside",
            inside.index,
            program::INGRESS,
            program::Mode::Release,
        )?;
        gate.deny_host_ingress(outside_bridge)?;
        context(gate.close(), "close mesh TCX admission")?;
        if let Some(index) = wireguard {
            protect_overlay(&mut gate, index)?;
        } else {
            context(gate.stamp(None), "reset mesh TCX revision stamp")?;
        }
        let family = wireguard_family()?;
        let clock = LinuxClock::open()?;
        Ok(Self {
            config,
            owner,
            _lock: lock,
            gate,
            wireguard,
            family,
            clock,
            grant: None,
            expected: None,
            needs_flush: false,
            inside: inside.index,
            outside: outside.index,
            outside_bridge,
            relay_sockets: BTreeMap::new(),
            mark_sequence: 0,
        })
    }

    /// Caller supplies the listener tuple assigned by the authenticated
    /// rendezvous service. Keep sockets private so grant changes can flush RX.
    pub fn bind_relay(&mut self, listener: SocketAddr) -> io::Result<()> {
        if self.relay_sockets.contains_key(&listener) {
            return Ok(());
        }
        if self.relay_sockets.len() >= MAX_REGISTRATIONS || listener.ip().is_unspecified() {
            return Err(invalid("invalid or excessive Linux mesh relay listener"));
        }
        let socket = bind_relay(listener, &self.config.underlay)?;
        self.relay_sockets.insert(
            listener,
            RelaySocket {
                socket,
                permit: None,
            },
        );
        Ok(())
    }

    /// Read one untruncated datagram from an existing listener. The caller
    /// passes it to the authenticated core relay for admission.
    pub fn receive_relay(
        &self,
        listener: SocketAddr,
        buffer: &mut [u8],
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        let socket = &self
            .relay_sockets
            .get(&listener)
            .ok_or_else(|| invalid("unknown relay listener"))?
            .socket;
        if buffer.len() <= crate::MAX_DATAGRAM_BYTES {
            return Err(invalid("relay buffer must include a truncation sentinel"));
        }
        match socket.recv_from(buffer) {
            Ok((size, source)) if (1..=crate::MAX_DATAGRAM_BYTES).contains(&size) => {
                Ok(Some((size, source)))
            }
            Ok(_) => Ok(None),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn kernel_endpoints(&self) -> io::Result<BTreeMap<PublicKey, Option<SocketAddr>>> {
        Ok(self
            .peers()?
            .into_iter()
            .map(|(key, peer)| (key, peer.endpoint))
            .collect())
    }

    /// Delete only owned devices. Delete the veth boundary before removing its
    /// persistent deny links so uninstall cannot open a surviving bypass.
    pub fn uninstall(mut self) -> io::Result<()> {
        self.close()?;
        self.check_transport()?;
        if self.wireguard.is_some() {
            let index = self.index()?;
            netlink::route()?.command(wire::DEL_LINK, 0, &wire::link_request(index, None))?;
        }
        netlink::route()?.command(wire::DEL_LINK, 0, &wire::link_request(self.inside, None))?;
        self.gate.remove()
    }

    fn check_transport(&self) -> io::Result<()> {
        let inside = owned_link(&self.config.inside, &self.owner, "veth")?;
        let outside = owned_link(&self.config.outside, &self.owner, "veth")?;
        if inside.index != self.inside
            || outside.index != self.outside
            || inside.peer != Some(outside.index)
            || outside.peer != Some(inside.index)
            || inside.namespace.is_some()
            || outside.namespace.is_some()
        {
            return Err(invalid("mesh transport boundary changed"));
        }
        let underlay = owned_link(&self.config.underlay, &self.owner, "bridge")?;
        if check_bridge(&inside, &outside, &underlay)? != self.outside_bridge {
            return Err(invalid("mesh outside bridge changed"));
        }
        check_routes(underlay.index, self.wireguard)
    }

    fn index(&self) -> io::Result<u32> {
        let link = owned_link(&self.config.wireguard, &self.owner, "wireguard")?;
        if self.wireguard != Some(link.index) {
            return Err(invalid("mesh WireGuard link changed"));
        }
        Ok(link.index)
    }

    fn peers(&self) -> io::Result<BTreeMap<PublicKey, wire::KernelPeer>> {
        let index = self.index()?;
        let messages =
            netlink::generic()?.request(self.family, wire::DUMP, &wire::get_peers(index))?;
        wire::peers(index, messages)
    }

    fn wg(&self, bytes: &[u8]) -> io::Result<()> {
        netlink::generic()?.command(self.family, 0, bytes)
    }

    fn close(&mut self) -> io::Result<()> {
        self.grant = None;
        self.gate.close()?;
        for entry in self.relay_sockets.values_mut() {
            if let Some((_, mark, _, _, _)) = entry.permit.take() {
                self.gate.revoke_relay(mark)?;
            }
        }
        Ok(())
    }

    fn flush_local(&mut self) -> io::Result<()> {
        if self.needs_flush {
            // Removing peers drains WireGuard crypto and NAPI queues and
            // revokes session keys. Transit qdiscs retain their old tags.
            let index = self.index()?;
            let peers = self.peers()?;
            self.wg(&wire::clear_peers(index))?;
            for (key, peer) in peers {
                self.wg(&wire::set_peer(index, &key, &peer.addresses, peer.endpoint))?;
            }
        }
        let listeners: Vec<_> = self.relay_sockets.keys().copied().collect();
        self.relay_sockets.clear();
        for listener in listeners {
            self.bind_relay(listener)?;
        }
        self.needs_flush = false;
        Ok(())
    }

    fn restore_grant(&mut self, gate: Option<Gate>) -> io::Result<()> {
        if let Some(grant) = gate.filter(|grant| self.clock.now() < grant.deadline) {
            self.check_transport()?;
            if self.expected.is_none() || self.read_back()?.as_ref() != self.expected.as_ref() {
                return Err(io::Error::other(
                    "Linux mesh enforcement changed before enabling admission",
                ));
            }
            self.gate.open_grant(grant)?;
            self.grant = Some(grant);
            self.needs_flush = true;
        }
        Ok(())
    }

    fn reconcile_addresses(&self, index: u32, desired: &BTreeSet<IpAddr>) -> io::Result<()> {
        let current = addresses(index)?;
        for address in current.difference(desired) {
            netlink::route()?.command(
                wire::DEL_ADDR,
                0,
                &wire::address_request(index, *address),
            )?;
        }
        for address in desired.difference(&current) {
            netlink::route()?.command(
                wire::NEW_ADDR,
                wire::CREATE_EXCLUSIVE,
                &wire::address_request(index, *address),
            )?;
        }
        Ok(())
    }

    fn reconcile_routes(&self, index: u32, desired: &BTreeSet<IpAddr>) -> io::Result<()> {
        let current: BTreeSet<_> = netlink::route()?
            .request(wire::GET_ROUTE, wire::DUMP, &[0; 12])?
            .iter()
            .map(|data| wire::route(data, index))
            .collect::<io::Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();
        for destination in current.difference(desired) {
            netlink::route()?.command(
                wire::DEL_ROUTE,
                0,
                &wire::route_request(index, *destination),
            )?;
        }
        for destination in desired.difference(&current) {
            netlink::route()?.command(
                wire::NEW_ROUTE,
                wire::CREATE_EXCLUSIVE,
                &wire::route_request(index, *destination),
            )?;
        }
        Ok(())
    }
}

impl Adapter for LinuxAdapter {
    fn configure(&mut self, config: &InterfaceConfig) -> io::Result<()> {
        self.close()?;
        if config.scope != self.config.scope || config.node != self.config.node {
            return Err(invalid(
                "Linux mesh adapter belongs to another node or epoch",
            ));
        }
        let underlay = owned_link(&self.config.underlay, &self.owner, "bridge")?;
        if config.listen.port() == 0
            || (!config.listen.ip().is_unspecified()
                && !addresses(underlay.index)?.contains(&config.listen.ip()))
        {
            return Err(invalid(
                "WireGuard listen address is outside the configured underlay",
            ));
        }
        let index = if self.wireguard.is_some() {
            self.index()?
        } else {
            netlink::route()?.command(
                wire::NEW_LINK,
                wire::CREATE_EXCLUSIVE,
                &wire::create_link(&self.config.wireguard),
            )?;
            // Linux applies IFLA_IFALIAS on a separate link update, not on
            // creation. Only mark after this process's exclusive create ACK.
            let created = netlink::link(&self.config.wireguard)?
                .filter(|link| {
                    link.name == self.config.wireguard
                        && link.kind == "wireguard"
                        && link.index != 0
                        && link.owner.is_empty()
                })
                .ok_or_else(|| {
                    invalid("exclusively created WireGuard link is missing or changed")
                })?;
            context(
                netlink::route()?.command(
                    wire::NEW_LINK,
                    0,
                    &wire::set_link_alias(created.index, &self.owner),
                ),
                "mark newly created WireGuard link",
            )?;
            let index = owned_link(&self.config.wireguard, &self.owner, "wireguard")?.index;
            if index != created.index {
                return Err(invalid("new WireGuard link changed after marking"));
            }
            protect_overlay(&mut self.gate, index)?;
            self.wireguard = Some(index);
            index
        };
        self.wg(&wire::set_device(
            index,
            &config.private_key,
            config.listen.port(),
        ))?;
        self.reconcile_addresses(index, &config.overlay_addresses)?;
        netlink::route()?.command(wire::NEW_LINK, 0, &wire::link_request(index, Some(true)))
    }

    fn set_gate(&mut self, gate: Option<Gate>) -> io::Result<()> {
        self.close()?;
        if gate.is_some() {
            self.flush_local()?;
            self.restore_grant(gate)?;
        }
        Ok(())
    }

    fn install(&mut self, enforcement: &Enforcement) -> io::Result<()> {
        self.close()?;
        if enforcement.peers.values().any(|peer| peer.grace.is_some()) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Linux WireGuard requires zero key overlap",
            ));
        }
        let index = self.index()?;
        self.gate.stamp(None)?;
        self.wg(&wire::clear_peers(index))?;
        for (key, peer) in &enforcement.peers {
            self.wg(&wire::set_peer(index, key, &peer.allowed_addresses, None))?;
        }
        let addresses = enforcement
            .peers
            .values()
            .flat_map(|peer| peer.allowed_addresses.iter().copied())
            .collect();
        self.reconcile_routes(index, &addresses)?;
        self.gate.stamp(Some(enforcement.stamp))?;
        self.expected = Some(enforcement.clone());
        self.needs_flush = false;
        Ok(())
    }

    fn read_back(&self) -> io::Result<Option<Enforcement>> {
        let Some(stamp) = self.gate.state()?.stamp else {
            return Ok(None);
        };
        let peers = self
            .peers()?
            .into_iter()
            .map(|(key, peer)| (key, peer.projection()))
            .collect();
        Ok(Some(Enforcement { stamp, peers }))
    }

    fn peer_stats(&self, peer: PeerIdentity) -> io::Result<Option<PeerStats>> {
        Ok(self.peers()?.remove(&peer.public_key).map(|peer| {
            let mut stats = peer.stats;
            // WireGuard reports a wall-clock handshake stamp. This derived
            // diagnostic is never used for admission or lease decisions.
            stats.last_handshake = peer.handshake_wall.and_then(|wall| {
                let now_wall = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .ok()?;
                self.clock.now().checked_sub(now_wall.checked_sub(wall)?)
            });
            stats
        }))
    }

    fn set_path(&mut self, peer: PeerIdentity, path: Option<Path>) -> io::Result<()> {
        let previous = self.grant;
        let result = (|| {
            let index = self.index()?;
            let current = self
                .peers()?
                .remove(&peer.public_key)
                .ok_or_else(|| invalid("unknown WireGuard peer"))?;
            let endpoint = path.map(|path| match path {
                Path::Direct(endpoint) | Path::Relay { endpoint, .. } => endpoint,
            });
            if current.endpoint == endpoint {
                return Ok(());
            }
            if let Some(endpoint) = endpoint {
                self.wg(&wire::set_endpoint(index, &peer.public_key, endpoint))?;
            } else {
                self.close()?;
                self.wg(&wire::remove_peer(index, &peer.public_key))?;
                self.wg(&wire::set_peer(
                    index,
                    &peer.public_key,
                    &current.addresses,
                    None,
                ))?;
                self.flush_local()?;
            }
            if self
                .peers()?
                .get(&peer.public_key)
                .is_none_or(|peer| peer.endpoint != endpoint)
            {
                return Err(io::Error::other("WireGuard endpoint read-back differs"));
            }
            if endpoint.is_none() {
                self.restore_grant(previous)?;
            }
            Ok(())
        })();
        if result.is_err() {
            self.close()?;
        }
        result
    }

    fn revoke_relay(&mut self, pair: Pair) -> io::Result<()> {
        for entry in self.relay_sockets.values_mut() {
            if entry
                .permit
                .is_some_and(|(active, _, _, _, _)| active == pair)
            {
                if let Some((_, mark, _, _, _)) = entry.permit.take() {
                    self.gate.revoke_relay(mark)?;
                }
            }
        }
        Ok(())
    }

    fn send_relay(&mut self, packet: RelayDatagram<'_>) -> io::Result<bool> {
        let state = self.gate.state()?;
        let now = self.clock.now();
        let deadline = packet.registration.deadline.min(packet.gate.deadline);
        if state.stamp != Some(packet.enforced)
            || !crate::admits(now, state.stamp, self.grant)
            || !crate::admits(now, state.stamp, Some(packet.gate))
            || now >= deadline
        {
            return Ok(false);
        }
        let deadline =
            u64::try_from(deadline.as_nanos()).map_err(|_| io::ErrorKind::InvalidInput)?;
        let entry = self
            .relay_sockets
            .get_mut(&packet.registration.listener)
            .ok_or_else(|| invalid("relay listener is not bound to the mesh underlay"))?;
        let pair = packet.registration.pair;
        let same = entry
            .permit
            .is_some_and(|(old_pair, _, stamp, old_deadline, generation)| {
                (old_pair, stamp, old_deadline, generation)
                    == (pair, packet.enforced, deadline, state.generation)
            });
        if !same {
            if let Some((_, mark, _, _, _)) = entry.permit.take() {
                self.gate.revoke_relay(mark)?;
            }
            let sequence = self
                .mark_sequence
                .checked_add(1)
                .filter(|mark| mark & program::RELAY_MARK == 0)
                .ok_or_else(|| io::Error::other("mesh relay marks exhausted"))?;
            self.mark_sequence = sequence;
            let mark = sequence | program::RELAY_MARK;
            self.gate.relay_permit(mark, state.generation, deadline)?;
            if let Err(error) = set_mark(&entry.socket, mark) {
                self.gate.revoke_relay(mark)?;
                return Err(error);
            }
            entry.permit = Some((pair, mark, packet.enforced, deadline, state.generation));
        }
        match entry.socket.send_to(packet.payload, packet.destination) {
            Ok(size) => Ok(size == packet.payload.len()),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(error) => Err(error),
        }
    }
}

fn protect_overlay(gate: &mut KernelGate, index: u32) -> io::Result<()> {
    gate.protect(
        "overlay-in",
        index,
        program::INGRESS,
        program::Mode::Overlay,
    )?;
    gate.protect(
        "overlay-out",
        index,
        program::EGRESS,
        program::Mode::Overlay,
    )
}

fn owned_link(name: &str, owner: &str, kind: &str) -> io::Result<wire::Link> {
    check_owner(
        context(
            netlink::link(name),
            format_args!("look up mesh {kind} interface {name}"),
        )?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing mesh {kind} interface {name}"),
            )
        })?,
        owner,
        kind,
    )
}

fn wireguard_family() -> io::Result<u16> {
    context(
        (|| {
            netlink::generic()?
                .request(wire::GENL_CONTROL, 0, &wire::family_request())?
                .first()
                .map(|message| wire::family(message))
                .transpose()?
                .ok_or_else(wire::malformed)
        })(),
        "resolve kernel WireGuard generic-netlink family",
    )
}

fn check_owner(link: wire::Link, owner: &str, kind: &str) -> io::Result<wire::Link> {
    if link.owner != owner || link.kind != kind {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "foreign Linux mesh interface",
        ));
    }
    Ok(link)
}

fn bind_relay(address: SocketAddr, underlay: &str) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind(address)?;
    socket.set_nonblocking(true)?;
    let bytes = std::ffi::CString::new(underlay)?;
    // SAFETY: bytes is a live NUL-terminated device name.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            bytes.as_ptr().cast(),
            bytes.as_bytes_with_nul().len() as libc::socklen_t,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(socket)
}

fn set_mark(socket: &UdpSocket, mark: u32) -> io::Result<()> {
    // SAFETY: Linux copies the initialized u32 during the syscall.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_MARK,
            (&raw const mark).cast(),
            4,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn check_bridge(
    inside: &wire::Link,
    outside: &wire::Link,
    underlay: &wire::Link,
) -> io::Result<u32> {
    if inside.master != Some(underlay.index)
        || outside.master.is_none()
        || outside.master == Some(underlay.index)
    {
        return Err(invalid("mesh veth devices are not on separate bridges"));
    }
    let links =
        netlink::route()?.request(wire::GET_LINK, wire::DUMP, &wire::link_request(0, None))?;
    let links = links
        .iter()
        .map(|message| wire::link(message))
        .collect::<io::Result<Vec<_>>>()?;
    let outer = links
        .iter()
        .find(|link| {
            Some(link.index) == outside.master
                && link.kind == "bridge"
                && link.owner == underlay.owner
        })
        .ok_or_else(|| invalid("mesh outside bridge is foreign or absent"))?;
    if links
        .iter()
        .any(|link| link.master == Some(underlay.index) && link.index != inside.index)
    {
        return Err(invalid("mesh underlay bridge has a path around the gate"));
    }
    Ok(outer.index)
}

fn check_routes(underlay: u32, overlay: Option<u32>) -> io::Result<()> {
    let loopback = netlink::link("lo")?.ok_or_else(wire::malformed)?.index;
    for data in netlink::route()?.request(wire::GET_ROUTE, wire::DUMP, &[0; 12])? {
        if data.get(7) != Some(&1) {
            continue;
        } // RTN_UNICAST
        for wire::Attr(kind, value) in wire::attrs(&data[12..])? {
            match kind {
                4 => {
                    let index = wire::u32_at(value, 0)?;
                    if ![underlay, loopback].contains(&index) && Some(index) != overlay {
                        return Err(invalid("mesh namespace has a route around the gate"));
                    }
                }
                9 | 30 => {
                    return Err(invalid(
                        "mesh namespace has a multipath or indirect next hop",
                    ))
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn addresses(index: u32) -> io::Result<BTreeSet<IpAddr>> {
    let mut addresses = BTreeSet::new();
    for data in netlink::route()?.request(wire::GET_ADDR, wire::DUMP, &[0; 8])? {
        addresses.extend(wire::address(&data, index)?);
    }
    Ok(addresses)
}

#[cfg(all(test, feature = "linux-wire-tests"))]
mod qualification;
