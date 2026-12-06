use super::{
    invalid, read_back, routes,
    system::{self, RoutingSocket, Tunnel},
    wire::{Output, Wire, MTU, WIRE_LIMIT},
    Admission, OverlayPrefix,
};
use crate::{
    Adapter, AdapterCapabilities, ContinuousClock, Enforcement, Gate, InterfaceConfig, NodeId,
    Pair, Path, PeerIdentity, PeerStats, PublicKey, RelayDatagram, Scope, Tick, MAX_DATAGRAM_BYTES,
    MAX_REGISTRATIONS,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub struct MacosClock {
    boot: Uuid,
    numer: u32,
    denom: u32,
}

impl MacosClock {
    pub fn open() -> io::Result<Self> {
        let (boot, numer, denom) = system::clock_parameters()?;
        Ok(Self { boot, numer, denom })
    }
}

impl ContinuousClock for MacosClock {
    fn now(&self) -> Tick {
        system::continuous(self.numer, self.denom)
    }

    fn boot_id(&self) -> Uuid {
        self.boot
    }
}

pub struct MacosConfig {
    pub scope: Scope,
    pub node: NodeId,
    /// Dedicated prefixes covered by administrator-provisioned reject routes.
    pub overlay_prefixes: Vec<OverlayPrefix>,
    pub underlay: String,
    /// Private daemon-owned directory, reserved for this installation.
    pub runtime: PathBuf,
}

struct Devices {
    tunnel: Tunnel,
    udp: UdpSocket,
    wire: Wire,
    local: BTreeSet<IpAddr>,
    hosts: BTreeSet<IpAddr>,
}

pub struct MacosAdapter {
    config: MacosConfig,
    clock: MacosClock,
    underlay: u16,
    record: PathBuf,
    devices: Option<Devices>,
    routing: RefCell<RoutingSocket>,
    admission: Admission,
    relay: BTreeMap<SocketAddr, UdpSocket>,
    _lock: File,
}

fn lock_owner(path: &std::path::Path, underlay: &str) -> io::Result<File> {
    let lock = system::network_step("open mesh owner lock", underlay, path.display(), || {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    })?;
    system::network_step("acquire mesh owner lock", underlay, path.display(), || {
        lock.try_lock().map_err(io::Error::from)
    })?;
    Ok(lock)
}

impl MacosAdapter {
    /// Acquire ownership until drop, without enabling the gate or touching any tunnel.
    pub fn open(config: MacosConfig, clock: MacosClock) -> io::Result<Self> {
        if config.overlay_prefixes.is_empty()
            || config.overlay_prefixes.len() > 2
            || (config.overlay_prefixes.len() == 2
                && config.overlay_prefixes[0].network.is_ipv4()
                    == config.overlay_prefixes[1].network.is_ipv4())
        {
            return Err(invalid(
                "provision one macOS overlay prefix per address family",
            ));
        }
        let underlay = CString::new(config.underlay.as_str())
            .map_err(|_| invalid("invalid underlay interface name"))?;
        if config.underlay.starts_with("utun") {
            return Err(invalid("the mesh underlay cannot be a utun interface"));
        }
        let underlay = system::network_step("if_nametoindex", &config.underlay, "-", || {
            system::interface_index(&underlay)
        })?;
        let owner = format!("{}-{}", config.scope.installation, config.node);
        let lock = lock_owner(
            &config.runtime.join(format!("{owner}.lock")),
            &config.underlay,
        )?;
        let record = config.runtime.join(format!("{owner}.utun"));
        let routing = RefCell::new(system::network_step(
            "open PF_ROUTE",
            &config.underlay,
            "-",
            RoutingSocket::open,
        )?);
        Ok(Self {
            config,
            clock,
            underlay,
            record,
            devices: None,
            routing,
            admission: Admission::default(),
            relay: BTreeMap::new(),
            _lock: lock,
        })
    }

    pub fn interface_name(&self) -> Option<&str> {
        self.devices.as_ref()?.tunnel.name().to_str().ok()
    }

    pub fn kernel_endpoints(&self) -> BTreeMap<PublicKey, Option<SocketAddr>> {
        self.devices
            .as_ref()
            .map(|devices| devices.wire.endpoints().collect())
            .unwrap_or_default()
    }

    pub fn uninstall(&mut self) -> io::Result<()> {
        self.close();
        // Closing the last fd tears down the utun and interface-scoped routes.
        // Explicit deletion occurs while this instance still owns its fd.
        let result = if let Some(devices) = self.devices.take() {
            devices
                .hosts
                .iter()
                .try_for_each(|&host| self.routing.get_mut().delete(&devices.tunnel, host))
        } else {
            Ok(())
        };
        match std::fs::remove_file(&self.record) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        result
    }

    /// Drive at most one frame per direction, plus one timer per configured peer.
    /// The daemon calls this from the same execution context as Adapter methods.
    pub fn drive(&mut self) -> io::Result<()> {
        let result = self.drive_packets();
        if result.is_err() {
            self.close();
        }
        result
    }

    pub fn bind_relay(&mut self, listener: SocketAddr) -> io::Result<()> {
        if self.relay.contains_key(&listener) {
            return Ok(());
        }
        if self.relay.len() >= MAX_REGISTRATIONS
            || listener.port() == 0
            || listener.ip().is_unspecified()
            || self.prefix_for(listener.ip()).is_some()
        {
            return Err(invalid("invalid or excessive macOS relay listeners"));
        }
        self.relay
            .insert(listener, system::bind_udp(listener, self.underlay)?);
        Ok(())
    }

    pub fn receive_relay(
        &self,
        listener: SocketAddr,
        buffer: &mut [u8],
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        if buffer.len() <= MAX_DATAGRAM_BYTES {
            return Err(invalid("relay buffer must include a truncation sentinel"));
        }
        let socket = self
            .relay
            .get(&listener)
            .ok_or_else(|| invalid("unknown macOS relay listener"))?;
        let read = nonblocking(socket.recv_from(buffer))?;
        Ok(read.filter(|(size, _)| {
            (1..=MAX_DATAGRAM_BYTES).contains(size) && self.admission.admits(self.clock.now())
        }))
    }

    fn prefix_for(&self, address: IpAddr) -> Option<OverlayPrefix> {
        self.config
            .overlay_prefixes
            .iter()
            .copied()
            .find(|prefix| prefix.contains(address))
    }

    fn close(&mut self) {
        self.admission.grant = None;
    }

    fn drive_packets(&mut self) -> io::Result<()> {
        let Some(devices) = self.devices.as_mut() else {
            return Ok(());
        };
        let mut plain = [0; MTU + 5];
        let mut encrypted = [0; WIRE_LIMIT + 1];
        // Nonblocking reads also drain closed-gate inputs. Each produced output
        // is consumed immediately and never handed to a background sender.
        let frame = nonblocking(devices.tunnel.read(&mut plain))?
            .and_then(|size| utun_payload(&plain[..size]));
        if let Some(output) = frame
            .filter(|_| self.admission.admits(self.clock.now()))
            .and_then(|frame| devices.wire.outgoing(frame))
        {
            release(devices, &self.admission, &self.clock, output)?;
        }

        let input = nonblocking(devices.udp.recv_from(&mut encrypted))?;
        if let Some(output) = input
            .filter(|(size, _)| *size <= WIRE_LIMIT && self.admission.admits(self.clock.now()))
            .and_then(|(size, source)| devices.wire.incoming(source, &encrypted[..size]))
        {
            release(devices, &self.admission, &self.clock, output)?;
        }
        if self.admission.admits(self.clock.now()) {
            let peers: Vec<_> = devices
                .wire
                .endpoints()
                .filter_map(|(key, endpoint)| endpoint.map(|_| key))
                .collect();
            for key in peers {
                if !self.admission.admits(self.clock.now()) {
                    break;
                }
                if let Some(output) = devices.wire.timer(key) {
                    release(devices, &self.admission, &self.clock, output)?;
                }
            }
        }
        Ok(())
    }

    fn verify_routes(&self, devices: &Devices) -> io::Result<()> {
        let mut routing = self.routing.borrow_mut();
        if !devices.hosts.iter().eq(devices.wire.routes().keys()) {
            return Err(io::Error::other(
                "macOS installed host routes differ from the WireGuard table",
            ));
        }
        for &address in &devices.hosts {
            routing.verify_host(&devices.tunnel, address)?;
        }
        for &prefix in &self.config.overlay_prefixes {
            routing.verify_guard(prefix.network, prefix)?;
        }
        Ok(())
    }
}

fn utun_payload(frame: &[u8]) -> Option<&[u8]> {
    let payload = frame.get(4..)?;
    let family = match payload.first()? >> 4 {
        4 => libc::AF_INET,
        6 => libc::AF_INET6,
        _ => return None,
    };
    (frame[..4] == family.to_be_bytes()).then_some(payload)
}

fn release(
    devices: &mut Devices,
    admission: &Admission,
    clock: &MacosClock,
    output: Output,
) -> io::Result<()> {
    match output {
        Output::Network(destination, packet) => {
            if admission.admits(clock.now()) {
                nonblocking(devices.udp.send_to(packet.as_ref(), destination))?;
            }
        }
        Output::Tunnel(packet) => {
            if admission.admits(clock.now()) {
                nonblocking(devices.tunnel.write(packet.as_ref()))?;
            }
        }
    }
    Ok(())
}

fn nonblocking<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error),
    }
}

