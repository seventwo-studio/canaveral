mod dns_tcp;
mod routed;

use crate::link::Link;
use crate::policy::{self, Filter, Port};
use crate::resolver::{AddressGroups, Rotation};
use crate::*;
use std::ffi::{c_int, c_ulong};
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TOOL_BUDGET: Duration = Duration::from_secs(2);
const MAX_CAPTURES: u64 = 4 * 1024 * 1024;
const NSFS_MAGIC: u32 = 0x6e73_6673;
const NS_GET_NSTYPE: c_ulong = 0xb703;
const CLONE_NEWNET: c_int = 0x4000_0000;

fn fixture_diagnostics() -> bool {
    cfg!(feature = "native-fixture") && std::env::var_os("CNV_NETWORK_FIXTURE").is_some()
}

fn fixture_note(message: std::fmt::Arguments<'_>) {
    if fixture_diagnostics() {
        eprintln!("project network fixture: {message}");
    }
}

extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

/// Trusted root-owned executable verified against the installation receipt.
pub struct Tool {
    path: PathBuf,
    sha256: [u8; 32],
}

impl Tool {
    pub fn new(path: PathBuf, sha256: [u8; 32]) -> Result<Self, Error> {
        let tool = Self { path, sha256 };
        tool.verify()?;
        Ok(tool)
    }

    fn verify(&self) -> Result<(), Error> {
        if self.path.canonicalize()? != self.path {
            return Err(Error::PrivateRoot);
        }
        let info = self.path.metadata()?;
        if !info.is_file()
            || info.uid() != 0
            || info.mode() & 0o122 != 0o100
            || self.path.ancestors().skip(1).any(|ancestor| {
                ancestor.metadata().map_or(true, |info| {
                    !info.is_dir() || info.uid() != 0 || info.mode() & 0o022 != 0
                })
            })
        {
            return Err(Error::PrivateRoot);
        }
        let mut hash = Sha256::new();
        std::io::copy(&mut File::open(&self.path)?, &mut hash)?;
        if <[u8; 32]>::from(hash.finalize()) != self.sha256 {
            return Err(Error::Engine);
        }
        Ok(())
    }

    fn run(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, Error> {
        let mut output = tempfile::tempfile()?;
        let stdin = match input {
            Some(bytes) => {
                let mut file = tempfile::tempfile()?;
                file.write_all(bytes)?;
                file.rewind()?;
                Stdio::from(file)
            }
            None => Stdio::null(),
        };
        let tool = self.path.file_name().unwrap_or_default();
        let mut child = Process::new(&self.path)
            .env_clear()
            .args(args)
            .stdin(stdin)
            .stdout(Stdio::from(output.try_clone()?))
            .stderr(if fixture_diagnostics() {
                Stdio::inherit()
            } else {
                Stdio::null()
            })
            .spawn()
            .inspect_err(|error| {
                fixture_note(format_args!("{tool:?} spawn failed: {:?}", error.kind()))
            })?;
        let until = Instant::now() + TOOL_BUDGET;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                result => {
                    fixture_note(format_args!("{tool:?} wait failed or expired: {result:?}"));
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::Engine);
                }
            }
        };
        if !status.success() {
            fixture_note(format_args!("{tool:?} exited with {status}"));
            return Err(Error::Engine);
        }
        if output.metadata()?.len() > MAX_CAPTURES {
            fixture_note(format_args!("{tool:?} output exceeded capture bound"));
            return Err(Error::Engine);
        }
        output.rewind()?;
        let mut bytes = Vec::new();
        output.take(MAX_CAPTURES + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}

/// A live file descriptor for a Linux network namespace. The adapter never
/// takes a caller-supplied path into ip or nsenter.
pub struct NetNamespace(File);

impl NetNamespace {
    pub fn new(descriptor: File) -> Result<Self, Error> {
        let namespace = Self(descriptor);
        namespace.identity()?;
        Ok(namespace)
    }

    fn proc_path(&self) -> String {
        format!("/proc/{}/fd/{}", std::process::id(), self.0.as_raw_fd())
    }

    fn identity(&self) -> Result<TargetIdentity, Error> {
        let info = self.0.metadata()?;
        let host = std::fs::metadata("/proc/self/ns/net")?;
        if rustix::fs::fstatfs(&self.0)
            .map_err(std::io::Error::from)?
            .f_type as u32
            != NSFS_MAGIC
            || (info.dev(), info.ino()) == (host.dev(), host.ino())
        {
            return Err(Error::Engine);
        }
        // NS_GET_NSTYPE operates on nsfs descriptors and returns the clone
        // type directly. The request has no argument or userspace buffer.
        if unsafe { ioctl(self.0.as_raw_fd(), NS_GET_NSTYPE) } != CLONE_NEWNET {
            return Err(Error::Engine);
        }
        Ok(TargetIdentity {
            device: info.dev(),
            inode: info.ino(),
        })
    }
}

/// The uplink is an operator-prepared WAN interface. Supply all additional
/// host, mesh and control IPv4 addresses that must be excluded from that link.
pub struct LinuxConfig {
    pub ip: Tool,
    pub nft: Tool,
    pub nsenter: Tool,
    pub conntrack: Tool,
    pub uplink: Option<String>,
    pub denied: Vec<Ipv4Addr>,
    pub upstream: Option<SocketAddrV4>,
    pub dns_port: u16,
}

pub struct Linux {
    config: LinuxConfig,
    boot: Uuid,
    sockets: Arc<Mutex<Sockets>>,
    routed: Option<routed::RoutedNamespace>,
}

/// Resolver listeners and forwarded queries. The engine binds and drops
/// listeners; the resolver serves them without the controller.
#[derive(Default)]
struct Sockets {
    resolvers: BTreeMap<Network, Listener>,
    forwarder: crate::forwarder::Forwarder<DnsClient, UdpSocket>,
}

struct DnsClient {
    handle: AttachmentHandle,
    address: SocketAddrV4,
}

struct Listener {
    socket: UdpSocket,
    tcp: dns_tcp::Listener,
    rotation: Rotation,
    queries: BTreeMap<AttachmentId, (Instant, u8)>,
}

#[derive(Clone)]
struct Names {
    bridge: String,
    creation_mac: String,
    label: String,
    table_owner: String,
}

