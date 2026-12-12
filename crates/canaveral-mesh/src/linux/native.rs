#![allow(unsafe_code)]

use super::gate::KernelGate;
use super::{context, netlink, program, wire};
use crate::file_lock::FileLock;
use crate::{
    Adapter, AdapterCapabilities, AppliedRevision, ContinuousClock, Enforcement, Gate,
    InterfaceConfig, Mesh, NodeId, Pair, Path, PeerIdentity, PeerStats, PublicKey, RelayDatagram,
    RevisionStore, Scope, Tick, MAX_REGISTRATIONS,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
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

pub(super) fn boot_time() -> io::Result<Duration> {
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
    _lock: FileLock,
    gate: KernelGate,
    wireguard: Option<u32>,
    family: u16,
    clock: LinuxClock,
    device: Option<(u16, PublicKey)>,
    overlay_addresses: BTreeSet<IpAddr>,
    grant: Option<Gate>,
    expected: Option<Enforcement>,
    needs_flush: bool,
    inside: u32,
    outside: u32,
    outside_bridge: u32,
    uplink: u32,
    relay_sockets: BTreeMap<SocketAddr, RelaySocket>,
    mark_sequence: u32,
    /// Bumped on every close; a fresh admission always closes first.
    admissions: u64,
    /// Runs after an install has rewritten peers and routes and before it
    /// publishes the stamp, so the fixture can probe the wire meanwhile.
    #[cfg(all(test, feature = "linux-wire-tests"))]
    before_stamp: Option<Box<dyn FnMut()>>,
}

impl<S: RevisionStore> Mesh<LinuxAdapter, LinuxClock, S> {
    /// Read back the live kernel grant for the installed plan.
    pub fn kernel_grant_open(&self) -> bool {
        let Some(grant) = self.gate else {
            return false;
        };
        let gate = &self.adapter.gate;
        gate.verify().is_ok()
            && gate.state().is_ok_and(|state| {
                crate::live_gate_readback(
                    self.clock.now(),
                    self.enforced(),
                    grant,
                    state.stamp,
                    Gate {
                        deadline: Tick::from_nanos(state.deadline),
                        epoch: state.epoch,
                        required_revision: state.required,
                    },
                )
            })
    }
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
        let owner = config.ownership_marker();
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
        let (outside_bridge, uplink) = context(
            check_bridge(&inside, &outside, &underlay),
            format_args!("inspect Linux mesh bridge topology for {}", config.underlay),
        )?;
        let family = wireguard_family()?;
        let clock = LinuxClock::open()?;
        KernelGate::preflight(&config.bpffs, inside.index)?;
        let lock = lock_runtime(&config)?;
        let wireguard = recover_wireguard(&config, &clock, family, &owner)?;
        let pin_dir = config.bpffs.join(config.owner_directory());
        let state_exists = pin_dir.join("state").try_exists()?;
        let links = netlink::route()?;
        if let Some(index) = wireguard {
            links.command(wire::NEW_LINK, 0, &wire::link_request(index, Some(false)))?;
        }
        if inside.up || outside.up {
            // Until the existing pins and programs are verified, the owned
            // pair itself is the only fence we can rely on.
            links.command(
                wire::NEW_LINK,
                0,
                &wire::link_request(inside.index, Some(false)),
            )?;
            if !state_exists {
                return Err(invalid("mesh veth was up without pinned admission state; reprovision with both ends down"));
            }
        }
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
        for index in [outside.index, inside.index] {
            links.command(wire::NEW_LINK, 0, &wire::link_request(index, Some(true)))?;
        }
        Ok(Self {
            config,
            owner,
            _lock: lock,
            gate,
            wireguard,
            family,
            clock,
            device: None,
            overlay_addresses: BTreeSet::new(),
            grant: None,
            expected: None,
            needs_flush: false,
            #[cfg(all(test, feature = "linux-wire-tests"))]
            before_stamp: None,
            inside: inside.index,
            outside: outside.index,
            outside_bridge,
            uplink,
            relay_sockets: BTreeMap::new(),
            mark_sequence: 0,
            admissions: 0,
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
    pub fn uninstall(&mut self) -> io::Result<()> {
        self.close()?;
        if netlink::link(&self.config.wireguard)?.is_some() {
            let index = self.index()?;
            netlink::route()?.command(wire::DEL_LINK, 0, &wire::link_request(index, None))?;
        }
        self.wireguard = None;
        match (
            netlink::link(&self.config.inside)?,
            netlink::link(&self.config.outside)?,
        ) {
            (None, None) => {}
            (Some(inside), Some(outside))
                if inside.owner == self.owner
                    && outside.owner == self.owner
                    && inside.kind == "veth"
                    && outside.kind == "veth"
                    && inside.index == self.inside
                    && outside.index == self.outside
                    && inside.peer == Some(outside.index)
                    && outside.peer == Some(inside.index)
                    && inside.namespace.is_none()
                    && outside.namespace.is_none() =>
            {
                netlink::route()?.command(
                    wire::DEL_LINK,
                    0,
                    &wire::link_request(self.inside, None),
                )?;
            }
            _ => {
                return Err(invalid(
                    "refuse to uninstall a changed Linux mesh veth pair",
                ))
            }
        }
        self.gate.remove()?;
        remove_intent(&self.config)
    }

    /// Retry clearing leftover pins if a prior uninstall removed the devices.
    pub fn resume_uninstall(config: &LinuxConfig) -> io::Result<()> {
        let _lock = lock_runtime(config)?;
        for name in [&config.wireguard, &config.inside, &config.outside] {
            if netlink::link(name)?.is_some() {
                return Err(invalid(
                    "cannot clear mesh pins while a configured interface name exists",
                ));
            }
        }
        let directory = config.bpffs.join(config.owner_directory());
        KernelGate::verify_boundary_detached(&directory)?;
        KernelGate::remove_pins(&directory)?;
        remove_intent(config)
    }

    fn check_transport(&self) -> io::Result<()> {
        let inside = owned_link(&self.config.inside, &self.owner, "veth")?;
        let outside = owned_link(&self.config.outside, &self.owner, "veth")?;
        if inside.index != self.inside
            || outside.index != self.outside
            || !inside.up
            || !outside.up
            || inside.peer != Some(outside.index)
            || outside.peer != Some(inside.index)
            || inside.namespace.is_some()
            || outside.namespace.is_some()
        {
            return Err(invalid("mesh transport boundary changed"));
        }
        let underlay = owned_link(&self.config.underlay, &self.owner, "bridge")?;
        if check_bridge(&inside, &outside, &underlay)? != (self.outside_bridge, self.uplink) {
            return Err(invalid("mesh outside bridge changed"));
        }
        if self.wireguard.is_some() {
            let link = owned_link(&self.config.wireguard, &self.owner, "wireguard")?;
            if link.qdisc != "noqueue" || link.mtu != Some(u32::from(crate::MESH_MTU)) {
                return Err(invalid(
                    "mesh WireGuard link requires noqueue and the mesh MTU",
                ));
            }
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
        wire::peers(index, messages.iter())
    }

    fn create_wireguard(&mut self) -> io::Result<u32> {
        // The nonce is the positive ownership evidence for an interrupted
        // creation: it is durable in the intent before the link exists and
        // the kernel registers the link with it already set.
        let nonce = context(creation_nonce(), "draw WireGuard creation nonce")?;
        let intent = intent_path(&self.config);
        let mut file = tempfile::NamedTempFile::new_in(&self.config.runtime)?;
        file.write_all(
            wire::creation_intent(self.clock.boot_id(), &self.config.wireguard, nonce).as_bytes(),
        )?;
        file.as_file().sync_all()?;
        file.persist(&intent).map_err(|error| error.error)?;
        File::open(&self.config.runtime)?.sync_all()?;
        let route = netlink::route()?;
        let replies = match route.request(
            wire::NEW_LINK,
            wire::CREATE_EXCLUSIVE | wire::ECHO,
            &wire::create_link(&self.config.wireguard, nonce),
        ) {
            Err(error) if netlink::code(&error) == Some(libc::EEXIST) => {
                remove_intent(&self.config)?;
                return Err(error);
            }
            result => result?,
        };
        let created = wire::link(&replies[0])?;
        if created.name != self.config.wireguard
            || created.kind != "wireguard"
            || created.index == 0
            || !created.owner.is_empty()
            || created.group != Some(nonce)
            || created.up
        {
            return Err(invalid(
                "unexpected WireGuard link in exclusive creation reply",
            ));
        }
        let index = created.index;
        #[cfg(all(test, feature = "linux-wire-tests"))]
        if std::env::var_os("MESH_FIXTURE_ABORT_AFTER_CREATE").is_some() {
            // Interrupt the adapter's own creation before it marks the link.
            std::process::abort();
        }
        let result = (|| {
            mark_wireguard(&self.config.wireguard, &self.owner, index)?;
            protect_overlay(&mut self.gate, index)?;
            remove_intent(&self.config)?;
            Ok(index)
        })();
        if let Err(error) = result {
            if let Err(cleanup) = route
                .command(wire::DEL_LINK, 0, &wire::link_request(index, None))
                .and_then(|()| self.gate.remove_overlay())
                .and_then(|()| remove_intent(&self.config))
            {
                return Err(io::Error::other(format!(
                    "{error}; cleanup of created ifindex {index}: {cleanup}"
                )));
            }
            return Err(error);
        }
        result
    }

    fn wg(&self, bytes: &[u8]) -> io::Result<()> {
        netlink::generic()?.command(self.family, 0, bytes)
    }

    fn wg_replace<'a>(
        &self,
        index: u32,
        peers: impl IntoIterator<
            Item = (
                &'a PublicKey,
                &'a BTreeSet<IpAddr>,
                &'a BTreeSet<crate::ProjectPrefix>,
                Option<SocketAddr>,
            ),
        >,
    ) -> io::Result<()> {
        let frames = wire::replace_peers(index, peers);
        netlink::generic()?.batch(
            frames
                .iter()
                .map(|frame| (self.family, 0, frame.as_slice())),
        )
    }

    fn close(&mut self) -> io::Result<()> {
        self.admissions += 1;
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
            let expected = self.expected.as_ref().ok_or_else(wire::malformed)?;
            self.wg_replace(
                index,
                expected.peers.iter().map(|(key, peer)| {
                    (
                        key,
                        &peer.allowed_addresses,
                        &peer.project_prefixes,
                        peers.get(key).and_then(|current| current.endpoint),
                    )
                }),
            )?;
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
            self.check_enforcement()?;
            self.gate.open_grant(grant)?;
            self.grant = Some(grant);
            self.needs_flush = true;
        }
        Ok(())
    }

    fn check_enforcement(&self) -> io::Result<()> {
        self.gate.verify()?;
        self.check_transport()?;
        if self.expected.is_none() || self.read_back()?.as_ref() != self.expected.as_ref() {
            return Err(io::Error::other(
                "Linux mesh enforcement changed before enabling admission",
            ));
        }
        Ok(())
    }

    fn update_gate(&mut self, gate: Option<Gate>) -> io::Result<()> {
        if let (Some(previous), Some(next), Some(enforced)) =
            (self.grant, gate, self.expected.as_ref())
        {
            let stamp = enforced.stamp;
            if wire::live_renewal(self.clock.now(), Some(stamp), previous, next) {
                self.check_enforcement()?;
                if self.gate.renew(stamp, previous, next)? {
                    self.grant = Some(next);
                    return Ok(());
                }
            }
        }
        self.close()?;
        self.gate.verify()?;
        if gate.is_some_and(|grant| self.clock.now() < grant.deadline) {
            self.check_enforcement()?;
            self.flush_local()?;
            self.restore_grant(gate)?;
        }
        Ok(())
    }

    fn reconcile_addresses(&self, index: u32, desired: &BTreeSet<IpAddr>) -> io::Result<()> {
        let current = interface_addresses(index)?;
        // Previous daemon versions may have installed these IPv6 addresses
        // with automatic prefix routes. Re-add them under the closed gate.
        for (&address, &length) in &current {
            if address.is_ipv4() && desired.contains(&address) {
                continue;
            }
            netlink::route()?.command(
                wire::DEL_ADDR,
                0,
                &wire::address_request(index, address, length),
            )?;
        }
        for &address in desired {
            if address.is_ipv4() && current.contains_key(&address) {
                continue;
            }
            netlink::route()?.command(
                wire::NEW_ADDR,
                wire::CREATE_EXCLUSIVE,
                &wire::overlay_address_request(index, address),
            )?;
        }
        Ok(())
    }

    /// The device settings install does not restore: a change needs an
    /// operator.
    fn check_device(&self, device: &wire::Device) -> io::Result<()> {
        if device.name.as_deref() != Some(self.config.wireguard.as_str())
            || device.mark != Some(0)
            || self.device != device.port.zip(device.public_key)
        {
            return Err(crate::NeedsOperator::error(
                io::ErrorKind::Other,
                "WireGuard device identity, listen port or mark changed",
            ));
        }
        Ok(())
    }

    fn reconcile_routes(
        &self,
        index: u32,
        desired: &BTreeSet<wire::KernelRoute>,
    ) -> io::Result<()> {
        let current = overlay_routes(index, &self.overlay_addresses)?;
        let frames: Vec<_> = current
            .difference(desired)
            .map(|route| (wire::DEL_ROUTE, 0, route.delete_request(index)))
            .chain(desired.difference(&current).map(|destination| {
                (
                    wire::NEW_ROUTE,
                    wire::CREATE_EXCLUSIVE,
                    wire::route_request(index, destination.target),
                )
            }))
            .collect();
        netlink::route()?.batch(
            frames
                .iter()
                .map(|(kind, flags, body)| (*kind, *flags, body.as_slice())),
        )
    }
}

impl Adapter for LinuxAdapter {
    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            receive_only_key_overlap: false,
            deadline_in_kernel: true,
        }
    }

    fn bind_relay(&mut self, listener: SocketAddr) -> io::Result<()> {
        LinuxAdapter::bind_relay(self, listener)
    }

    fn receive_relay(
        &self,
        listener: SocketAddr,
        buffer: &mut [u8],
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        LinuxAdapter::receive_relay(self, listener, buffer)
    }

    fn admission(&self) -> u64 {
        self.admissions
    }

    fn kernel_endpoints(&self) -> io::Result<BTreeMap<PublicKey, Option<SocketAddr>>> {
        LinuxAdapter::kernel_endpoints(self)
    }

    fn uninstall(&mut self) -> io::Result<()> {
        LinuxAdapter::uninstall(self)
    }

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
        let created = self.wireguard.is_none();
        let index = if created {
            let index = self.create_wireguard()?;
            self.wireguard = Some(index);
            index
        } else {
            self.index()?
        };
        let result = (|| {
            netlink::route()?.command(
                wire::NEW_LINK,
                0,
                &wire::set_link_mtu(index, crate::MESH_MTU.into()),
            )?;
            self.wg(&wire::set_device(
                index,
                config.private_key.expose(),
                config.listen.port(),
            ))?;
            netlink::route()?.command(
                wire::NEW_LINK,
                0,
                &wire::disable_ipv6_autoconfiguration(index),
            )?;
            self.reconcile_addresses(index, &config.overlay_addresses)?;
            set_link_state(index, true)?;
            let frames =
                netlink::generic()?.request(self.family, wire::DUMP, &wire::get_peers(index))?;
            let device = wire::device(index, &frames)?;
            self.overlay_addresses = config.overlay_addresses.clone();
            // The previous process may have crashed after programming
            // routes. The gate is closed and the old project projection
            // cannot be reused until a new committed plan is verified.
            let overlay_only = overlay_routes(index, &self.overlay_addresses)?
                .into_iter()
                .filter(|route| matches!(route.target, wire::TunnelRoute::Host(_)))
                .collect();
            self.reconcile_routes(index, &overlay_only)?;
            self.device = Some((
                config.listen.port(),
                device.public_key.ok_or_else(wire::malformed)?,
            ));
            Ok(())
        })();
        if created && result.is_err() {
            netlink::route()?.command(wire::DEL_LINK, 0, &wire::link_request(index, None))?;
            self.wireguard = None;
            self.gate.remove_overlay()?;
        }
        result
    }

    fn set_gate(&mut self, gate: Option<Gate>) -> io::Result<()> {
        let result = self.update_gate(gate);
        if result.is_err() {
            #[cfg(all(test, feature = "linux-wire-tests"))]
            if self.grant.is_some()
                && result
                    .as_ref()
                    .is_err_and(|error| error.kind() == io::ErrorKind::InvalidData)
                && std::env::var("MESH_FIXTURE_MUTATION").as_deref() == Ok("drift")
            {
                // Qualify the wire assertion against a real read-back error with the old gate intact.
                return result;
            }
            let integrity = self.gate.verify();
            let close = self.close();
            let fence_links = integrity.is_err() || close.is_err();
            #[cfg(all(test, feature = "linux-wire-tests"))]
            let fence_links = fence_links
                && std::env::var("MESH_FIXTURE_MUTATION").as_deref() != Ok("missing-pin");
            if fence_links {
                if let Ok(index) = self.index() {
                    set_link_state(index, false)?;
                }
                let inside = owned_link(&self.config.inside, &self.owner, "veth")?;
                if inside.index == self.inside {
                    set_link_state(inside.index, false)?;
                }
            }
            close?;
        }
        result
    }

    fn install(&mut self, enforcement: &Enforcement) -> io::Result<()> {
        if enforcement.peers.values().any(|peer| peer.grace.is_some()) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Linux WireGuard requires zero key overlap",
            ));
        }
        self.close()?;
        self.gate.verify()?;
        self.check_transport()?;
        let index = self.index()?;
        self.gate.stamp(None)?;
        self.wg_replace(
            index,
            enforcement
                .peers
                .iter()
                .map(|(key, peer)| (key, &peer.allowed_addresses, &peer.project_prefixes, None)),
        )?;
        let addresses = enforcement
            .peers
            .values()
            .flat_map(|peer| {
                wire::TunnelRoute::all(&peer.allowed_addresses, &peer.project_prefixes)
            })
            .map(wire::KernelRoute::expected)
            .collect();
        self.reconcile_routes(index, &addresses)?;
        #[cfg(all(test, feature = "linux-wire-tests"))]
        if let Some(hook) = self.before_stamp.as_mut() {
            hook();
        }
        self.gate.stamp(Some(enforcement.stamp))?;
        self.expected = Some(enforcement.clone());
        self.needs_flush = false;
        Ok(())
    }

    fn check_host(&self) -> io::Result<()> {
        // Unlike read_back, this runs whether or not a stamp is installed: a
        // failed install clears the stamp, and the drift must still show.
        let index = self.index()?;
        let frames =
            netlink::generic()?.request(self.family, wire::DUMP, &wire::get_peers(index))?;
        self.check_device(&wire::device(index, &frames)?)?;
        overlay_routes(index, &self.overlay_addresses).map(drop)
    }

    fn read_back(&self) -> io::Result<Option<Enforcement>> {
        let Some(stamp) = self.gate.state()?.stamp else {
            return Ok(None);
        };
        let index = self.index()?;
        let frames =
            netlink::generic()?.request(self.family, wire::DUMP, &wire::get_peers(index))?;
        self.check_device(&wire::device(index, &frames)?)?;
        let peers: BTreeMap<_, _> = wire::peers(index, frames.iter())?
            .into_iter()
            .map(|(key, peer)| (key, peer.projection()))
            .collect();
        let desired = peers
            .values()
            .flat_map(|peer| {
                wire::TunnelRoute::all(&peer.allowed_addresses, &peer.project_prefixes)
            })
            .map(wire::KernelRoute::expected)
            .collect();
        if overlay_routes(index, &self.overlay_addresses)? != desired {
            return Err(io::Error::other(
                "Linux WireGuard routes differ from allowed prefixes",
            ));
        }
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
                let expected = self
                    .expected
                    .as_ref()
                    .and_then(|expected| expected.peers.get(&peer.public_key))
                    .ok_or_else(|| invalid("unknown journaled WireGuard peer"))?;
                self.wg(&wire::remove_peer(index, &peer.public_key))?;
                self.wg(&wire::set_peer(
                    index,
                    &peer.public_key,
                    &expected.allowed_addresses,
                    &expected.project_prefixes,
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
            #[cfg(all(test, feature = "linux-wire-tests"))]
            if let Some(expected) = &self.expected {
                let stamp = expected.stamp;
                let mutation = std::env::var("MESH_FIXTURE_MUTATION");
                if matches!(
                    (mutation.as_deref(), stamp.revision),
                    (Ok("default"), 1) | (Ok("restart"), 7)
                ) {
                    // Negative control: let path setup incorrectly open admission without a grant.
                    self.restore_grant(Some(Gate {
                        epoch: stamp.epoch,
                        required_revision: stamp.revision,
                        deadline: self.clock.now() + Duration::from_secs(60),
                    }))?;
                }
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
            format!("foreign Linux mesh interface {}", link.name),
        ));
    }
    Ok(link)
}

