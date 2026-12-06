use super::{
    invalid, read_back, routes,
    system::{self, Owned, RoutingSocket, Tunnel},
    wire::{Output, Wire, MTU, TIMER_PERIOD, WIRE_LIMIT},
    Admission, OverlayPrefix,
};
use crate::{
    Adapter, AdapterCapabilities, ContinuousClock, Enforcement, Gate, InterfaceConfig, NodeId,
    PacketDriver, Pair, Path, PeerIdentity, PeerStats, PublicKey, RelayDatagram, Scope, Tick,
    MAX_DATAGRAM_BYTES, MAX_REGISTRATIONS,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;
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

/// Frames read per descriptor per wakeup, so one busy direction cannot
/// starve the other or the timers.
const BATCH: usize = 64;

struct Devices {
    tunnel: Tunnel,
    udp: UdpSocket,
    wire: Wire,
    local: BTreeSet<IpAddr>,
    hosts: BTreeSet<IpAddr>,
    next_timer: Instant,
}

/// The data plane that the adapter methods and the packet driver share.
/// Locks are taken in the order devices, then admission. A poisoned lock
/// fails closed: nothing is admitted until the devices are configured again.
struct Shared {
    clock: MacosClock,
    devices: Mutex<Option<Devices>>,
    admission: Mutex<Admission>,
    /// Nonblocking pipe: the read end, then the write end.
    wake: (File, File),
    stop: AtomicBool,
    driving: AtomicBool,
    failed: AtomicBool,
    #[cfg(test)]
    inject_panic: AtomicBool,
}

impl Shared {
    /// Evaluate admission at the moment of the call. Release calls this
    /// immediately before each send syscall.
    fn admits(&self) -> bool {
        !self.failed.load(Ordering::SeqCst)
            && self
                .admission
                .lock()
                .is_ok_and(|admission| admission.admits(self.clock.now()))
    }

    fn devices(&self) -> io::Result<MutexGuard<'_, Option<Devices>>> {
        self.devices.lock().map_err(|_| {
            self.revoke();
            io::Error::other("macOS packet state is poisoned; uninstall and configure again")
        })
    }

    fn admission(&self) -> io::Result<MutexGuard<'_, Admission>> {
        self.admission
            .lock()
            .map_err(|_| io::Error::other("macOS admission state is poisoned"))
    }

    /// Close admission. The caller either holds the devices lock or does not
    /// need to wait for an in-flight release.
    fn revoke(&self) {
        self.admission
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .grant = None;
    }

    /// Close admission after any release that is in flight on the driver.
    /// The caller must not hold the devices lock.
    fn close(&self) {
        let _fence = self.devices.lock().unwrap_or_else(PoisonError::into_inner);
        self.revoke();
    }

    fn fail(&self) {
        self.failed.store(true, Ordering::SeqCst);
        self.revoke();
    }

    fn wake(&self) {
        // A full pipe already holds a pending wakeup.
        let _ = (&self.wake.1).write(&[1]);
    }

    fn drain_wake(&self) {
        let mut buffer = [0u8; 64];
        while (&self.wake.0).read(&mut buffer).is_ok_and(|size| size > 0) {}
    }
}