impl Names {
    fn new(root: Uuid, network: Network) -> Self {
        let mut hash = Sha256::new();
        hash.update(root.as_bytes());
        hash.update(network.project.0.as_bytes());
        hash.update(network.generation.get().to_be_bytes());
        let hash = format!("{:x}", hash.finalize());
        Self {
            bridge: format!("cb{}", &hash[..12]),
            creation_mac: creation_mac(&hash),
            label: format!("canaveral-network:{root}:{hash}"),
            table_owner: format!("cnvn:{}", &hash[..32]),
        }
    }

    fn port(&self, endpoint: &Endpoint) -> Port {
        let hash = format!("{:x}", Sha256::digest(endpoint.handle.token.as_bytes()));
        let mac = format!(
            "02:{}:{}:{}:{}:{}",
            &hash[..2],
            &hash[2..4],
            &hash[4..6],
            &hash[6..8],
            &hash[8..10]
        );
        Port {
            endpoint: endpoint.clone(),
            name: format!("cv{}", &hash[..12]),
            mac,
        }
    }

    fn port_label(&self, port: &Port) -> String {
        format!("{}:{}", self.label, port.endpoint.handle.token)
    }
}

fn creation_mac(hash: &str) -> String {
    format!(
        "02:{}:{}:{}:{}:{}",
        &hash[12..14],
        &hash[14..16],
        &hash[16..18],
        &hash[18..20],
        &hash[20..22]
    )
}

fn port_creation_mac(endpoint: &Endpoint) -> String {
    creation_mac(&format!(
        "{:x}",
        Sha256::digest(endpoint.handle.token.as_bytes())
    ))
}

fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 15
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
        && name.as_bytes()[0].is_ascii_alphanumeric()
}

enum PortReadBack {
    All,
    AllowAbsent,
    Require(AttachmentHandle),
}

impl Linux {
    pub fn new(config: LinuxConfig) -> Result<Self, Error> {
        if config.dns_port == 0
            || config.denied.len() > 256
            || config
                .uplink
                .as_ref()
                .is_some_and(|name| !name_ok(name) || name.starts_with("cb") || name == "lo")
            || config.upstream.is_some_and(|address| {
                address.port() == 0
                    || !policy::public(*address.ip())
                    || config.denied.contains(address.ip())
            })
        {
            return Err(Error::Engine);
        }
        if config.uplink.is_some()
            && std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward")?.trim() != "1"
        {
            return Err(Error::Engine);
        }
        let bridge_nf = Path::new("/proc/sys/net/bridge/bridge-nf-call-iptables");
        if bridge_nf.exists() && std::fs::read_to_string(bridge_nf)?.trim() != "0" {
            return Err(Error::Engine);
        }
        config.ip.verify()?;
        config.nft.verify()?;
        config.nsenter.verify()?;
        config.conntrack.verify()?;
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
            .trim()
            .parse()
            .map_err(|_| Error::Engine)?;
        Ok(Self {
            config,
            boot,
            sockets: Arc::default(),
            routed: None,
        })
    }

    pub fn clock(&self) -> Result<Deadline, Error> {
        self.now()
    }

    pub fn new_routed(
        config: LinuxConfig,
        namespace: NetNamespace,
        interface: String,
    ) -> Result<Self, Error> {
        Self::open_routed(config, namespace, interface, false)
    }

    #[cfg(feature = "native-fixture")]
    pub fn new_routed_fixture(
        config: LinuxConfig,
        namespace: NetNamespace,
        interface: String,
    ) -> Result<Self, Error> {
        Self::open_routed(config, namespace, interface, true)
    }