fn lock_runtime(config: &LinuxConfig) -> io::Result<FileLock> {
    let lock_path = config.runtime.join(config.owner_directory());
    let lock = context(
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path),
        format_args!("open Linux mesh lock {}", lock_path.display()),
    )?;
    context(
        FileLock::try_lock(lock),
        format_args!("acquire Linux mesh lock {}", lock_path.display()),
    )
}

fn intent_path(config: &LinuxConfig) -> PathBuf {
    config
        .runtime
        .join(format!("{}.create", config.owner_directory()))
}

fn creation_nonce() -> io::Result<u32> {
    loop {
        let mut bytes = [0u8; 4];
        // SAFETY: bytes is writable for its full length.
        let read = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
        if read < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        // Zero is the kernel's default group, which any other link has.
        // A positive i32 reads back the same in iproute2's signed output.
        let nonce = u32::from_ne_bytes(bytes) & wire::MAX_CREATION_NONCE;
        if read as usize == bytes.len() && nonce != 0 {
            return Ok(nonce);
        }
    }
}

fn remove_intent(config: &LinuxConfig) -> io::Result<()> {
    match fs::remove_file(intent_path(config)) {
        Ok(()) => File::open(&config.runtime)?.sync_all(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn mark_wireguard(name: &str, owner: &str, index: u32) -> io::Result<()> {
    context(
        netlink::route()?.command(wire::NEW_LINK, 0, &wire::set_link_alias(index, owner)),
        format_args!("mark WireGuard interface {name} at ifindex {index}"),
    )?;
    if owned_link(name, owner, "wireguard")?.index != index {
        return Err(invalid("new WireGuard link changed after marking"));
    }
    Ok(())
}

fn recover_wireguard(
    config: &LinuxConfig,
    clock: &LinuxClock,
    family: u16,
    owner: &str,
) -> io::Result<Option<u32>> {
    let link = context(
        netlink::link(&config.wireguard),
        format_args!("look up WireGuard interface {}", config.wireguard),
    )?;
    let nonce = match fs::read_to_string(intent_path(config)) {
        Ok(intent) => wire::intent_nonce(&intent, clock.boot_id(), &config.wireguard),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(link) = link {
        // Adopt only the link this adapter created: it carries the nonce of
        // the matching intent. Any other unmarked link, even an inert one
        // with the configured name, is refused below and left untouched,
        // and the intent stays until the name is free or owned again.
        if nonce.is_some()
            && link.group == nonce
            && link.owner.is_empty()
            && link.kind == "wireguard"
            && !link.up
        {
            let frames =
                netlink::generic()?.request(family, wire::DUMP, &wire::get_peers(link.index))?;
            if wire::inert_unmarked(
                &link,
                &config.wireguard,
                nonce,
                &wire::device(link.index, &frames)?,
            ) && wire::peers(link.index, frames.iter())?.is_empty()
            {
                mark_wireguard(&config.wireguard, owner, link.index)?;
                remove_intent(config)?;
                return Ok(Some(link.index));
            }
        }
        let known = wire::owned_wireguard(Some(link), &config.wireguard, owner)?;
        remove_intent(config)?;
        return Ok(known);
    }
    remove_intent(config)?;
    Ok(None)
}

fn set_link_state(index: u32, up: bool) -> io::Result<()> {
    netlink::route()?.command(wire::NEW_LINK, 0, &wire::link_request(index, Some(up)))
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
) -> io::Result<(u32, u32)> {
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
    let uplink = wire::outside_queue_free(outside, outer, &links)?;
    Ok((outer.index, uplink))
}

/// The route the calling thread's network namespace would use for
/// `destination`, from an unprivileged FIB-match lookup, or none when no
/// route matches. A host route the provisioner installed is a unicast /32
/// with [`OWNED_ROUTE_PROTOCOL`](wire::OWNED_ROUTE_PROTOCOL).
pub fn host_route(destination: std::net::Ipv4Addr) -> io::Result<Option<wire::MatchedRoute>> {
    match netlink::route()?.request(wire::GET_ROUTE, 0, &wire::fib_match_request(destination)) {
        Err(error)
            if matches!(
                netlink::code(&error),
                Some(libc::ENETUNREACH | libc::EHOSTUNREACH)
            ) =>
        {
            Ok(None)
        }
        Ok(replies) if replies.len() == 1 => wire::matched_route(&replies[0]).map(Some),
        Ok(_) => Err(wire::malformed()),
        Err(error) => Err(error),
    }
}

/// The route check the worker runs on every install and gate change, for
/// fixtures that build a namespace like the mesh's: every unicast route in
/// the calling thread's network namespace must leave through `underlay`,
/// loopback, `overlay` or a project bridge's own /26.
pub fn check_namespace_routes(underlay: &str, overlay: Option<&str>) -> io::Result<()> {
    let index = |name: &str| {
        netlink::link(name)?
            .map(|link| link.index)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no link {name}")))
    };
    check_routes(index(underlay)?, overlay.map(index).transpose()?)
}

fn check_routes(underlay: u32, overlay: Option<u32>) -> io::Result<()> {
    let loopback = netlink::link("lo")?.ok_or_else(wire::malformed)?.index;
    let links =
        netlink::route()?.request(wire::GET_LINK, wire::DUMP, &wire::link_request(0, None))?;
    let bridges: BTreeSet<_> = links
        .iter()
        .map(|data| wire::link(data))
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .filter(wire::project_bridge)
        .map(|link| link.index)
        .collect();
    for data in netlink::route()?
        .request(wire::GET_ROUTE, wire::DUMP, &[0; 12])?
        .iter()
    {
        if data.get(7) != Some(&1) {
            continue;
        } // RTN_UNICAST
        for wire::Attr(kind, value) in wire::attrs(data.get(12..).ok_or_else(wire::malformed)?)? {
            match kind {
                4 => {
                    let index = wire::u32_at(value, 0)?;
                    if ![underlay, loopback].contains(&index)
                        && Some(index) != overlay
                        && !(bridges.contains(&index) && wire::project_bridge_route(data)?)
                    {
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
    Ok(interface_addresses(index)?.into_keys().collect())
}

fn interface_addresses(index: u32) -> io::Result<BTreeMap<IpAddr, u8>> {
    let mut addresses = BTreeMap::new();
    for data in netlink::route()?
        .request(wire::GET_ADDR, wire::DUMP, &[0; 8])?
        .iter()
    {
        addresses.extend(wire::address(data, index)?);
    }
    Ok(addresses)
}

fn overlay_routes(
    index: u32,
    addresses: &BTreeSet<IpAddr>,
) -> io::Result<BTreeSet<wire::KernelRoute>> {
    let mut routes = BTreeSet::new();
    for data in netlink::route()?
        .request(wire::GET_ROUTE, wire::DUMP, &[0; 12])?
        .iter()
    {
        if let Some(address) = wire::overlay_route(data, index, addresses)? {
            if !routes.insert(address) {
                return Err(crate::NeedsOperator::error(
                    io::ErrorKind::InvalidData,
                    "duplicate Linux WireGuard route",
                ));
            }
        }
    }
    Ok(routes)
}

#[cfg(all(test, feature = "linux-wire-tests"))]
mod qualification;