pub struct MacosAdapter {
    config: MacosConfig,
    clock: MacosClock,
    underlay: u16,
    record: PathBuf,
    shared: Arc<Shared>,
    routing: RefCell<RoutingSocket>,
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
        // The lock is authority only inside a directory no one else can
        // write, as on Linux.
        system::private_directory(&config.runtime)?;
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
        let shared = Arc::new(Shared {
            clock,
            devices: Mutex::new(None),
            admission: Mutex::new(Admission::default()),
            wake: system::pipe().map(|(read, write)| (read.into(), write.into()))?,
            stop: AtomicBool::new(false),
            driving: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            #[cfg(test)]
            inject_panic: AtomicBool::new(false),
        });
        Ok(Self {
            config,
            clock,
            underlay,
            record,
            shared,
            routing,
            relay: BTreeMap::new(),
            _lock: lock,
        })
    }

    pub fn interface_name(&self) -> Option<String> {
        let devices = self.shared.devices().ok()?;
        Some(devices.as_ref()?.tunnel.name().to_str().ok()?.to_owned())
    }

    pub fn kernel_endpoints(&self) -> io::Result<BTreeMap<PublicKey, Option<SocketAddr>>> {
        Ok(self
            .shared
            .devices()?
            .as_ref()
            .map(|devices| devices.wire.endpoints().collect())
            .unwrap_or_default())
    }

    pub fn uninstall(&mut self) -> io::Result<()> {
        self.shared.close();
        // Closing the last fd tears down the utun and interface-scoped routes.
        // Explicit deletion occurs while this instance still owns its fd.
        let devices = self
            .shared
            .devices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        self.shared.wake();
        let result = if let Some(devices) = devices {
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

    /// Move one batch of frames in each direction and run due timers,
    /// without waiting. `packet_driver` runs the same batch on its own
    /// thread whenever a descriptor is readable or a timer is due.
    pub fn drive(&mut self) -> io::Result<()> {
        let mut devices = self.shared.devices()?;
        let Some(devices) = devices.as_mut() else {
            return Ok(());
        };
        let result = drive_batch(&self.shared, devices);
        if result.is_err() {
            self.shared.revoke();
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
        Ok(
            read.filter(|(size, _)| {
                (1..=MAX_DATAGRAM_BYTES).contains(size) && self.shared.admits()
            }),
        )
    }

    fn prefix_for(&self, address: IpAddr) -> Option<OverlayPrefix> {
        self.config
            .overlay_prefixes
            .iter()
            .copied()
            .find(|prefix| prefix.contains(address))
    }

    /// Everything a grant rests on: the exact host routes, the guard, no
    /// route that shadows the guard anywhere in a prefix, and the mesh MTU.
    fn verify_routes(&self, devices: &Devices) -> io::Result<()> {
        let mut routing = self.routing.borrow_mut();
        if !devices.hosts.iter().eq(devices.wire.routes().keys()) {
            return Err(io::Error::other(
                "macOS installed host routes differ from the WireGuard table",
            ));
        }
        let mtu = devices.tunnel.mtu()?;
        if mtu != MTU {
            return Err(io::Error::other(format!(
                "owned utun MTU is {mtu}, expected the mesh MTU {MTU}"
            )));
        }
        for &address in &devices.hosts {
            routing.verify_host(&devices.tunnel, address)?;
        }
        let owned = Owned {
            tunnel: devices.tunnel.index(),
            hosts: &devices.hosts,
            local: &devices.local,
        };
        for &prefix in &self.config.overlay_prefixes {
            routing.verify_guard(prefix.network, prefix)?;
            routing.verify_no_shadow(prefix, Some(&owned))?;
        }
        Ok(())
    }
}

impl Drop for MacosAdapter {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.close();
        // Close the utun now rather than when the driver thread lets go.
        drop(
            self.shared
                .devices
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        self.shared.wake();
    }
}

/// The packet driver's loop: wait for a frame, a datagram, a due timer or
/// a wakeup, then move one batch.
fn run(shared: &Shared) -> io::Result<()> {
    loop {
        if shared.stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let (descriptors, timeout) = {
            let devices = shared.devices()?;
            match devices.as_ref() {
                Some(devices) => (
                    vec![
                        shared.wake.0.as_raw_fd(),
                        devices.tunnel.descriptor(),
                        devices.udp.as_raw_fd(),
                    ],
                    devices.next_timer.saturating_duration_since(Instant::now()),
                ),
                None => (vec![shared.wake.0.as_raw_fd()], TIMER_PERIOD),
            }
        };
        // Configure and uninstall wake the driver, so it never waits long
        // on a descriptor that has been replaced.
        system::wait(&descriptors, timeout)?;
        shared.drain_wake();
        if shared.stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut devices = shared.devices()?;
        #[cfg(test)]
        if shared.inject_panic.load(Ordering::SeqCst) {
            panic!("injected macOS packet driver panic");
        }
        if let Some(devices) = devices.as_mut() {
            drive_batch(shared, devices)?;
        }
    }
}

fn drive_batch(shared: &Shared, devices: &mut Devices) -> io::Result<()> {
    let mut plain = [0; MTU + 5];
    let mut encrypted = [0; WIRE_LIMIT + 1];
    // Reads continue while the gate is closed so that closed-gate input is
    // drained, never queued. Each output is released at once, on this thread.
    for _ in 0..BATCH {
        let Some(size) = nonblocking(devices.tunnel.read(&mut plain))? else {
            break;
        };
        if !shared.admits() {
            continue;
        }
        if let Some(output) =
            utun_payload(&plain[..size]).and_then(|frame| devices.wire.outgoing(frame))
        {
            release(shared, devices, output);
        }
    }
    for _ in 0..BATCH {
        let Some((size, source)) = nonblocking(devices.udp.recv_from(&mut encrypted))? else {
            break;
        };
        if size > WIRE_LIMIT || !shared.admits() {
            continue;
        }
        if let Some(output) = devices.wire.incoming(source, &encrypted[..size]) {
            release(shared, devices, output);
        }
    }
    let now = Instant::now();
    if now >= devices.next_timer {
        devices.next_timer = now + TIMER_PERIOD;
        for output in devices.wire.timers() {
            release(shared, devices, output);
        }
    }
    Ok(())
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

/// Send one output if admission holds at this instant. A stall between this
/// check and the syscall can let at most this one datagram leave late. A
/// datagram the kernel refuses is lost, as it would be on the wire.
fn release(shared: &Shared, devices: &mut Devices, output: Output) {
    match output {
        Output::Network(destination, packet) => {
            if shared.admits() {
                let _ = devices.udp.send_to(packet.as_ref(), destination);
            }
        }
        Output::Tunnel(packet) => {
            if shared.admits() {
                let _ = devices.tunnel.write(packet.as_ref());
            }
        }
    }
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
    /// `deadline_in_kernel` is false: release is a userspace check before
    /// each send. See the field's documentation for what callers must do.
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
        MacosAdapter::kernel_endpoints(self)
    }

    fn uninstall(&mut self) -> io::Result<()> {
        MacosAdapter::uninstall(self)
    }

    fn configure(&mut self, config: &InterfaceConfig) -> io::Result<()> {
        self.shared.close();
        if config.node != self.config.node
            || config.scope != self.config.scope
            || config.listen.port() == 0
            || self.prefix_for(config.listen.ip()).is_some()
        {
            return Err(invalid(
                "macOS mesh interface configuration differs from provisioning",
            ));
        }
        if self
            .shared
            .devices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
        {
            return Err(invalid("macOS mesh interface is already configured"));
        }
        for &local in &config.overlay_addresses {
            let prefix = self
                .prefix_for(local)
                .ok_or_else(|| invalid("local address outside the overlay prefix"))?;
            self.routing.get_mut().verify_guard(local, prefix)?;
        }
        for &prefix in &self.config.overlay_prefixes {
            let routing = self.routing.get_mut();
            routing.verify_guard(prefix.network, prefix)?;
            routing.verify_no_shadow(prefix, None)?;
        }
        let udp = system::bind_udp(config.listen, self.underlay)?;
        let mut tunnel = Tunnel::open()?;
        for &address in &config.overlay_addresses {
            tunnel.add_address(address)?;
        }
        tunnel.up()?;
        let mtu = tunnel.mtu()?;
        if mtu != MTU {
            return Err(io::Error::other(format!(
                "new utun MTU is {mtu}, expected the mesh MTU {MTU}"
            )));
        }
        let hosts = BTreeSet::new();
        let owned = Owned {
            tunnel: tunnel.index(),
            hosts: &hosts,
            local: &config.overlay_addresses,
        };
        for &prefix in &self.config.overlay_prefixes {
            self.routing
                .get_mut()
                .verify_no_shadow(prefix, Some(&owned))?;
        }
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
        let mut devices = self
            .shared
            .devices
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *devices = Some(Devices {
            tunnel,
            udp,
            wire: Wire::new(&config.private_key, config.overlay_addresses.clone()),
            local: config.overlay_addresses.clone(),
            hosts,
            next_timer: Instant::now(),
        });
        // Fresh devices end a failure: no state survives from before.
        self.shared.devices.clear_poison();
        self.shared.admission.clear_poison();
        self.shared.failed.store(false, Ordering::SeqCst);
        drop(devices);
        self.shared.wake();
        Ok(())
    }

    fn set_gate(&mut self, gate: Option<Gate>) -> io::Result<()> {
        // Closing always succeeds, also with poisoned packet state.
        if gate.is_none() {
            self.shared.close();
            return Ok(());
        }
        let shared = Arc::clone(&self.shared);
        let mut devices = shared.devices()?;
        let mut admission = shared.admission()?;
        if shared.failed.load(Ordering::SeqCst) {
            admission.grant = None;
            return Err(io::Error::other(
                "macOS packet driver failed; uninstall and configure again",
            ));
        }
        if crate::continuous_grant(self.clock.now(), admission.stamp, admission.grant, gate) {
            let result = devices
                .as_ref()
                .ok_or_else(|| invalid("no macOS utun is configured"))
                .and_then(|devices| self.verify_routes(devices));
            if result.is_err() {
                admission.grant = None;
            }
            result?;
            if crate::continuous_grant(self.clock.now(), admission.stamp, admission.grant, gate) {
                admission.grant = gate;
                return Ok(());
            }
        }
        admission.grant = None;
        let Some(gate) = gate.filter(|gate| self.clock.now() < gate.deadline) else {
            return Ok(());
        };
        if admission.stamp.is_none() {
            return Err(invalid("no macOS WireGuard revision is installed"));
        }
        let devices = devices
            .as_mut()
            .ok_or_else(|| invalid("no macOS utun is configured"))?;
        self.verify_routes(devices)?;
        devices.wire.clear_sessions();
        drain(|buffer| devices.tunnel.read(buffer))?;
        drain(|buffer| devices.udp.recv_from(buffer).map(|(size, _)| size))?;
        for socket in self.relay.values() {
            drain(|buffer| socket.recv_from(buffer).map(|(size, _)| size))?;
        }
        admission.grant = Some(gate);
        Ok(())
    }

    fn install(&mut self, enforcement: &Enforcement) -> io::Result<()> {
        let shared = Arc::clone(&self.shared);
        let mut devices = shared.devices()?;
        {
            let mut admission = shared.admission()?;
            admission.grant = None;
            admission.stamp = None;
        }
        let devices = devices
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
        let owned = Owned {
            tunnel: devices.tunnel.index(),
            hosts: &devices.hosts,
            local: &devices.local,
        };
        for &prefix in &self.config.overlay_prefixes {
            routing.verify_no_shadow(prefix, Some(&owned))?;
        }
        shared.admission()?.stamp = Some(enforcement.stamp);
        Ok(())
    }

    fn read_back(&self) -> io::Result<Option<Enforcement>> {
        let devices = self.shared.devices()?;
        let Some(stamp) = self.shared.admission()?.stamp else {
            return Ok(None);
        };
        let devices = devices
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
            .shared
            .devices()?
            .as_ref()
            .and_then(|devices| devices.wire.stats(peer.public_key, self.clock.now())))
    }

    fn set_path(&mut self, peer: PeerIdentity, path: Option<Path>) -> io::Result<()> {
        let endpoint = path.map(|path| match path {
            Path::Direct(endpoint) | Path::Relay { endpoint, .. } => endpoint,
        });
        if endpoint.is_some_and(|endpoint| self.prefix_for(endpoint.ip()).is_some()) {
            self.shared.close();
            return Err(invalid("WireGuard endpoint is inside the overlay"));
        }
        let mut devices = self.shared.devices()?;
        let result = devices
            .as_mut()
            .ok_or_else(|| invalid("no macOS utun is configured"))
            .and_then(|devices| devices.wire.set_endpoint(peer.public_key, endpoint));
        if result.is_err() {
            self.shared.revoke();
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
        // Checked immediately before the syscall, as for overlay release.
        let admitted = !self.shared.failed.load(Ordering::SeqCst)
            && self.shared.admission.lock().is_ok_and(|admission| {
                admission.relay(
                    self.clock.now(),
                    packet.enforced,
                    packet.gate,
                    packet.registration.deadline,
                )
            });
        if !admitted {
            return Ok(false);
        }
        Ok(
            nonblocking(socket.send_to(packet.payload, packet.destination))?
                == Some(packet.payload.len()),
        )
    }

    /// Start the one thread that encrypts, decrypts and releases overlay
    /// packets. A second driver is refused while one runs. When the driver
    /// fails or panics it closes admission and the adapter stays closed
    /// until it is uninstalled and configured again.
    fn packet_driver(&mut self) -> io::Result<Option<PacketDriver>> {
        if self.shared.driving.swap(true, Ordering::SeqCst) {
            return Err(invalid("a macOS packet driver is already running"));
        }
        if self.shared.failed.load(Ordering::SeqCst) {
            self.shared.driving.store(false, Ordering::SeqCst);
            return Err(io::Error::other(
                "macOS packet driver failed; uninstall and configure again",
            ));
        }
        self.shared.stop.store(false, Ordering::SeqCst);
        let shared = Arc::clone(&self.shared);
        let stopper = Arc::clone(&self.shared);
        let driver = PacketDriver::spawn(
            "canaveral-mesh-macos",
            move || {
                stopper.stop.store(true, Ordering::SeqCst);
                stopper.wake();
            },
            move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&shared)))
                        .unwrap_or_else(|_| Err(io::Error::other("macOS packet driver panicked")));
                if result.is_err() {
                    shared.fail();
                }
                shared.driving.store(false, Ordering::SeqCst);
                result
            },
        );
        if driver.is_err() {
            self.shared.driving.store(false, Ordering::SeqCst);
        }
        driver.map(Some)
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

    pub(super) fn private_runtime() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let runtime = tempfile::tempdir().unwrap();
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        runtime
    }

    fn unprivileged(runtime: &std::path::Path) -> MacosAdapter {
        MacosAdapter::open(
            MacosConfig {
                scope: scope(),
                node: Uuid::from_u128(2),
                overlay_prefixes: vec![OverlayPrefix::new([198, 18, 221, 0].into(), 24).unwrap()],
                underlay: "lo0".into(),
                runtime: runtime.into(),
            },
            MacosClock::open().unwrap(),
        )
        .unwrap()
    }

    fn scope() -> Scope {
        Scope {
            installation: Uuid::from_u128(17),
            epoch: 1,
        }
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn runtime_directory_is_checked_before_its_lock_is_trusted() {
        use std::os::unix::fs::PermissionsExt;
        let runtime = tempfile::tempdir().unwrap();
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = MacosConfig {
            scope: scope(),
            node: Uuid::from_u128(2),
            overlay_prefixes: vec![OverlayPrefix::new([198, 18, 221, 0].into(), 24).unwrap()],
            underlay: "lo0".into(),
            runtime: runtime.path().into(),
        };
        let error = MacosAdapter::open(config, MacosClock::open().unwrap())
            .err()
            .expect("a group-readable runtime directory is refused");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(std::fs::read_dir(runtime.path()).unwrap().next().is_none());
    }

    #[test]
    fn one_packet_driver_runs_until_stopped_or_the_adapter_drops() {
        let runtime = private_runtime();
        let mut adapter = unprivileged(runtime.path());
        let driver = adapter
            .packet_driver()
            .unwrap()
            .expect("macOS moves packets in userspace");
        let second = adapter
            .packet_driver()
            .err()
            .expect("a second driver is refused");
        assert!(second.to_string().contains("already running"));
        driver.stop().unwrap();
        let driver = adapter.packet_driver().unwrap().unwrap();
        assert!(!driver.is_finished());
        drop(adapter);
        until("driver exit after adapter drop", || driver.is_finished());
        driver.stop().unwrap();
    }

    #[test]
    fn packet_driver_panic_closes_admission_and_relay_release() {
        let runtime = private_runtime();
        let mut adapter = unprivileged(runtime.path());
        let (first, second) = (
            UdpSocket::bind("127.0.0.1:0").unwrap(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
        );
        second
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let listener = (0..16)
            .find_map(|_| {
                let free = UdpSocket::bind("127.0.0.1:0")
                    .unwrap()
                    .local_addr()
                    .unwrap();
                adapter.bind_relay(free).ok().map(|()| free)
            })
            .expect("bind a loopback relay listener");
        let now = adapter.clock.now();
        let stamp = crate::AppliedRevision {
            epoch: 1,
            revision: 1,
        };
        let gate = Gate {
            deadline: now + std::time::Duration::from_secs(60),
            required_revision: 1,
            epoch: 1,
        };
        {
            let mut admission = adapter.shared.admission.lock().unwrap();
            admission.stamp = Some(stamp);
            admission.grant = Some(gate);
        }
        let identity = |node: u128, key: u8| PeerIdentity {
            node: Uuid::from_u128(node),
            incarnation: 1,
            public_key: [key; 32],
        };
        let endpoints = [first.local_addr().unwrap(), second.local_addr().unwrap()];
        let registration = crate::Registration {
            scope: scope(),
            relay: Uuid::from_u128(2),
            revision: 1,
            pair: Pair::new(identity(1, 1), identity(3, 3)).unwrap(),
            sequence: 1,
            listener,
            endpoints,
            deadline: gate.deadline,
        };
        let payload = b"relay release after a driver panic";
        let datagram = || RelayDatagram {
            registration,
            enforced: stamp,
            gate,
            direction: crate::Direction::FirstToSecond,
            destination: endpoints[1],
            payload,
        };

        let driver = adapter.packet_driver().unwrap().unwrap();
        assert!(adapter.send_relay(datagram()).unwrap());
        let mut buffer = [0; 64];
        let (size, from) = second.recv_from(&mut buffer).unwrap();
        assert_eq!((&buffer[..size], from), (&payload[..], listener));

        adapter.shared.inject_panic.store(true, Ordering::SeqCst);
        adapter.shared.wake();
        until("driver exit after an injected panic", || {
            driver.is_finished()
        });
        assert_eq!(adapter.shared.admission.lock().unwrap().grant, None);
        assert!(!adapter.send_relay(datagram()).unwrap());
        assert!(adapter.set_gate(Some(gate)).is_err());
        assert!(adapter.set_gate(None).is_ok());
        assert!(adapter
            .packet_driver()
            .err()
            .expect("no driver after a failure")
            .to_string()
            .contains("uninstall and configure"));
        let ended = driver.stop().unwrap_err();
        assert!(ended.to_string().contains("panicked"), "{ended}");
        // The panic poisoned the packet state. Teardown still completes.
        adapter.uninstall().unwrap();
        second.set_nonblocking(true).unwrap();
        assert!(nonblocking(second.recv_from(&mut buffer))
            .unwrap()
            .is_none());
    }
}