    fn open_routed(
        config: LinuxConfig,
        namespace: NetNamespace,
        interface: String,
        fixture: bool,
    ) -> Result<Self, Error> {
        if config.uplink.is_some() || config.upstream.is_some() {
            return Err(Error::Engine);
        }
        let mut engine = Self::new(config)?;
        let routed = routed::RoutedNamespace::new(namespace, interface, fixture)?;
        routed.enter(|| {
            if std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward")?.trim() != "1" {
                return Err(Error::Engine);
            }
            Ok(())
        })?;
        engine.routed = Some(routed);
        Ok(engine)
    }

    fn run_tool(&self, tool: &Tool, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, Error> {
        match &self.routed {
            Some(routed) => routed.run_tool(&self.config.nsenter, tool, args, input),
            None => tool.run(args, input),
        }
    }

    fn ip(&self, args: &[&str]) -> Result<Vec<u8>, Error> {
        self.run_tool(&self.config.ip, args, None)
    }

    fn nft(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, Error> {
        self.run_tool(&self.config.nft, args, input)
    }

    fn guest(&self, target: &NetNamespace, args: &[&str]) -> Result<Vec<u8>, Error> {
        target.identity()?;
        let access = format!("--net={}", target.proc_path());
        let executable = self.config.ip.path.to_str().ok_or(Error::Engine)?;
        let mut command = vec![access.as_str(), "--", executable];
        command.extend_from_slice(args);
        self.config.nsenter.run(&command, None)
    }

    fn links(&self) -> Result<Vec<Link>, Error> {
        serde_json::from_slice(&self.ip(&["-j", "-d", "link", "show"])?).map_err(|error| {
            fixture_note(format_args!("ip link read-back invalid JSON: {error}"));
            Error::Engine
        })
    }

    fn bridge(&self, names: &Names, links: &[Link]) -> Result<bool, Error> {
        let Some(link) = links.iter().find(|link| link.ifname == names.bridge) else {
            if links
                .iter()
                .any(|link| link.ifalias.as_deref() == Some(&names.label))
            {
                return Err(Error::Engine);
            }
            return Ok(false);
        };
        if link.ifalias.as_deref() != Some(&names.label) || !link.is_kind("bridge") {
            fixture_note(format_args!(
                "bridge {} read-back: expected bridge with matching alias; kind matches={}, alias present={}, alias matches={}",
                names.bridge, link.is_kind("bridge"), link.ifalias.is_some(), link.ifalias.as_deref() == Some(&names.label)));
            return Err(Error::Engine);
        }
        Ok(true)
    }

    fn port(&self, names: &Names, port: &Port, links: &[Link]) -> Result<bool, Error> {
        let Some(link) = links.iter().find(|link| link.ifname == port.name) else {
            if links
                .iter()
                .any(|link| link.ifalias.as_deref() == Some(&names.port_label(port)))
            {
                return Err(Error::Engine);
            }
            return Ok(false);
        };
        if link.ifalias.as_deref() != Some(&names.port_label(port))
            || link.master.as_deref() != Some(&names.bridge)
            || !link.is_kind("veth")
        {
            fixture_note(format_args!(
                "port {} read-back: expected owned veth on {}; kind matches={}, alias present={}, alias matches={}, master matches={}",
                port.name, names.bridge, link.is_kind("veth"), link.ifalias.is_some(),
                link.ifalias.as_deref() == Some(&names.port_label(port)), link.master.as_deref() == Some(&names.bridge)));
            return Err(Error::Engine);
        }
        Ok(true)
    }

    fn tables(&self, names: &Names) -> Result<BTreeMap<String, String>, Error> {
        let data = self.nft(&["-j", "list", "ruleset"], None)?;
        let json: serde_json::Value = serde_json::from_slice(&data).map_err(|error| {
            fixture_note(format_args!(
                "nft ruleset read-back invalid JSON ({} bytes): {error}",
                data.len()
            ));
            Error::Engine
        })?;
        let items = json["nftables"].as_array().ok_or_else(|| {
            fixture_note(format_args!("nft ruleset read-back missing nftables array"));
            Error::Engine
        })?;
        let mut tables = BTreeMap::new();
        for table in items.iter().filter_map(|item| item.get("table")) {
            if table["name"].as_str() == Some(&names.bridge) {
                let family = table["family"].as_str().ok_or_else(|| {
                    fixture_note(format_args!(
                        "nft read-back for {} missing table family",
                        names.bridge
                    ));
                    Error::Engine
                })?;
                let comment = table["comment"].as_str().ok_or_else(|| {
                    fixture_note(format_args!(
                        "nft read-back for {} missing ownership comment",
                        names.bridge
                    ));
                    Error::Engine
                })?;
                if !matches!(family, "bridge" | "inet")
                    || !comment
                        .strip_prefix(&names.table_owner)
                        .is_some_and(|suffix| suffix.starts_with(':'))
                {
                    fixture_note(format_args!(
                        "nft read-back for {} has unexpected family or ownership comment",
                        names.bridge
                    ));
                    return Err(Error::Engine);
                }
                tables.insert(family.to_owned(), comment.to_owned());
            }
        }
        Ok(tables)
    }

    fn signature(&self, names: &Names, inventory: &Inventory) -> Result<String, Error> {
        let projection: Vec<_> = inventory
            .endpoints
            .iter()
            .map(|endpoint| {
                (
                    endpoint.handle,
                    endpoint.address,
                    endpoint.spec.egress,
                    endpoint.spec.deadline,
                    endpoint.state == EndpointState::Fenced,
                )
            })
            .collect();
        let contents = serde_json::to_vec(&(
            inventory.subnet,
            projection,
            &self.config.uplink,
            &self.config.denied,
            self.config.dns_port,
            self.mesh_interface(inventory.subnet)?,
        ))
        .map_err(|_| Error::Engine)?;
        Ok(format!(
            "{}:{:x}",
            names.table_owner,
            Sha256::digest(contents)
        ))
    }

    fn mesh_interface(&self, subnet: Subnet) -> Result<Option<&str>, Error> {
        if subnet.routed() {
            Ok(Some(
                &self.routed.as_ref().ok_or(Error::InvalidRange)?.interface,
            ))
        } else {
            Ok(None)
        }
    }

    fn rules(&self, names: &Names, inventory: &Inventory) -> Result<(), Error> {
        let tables = self.tables(names)?;

        let ports: Vec<_> = inventory
            .endpoints
            .iter()
            .map(|endpoint| names.port(endpoint))
            .collect();
        let signature = self.signature(names, inventory)?;
        let mut content = String::new();
        for family in tables.keys() {
            content.push_str(&format!("delete table {family} {}\n", names.bridge));
        }
        content.push_str(
            &Filter {
                name: &names.bridge,
                owner: &signature,
                subnet: inventory.subnet,
                uplink: self.config.uplink.as_deref().unwrap_or("cnv-no-uplink"),
                denied: &self.config.denied,
                dns_port: self.config.dns_port,
                mesh: self.mesh_interface(inventory.subnet)?,
                ports: &ports,
                now: self.now()?,
                wall: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|_| Error::Engine)?
                    .as_secs(),
            }
            .render(false),
        );
        let install = self.nft(&["-f", "-"], Some(content.as_bytes()));
        let verified = install.and_then(|_| self.rules_match(names, inventory));
        if !matches!(verified, Ok(true)) && fixture_diagnostics() {
            // Generated syntax only. Never dump a foreign ruleset or the tool environment.
            let prefix = String::from_utf8_lossy(&content.as_bytes()[..content.len().min(8192)]);
            fixture_note(format_args!("nft apply or verification failed for {}; rendered ({} bytes, up to 8192 shown):\n{prefix}", names.bridge, content.len()));
        }
        if verified? {
            Ok(())
        } else {
            Err(Error::Engine)
        }
    }

    fn rules_match(&self, names: &Names, inventory: &Inventory) -> Result<bool, Error> {
        let tables = self.tables(names)?;
        let signature = self.signature(names, inventory)?;
        let verified = tables.len() == 2 && tables.values().all(|actual| actual == &signature);
        if !verified && fixture_diagnostics() {
            let observed: Vec<_> = tables
                .iter()
                .map(|(family, actual)| {
                    let value = actual
                        .rsplit_once(':')
                        .map(|(_, digest)| digest)
                        .filter(|digest| {
                            digest.len() == 64
                                && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                        })
                        .unwrap_or("<invalid digest>");
                    (family, value)
                })
                .collect();
            fixture_note(format_args!("nft {} read-back: expected bridge and inet signature {signature}; read family and digest {observed:?}", names.bridge));
        }
        Ok(verified)
    }

    fn drop_resolver(&self, network: Network) {
        if let Ok(mut sockets) = self.sockets.lock() {
            sockets.resolvers.remove(&network);
        }
    }

    fn bind_resolver(&mut self, inventory: &Inventory) -> Result<(), Error> {
        let mut sockets = self.sockets.lock().map_err(|_| Error::Engine)?;
        if let std::collections::btree_map::Entry::Vacant(slot) =
            sockets.resolvers.entry(inventory.network)
        {
            let address = SocketAddrV4::new(inventory.subnet.gateway(), self.config.dns_port);
            let bind = move || {
                let socket = UdpSocket::bind(address).inspect_err(|error| {
                    fixture_note(format_args!("resolver bind failed: {:?}", error.kind()))
                })?;
                socket.set_nonblocking(true)?;
                Ok(Listener {
                    socket,
                    tcp: dns_tcp::Listener::bind(address)?,
                    rotation: Rotation::default(),
                    queries: BTreeMap::new(),
                })
            };
            let listener = match &self.routed {
                Some(routed) => routed.enter(bind)?,
                None => bind()?,
            };
            slot.insert(listener);
        }
        Ok(())
    }

    fn add_bridge(&mut self, names: &Names, after: &Inventory) -> Result<(), Error> {
        let links = self.links()?;
        if self.bridge(names, &links)? || !self.tables(names)?.is_empty() {
            fixture_note(format_args!(
                "Ensure cannot create {}: bridge or tables already present",
                names.bridge
            ));
            return Err(Error::Engine);
        }
        let bridge = &names.bridge;
        self.ip(&[
            "link",
            "add",
            "name",
            bridge,
            "address",
            &names.creation_mac,
            "type",
            "bridge",
            "stp_state",
            "0",
        ])?;
        // RTM_NEWLINK creation accepts the address but does not apply IFLA_IFALIAS.
        self.ip(&["link", "set", "dev", bridge, "alias", &names.label])?;
        if after.subnet.routed() {
            self.ip(&["link", "set", "dev", bridge, "addrgenmode", "none"])?;
        }
        if !self.bridge(names, &self.links()?)? {
            fixture_note(format_args!(
                "Ensure created {} but bridge read-back is absent",
                names.bridge
            ));
            return Err(Error::Engine);
        }
        self.ip(&[
            "-4",
            "addr",
            "add",
            &format!("{}/{}", after.subnet.gateway(), after.subnet.prefix),
            "dev",
            bridge,
        ])?;
        self.bind_resolver(after)?;
        self.rules(names, after)?;
        self.ip(&["link", "set", "dev", bridge, "up"])?;
        Ok(())
    }

    fn add_port(
        &mut self,
        names: &Names,
        after: &Inventory,
        endpoint: &Endpoint,
        target: &NetNamespace,
    ) -> Result<(), Error> {
        // Recheck after journalling. A target can change or run out of time
        // between planning and dispatch; recovery can prove the intent absent.
        self.admit(&endpoint.spec, target)
            .map_err(|_| Error::Engine)?;
        let port = names.port(endpoint);
        let peer = format!("vp{}", &port.name[2..]);
        let links = self.links()?;
        if links
            .iter()
            .any(|link| link.ifname == port.name || link.ifname == peer)
        {
            return Err(Error::Engine);
        }
        self.ip(&[
            "link",
            "add",
            "name",
            &port.name,
            "address",
            &port_creation_mac(endpoint),
            "type",
            "veth",
            "peer",
            "name",
            &peer,
        ])?;
        self.ip(&[
            "link",
            "set",
            "dev",
            &port.name,
            "alias",
            &names.port_label(&port),
        ])?;
        self.ip(&[
            "link",
            "set",
            "dev",
            &peer,
            "alias",
            &names.port_label(&port),
            "address",
            &port.mac,
        ])?;
        self.ip(&["link", "set", "dev", &port.name, "master", &names.bridge])?;
        if !self.port(names, &port, &self.links()?)? {
            fixture_note(format_args!(
                "Attach created {} but port read-back is absent",
                port.name
            ));
            return Err(Error::Engine);
        }
        self.ip(&["link", "set", "dev", &peer, "netns", &target.proc_path()])?;
        let address = format!("{}/{}", endpoint.address, after.subnet.prefix);
        self.guest(target, &["-4", "addr", "add", &address, "dev", &peer])?;
        // Local delivery to the attachment address, including TCP health
        // checks from within this namespace, uses its loopback device.
        self.guest(target, &["link", "set", "dev", "lo", "up"])?;
        // The guest needs an up interface for its connected route. The
        // host port stays down until the filtering transaction is installed.
        self.guest(target, &["link", "set", "dev", &peer, "up"])?;
        let gateway = after.subnet.gateway().to_string();
        for destination in policy::guest_routes(after.subnet, endpoint.spec.egress) {
            self.guest(
                target,
                &[
                    "-4",
                    "route",
                    "add",
                    &destination,
                    "via",
                    &gateway,
                    "dev",
                    &peer,
                ],
            )?;
        }
        self.rules(names, after)?;
        self.ip(&["link", "set", "dev", &port.name, "up"])?;
        Ok(())
    }

    fn drain_flows(&self, subnet: Subnet) -> Result<(), Error> {
        use crate::flows::DrainFailure;

        let tool = &self.config.conntrack;
        crate::flows::drain(
            subnet,
            || self.run_tool(tool, &["-L", "-f", "ipv4"], None),
            |field, address| {
                if self
                    .run_tool(
                        tool,
                        &["-D", "-f", "ipv4", field, &address.to_string()],
                        None,
                    )
                    .is_err()
                {
                    fixture_note(format_args!(
                        "conntrack exact delete refused for {field}; checking read-back"
                    ));
                }
            },
        )
        .map_err(|failure| {
            let (reason, error) = match failure {
                DrainFailure::ListRefused(error) => ("IPv4 listing refused", error),
                DrainFailure::ReadBackRefused(error) => ("IPv4 read-back refused", error),
                DrainFailure::InvalidListing => ("invalid IPv4 tuple listing", Error::Engine),
                DrainFailure::StillPresent => (
                    "matching IPv4 tuples remain after drain batch",
                    Error::Engine,
                ),
            };
            fixture_note(format_args!(
                "conntrack drain held for {}/{}: {reason} ({error})",
                subnet.base, subnet.prefix
            ));
            error
        })
    }

    fn remove_bridge(&mut self, names: &Names, pending_creation: bool) -> Result<(), Error> {
        let links = self.links()?;
        if links
            .iter()
            .any(|link| link.master.as_deref() == Some(&names.bridge))
        {
            return Err(Error::Engine);
        }
        let tables = self.tables(names)?;
        let partial = pending_creation
            && links
                .iter()
                .any(|link| link.matches_creation(&names.bridge, "bridge", &names.creation_mac));
        if partial || self.bridge(names, &links)? {
            self.ip(&["link", "delete", "dev", &names.bridge])?;
        }
        let mut commands = String::new();
        for family in tables.keys() {
            commands.push_str(&format!("delete table {family} {}\n", names.bridge));
        }
        if !commands.is_empty() {
            self.nft(&["-f", "-"], Some(commands.as_bytes()))?;
        }
        Ok(())
    }

    fn remove_partial_port(&self, names: &Names, endpoint: &Endpoint) -> Result<(), Error> {
        let port = names.port(endpoint);
        let label = names.port_label(&port);
        let links = self.links()?;
        if let Some(link) = links.iter().find(|link| link.ifname == port.name) {
            let labelled = link.ifalias.as_deref() == Some(&label)
                && link.is_kind("veth")
                && link
                    .master
                    .as_ref()
                    .is_none_or(|master| *master == names.bridge);
            if !labelled && !link.matches_creation(&port.name, "veth", &port_creation_mac(endpoint))
            {
                return Err(Error::Engine);
            }
            self.ip(&["link", "delete", "dev", &port.name])?;
        }
        let peer = format!("vp{}", &port.name[2..]);
        if self.links()?.iter().any(|link| {
            link.ifname == port.name
                || link.ifname == peer
                || link.ifalias.as_deref() == Some(&label)
        }) {
            return Err(Error::Engine);
        }
        Ok(())
    }

    fn bridge_ready(&self, names: &Names, links: &[Link]) -> Result<bool, Error> {
        Ok(self.bridge(names, links)?
            && links
                .iter()
                .any(|link| link.ifname == names.bridge && link.is_up()))
    }

    fn ports_match(
        &self,
        names: &Names,
        inventory: &Inventory,
        links: &[Link],
        read_back: PortReadBack,
    ) -> Result<bool, Error> {
        let mut verified = BTreeSet::new();
        for endpoint in &inventory.endpoints {
            let port = names.port(endpoint);
            if self.port(names, &port, links)? {
                if !links
                    .iter()
                    .any(|link| link.ifname == port.name && link.is_up())
                    || !verified.insert(port.name)
                {
                    return Ok(false);
                }
            } else {
                let required = match read_back {
                    PortReadBack::All => true,
                    PortReadBack::AllowAbsent => false,
                    PortReadBack::Require(handle) => endpoint.handle == handle,
                };
                let peer = format!("vp{}", &port.name[2..]);
                if required || links.iter().any(|link| link.ifname == peer) {
                    return Ok(false);
                }
            }
        }
        // Every remaining member has to be one of the verified owned links.
        Ok(links
            .iter()
            .filter(|link| link.master.as_deref() == Some(&names.bridge))
            .all(|link| verified.contains(&link.ifname)))
    }

    fn verified(
        &self,
        names: &Names,
        inventory: &Inventory,
        ports: PortReadBack,
    ) -> Result<bool, Error> {
        let links = self.links()?;
        Ok(self.bridge_ready(names, &links)?
            && self.rules_match(names, inventory)?
            && self.ports_match(names, inventory, &links, ports)?)
    }
}