fn drain(mut read: impl FnMut(&mut [u8]) -> io::Result<usize>) -> io::Result<()> {
    let mut buffer = [0; WIRE_LIMIT + 1];
    for _ in 0..4096 {
        if nonblocking(read(&mut buffer))?.is_none() {
            return Ok(());
        }
    }
    Err(io::Error::other(
        "macOS input queue remained busy while fencing",
    ))
}

impl Adapter for MacosAdapter {
    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            receive_only_key_overlap: false,
            deadline_in_kernel: false,
        }
    }

    fn bind_relay(&mut self, listener: SocketAddr) -> io::Result<()> {
        MacosAdapter::bind_relay(self, listener)
    }

    fn receive_relay(
        &self,
        listener: SocketAddr,
        buffer: &mut [u8],
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        MacosAdapter::receive_relay(self, listener, buffer)
    }

    fn kernel_endpoints(&self) -> io::Result<BTreeMap<PublicKey, Option<SocketAddr>>> {
        Ok(MacosAdapter::kernel_endpoints(self))
    }

    fn uninstall(&mut self) -> io::Result<()> {
        MacosAdapter::uninstall(self)
    }

    fn configure(&mut self, config: &InterfaceConfig) -> io::Result<()> {
        self.close();
        if config.node != self.config.node
            || config.scope != self.config.scope
            || config.listen.port() == 0
            || self.prefix_for(config.listen.ip()).is_some()
        {
            return Err(invalid(
                "macOS mesh interface configuration differs from provisioning",
            ));
        }
        if self.devices.is_some() {
            return Err(invalid("macOS mesh interface is already configured"));
        }
        for &local in &config.overlay_addresses {
            let prefix = self
                .prefix_for(local)
                .ok_or_else(|| invalid("local address outside the overlay prefix"))?;
            self.routing.get_mut().verify_guard(local, prefix)?;
        }
        for &prefix in &self.config.overlay_prefixes {
            self.routing
                .get_mut()
                .verify_guard(prefix.network, prefix)?;
        }
        let udp = system::bind_udp(config.listen, self.underlay)?;
        let mut tunnel = Tunnel::open()?;
        for &address in &config.overlay_addresses {
            tunnel.add_address(address)?;
        }
        tunnel.up()?;
        // A stale record is evidence for diagnostics, never authority over a
        // name a foreign socket may now own. Publish only our fresh allocation.
        let mut record = tempfile::NamedTempFile::new_in(&self.config.runtime)?;
        writeln!(
            record,
            "{} {}",
            tunnel.name().to_string_lossy(),
            self.clock.boot_id()
        )?;
        record.as_file().sync_all()?;
        record.persist(&self.record).map_err(|error| error.error)?;
        self.devices = Some(Devices {
            tunnel,
            udp,
            wire: Wire::new(config.private_key, config.overlay_addresses.clone()),
            local: config.overlay_addresses.clone(),
            hosts: BTreeSet::new(),
        });
        Ok(())
    }

    fn set_gate(&mut self, gate: Option<Gate>) -> io::Result<()> {
        if crate::continuous_grant(
            self.clock.now(),
            self.admission.stamp,
            self.admission.grant,
            gate,
        ) {
            let result = self
                .devices
                .as_ref()
                .ok_or_else(|| invalid("no macOS utun is configured"))
                .and_then(|devices| self.verify_routes(devices));
            if result.is_err() {
                self.close();
            }
            result?;
            if crate::continuous_grant(
                self.clock.now(),
                self.admission.stamp,
                self.admission.grant,
                gate,
            ) {
                self.admission.grant = gate;
                return Ok(());
            }
        }
        self.close();
        let Some(gate) = gate.filter(|gate| self.clock.now() < gate.deadline) else {
            return Ok(());
        };
        if self.admission.stamp.is_none() {
            return Err(invalid("no macOS WireGuard revision is installed"));
        }
        let devices = self
            .devices
            .as_ref()
            .ok_or_else(|| invalid("no macOS utun is configured"))?;
        self.verify_routes(devices)?;
        let devices = self.devices.as_mut().unwrap();
        devices.wire.clear_sessions();
        drain(|buffer| devices.tunnel.read(buffer))?;
        drain(|buffer| devices.udp.recv_from(buffer).map(|(size, _)| size))?;
        for socket in self.relay.values() {
            drain(|buffer| socket.recv_from(buffer).map(|(size, _)| size))?;
        }
        self.admission.grant = Some(gate);
        Ok(())
    }

    fn install(&mut self, enforcement: &Enforcement) -> io::Result<()> {
        self.close();
        self.admission.stamp = None;
        let devices = self
            .devices
            .as_mut()
            .ok_or_else(|| invalid("no macOS utun is configured"))?;
        let desired = routes(enforcement, &self.config.overlay_prefixes, &devices.local)?;
        devices
            .wire
            .replace(enforcement.peers.keys().copied(), desired)?;
        let routing = self.routing.get_mut();
        let removed: Vec<_> = devices
            .hosts
            .iter()
            .copied()
            .filter(|address| !devices.wire.routes().contains_key(address))
            .collect();
        for address in removed {
            routing.delete(&devices.tunnel, address)?;
            devices.hosts.remove(&address);
        }
        for &address in devices.wire.routes().keys() {
            if !devices.hosts.contains(&address) {
                let prefix = self
                    .config
                    .overlay_prefixes
                    .iter()
                    .copied()
                    .find(|prefix| prefix.contains(address))
                    .unwrap();
                routing.verify_guard(address, prefix)?;
                routing.add(&devices.tunnel, address)?;
                devices.hosts.insert(address);
            }
            routing.verify_host(&devices.tunnel, address)?;
        }
        self.admission.stamp = Some(enforcement.stamp);
        Ok(())
    }

    fn read_back(&self) -> io::Result<Option<Enforcement>> {
        let Some(stamp) = self.admission.stamp else {
            return Ok(None);
        };
        let devices = self
            .devices
            .as_ref()
            .ok_or_else(|| invalid("no macOS utun is configured"))?;
        self.verify_routes(devices)?;
        read_back(
            stamp,
            devices.wire.endpoints().map(|(key, _)| key),
            devices.wire.routes(),
        )
        .map(Some)
    }

    fn peer_stats(&self, peer: PeerIdentity) -> io::Result<Option<PeerStats>> {
        Ok(self
            .devices
            .as_ref()
            .and_then(|devices| devices.wire.stats(peer.public_key, self.clock.now())))
    }

    fn set_path(&mut self, peer: PeerIdentity, path: Option<Path>) -> io::Result<()> {
        let endpoint = path.map(|path| match path {
            Path::Direct(endpoint) | Path::Relay { endpoint, .. } => endpoint,
        });
        if endpoint.is_some_and(|endpoint| self.prefix_for(endpoint.ip()).is_some()) {
            self.close();
            return Err(invalid("WireGuard endpoint is inside the overlay"));
        }
        let result = self
            .devices
            .as_mut()
            .ok_or_else(|| invalid("no macOS utun is configured"))?
            .wire
            .set_endpoint(peer.public_key, endpoint);
        if result.is_err() {
            self.close();
        }
        result
    }

    fn revoke_relay(&mut self, _pair: Pair) -> io::Result<()> {
        // This adapter holds no cached relay permits or pending send queue.
        Ok(())
    }

    fn send_relay(&mut self, packet: RelayDatagram<'_>) -> io::Result<bool> {
        let destination = match packet.direction {
            crate::Direction::FirstToSecond => packet.registration.endpoints[1],
            crate::Direction::SecondToFirst => packet.registration.endpoints[0],
        };
        if packet.registration.scope != self.config.scope
            || packet.registration.relay != self.config.node
            || packet.destination != destination
            || self.prefix_for(packet.destination.ip()).is_some()
            || !(1..=MAX_DATAGRAM_BYTES).contains(&packet.payload.len())
        {
            return Ok(false);
        }
        let socket = self
            .relay
            .get(&packet.registration.listener)
            .ok_or_else(|| invalid("unknown macOS relay listener"))?;
        if !self.admission.relay(
            self.clock.now(),
            packet.enforced,
            packet.gate,
            packet.registration.deadline,
        ) {
            return Ok(false);
        }
        Ok(
            nonblocking(socket.send_to(packet.payload, packet.destination))?
                == Some(packet.payload.len()),
        )
    }
}

#[cfg(all(test, feature = "macos-wire-tests"))]
mod qualification;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_lock_excludes_a_second_open_until_drop() {
        let runtime = tempfile::tempdir().unwrap();
        let path = runtime.path().join("node.lock");
        let owner = lock_owner(&path, "lo0").unwrap();
        let held = lock_owner(&path, "lo0").unwrap_err();
        assert_eq!(held.kind(), io::ErrorKind::WouldBlock);
        assert!(held.to_string().contains("acquire mesh owner lock"));

        drop(owner);
        let _replacement = lock_owner(&path, "lo0").unwrap();
    }
}