impl Engine for Linux {
    type Target = NetNamespace;

    fn target_identity(&self, target: &NetNamespace) -> Result<TargetIdentity, Error> {
        target.identity()
    }

    fn now(&self) -> Result<Deadline, Error> {
        boottime(self.boot)
    }

    fn admit(&self, spec: &AttachmentSpec, target: &NetNamespace) -> Result<(), Refusal> {
        if spec.egress == Egress::Outbound && self.config.uplink.is_none() {
            return Err(Refusal::InvalidTarget);
        }
        if let Some(deadline) = spec.deadline {
            let now = self.now().map_err(|_| Refusal::InvalidTarget)?;
            if !deadline.valid_at(now) || deadline.millis.get() - now.millis.get() < 4_000 {
                return Err(Refusal::Expired);
            }
        }
        let guest = self
            .guest(target, &["-j", "link", "show"])
            .map_err(|_| Refusal::InvalidTarget)?;
        let guest: Vec<Link> =
            serde_json::from_slice(&guest).map_err(|_| Refusal::InvalidTarget)?;
        if guest.iter().any(|link| link.ifname != "lo") {
            return Err(Refusal::InvalidTarget);
        }
        Ok(())
    }

    fn apply(
        &mut self,
        root: Uuid,
        effect: &Effect,
        before: Option<&Inventory>,
        after: &Inventory,
        target: Option<&NetNamespace>,
    ) -> Result<Confirmation, Error> {
        let names = Names::new(root, after.network);
        match effect {
            Effect::Ensure(..) => self.add_bridge(&names, after).inspect_err(|error| {
                fixture_note(format_args!(
                    "Ensure {} held during bridge installation: {error}",
                    names.bridge
                ));
            })?,
            Effect::Attach(endpoint, _, identity) => {
                if !self.verified(
                    &names,
                    before.ok_or(Error::Engine)?,
                    PortReadBack::AllowAbsent,
                )? {
                    return Ok(Confirmation::Unknown);
                }
                let target = target.ok_or(Error::Engine)?;
                if target.identity()? != *identity {
                    return Err(Error::Engine);
                }
                self.add_port(&names, after, endpoint, target)
                    .inspect_err(|error| {
                        fixture_note(format_args!(
                            "Attach on {} held during port installation: {error}",
                            names.bridge
                        ));
                    })?;
            }
            Effect::Ready(..) => {}
            Effect::RenewDeadline(endpoint, previous) => {
                let now = self.now()?;
                if !previous.valid_at(now)
                    || previous.millis.get() - now.millis.get() < 4_000
                    || !self.verified(
                        &names,
                        before.ok_or(Error::Engine)?,
                        PortReadBack::Require(endpoint.handle),
                    )?
                {
                    return Ok(Confirmation::Unknown);
                }
                // Compare again immediately before the bounded nft dispatch.
                let now = self.now()?;
                if !previous.valid_at(now) || previous.millis.get() - now.millis.get() < 4_000 {
                    return Ok(Confirmation::Unknown);
                }
                self.rules(&names, after)?;
            }
            Effect::Fence(..) => {
                let links = self.links()?;
                // An Ensure interrupted before setting the alias cannot have
                // brought the bridge up or admitted a port.
                if links
                    .iter()
                    .any(|link| link.matches_creation(&names.bridge, "bridge", &names.creation_mac))
                    && !links
                        .iter()
                        .any(|link| link.master.as_deref() == Some(&names.bridge))
                {
                    return Ok(Confirmation::Confirmed);
                }
                if self.bridge(&names, &links)? {
                    let mut restricted = after.clone();
                    restricted.endpoints.retain(|endpoint| {
                        matches!(self.port(&names, &names.port(endpoint), &links), Ok(true))
                    });
                    self.rules(&names, &restricted)?;
                }
                // A fence is independent of unrelated missing ports. Do not
                // require the whole inventory to be present to tighten policy.
                return Ok(Confirmation::Confirmed);
            }
            Effect::Detach(endpoint) => {
                let port = names.port(endpoint);
                let links = self.links()?;
                if !self.bridge(&names, &links)? {
                    return Ok(Confirmation::Unknown);
                }
                for other in &after.endpoints {
                    self.port(&names, &names.port(other), &links)?;
                }
                self.port(&names, &port, &links)?;
                self.rules(&names, after)?;
                if self.port(&names, &port, &self.links()?)? {
                    self.ip(&["link", "delete", "dev", &port.name])?;
                }
            }
            Effect::Remove(..) => {
                if !after.endpoints.is_empty() {
                    return Err(Error::Engine);
                }
                self.remove_bridge(&names, false)?;
            }
        }
        let confirmation = self.confirm(root, effect, after);
        if matches!(effect, Effect::Ensure(..)) {
            match &confirmation {
                Ok(Confirmation::Confirmed) => (),
                Ok(_) => fixture_note(format_args!(
                    "Ensure {} held during final read-back",
                    names.bridge
                )),
                Err(error) => fixture_note(format_args!(
                    "Ensure {} held during final read-back: {error}",
                    names.bridge
                )),
            }
        }
        confirmation
    }

    fn confirm(
        &mut self,
        root: Uuid,
        effect: &Effect,
        after: &Inventory,
    ) -> Result<Confirmation, Error> {
        let names = Names::new(root, after.network);
        if matches!(effect, Effect::Remove(..)) {
            let links = self.links()?;
            if self.bridge(&names, &links)?
                || !self.tables(&names)?.is_empty()
                || links
                    .iter()
                    .any(|link| link.master.as_deref() == Some(&names.bridge))
            {
                return Ok(Confirmation::Unknown);
            }
            self.drain_flows(after.subnet)?;
            self.drop_resolver(after.network);
            return Ok(Confirmation::Confirmed);
        }
        if let Effect::Detach(endpoint) = effect {
            let links = self.links()?;
            if !self.bridge(&names, &links)?
                || !self.rules_match(&names, after)?
                || self.port(&names, &names.port(endpoint), &links)?
            {
                return Ok(Confirmation::Unknown);
            }
            self.drain_flows(Subnet {
                base: endpoint.address,
                prefix: 32,
            })?;
            return Ok(Confirmation::Confirmed);
        }
        let verified = match effect {
            // Readiness changes only the journal and the DNS projection.
            Effect::Ready(..) => {
                self.bridge_ready(&names, &self.links()?)? && self.rules_match(&names, after)?
            }
            Effect::Attach(endpoint, ..) | Effect::RenewDeadline(endpoint, _) => {
                self.verified(&names, after, PortReadBack::Require(endpoint.handle))?
            }
            _ => self.verified(&names, after, PortReadBack::All)?,
        };
        if !verified {
            fixture_note(format_args!("{} held: expected an up, owned bridge, the intended nft tables, and {} up, owned ports", names.bridge, after.endpoints.len()));
            return Ok(Confirmation::Unknown);
        }
        self.bind_resolver(after)?;
        Ok(Confirmation::Confirmed)
    }

    fn recover(
        &mut self,
        root: Uuid,
        effect: &Effect,
        before: Option<&Inventory>,
        after: &Inventory,
    ) -> Result<Confirmation, Error> {
        if matches!(
            self.confirm(root, effect, after),
            Ok(Confirmation::Confirmed)
        ) {
            return Ok(Confirmation::Confirmed);
        }
        let names = Names::new(root, after.network);
        match effect {
            Effect::Ensure(..) => {
                self.remove_bridge(&names, true)?;
                self.drop_resolver(after.network);
                self.apply(root, effect, before, after, None)
            }
            Effect::Attach(endpoint, ..) => {
                let before = before.ok_or(Error::Engine)?;
                let links = self.links()?;
                if !self.bridge(&names, &links)? || self.tables(&names)?.is_empty() {
                    return Ok(Confirmation::Unknown);
                }
                self.remove_partial_port(&names, endpoint)?;
                let links = self.links()?;
                if !self.bridge_ready(&names, &links)?
                    || !self.ports_match(&names, before, &links, PortReadBack::AllowAbsent)?
                {
                    return Ok(Confirmation::Unknown);
                }
                self.drain_flows(Subnet {
                    base: endpoint.address,
                    prefix: 32,
                })?;
                self.rules(&names, before)?;
                if self.verified(&names, before, PortReadBack::AllowAbsent)? {
                    self.bind_resolver(before)?;
                    Ok(Confirmation::Absent)
                } else {
                    Ok(Confirmation::Unknown)
                }
            }
            // Confirm an already installed certified deadline by read-back.
            // A restart never dispatches an unresolved deadline extension.
            Effect::RenewDeadline(..) => {
                let before = before.ok_or(Error::Engine)?;
                if self.verified(&names, before, PortReadBack::All)? {
                    Ok(Confirmation::Absent)
                } else {
                    Ok(Confirmation::Unknown)
                }
            }
            _ => self.apply(root, effect, before, after, None),
        }
    }

    fn gone(&mut self, root: Uuid, inventories: &[Inventory]) -> Result<bool, Error> {
        let first = inventories.first().ok_or(Error::Engine)?;
        let names = Names::new(root, first.network);
        let links = self.links()?;
        if self.bridge(&names, &links)?
            || links.iter().any(|link| {
                link.master.as_deref() == Some(&names.bridge)
                    || link
                        .ifalias
                        .as_ref()
                        .is_some_and(|alias| alias.starts_with(&names.label))
            })
        {
            return Ok(false);
        }
        for inventory in inventories {
            if inventory.network != first.network || inventory.subnet != first.subnet {
                return Err(Error::Engine);
            }
            for endpoint in &inventory.endpoints {
                let port = names.port(endpoint);
                if links.iter().any(|link| {
                    link.ifname == port.name || link.ifname == format!("vp{}", &port.name[2..])
                }) {
                    return Ok(false);
                }
            }
        }
        let routes = self.ip(&crate::range::ROUTE_LIST)?;
        crate::range::check(
            Range {
                base: first.subnet.base,
                prefix: first.subnet.prefix,
                project_prefix: first.subnet.prefix,
            },
            &[],
            &BTreeMap::new(),
            &routes,
            &self.ip(&["-j", "-4", "addr", "show"])?,
        )?;
        // Owned rules may outlive a vanished bridge. Sweep only after
        // checking every current and pending port name for this generation.
        self.remove_bridge(&names, false)?;
        Ok(
            self.confirm(root, &Effect::Remove(first.network, first.subnet), first)?
                == Confirmation::Confirmed,
        )
    }

    fn check_range(
        &self,
        root: Uuid,
        range: Range,
        inventories: &[Inventory],
    ) -> Result<(), Error> {
        let links = self.links()?;
        let mut known = BTreeMap::new();
        for inventory in inventories {
            let names = Names::new(root, inventory.network);
            if self.bridge(&names, &links)? {
                known.insert(names.bridge, inventory.subnet);
            }
        }
        let routes = self.ip(&crate::range::ROUTE_LIST)?;
        let addresses = self.ip(&["-j", "-4", "addr", "show"])?;
        crate::range::check(range, &self.config.denied, &known, &routes, &addresses)
    }

    fn routed(&self) -> bool {
        self.routed.is_some()
    }

    fn check_routed_range(
        &self,
        root: Uuid,
        subnet: Subnet,
        inventories: &[Inventory],
    ) -> Result<(), Error> {
        let routed = self.routed.as_ref().ok_or(Error::InvalidRange)?;
        if !subnet.routed() {
            return Err(Error::InvalidRange);
        }
        let links = self.links()?;
        let mut known = BTreeMap::new();
        for inventory in inventories {
            let names = Names::new(root, inventory.network);
            if self.bridge(&names, &links)? {
                known.insert(names.bridge, inventory.subnet);
            }
        }
        // The data-plane namespace must not shadow the host's own routes
        // or addresses, even though no project packets are routed there.
        crate::range::check_project_pool(
            subnet,
            "",
            &[],
            &BTreeMap::new(),
            &self.config.ip.run(&crate::range::ROUTE_LIST, None)?,
            &self.config.ip.run(&["-j", "-4", "addr", "show"], None)?,
        )?;
        crate::range::check_project_pool(
            subnet,
            &routed.interface,
            &self.config.denied,
            &known,
            &self.ip(&crate::range::ROUTE_LIST)?,
            &self.ip(&["-j", "-4", "addr", "show"])?,
        )?;
        routed.install_guard(self)
    }

    fn audit(&mut self, root: Uuid, inventory: &Inventory) -> Result<Confirmation, Error> {
        if !self.verified(
            &Names::new(root, inventory.network),
            inventory,
            PortReadBack::All,
        )? {
            return Ok(Confirmation::Unknown);
        }
        self.bind_resolver(inventory)?;
        Ok(Confirmation::Confirmed)
    }
}

fn boottime(boot: Uuid) -> Result<Deadline, Error> {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    let millis = (now.tv_sec as u64)
        .saturating_mul(1000)
        .saturating_add(now.tv_nsec as u64 / 1_000_000);
    Ok(Deadline {
        clock: boot,
        millis: NonZeroU64::new(millis.max(1)).ok_or(Error::Engine)?,
    })
}

impl ProjectNetworks<Linux> {
    pub fn clock(&self) -> Result<Deadline, Error> {
        self.engine.now()
    }

    pub fn cleanup_local_project(
        &mut self,
        network: Network,
        floors: &AuthorityFloors,
    ) -> Result<bool, Error> {
        self.refresh(floors)?;
        if self.authority_held || self.state.pending.contains_key(&network.project) {
            return Ok(false);
        }
        let Some(subnet) = self
            .state
            .projects
            .get(&network.project)
            .filter(|project| project.network == network)
            .map(|project| project.subnet)
        else {
            return Ok(true);
        };
        self.cleanup_routed(network, subnet, None, floors)
    }

    /// Clean a quarantined address or retire the exact empty routed slice.
    /// This operation has a journaled terminal state and needs no caller
    /// receipt, so subsequent confirmed sweep passes cost no receipt slots.
    pub fn cleanup_routed(
        &mut self,
        network: Network,
        subnet: Subnet,
        address: Option<Ipv4Addr>,
        floors: &AuthorityFloors,
    ) -> Result<bool, Error> {
        self.refresh(floors)?;
        if self.authority_held || self.state.pending.contains_key(&network.project) {
            return Ok(false);
        }
        let known = self.state.projects.get(&network.project);
        if known
            .is_some_and(|known| known.network != network || known.subnet != subnet || known.held)
        {
            return Ok(false);
        }
        if let Some(address) = address {
            if !subnet.usable(address)
                || known.is_some_and(|known| {
                    known
                        .endpoints
                        .values()
                        .any(|endpoint| endpoint.address == address)
                })
            {
                return Ok(false);
            }
            self.engine.drain_flows(Subnet {
                base: address,
                prefix: 32,
            })?;
            return Ok(true);
        }
        if let Some(project) = known.filter(|project| !project.removed) {
            if !project.endpoints.is_empty() {
                return Ok(false);
            }
            let (effect, committed, success) = self
                .plan(&Command::Remove(network), None, None, self.engine.now()?)
                .map_err(|_| Error::Engine)?;
            let before = self.before(network.project);
            let after = committed.installed();
            self.state.pending.insert(
                network.project,
                Pending {
                    id: None,
                    effect: effect.clone(),
                    committed,
                    success,
                },
            );
            self.save()?;
            self.dispatch()?;
            if self
                .engine
                .apply(self.state.root, &effect, before.as_ref(), &after, None)?
                != Confirmation::Confirmed
            {
                return Ok(false);
            }
            self.complete(network.project)?;
            return Ok(true);
        }
        self.engine.gone(
            self.state.root,
            &[Inventory {
                network,
                subnet,
                held: false,
                endpoints: Vec::new(),
            }],
        )
    }

    /// Verify and refresh the containment guard even when reusing an existing
    /// bridge. Return authority bound to the exact kernel network namespace.
    pub fn routed_boundary(&self, subnet: Subnet) -> Result<(Uuid, TargetIdentity), Error> {
        let inventories = self
            .state
            .projects
            .values()
            .filter(|project| !project.removed)
            .map(Project::installed)
            .collect::<Vec<_>>();
        self.engine
            .check_routed_range(self.state.root, subnet, &inventories)?;
        let routed = self.engine.routed.as_ref().ok_or(Error::Engine)?;
        Ok((self.engine.boot, routed.namespace.identity()?))
    }

    /// A resolver for this controller's projects. It answers from the view
    /// the controller last published, so it never waits for a network
    /// operation, and it shares the controller's listeners.
    pub fn dns_server(&self) -> DnsServer {
        DnsServer {
            boot: self.engine.boot,
            upstream: self.engine.config.upstream,
            sockets: self.engine.sockets.clone(),
            snapshot: self.dns(),
        }
    }

    /// Refresh the floors and service at most one DNS datagram per bound
    /// project. Kernel fencing does not depend on it.
    pub fn poll_dns(&mut self, floors: &AuthorityFloors) -> Result<usize, Error> {
        self.refresh(floors)?;
        self.dns_server().poll_using(|view, network, name, now| {
            Some(AddressGroups {
                local: view.ready(network, name, now),
                remote: Vec::new(),
            })
        })
    }
}

/// The project resolver: listeners shared with the engine and the view the
/// controller publishes. Its owner polls it on a thread of its own.
#[derive(Clone)]
pub struct DnsServer {
    boot: Uuid,
    upstream: Option<SocketAddrV4>,
    sockets: Arc<Mutex<Sockets>>,
    snapshot: DnsSnapshot,
}

impl DnsServer {
    /// The view this resolver answers from, and its fenced set.
    pub fn snapshot(&self) -> &DnsSnapshot {
        &self.snapshot
    }

    /// Serve only current endpoints selected by the trusted committed
    /// projection. None means unavailable evidence and returns SERVFAIL.
    pub fn poll_committed(
        &self,
        mut published: impl FnMut(Network, &EndpointName, Deadline) -> Option<Vec<AttachmentHandle>>,
    ) -> Result<usize, Error> {
        self.poll_project(|network, name, now| Some((published(network, name, now)?, Vec::new())))
    }

    /// The caller supplies committed addresses in replica order. A local
    /// address requires its exact live attachment in the network view.
    pub fn poll_project(
        &self,
        mut published: impl FnMut(
            Network,
            &EndpointName,
            Deadline,
        ) -> Option<(Vec<AttachmentHandle>, Vec<Ipv4Addr>)>,
    ) -> Result<usize, Error> {
        self.poll_using(|view, network, name, now| {
            let (handles, remote) = published(network, name, now)?;
            let local = view
                .committed(network, name, now, &handles)
                .unwrap_or_default();
            if local.is_empty() && remote.is_empty() {
                return None;
            }
            Some(AddressGroups { local, remote })
        })
    }

    fn poll_using(
        &self,
        mut lookup: impl FnMut(&DnsView, Network, &EndpointName, Deadline) -> Option<AddressGroups>,
    ) -> Result<usize, Error> {
        let mut sockets = self.sockets.lock().map_err(|_| Error::Engine)?;
        let Sockets {
            resolvers,
            forwarder,
        } = &mut *sockets;
        let view = self.snapshot.view();
        let now = boottime(self.boot)?;
        let mut served = 0;
        for (client, reply) in forwarder.poll(Instant::now()) {
            if view.accepts_forwarded_reply(
                client.handle,
                *client.address.ip(),
                boottime(self.boot)?,
            ) && resolvers
                .get(&client.handle.network)
                .is_some_and(|listener| listener.socket.send_to(&reply, client.address).is_ok())
            {
                served += 1;
            }
        }
        for (network, listener) in resolvers.iter_mut() {
            let project = view.project(*network, now);
            let live = |id| project.is_some_and(|project| project.endpoints.contains_key(&id));
            listener.rotation.retain(live);
            listener.queries.retain(|id, _| live(*id));
            let rotation = &mut listener.rotation;
            served += listener.tcp.poll(
                |source| {
                    view.endpoint(*network, source, now)
                        .map(|endpoint| endpoint.handle)
                },
                |handle, source, query| {
                    let clock = boottime(self.boot).ok()?;
                    let endpoint = view.endpoint(*network, source, clock)?;
                    if endpoint.handle != handle {
                        return None;
                    }
                    match crate::resolver::resolve_tcp(query, |name| {
                        Some(rotation.order(
                            handle.attachment(),
                            name,
                            lookup(&view, *network, name, clock)?,
                        ))
                    }) {
                        DnsAction::Reply(reply) => Some(reply),
                        _ => None,
                    }
                },
            );
            // Each poll drains up to one datagram per admitted endpoint.
            // A datagram over its sender's budget is dropped without
            // costing another querier its turn.
            for _ in 0..crate::MAX_ENDPOINTS {
                let mut query = [0; 513];
                let (length, source) = match listener.socket.recv_from(&mut query) {
                    Ok(value) => value,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error.into()),
                };
                let SocketAddr::V4(source) = source else {
                    continue;
                };
                let Some(client) = view.endpoint(*network, *source.ip(), now) else {
                    continue;
                };
                let client = client.handle.attachment();
                let counter = listener
                    .queries
                    .entry(client)
                    .or_insert((Instant::now(), 0));
                if counter.0.elapsed() >= Duration::from_secs(1) {
                    *counter = (Instant::now(), 0);
                }
                if counter.1 >= policy::DNS_QUERY_RATE {
                    continue;
                }
                counter.1 += 1;
                let query = &query[..length];
                match view.serve(
                    *network,
                    *source.ip(),
                    query,
                    now,
                    self.upstream.is_some(),
                    |view, network, name, clock| {
                        Some(rotation.order(client, name, lookup(view, network, name, clock)?))
                    },
                ) {
                    DnsServe::Reply(reply, deadline) => {
                        if deadline.is_none_or(|deadline| {
                            boottime(self.boot).is_ok_and(|clock| deadline.valid_at(clock))
                        }) {
                            // UDP is lossy: a reply the socket refuses is
                            // dropped and the other queriers are still served.
                            if listener.socket.send_to(&reply, source).is_ok() {
                                served += 1;
                            }
                        }
                    }
                    DnsServe::Forward(handle) => {
                        if let Some(upstream) = self.upstream {
                            let client = DnsClient {
                                handle,
                                address: source,
                            };
                            let _ = forwarder.start(upstream, query, client, Instant::now());
                        }
                    }
                    DnsServe::Drop => {}
                }
            }
        }
        Ok(served)
    }
}
