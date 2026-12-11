//! Outbound Linux-on-Apple lease supervision. No guest capability is inferred from boot.
#![cfg(unix)]
use canaveral_runner_client::{Binding, Identity, LeaseRoute, Transport};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};
mod bootstrap;
pub mod bundle;
pub mod clock;
pub mod data;
pub mod guest;
mod operations;
mod preview;
mod reconcile;
pub use reconcile::reconcile;
pub mod ownership;
mod private;
pub mod reactor;
mod transfers;
pub mod workspace;

/// Workspace v2 implementation is available; native acceptance remains separate.
/// Both inventory and assignment admission consult this single switch.
pub const WORKSPACE_V2_ADMISSION_ENABLED: bool = true;
pub type Result<T> = std::result::Result<T, &'static str>;
/// Interval between heartbeat reports while a guest runs; replies carry renewals and stop intent.
const REPORT_EVERY: Duration = Duration::from_secs(1);
/// Bounded wait for the native power cut and handle release after a fence.
const STOP_WAIT: Duration = Duration::from_secs(60);
const QUICK: Duration = Duration::from_secs(30);
/// Native MachineStore limits for headless Linux machines.
const NATIVE_CPU: std::ops::RangeInclusive<u64> = 1..=64;
const NATIVE_MEMORY_GIB: std::ops::RangeInclusive<u64> = 1..=128;
const NATIVE_DISK_GIB: std::ops::RangeInclusive<u64> = 4..=1024;
#[cfg(target_os = "macos")]
const LSOF: &str = "/usr/sbin/lsof";
#[cfg(not(target_os = "macos"))]
const LSOF: &str = "/usr/bin/lsof";
fn io<T>(r: std::io::Result<T>) -> Result<T> {
    r.map_err(|_| "local IO failed; retain state")
}
fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|_| "invalid local/protocol JSON")
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Image {
    pub id: String,
    pub revision: String,
    pub arch: String,
    pub backend: String,
    pub digest: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Installed {
    /// Exact guest-wire bundle digest (64 lowercase hex) attested to support preview HTTP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_bundle_digest: Option<String>,
    /// Operator attests this exact digest contains no reusable guest credentials.
    pub credential_free: bool,
    /// Omitted for existing EFI raw inventory, so retained journals keep their fingerprint.
    #[serde(default, skip_serializing_if = "bundle::Format::is_efi_raw")]
    pub format: bundle::Format,
    pub image: Image,
    pub path: PathBuf,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operator_deny_cidrs: Vec<String>,
    pub origin: String,
    pub identity: PathBuf,
    pub binding: Binding,
    pub state: PathBuf,
    pub helper: PathBuf,
    pub helper_sha256: String,
    pub signing_requirement: String,
    pub ca: Option<PathBuf>,
    pub inventory: Vec<Installed>,
    pub max_cpu: u64,
    pub max_memory_mi_b: u64,
    pub max_disk_gi_b: u64,
    /// Required by boot-bundle inventory: pinned per-launch bootstrap medium builder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap_builder: Option<bundle::Builder>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Resources {
    cpu: u64,
    memory_mi_b: u64,
    disk_gi_b: u64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Lease {
    state: String,
    revision: u64,
    expires_at: f64,
    controller_now: f64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Assignment {
    id: uuid::Uuid,
    claim_id: uuid::Uuid,
    lease_id: uuid::Uuid,
    member_id: uuid::Uuid,
    domain_id: uuid::Uuid,
    sequence: u64,
    closed: bool,
    image: Image,
    resources: Resources,
    capabilities: Vec<String>,
    required_capabilities: Vec<String>,
    lease: Lease,
    stop_requested: bool,
    #[serde(
        rename = "workspaceIOVersion",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    workspace_io_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<WorkspaceAdmission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    egress: Option<canaveral_guest_protocol::bundle::Egress>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WorkspaceAdmission {
    bytes: u64,
    overhead_bytes: u64,
}
/// First reason for stopping; later supervision cannot overwrite it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum StopCause {
    Controller,
    /// Explicit recovery fences execution but cannot manufacture terminal lease intent.
    Reconciliation,
    Deadline,
    Runtime,
}

/// Durable per-claim journal. Every flag is forward-only within one claim.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Journal {
    config: Value,
    claim_id: uuid::Uuid,
    assignment: Option<Assignment>,
    /// Published before workspace/prepare/run: irreversible, even when an effect's result was lost.
    launch_intent: bool,
    /// Present only for launches whose data workers retain the private flock.
    #[serde(default)]
    worker_ownership_protocol: Option<u32>,
    #[serde(default)]
    reconciliation: Option<reconcile::Request>,
    prepared: bool,
    fenced: bool,
    #[serde(default)]
    stop_cause: Option<StopCause>,
    /// Declined before launch intent: nothing was created for this assignment.
    abandoned: bool,
    boot: f64,
    boot_session_id: uuid::Uuid,
    deadline: f64,
    revision: u64,
    /// Positive in-process stop proof: helper exited, runtime lock free, no handles on the workspace.
    stopped: bool,
    terminal: bool,
    cleaning: bool,
    cleaned: bool,
    sequence: u64,
    pending: Option<Value>,
    released: bool,
    /// Send time of the claim that produced this assignment (continuous seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claimed_at: Option<f64>,
    /// Boot-bundle launch state; absent for EFI raw journals, including retained ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    direct: Option<Direct>,
    #[serde(default)]
    operations: operations::Lane,
    #[serde(default)]
    transfers: transfers::Lane,
}
/// Durable direct-boot launch tuple. The boot attempt is consumed with launch intent.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Direct {
    boot_attempt: uuid::Uuid,
    /// Lease revision written into launch.json; hello repeats it, renewals follow.
    revision: u64,
    bundle_digest: String,
    /// Admission hashes and metadata identities of kernel, initrd and rootfs.
    artifacts: Vec<bundle::Pinned>,
    medium: Option<bundle::Pinned>,
    /// Exact relay path published by the helper; removed only after positive stop.
    agent_socket: Option<String>,
    /// Guest ready observed in this process; withdrawal is sticky.
    ready: bool,
    withdrawn: bool,
    timings: Timings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_disk: Option<workspace::Disk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data_nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    operator_deny_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data_closed: Option<bool>,
}
/// Continuous-clock milestones (seconds). Fixture values are not performance evidence.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Timings {
    claimed: Option<f64>,
    admitted: Option<f64>,
    medium_built: Option<f64>,
    prepared: Option<f64>,
    vmm_started: Option<f64>,
    guest_ready: Option<f64>,
    first_command: Option<f64>,
}
/// A boot bundle with its artifacts hashed once for this admission.
type Admitted = (bundle::Bundle, Vec<bundle::Pinned>);
fn random_uuid() -> Result<uuid::Uuid> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| "randomness unavailable")?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(uuid::Uuid::from_bytes(bytes))
}
impl Journal {
    fn fresh(config: Value) -> Result<Self> {
        Ok(Self {
            config,
            claim_id: random_uuid()?,
            assignment: None,
            launch_intent: false,
            worker_ownership_protocol: None,
            reconciliation: None,
            prepared: false,
            fenced: false,
            stop_cause: None,
            abandoned: false,
            boot: 0.0,
            boot_session_id: uuid::Uuid::nil(),
            deadline: 0.0,
            revision: 0,
            stopped: false,
            terminal: false,
            cleaning: false,
            cleaned: false,
            sequence: 0,
            pending: None,
            released: false,
            claimed_at: None,
            direct: None,
            operations: operations::Lane::default(),
            transfers: transfers::Lane::default(),
        })
    }
}
pub trait Controller {
    /// Independent bounded data transport; no shared queue ahead of lease control.
    fn data_transport(&self) -> Option<Self>
    where
        Self: Sized,
    {
        None
    }
    fn request(&mut self, route: LeaseRoute, body: Value) -> Result<Value>;
}
pub struct Authenticated<'a> {
    pub identity: &'a Identity,
    pub transport: &'a Transport,
}
impl Controller for Authenticated<'_> {
    fn data_transport(&self) -> Option<Self> {
        Some(Self {
            identity: self.identity,
            transport: self.transport,
        })
    }
    fn request(&mut self, route: LeaseRoute, body: Value) -> Result<Value> {
        self.identity
            .linux_lease_request(self.transport, route, body)
            .map_err(|_| "controller reply missing/rejected; intent retained")
    }
}
fn hash_file(path: &Path) -> Result<String> {
    artifact_hash(path, false)
}
fn artifact_hash(path: &Path, raw: bool) -> Result<String> {
    let parent = private::walk(path.parent().ok_or("absolute file required")?)?;
    drop(parent);
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut f = io(std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path))?;
    let m = io(f.metadata())?;
    if !m.is_file()
        || m.nlink() != 1
        || m.mode() & 0o222 != 0
        || !(m.uid() == 0 || m.uid() == unsafe { libc::geteuid() })
    {
        return Err("installed artifact must be immutable regular file");
    }
    let mut hash = Sha256::new();
    if raw {
        let mut magic = [0; 4];
        io(f.read_exact(&mut magic))?;
        // Swift detects QCOW2 by magic, regardless of the source filename.
        if magic == *b"QFI\xfb" {
            return Err("installed image must be raw, not QCOW2");
        }
        hash.update(magic);
    }
    let mut buf = [0; 65536];
    loop {
        let n = io(f.read(&mut buf))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(format!("sha256:{:x}", hash.finalize()))
}
fn command(helper: &Path, args: &[&str], input: Option<&Value>, limit: Duration) -> Result<Value> {
    let mut child = io(ownership::command(helper)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn())?;
    if let Some(input) = input {
        io(child
            .stdin
            .take()
            .ok_or("missing stdin")?
            .write_all(input.to_string().as_bytes()))?;
    }
    drop(child.stdin.take());
    let start = clock::Clock::now();
    loop {
        if let Some(status) = io(child.try_wait())? {
            if !status.success() {
                return Err("helper rejected operation");
            }
            let mut bytes = Vec::new();
            io(child
                .stdout
                .take()
                .ok_or("missing stdout")?
                .take(65537)
                .read_to_end(&mut bytes))?;
            if bytes.len() > 65536 {
                return Err("helper output too large");
            }
            return if bytes.starts_with(b"{") {
                decode(&bytes)
            } else {
                Ok(Value::Null)
            };
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return Err("helper timeout; effect unknown");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
/// Load the operator's CA through the same pinned trust-file boundary as configuration.
pub fn read_ca(path: &Path) -> Result<Vec<u8>> {
    private::trust_file(path, false)
}
pub fn read_config(path: &Path) -> Result<Config> {
    decode(&private::trust_file(path, true)?)
}
fn host_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    }
}
/// Local artifact pins. Everything here runs before any claim is sent.
fn validate_local(c: &Config) -> Result<()> {
    egress::Policy::new(&c.operator_deny_cidrs).map_err(|_| "invalid operator deny CIDRs")?;
    if c.identity.starts_with(&c.state)
        || c.state.starts_with(&c.identity)
        || !c.identity.is_absolute()
        || !c.state.is_absolute()
        || c.max_disk_gi_b > u64::MAX / 1073741824
        || c.inventory.is_empty()
        || c.max_cpu == 0
        || c.max_memory_mi_b == 0
        || c.max_disk_gi_b == 0
        || c.signing_requirement.trim().is_empty()
        || hash_file(&c.helper)? != c.helper_sha256
    {
        return Err("invalid helper or local configuration");
    }
    if let Some(builder) = &c.bootstrap_builder {
        bundle::verify_builder(builder)?;
    }
    for item in &c.inventory {
        if !item.credential_free
            || item.image.backend != "appleVirtualization"
            || item.image.arch != host_arch()
        {
            return Err("installed image mismatch");
        }
        match item.format {
            bundle::Format::EfiRaw => {
                if item.path.extension().and_then(|s| s.to_str()) != Some("raw")
                    || artifact_hash(&item.path, true)? != item.image.digest
                {
                    return Err("installed image mismatch");
                }
            }
            bundle::Format::BootBundle => {
                if c.bootstrap_builder.is_none() {
                    return Err("boot bundle requires a pinned bootstrap builder");
                }
                // Cheap descriptor proof and canonical manifest digest; hashing is per admission.
                bundle::Bundle::open(item)?;
            }
        }
    }
    Ok(())
}
fn validate_config(c: &Config) -> Result<()> {
    validate_local(c)?;
    #[cfg(not(target_os = "macos"))]
    return Err("Apple virtualization requires macOS");
    #[cfg(target_os = "macos")]
    {
        // `=` makes codesign parse requirement text; without it, -R names a requirement file.
        if !io(Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict", "-R"])
            .arg(format!("={}", c.signing_requirement))
            .arg(&c.helper)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status())?
        .success()
        {
            return Err("helper signature requirement failed");
        }
        // The pinned file may not change between hashing and signature verification.
        if hash_file(&c.helper)? != c.helper_sha256 {
            return Err("helper changed during verification");
        }
        command(&c.helper, &["check"], None, QUICK)?;
        Ok(())
    }
}
/// Validate private runtime state and authenticate the current binding before managed readiness.
/// The callback must return before any claim, helper clock request or execution effect.
pub fn run_once_with_ready(config: Config, ready: impl FnOnce() -> Result<()>) -> Result<()> {
    let mut satellite = Satellite::open(config.clone())?;
    let ca = config.ca.as_ref().map(|path| read_ca(path)).transpose()?;
    let transport =
        Transport::new(&config.origin, ca.as_deref()).map_err(|_| "invalid HTTPS transport")?;
    let mut identity = Identity::open(&config.identity, &config.origin, &config.binding)
        .map_err(|_| "identity binding rejected")?;
    identity
        .authenticate(&transport)
        .map_err(|_| "current identity authentication failed")?;
    ready()?;
    satellite.run_once(&mut Authenticated {
        identity: &identity,
        transport: &transport,
    })
}

pub struct Satellite {
    config: Config,
    dir: private::Directory,
    state: Journal,
    data_authority: Option<reactor::Authority>,
    preview_ready: bool,
    files_ready: bool,
}
impl Satellite {
    /// Completes artifact, signature and binding-local preflight before any claim.
    pub fn open(config: Config) -> Result<Self> {
        validate_config(&config)?;
        Self::open_preflighted(config)
    }
    fn open_preflighted(config: Config) -> Result<Self> {
        let dir = private::Directory::open(&config.state)?;
        let fingerprint = serde_json::to_value(&config).map_err(|_| "invalid config")?;
        let state = if let Some(bytes) = dir.read_optional("state.json")? {
            let s: Journal = decode(&bytes)?;
            if s.config != fingerprint {
                return Err("saved binding/config differs; reconcile");
            }
            s
        } else {
            Journal::fresh(fingerprint)?
        };
        let mut s = Self {
            config,
            dir,
            state,
            data_authority: None,
            preview_ready: false,
            files_ready: false,
        };
        if !s.state.operations.completed.is_empty() {
            let assignment = s.assignment()?.id;
            for id in &s.state.operations.completed {
                s.dir.record_operation(s.state.claim_id, assignment, *id)?;
            }
            // Publish replay membership before retiring legacy inline UUIDs.
            s.state.operations.completed.clear();
        }
        s.save()?;
        Ok(s)
    }
    fn save(&self) -> Result<()> {
        self.dir.write(
            "state.json",
            "state.next",
            &serde_json::to_vec(&self.state).map_err(|_| "journal encode failed")?,
        )
    }
    fn assignment(&self) -> Result<&Assignment> {
        self.state.assignment.as_ref().ok_or("no assignment")
    }
    fn workspace(&self) -> PathBuf {
        self.config.state.join("workspace")
    }
    fn machine(&self) -> Result<PathBuf> {
        Ok(self
            .workspace()
            .join(self.assignment()?.member_id.to_string().to_uppercase()))
    }
    /// Protocol identity. A mismatch is not ours to report on, so it is held, not declined.
    fn check_identity(&self, a: &Assignment) -> Result<()> {
        if a.claim_id != self.state.claim_id
            || a.closed
            || a.sequence != 0
            || a.id.is_nil()
            || a.member_id.is_nil()
            || a.lease_id.is_nil()
            || a.domain_id.is_nil()
            || a.lease.revision == 0
            || !a.lease.expires_at.is_finite()
            || !a.lease.controller_now.is_finite()
        {
            return Err("assignment identity invalid; hold");
        }
        Ok(())
    }
    /// Pre-launch admission. Any failure has had no local effect and is declined.
    fn validate_assignment(&self, a: &Assignment) -> Result<&Installed> {
        if !WORKSPACE_V2_ADMISSION_ENABLED
            && (a.workspace_io_version.is_some() || a.workspace.is_some() || a.egress.is_some())
        {
            return Err("workspace-v2 runtime integration is not available");
        }
        let workspace =
            a.workspace_io_version.is_some() || a.workspace.is_some() || a.egress.is_some();
        if workspace
            && (a.workspace_io_version != Some(1) || a.workspace.is_none() || a.egress.is_none())
        {
            return Err("incomplete workspace admission snapshot");
        }
        let r = &a.resources;
        if r.cpu > self.config.max_cpu
            || !NATIVE_CPU.contains(&r.cpu)
            || !r.memory_mi_b.is_multiple_of(1024)
            || !NATIVE_MEMORY_GIB.contains(&(r.memory_mi_b / 1024))
            || r.memory_mi_b > self.config.max_memory_mi_b
            || !NATIVE_DISK_GIB.contains(&r.disk_gi_b)
            || r.disk_gi_b > self.config.max_disk_gi_b
            || a.lease.expires_at <= a.lease.controller_now
            || a.stop_requested
            || a.lease.state != "provisioning"
        {
            return Err("assignment not admissible; declined");
        }
        let installed = self
            .config
            .inventory
            .iter()
            .find(|i| i.image == a.image)
            .ok_or("assignment image not installed; declined")?;
        if workspace && installed.format.is_efi_raw() {
            return Err("workspace requires bundle v2");
        }
        if installed.format.is_efi_raw()
            && io(std::fs::metadata(&installed.path))?.len() > r.disk_gi_b * 1073741824
        {
            return Err("installed disk exceeds assigned storage; declined");
        }
        Ok(installed)
    }
    fn helper_clock(&self) -> Result<(uuid::Uuid, f64)> {
        let clock = command(&self.config.helper, &["lease-clock"], None, QUICK)?;
        let boot_id: uuid::Uuid = serde_json::from_value(clock["bootSessionID"].clone())
            .map_err(|_| "invalid boot identity")?;
        let continuous = clock["continuous"].as_f64().ok_or("invalid helper clock")?;
        if boot_id.is_nil()
            || !continuous.is_finite()
            || (continuous - clock::now().as_secs_f64()).abs() > 2.0
        {
            return Err("helper clock mismatch");
        }
        Ok((boot_id, continuous))
    }
    fn admit(&self) -> Result<(Installed, Option<Admitted>)> {
        let a = self.assignment()?;
        let installed = self.validate_assignment(a)?.clone();
        if self.expired() {
            return Err("assignment expired before launch; declined");
        }
        // The deadline is measured on this boot's continuous clock.
        if self.helper_clock()?.0 != self.state.boot_session_id {
            return Err("host rebooted after claim; declined");
        }
        if installed.format.is_efi_raw() {
            if hash_file(&installed.path)? != a.image.digest {
                return Err("installed image changed; declined");
            }
            return Ok((installed, None));
        }
        // Hash once per admission; record identities for fail-closed rechecks before effects.
        let b = bundle::Bundle::open(&installed)?;
        if self.config.bootstrap_builder.is_none() {
            return Err("boot bundle requires a pinned bootstrap builder");
        }
        if (b.manifest.version == 2) != (a.workspace_io_version == Some(1)) {
            return Err("workspace bundle/assignment version mismatch");
        }
        let pins = b.admit()?;
        Ok((installed, Some((b, pins))))
    }
    fn write_machine(&self, name: &str, body: Value) -> Result<()> {
        // Machine directory is created exclusively below our locked workspace by prepare.
        self.dir.check()?;
        let path = self.machine()?;
        let _ = private::walk(&path)?;
        let temp = path.join(format!("{name}.next"));
        // Only an unpublished candidate from an interrupted write can exist here.
        let _ = std::fs::remove_file(&temp);
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = io(std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp))?;
        io(f.write_all(body.to_string().as_bytes()))?;
        io(f.sync_all())?;
        io(std::fs::rename(temp, path.join(name)))?;
        io(io(File::open(path))?.sync_all())
    }
    fn authorize(&self) -> Result<()> {
        let a = self.assignment()?;
        self.write_machine("lease-authorization.json",json!({"version":1,"machineID":a.member_id,
            "leaseID":a.lease_id,"revision":self.state.revision,"boot":self.state.boot,
            "bootSessionID":self.state.boot_session_id,"deadline":self.state.deadline,"fenced":self.state.fenced}))
    }
    /// Sticky. Signals the native helper only while a prepared machine may still execute.
    fn fence(&mut self) -> Result<()> {
        self.fence_for(StopCause::Runtime)
    }
    fn error_cause(&self, child: &mut Child, session: Option<&guest::Session>) -> StopCause {
        if self.state.terminal {
            StopCause::Controller
        } else if matches!(child.try_wait(), Ok(Some(_))) {
            StopCause::Runtime
        } else if self.deadline_reached(session) {
            StopCause::Deadline
        } else {
            StopCause::Runtime
        }
    }
    fn supervision_cause(
        &self,
        exited: bool,
        session: Option<&guest::Session>,
    ) -> Option<StopCause> {
        if exited {
            Some(StopCause::Runtime)
        } else if self.deadline_reached(session) {
            Some(StopCause::Deadline)
        } else {
            None
        }
    }
    fn deadline_reached(&self, session: Option<&guest::Session>) -> bool {
        let now = clock::now().as_secs_f64();
        self.expired()
            || (self.state.direct.is_some()
                && now >= self.state.deadline - guest::MARGIN_MS as f64 / 1000.0)
            || session.is_some_and(|s| s.authority_expired(now))
    }
    fn fence_for(&mut self, cause: StopCause) -> Result<()> {
        if let Some(authority) = &self.data_authority {
            authority.revoke();
        }
        // Old fenced journals have no recorded cause: retain their runtime classification.
        if self.state.stop_cause.is_none() {
            self.state.stop_cause = Some(if self.state.fenced {
                StopCause::Runtime
            } else {
                cause
            });
        }
        self.state.fenced = true;
        if self.state.prepared && !self.state.stopped && !self.state.cleaning {
            self.authorize()?;
            self.write_machine(
                "power-off.request",
                json!({"id":self.assignment()?.member_id,"boot":self.state.boot}),
            )?;
        }
        // Fencing only removes authority. Publish it before journal persistence
        // so a stalled journal cannot postpone the helper or data fence.
        self.save()
    }
    fn expired(&self) -> bool {
        clock::now().as_secs_f64() >= self.state.deadline
    }
    fn receipt(&self) -> Result<Value> {
        let a = self.assignment()?;
        let s = &self.state;
        let failure = if s.abandoned {
            Some("provisioning")
        } else if s.fenced {
            match s.stop_cause.unwrap_or(StopCause::Runtime) {
                StopCause::Controller | StopCause::Reconciliation => None,
                StopCause::Deadline => Some("deadline"),
                StopCause::Runtime => Some("runtime"),
            }
        } else {
            None
        };
        let direct = s.direct.as_ref();
        // Ready only after the guest's bound probes and exact ready echo, never after restart.
        let guest_ready =
            direct.is_some_and(|d| d.ready && !d.withdrawn) && !s.fenced && !s.stopped;
        let runtime = if s.stopped {
            "stopped"
        } else if guest_ready {
            "running"
        } else if direct.is_some_and(|d| !d.withdrawn) && !s.fenced {
            "starting"
        } else {
            "unknown"
        };
        let command = guest_ready && a.capabilities.iter().any(|c| c == "command");
        let cleanup = if s.cleaned {
            "complete"
        } else if s.terminal && s.stopped {
            "running"
        } else if s.terminal && s.fenced {
            "blocked"
        } else {
            "pending"
        };
        let mut report = json!({"assignmentId":a.id,"sequence":s.sequence+1,"receipt":{
            "leaseId":a.lease_id,"memberId":a.member_id,"backend":a.image.backend,"imageDigest":a.image.digest,
            "observedRevision":s.revision,"runtimeState":runtime,
            // EFI boot never implies readiness; PTY and files have no guest transport yet.
            "ready":{"command":command,"pty":false,"files":guest_ready && self.files_ready && a.capabilities.iter().any(|c| c == "files")},
            "failure":failure,"executionStopped":s.stopped,"storageRemoved":s.cleaned,
            "credentialsErased":s.cleaned,"cleanup":cleanup}});
        if a.workspace_io_version == Some(1) {
            if command && self.preview_ready {
                report["receipt"]["ready"]["preview"] = json!(true);
            }
            report["receipt"]["workspaceRemoved"] = json!(
                s.stopped
                    && (s.abandoned
                        || direct
                            .and_then(|d| d.workspace_disk.as_ref())
                            .is_some_and(|d| d.removed))
            );
            // Launched v2 assignments retain their reservation unless all data
            // sockets, workers and relay descriptors were positively closed.
            report["receipt"]["dataPlaneClosed"] = json!(
                (s.abandoned && s.cleaned)
                    || self
                        .state
                        .direct
                        .as_ref()
                        .is_some_and(|d| s.stopped && d.data_closed == Some(true))
            );
        }
        Ok(report)
    }
    /// Sends the persisted pending report, or persists then sends the current one.
    fn report(&mut self, controller: &mut impl Controller) -> Result<()> {
        if self.state.pending.is_none() {
            self.state.pending = Some(self.receipt()?);
            self.save()?;
        }
        let start = clock::now().as_secs_f64();
        let reply = controller.request(
            LeaseRoute::Report,
            self.state.pending.clone().ok_or("missing report")?,
        )?;
        self.accept_report(reply, start)
    }
    fn accept_runtime_report(
        &mut self,
        reply: Value,
        start: f64,
        last: &mut Option<clock::Clock>,
    ) -> Result<()> {
        let current = self.receipt()?;
        let stale = self
            .state
            .pending
            .as_ref()
            .is_some_and(|p| p["receipt"]["ready"] != current["receipt"]["ready"]);
        self.accept_report(reply, start)?;
        if stale {
            *last = None;
        }
        Ok(())
    }
    fn accept_report(&mut self, reply: Value, start: f64) -> Result<()> {
        if reply["assignmentId"] != json!(self.assignment()?.id)
            || reply["sequence"] != json!(self.state.sequence + 1)
        {
            return Err("report acknowledgment identity mismatch");
        }
        let lease: Lease =
            serde_json::from_value(reply["lease"].clone()).map_err(|_| "invalid report lease")?;
        if !lease.expires_at.is_finite() || !lease.controller_now.is_finite() {
            return Err("invalid lease clock");
        }
        // Expiry is evaluated before renewal, including network latency and sleep.
        let controller_stop = reply["stopRequested"] == true
            || !matches!(lease.state.as_str(), "provisioning" | "ready");
        let mut fence = self.state.fenced
            || self.expired()
            || reply["stopRequested"] == true
            || !matches!(lease.state.as_str(), "provisioning" | "ready");
        let mut renewed = false;
        if !fence && lease.revision > self.state.revision {
            self.state.deadline = start + (lease.expires_at - lease.controller_now).max(0.0);
            self.state.revision = lease.revision;
            fence = self.expired();
            renewed = !fence;
        }
        if matches!(lease.state.as_str(), "released" | "expired" | "failed") {
            self.state.terminal = true;
        }
        self.state.sequence += 1;
        self.state.pending = None;
        self.state.released = reply["released"] == true && self.state.cleaned;
        // Fence cause and acknowledgment are committed together before native effects.
        if fence {
            self.fence_for(if controller_stop {
                StopCause::Controller
            } else {
                StopCause::Deadline
            })?;
        } else {
            self.save()?;
            if renewed && self.state.prepared && !self.state.stopped {
                self.authorize()?;
            }
        }
        Ok(())
    }
    /// Replays any pending report, then reports the current durable state.
    fn sync(&mut self, controller: &mut impl Controller) -> Result<()> {
        if self.state.pending.is_some() {
            self.report(controller)?;
            if self.state.released {
                return Ok(());
            }
        }
        self.report(controller)
    }
    /// Positive stop evidence only. Missing tools, errors or any handle mean unproven.
    fn prove_stopped(&self, child: Option<&mut Child>) -> Result<bool> {
        if let Some(child) = child {
            if io(child.try_wait())?.is_none() {
                return Ok(false);
            }
        }
        let machine = self.machine()?;
        if std::fs::symlink_metadata(&machine).is_ok()
            && command(
                &self.config.helper,
                &["inspect", machine.to_str().ok_or("invalid path")?],
                None,
                QUICK,
            )?["locked"]
                != false
        {
            return Ok(false);
        }
        // lsof covers the whole owned workspace: disks, EFI, partial preparation and credentials.
        let output = io(Command::new(LSOF)
            .args(["-nP", "-F", "p", "+D"])
            .arg(self.workspace())
            .output())?;
        Ok(output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty())
    }
    fn wait_stopped(&mut self, mut child: Option<&mut Child>) -> Result<bool> {
        let wait = clock::Clock::now();
        while wait.elapsed() < STOP_WAIT {
            if self.prove_stopped(child.as_deref_mut())? {
                self.state.stopped = true;
                self.save()?;
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(false)
    }
    /// After positive stop (or decline): terminal acknowledgment, deletion, then release.
    fn finish(&mut self, controller: &mut impl Controller) -> Result<()> {
        if !self.state.cleaned {
            self.sync(controller)?;
            if !self.state.terminal {
                return Err("awaiting terminal lease acknowledgment; reservation held");
            }
            let resumed = self.state.cleaning;
            self.state.cleaning = true;
            self.save()?;
            if let Some(path) = self
                .state
                .direct
                .as_ref()
                .and_then(|d| d.agent_socket.clone())
            {
                // Positive stop is proven; only the exact published relay path is removed.
                guest::remove_published(&path)?;
            }
            if let Some(mut disk) = self
                .state
                .direct
                .as_ref()
                .and_then(|d| d.workspace_disk.clone())
            {
                if !disk.removed {
                    if !self.state.stopped {
                        return Err("workspace removal requires positive stop proof");
                    }
                    workspace::remove(&self.workspace(), &mut disk, |disk| {
                        self.state
                            .direct
                            .as_mut()
                            .ok_or("no direct launch")?
                            .workspace_disk = Some(disk.clone());
                        self.save()
                    })?;
                }
            }
            self.dir.cleanup_workspace(resumed)?;
            self.state.cleaned = true;
            self.save()?;
        }
        self.sync(controller)?;
        if self.state.released {
            Ok(())
        } else {
            Err("cleanup report awaiting release acknowledgment")
        }
    }
    fn decline(&mut self, controller: &mut impl Controller, reason: &'static str) -> Result<()> {
        // Only an assignment with no launch intent and no workspace can be declined.
        if self.state.launch_intent || !self.dir.absent("workspace")? {
            return Err("unreconciled workspace; hold");
        }
        self.state.abandoned = true;
        self.state.fenced = true;
        self.state.stopped = true;
        self.state.cleaning = true;
        self.state.cleaned = true;
        self.save()?;
        self.finish(controller)?;
        Err(reason)
    }
    fn guest_binding(&self, revision: u64) -> Result<canaveral_guest_protocol::Binding> {
        let a = self.assignment()?;
        let d = self.state.direct.as_ref().ok_or("no direct launch")?;
        Ok(canaveral_guest_protocol::Binding {
            lease_id: a.lease_id,
            member_id: a.member_id,
            revision,
            boot_attempt: d.boot_attempt,
            bundle_digest: d.bundle_digest.clone(),
        })
    }
    /// Builds the fresh launch medium, rechecks admitted identities, returns the prepare request.
    fn direct_request(&mut self, a: &Assignment, b: &bundle::Bundle) -> Result<Value> {
        let builder = self
            .config
            .bootstrap_builder
            .clone()
            .ok_or("boot bundle requires a pinned bootstrap builder")?;
        if b.manifest.version == 2 {
            return self.workspace_request(a, b, &builder);
        }
        // Guest tmpfs: a quarter of reserved memory, within the agent's 16MiB..1GiB bounds.
        let workspace_bytes =
            (a.resources.memory_mi_b * 1048576 / 4).clamp(16 * 1048576, 1073741824);
        let launch = canaveral_guest_protocol::bundle::Launch {
            binding: self.guest_binding(self.state.revision)?,
            workspace_bytes,
            manifest: b.manifest.clone(),
        };
        let medium = bootstrap::build(&builder, &self.workspace().join("bootstrap"), &launch)?;
        let d = self.state.direct.as_mut().ok_or("no direct launch")?;
        d.medium = Some(medium.clone());
        d.timings.medium_built = Some(clock::now().as_secs_f64());
        let d = d.clone();
        self.save()?;
        for pin in &d.artifacts {
            bundle::recheck(pin)?;
        }
        let role = |r: &str| {
            d.artifacts
                .iter()
                .find(|p| p.role == r)
                .map(bundle::Pinned::swift)
                .ok_or("missing admitted artifact")
        };
        Ok(json!({
            "id":a.member_id,"leaseID":a.lease_id,"name":"leased-linux","os":"linux","mode":"headless",
            "cpu":a.resources.cpu,"memoryMiB":a.resources.memory_mi_b,"diskGiB":a.resources.disk_gi_b,
            "directory":self.workspace(),
            "directBoot":{
                "version":1,"revision":self.state.revision,
                "kernel":role("kernel")?,"initrd":role("initrd")?,"rootfs":role("rootfs")?,
                "launchMedium":medium.swift(),"launchFilesystemUUID":d.boot_attempt,
                "bundleDigest":d.bundle_digest,"commandLine":b.manifest.command_line,
                "leaseID":a.lease_id,"memberID":a.member_id,
                "bootSessionID":self.state.boot_session_id,"bootAttempt":d.boot_attempt,
                "workspaceBytes":workspace_bytes
            }
        }))
    }
    /// Build a fresh, owned v2 workspace launch after immutable admission checks.
    fn workspace_request(
        &mut self,
        a: &Assignment,
        b: &bundle::Bundle,
        builder: &bundle::Builder,
    ) -> Result<Value> {
        let admitted = a.workspace.as_ref().ok_or("missing workspace admission")?;
        let egress = a.egress.clone().ok_or("missing egress admission")?;
        let expected = a
            .resources
            .disk_gi_b
            .checked_mul(1073741824)
            .and_then(|n| n.checked_sub(67108864))
            .ok_or("invalid workspace reservation")?
            / 4096
            * 4096;
        if a.workspace_io_version != Some(1)
            || admitted.overhead_bytes != 67108864
            || admitted.bytes != expected
            || egress.policy != "public-https-v1"
        {
            return Err("workspace admission mismatch");
        }
        let d = self.state.direct.as_ref().ok_or("no direct launch")?;
        if d.workspace_disk.is_some() || d.data_nonce.is_some() {
            return Err("workspace launch attempt consumed");
        }
        let launch_serial = d.boot_attempt.simple().to_string()[..20].to_owned();
        let serial = random_uuid()?.simple().to_string()[..20].to_owned();
        let mut disk = workspace::Disk::intent(serial, admitted.bytes, &launch_serial)?;
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce).map_err(|_| "randomness unavailable")?;
        let nonce: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
        self.state
            .direct
            .as_mut()
            .ok_or("no direct launch")?
            .data_nonce = Some(nonce.clone());
        let digest = format!(
            "{:x}",
            sha2::Sha256::digest(
                serde_json::to_vec(&self.config.operator_deny_cidrs)
                    .map_err(|_| "invalid deny list")?
            )
        );
        self.state
            .direct
            .as_mut()
            .ok_or("no direct launch")?
            .operator_deny_digest = Some(digest);
        self.save()?;
        workspace::create(&self.workspace(), &mut disk, |disk| {
            self.state
                .direct
                .as_mut()
                .ok_or("no direct launch")?
                .workspace_disk = Some(disk.clone());
            self.save()
        })?;
        let launch = canaveral_guest_protocol::bundle::WorkspaceLaunch {
            version: 2,
            binding: self.guest_binding(self.state.revision)?,
            manifest: b.manifest.clone(),
            workspace: canaveral_guest_protocol::bundle::Workspace {
                serial: disk.serial.clone(),
                bytes: disk.bytes,
                overhead_bytes: admitted.overhead_bytes,
            },
            egress,
            data: canaveral_guest_protocol::bundle::DataLaunch { port: 1025, nonce },
        };
        let medium =
            bootstrap::build_workspace(builder, &self.workspace().join("bootstrap"), &launch)?;
        let d = self.state.direct.as_mut().ok_or("no direct launch")?;
        d.medium = Some(medium.clone());
        d.timings.medium_built = Some(clock::now().as_secs_f64());
        let d = d.clone();
        self.save()?;
        for pin in &d.artifacts {
            bundle::recheck(pin)?;
        }
        workspace::verify(&self.workspace(), &disk)?;
        let role = |r: &str| {
            d.artifacts
                .iter()
                .find(|p| p.role == r)
                .map(bundle::Pinned::swift)
                .ok_or("missing admitted artifact")
        };
        Ok(json!({
            "id":a.member_id,"leaseID":a.lease_id,"name":"leased-linux","os":"linux","mode":"headless",
            "cpu":a.resources.cpu,"memoryMiB":a.resources.memory_mi_b,"diskGiB":a.resources.disk_gi_b,
            "directory":self.workspace(),
            "directBoot":{
                "version":2,"revision":self.state.revision,
                "kernel":role("kernel")?,"initrd":role("initrd")?,"rootfs":role("rootfs")?,
                "launchMedium":medium.swift(),"launchFilesystemUUID":d.boot_attempt,
                "bundleDigest":d.bundle_digest,"commandLine":b.manifest.command_line,
                "leaseID":a.lease_id,"memberID":a.member_id,
                "bootSessionID":self.state.boot_session_id,"bootAttempt":d.boot_attempt,
                "workspace":{"path":self.workspace().join("workspace.raw"),"serial":disk.serial,"bytes":disk.bytes}
            }
        }))
    }
    fn withdraw(&mut self) -> Result<()> {
        if let Some(d) = self.state.direct.as_mut() {
            d.ready = false;
            d.withdrawn = true;
        }
        self.save()
    }
    /// One nonblocking guest step: started record, verified connect, hello, ready, liveness.
    fn guest_step(
        &mut self,
        session: &mut Option<guest::Session>,
        data: &mut data::Lane,
        last: &mut Option<clock::Clock>,
    ) -> Result<()> {
        let now = clock::now().as_secs_f64();
        data.configure(
            self.assignment()?
                .egress
                .as_ref()
                .is_some_and(|e| e.enabled),
            self.config.operator_deny_cidrs.clone(),
            Duration::from_secs_f64(self.state.deadline.max(0.0)),
        );
        if session.is_none() {
            let d = self.state.direct.as_ref().ok_or("no direct launch")?;
            if d.agent_socket.is_some() || d.withdrawn {
                return Err("guest session cannot be reopened");
            }
            let a = self.assignment()?;
            let expected = guest::Expected {
                lease_id: a.lease_id,
                member_id: a.member_id,
                boot_session_id: self.state.boot_session_id,
                boot_attempt: d.boot_attempt,
                boot: self.state.boot,
            };
            let path = if d.data_nonce.is_some() {
                guest::read_started_with_data(&self.machine()?, &expected, now)?
            } else {
                guest::read_started(&self.machine()?, &expected, now)?
            };
            let Some(path) = path else {
                return Ok(());
            };
            let d = self.state.direct.as_mut().ok_or("no direct launch")?;
            d.agent_socket = Some(path.clone());
            d.timings.vmm_started = Some(now);
            self.save()?;
            let launch_revision = self.state.direct.as_ref().map_or(0, |d| d.revision);
            *session = Some(guest::Session::open(
                &path,
                self.guest_binding(launch_revision)?,
                self.state.deadline,
                now,
            )?);
            if let Some(nonce) = self
                .state
                .direct
                .as_ref()
                .and_then(|d| d.data_nonce.clone())
            {
                data.start(&path, self.guest_binding(launch_revision)?, nonce);
                self.data_authority = data.authority();
            }
        }
        let s = session.as_mut().ok_or("no guest session")?;
        s.pump(now)?;
        // Data errors are permanently local to data, including initial mismatch.
        // Keep control pumping for renewal/expiry even if readiness never arrives.
        data.pump();
        let files_ready = data.files_ready();
        if self.files_ready != files_ready {
            self.files_ready = files_ready;
            *last = None;
        }
        let d = self.state.direct.as_ref().ok_or("no direct launch")?;
        if !d.ready && s.ready(now) && data.commands_ready(d.data_nonce.is_some()) {
            let d = self.state.direct.as_mut().ok_or("no direct launch")?;
            d.ready = true;
            d.timings.guest_ready = Some(now);
            self.save()?;
            *last = None; // Report readiness promptly.
        }
        let d = self.state.direct.as_ref().ok_or("no direct launch")?;
        if d.ready && !s.ready(now) {
            return Err("guest readiness lapsed");
        }
        Ok(())
    }
    fn transfer_report_retry(&mut self, controller: &mut impl Controller) -> Result<()> {
        if self
            .state
            .transfers
            .current
            .as_ref()
            .is_some_and(|s| s.receipt.is_some() && !s.acknowledged)
        {
            let body = self.state.transfers.report(self.operation_binding()?)?;
            let reply = controller.request(LeaseRoute::TransferReport, body)?;
            self.state.transfers.acknowledge(reply)?;
            self.save()?;
        }
        Ok(())
    }
    fn transfer_cancel(
        &mut self,
        data: &data::Lane,
        reason: canaveral_guest_protocol::data::CancelReason,
    ) -> Result<()> {
        if let Some(step) = self
            .state
            .transfers
            .current
            .as_mut()
            .filter(|s| (s.handed_off || s.guest_open()) && !s.cancel_sent)
        {
            if data
                .send_transfer(canaveral_guest_protocol::data::Frame::TransferCancel {
                    version: 1,
                    id: step.work.id,
                    reason,
                })
                .is_ok()
            {
                step.cancel_sent = true;
                self.save()?;
            }
        }
        Ok(())
    }
    fn transfer_events(&mut self, data: &data::Lane) -> Result<()> {
        while let Some(frame) = data.receipt() {
            self.state.transfers.event(frame)?;
            self.save()?; // Receipt is durable before any report.
        }
        // A controller terminal does not prove closure of an opened guest transfer.
        // The durable blocked flag keeps retrying until cancellation is queued.
        if self.state.transfers.current.as_ref().is_some_and(|s| {
            s.guest_open()
                && (self.state.transfers.blocked
                    || matches!(
                        s.receipt,
                        Some(canaveral_guest_protocol::data::Receipt::Unknown { .. })
                    ))
        }) {
            self.transfer_cancel(data, canaveral_guest_protocol::data::CancelReason::Deadline)?;
        }
        if self
            .state
            .transfers
            .current
            .as_ref()
            .is_none_or(|s| s.receipt.is_some())
        {
            return Ok(());
        }
        if !data.files_ready() {
            self.state.transfers.loss("data_channel_lost");
        } else if self
            .state
            .transfers
            .current
            .as_ref()
            .is_some_and(|s| s.receipt.is_none() && clock::now().as_secs_f64() >= s.deadline - 2.0)
        {
            self.transfer_cancel(data, canaveral_guest_protocol::data::CancelReason::Deadline)?;
            self.state.transfers.loss("deadline");
        } else {
            return Ok(());
        }
        self.save()
    }
    fn accept_transfer_poll(&mut self, reply: Value, sent: f64, data: &data::Lane) -> Result<()> {
        self.accept_transfer_poll_with_clock(reply, sent, data, || clock::now().as_secs_f64())
    }
    fn accept_transfer_poll_with_clock(
        &mut self,
        reply: Value,
        sent: f64,
        data: &data::Lane,
        mut now: impl FnMut() -> f64,
    ) -> Result<()> {
        let poll: transfers::Poll =
            serde_json::from_value(reply).map_err(|_| "invalid transfer poll")?;
        let lease = &poll.lease;
        if !lease.controller_now.is_finite()
            || !lease.expires_at.is_finite()
            || lease.revision == 0
            || lease.revision > canaveral_guest_protocol::MAX_SAFE
        {
            return Err("invalid transfer lease");
        }
        if matches!(lease.state.as_str(), "released" | "expired" | "failed") {
            self.state.terminal = true;
            self.fence_for(StopCause::Controller)?;
        } else if poll.stop_requested {
            self.fence_for(StopCause::Runtime)?;
        }
        let revoked = poll.cancel_requested
            || !matches!(lease.state.as_str(), "ready" | "provisioning")
            || lease.expires_at <= lease.controller_now
            || self.expired();
        if let Some(work) = &poll.transfer {
            let a = self.assignment()?;
            let d = self.state.direct.as_ref().ok_or("no transfer boot")?;
            if work.lease_id != a.lease_id
                || work.member_id != a.member_id
                || work.assignment_id != a.id
                || work.boot_attempt != d.boot_attempt
                || work.bundle_digest != d.bundle_digest
            {
                return Err("transfer owner mismatch");
            }
        }
        let frame = if let Some(work) = poll.transfer {
            self.state.transfers.receive(
                work,
                sent,
                lease.controller_now,
                now(),
                self.state.deadline,
            )?
        } else {
            None
        };
        self.save()?; // Work is durable before any guest bytes.
        if revoked {
            self.transfer_cancel(
                data,
                canaveral_guest_protocol::data::CancelReason::AuthorizationLost,
            )?;
            self.state.transfers.loss("authorization_lost");
        } else if !data.files_ready() {
            self.state.transfers.loss("data_channel_lost");
        } else if let Some(mut frame) = frame {
            self.state
                .transfers
                .current
                .as_mut()
                .ok_or("missing transfer")?
                .handed_off = true;
            self.save()?; // Uncertain crash after this point is never executable again.
            let step = self
                .state
                .transfers
                .current
                .as_ref()
                .ok_or("missing transfer")?;
            let now = now();
            let remaining = guest::remaining_ms(step.deadline, now)
                .ok()
                .filter(|_| sent + step.work.start_before - lease.controller_now > now);
            let Some(remaining) = remaining else {
                self.state
                    .transfers
                    .current
                    .as_mut()
                    .ok_or("missing transfer")?
                    .handed_off = false;
                self.state.transfers.loss("deadline");
                self.transfer_cancel(data, canaveral_guest_protocol::data::CancelReason::Deadline)?;
                return self.save();
            };
            if let canaveral_guest_protocol::data::Frame::TransferRequest { remaining_ms, .. } =
                &mut frame
            {
                *remaining_ms = remaining;
            }
            if data.send_transfer(frame).is_err() {
                self.state
                    .transfers
                    .current
                    .as_mut()
                    .ok_or("missing transfer")?
                    .handed_off = false;
                self.state.transfers.loss("data_channel_lost");
            }
        }
        self.transfer_events(data)?;
        self.save()
    }
    fn operation_binding(&self) -> Result<Value> {
        let d = self
            .state
            .direct
            .as_ref()
            .ok_or("operations require direct boot")?;
        Ok(
            json!({"binding":self.config.binding,"assignmentId":self.assignment()?.id,
            "bootAttempt":d.boot_attempt,"bundleDigest":d.bundle_digest}),
        )
    }
    fn operation_report(&self) -> Result<Value> {
        let mut body = self.operation_binding()?;
        let op = self
            .state
            .operations
            .current
            .as_ref()
            .ok_or("missing operation")?;
        body["operationId"] = json!(op.command.id);
        body["receipt"] = op.receipt.clone().ok_or("missing operation receipt")?;
        Ok(body)
    }
    fn retry_operation_report(&mut self, controller: &mut impl Controller) -> Result<()> {
        if self
            .state
            .operations
            .current
            .as_ref()
            .is_some_and(|op| op.receipt.is_some() && !op.acknowledged)
        {
            let reply =
                controller.request(LeaseRoute::OperationReport, self.operation_report()?)?;
            self.acknowledge_operation(reply)?;
        }
        Ok(())
    }
    fn acknowledge_operation(&mut self, reply: Value) -> Result<()> {
        self.state.operations.validate_acknowledgment(&reply)?;
        let id = self
            .state
            .operations
            .current
            .as_ref()
            .ok_or("missing operation")?
            .command
            .id;
        self.dir
            .record_operation(self.state.claim_id, self.assignment()?.id, id)?;
        self.state.operations.acknowledge(reply)?;
        self.save()
    }
    fn operation_events(&mut self, session: &mut guest::Session) -> Result<()> {
        while let Some(event) = session.next_event() {
            let op = self
                .state
                .operations
                .current
                .as_mut()
                .ok_or("unsolicited guest event")?;
            op.event(event, session)?;
            self.save()?;
        }
        if let Some(op) = self.state.operations.current.as_mut() {
            if op.receipt.is_none()
                && !op.cancel_sent
                && clock::now().as_secs_f64() >= op.deadline - 2.0
            {
                if let Some(id) = op.guest_id {
                    session.cancel(id)?;
                }
                op.cancel_sent = true;
            }
            if op.receipt.is_none() && clock::now().as_secs_f64() >= op.deadline {
                if let Some(id) = op.guest_id {
                    session.cancel(id)?;
                }
                op.unknown();
                self.save()?;
                return Err("operation termination uncertain");
            }
            if op.receipt.as_ref().is_some_and(|r| r["state"] == "unknown") {
                return Err("operation termination uncertain");
            }
        }
        Ok(())
    }
    fn accept_poll(
        &mut self,
        reply: Value,
        start: f64,
        session: Option<&mut guest::Session>,
    ) -> Result<()> {
        let poll: operations::Poll =
            serde_json::from_value(reply).map_err(|_| "invalid operation poll")?;
        let lease = &poll.lease;
        if lease.expires_at.is_finite()
            && lease.controller_now.is_finite()
            && lease.revision >= self.state.revision
            && lease.revision > 0
            && lease.revision <= canaveral_guest_protocol::MAX_SAFE
            && matches!(lease.state.as_str(), "released" | "expired" | "failed")
        {
            self.state.terminal = true;
            self.fence_for(StopCause::Controller)?;
            return Ok(());
        }
        if !lease.expires_at.is_finite()
            || !lease.controller_now.is_finite()
            || lease.revision < self.state.revision
            || lease.revision == 0
            || lease.revision > canaveral_guest_protocol::MAX_SAFE
            || lease.expires_at <= lease.controller_now
            || self.expired()
            || !matches!(lease.state.as_str(), "ready" | "provisioning")
        {
            return Err("operation authorization ended");
        }
        if lease.revision > self.state.revision {
            self.state.deadline = start + (lease.expires_at - lease.controller_now).max(0.0);
            self.state.revision = lease.revision;
            self.save()?;
            self.authorize()?;
        }
        if poll.stop_requested {
            // The lease is active, so a failure-bearing stop must end it before cleanup.
            self.fence_for(StopCause::Runtime)?;
            return Ok(());
        }
        let Some(c) = poll.command else {
            return Ok(());
        };
        let a = self.assignment()?;
        let d = self.state.direct.as_ref().ok_or("no direct boot")?;
        if c.id.is_nil()
            || c.lease_id != a.lease_id
            || c.member_id != a.member_id
            || c.assignment_id != a.id
            || c.boot_attempt != d.boot_attempt
            || c.bundle_digest != d.bundle_digest
            || !c.start_before.is_finite()
            || c.validate_timing(a.workspace_io_version == Some(1))
                .is_err()
            || !d.ready
            || d.withdrawn
            || a.image.backend != "appleVirtualization"
            || !a.capabilities.iter().any(|c| c == "command")
        {
            return Err("operation launch binding mismatch");
        }
        if poll.cancel_requested {
            if let Some(op) = self.state.operations.current.as_mut() {
                if op.command.id != c.id {
                    return Err("operation cancellation binding mismatch");
                }
                if !op.cancel_sent {
                    if let Some(id) = op.guest_id.filter(|_| op.receipt.is_none()) {
                        session.ok_or("missing guest session")?.cancel(id)?;
                    }
                    op.cancel_sent = true;
                    self.save()?;
                }
            }
            return Ok(());
        }
        if let Some(op) = self
            .state
            .operations
            .current
            .as_ref()
            .filter(|o| o.command.id == c.id)
        {
            if op.command.arguments != c.arguments
                || op.command.start_before != c.start_before
                || op.command.timeout_ms != c.timeout_ms
                || op.command.execution_deadline_at != c.execution_deadline_at
            {
                return Err("operation replay changed immutable request");
            }
            return Ok(());
        }
        if self
            .dir
            .operation_completed(self.state.claim_id, a.id, c.id)?
        {
            return Err("completed operation cannot execute again");
        }
        if c.state != "queued" {
            return Err("unexpected terminal operation handoff");
        }
        let now = clock::now().as_secs_f64();
        let remaining_start = c.start_before - lease.controller_now - (now - start);
        if remaining_start <= 0.0 {
            return Err("operation start expired");
        }
        let workspace = a.workspace_io_version == Some(1);
        let env = if workspace {
            operations::environment(a.egress.as_ref().is_some_and(|e| e.enabled))
        } else {
            std::collections::BTreeMap::new()
        };
        let timeout = c.timeout(
            workspace,
            start,
            lease.controller_now,
            self.state.deadline,
            now,
        )?;
        let receipt_deadline = if workspace {
            (start
                + c.execution_deadline_at
                    .ok_or("missing execution deadline")?
                - lease.controller_now
                + 5.0)
                .min(self.state.deadline)
        } else {
            now + timeout as f64 / 1000.0 + 2.0
        };
        self.state.operations.receive(c, receipt_deadline)?;
        self.save()?; // Durable dispatch intent precedes any exec/credit effect.
        if timeout == 0 {
            self.state
                .operations
                .current
                .as_mut()
                .ok_or("missing operation")?
                .timed_out_before_exec();
            return self.save();
        }
        let session = session.ok_or("missing guest session")?;
        if session.revision() < self.state.revision {
            session.renew(
                self.guest_binding(self.state.revision)?,
                self.state.deadline,
                now,
            )?;
            session.pump(now)?;
        }
        let argv = self
            .state
            .operations
            .current
            .as_ref()
            .ok_or("missing operation")?
            .command
            .arguments
            .argv
            .clone();
        let (timeout, dispatch_now) = if workspace {
            let dispatch_now = clock::now().as_secs_f64();
            let command = &self
                .state
                .operations
                .current
                .as_ref()
                .ok_or("missing operation")?
                .command;
            if command.start_before - lease.controller_now - (dispatch_now - start) <= 0.0 {
                return Err("operation start expired before dispatch");
            }
            (
                command.timeout(
                    true,
                    start,
                    lease.controller_now,
                    self.state.deadline,
                    dispatch_now,
                )?,
                dispatch_now,
            )
        } else {
            (timeout, now)
        };
        if timeout == 0 {
            self.state
                .operations
                .current
                .as_mut()
                .ok_or("missing operation")?
                .timed_out_before_exec();
            return self.save();
        }
        let id = session.exec(argv, "/workspace".into(), env, timeout, dispatch_now)?;
        self.state
            .operations
            .current
            .as_mut()
            .ok_or("missing operation")?
            .guest_id = Some(id);
        self.save()?;
        session.start_output_credit()?;
        if let Some(d) = self.state.direct.as_mut() {
            d.timings.first_command = Some(now);
        }
        self.save()
    }
    /// Select the next request for the runtime loop, preserving report priority.
    fn runtime_request_tick(
        &mut self,
        last: &mut Option<clock::Clock>,
        polled: &mut Option<clock::Clock>,
        guest_ready: bool,
    ) -> Result<Option<(LeaseRoute, Value)>> {
        let request =
            if self.state.pending.is_some() || last.is_none_or(|t| t.elapsed() >= REPORT_EVERY) {
                if self.state.pending.is_none() {
                    self.state.pending = Some(self.receipt()?);
                    self.save()?;
                }
                *last = Some(clock::Clock::now());
                Some((
                    LeaseRoute::Report,
                    self.state.pending.clone().ok_or("missing report")?,
                ))
            } else if self
                .state
                .operations
                .current
                .as_ref()
                .is_some_and(|o| o.receipt.is_some() && !o.acknowledged)
            {
                Some((LeaseRoute::OperationReport, self.operation_report()?))
            } else if guest_ready
                && self
                    .assignment()?
                    .capabilities
                    .iter()
                    .any(|c| c == "command")
                && polled.is_none_or(|t| t.elapsed() >= Duration::from_millis(200))
            {
                let poll_id = self.state.operations.poll_id()?;
                self.save()?;
                let mut body = self.operation_binding()?;
                body["pollId"] = json!(poll_id);
                *polled = Some(clock::Clock::now());
                Some((LeaseRoute::OperationPoll, body))
            } else {
                None
            };
        Ok(request)
    }

    /// One durable claim per journal. Restart never repeats prepare/run after launch intent.
    pub fn run_once(&mut self, controller: &mut (impl Controller + Send)) -> Result<()> {
        ownership::with_guard(Some(self.dir.worker_guard()), || self.run_owned(controller))
    }
    fn run_owned(&mut self, controller: &mut (impl Controller + Send)) -> Result<()> {
        if !self.state.released {
            if let Some(request) = self.state.reconciliation.clone() {
                return self.reconcile(controller, request).map(|_| ());
            }
        }
        if self.state.released {
            self.seal_reconciliation()?;
            // Cleanup acknowledgment cannot retire a command receipt that has not
            // itself been acknowledged. Keep the old binding until exact replay succeeds.
            self.transfer_report_retry(controller)?;
            self.retry_operation_report(controller)?;
            // The closed assignment's workspace is deleted; a new claim starts a new journal.
            self.state = Journal::fresh(self.state.config.clone())?;
            self.save()?;
        }
        if self.state.assignment.is_none() {
            let (boot_id, _) = self.helper_clock()?;
            // A replayed claim returns the controller's current clock, so the latest send time
            // is a conservative base. A lost reply keeps the same claimId for exact replay.
            let start = clock::now().as_secs_f64();
            let response =
                controller.request(LeaseRoute::Claim, json!({"claimId":self.state.claim_id}))?;
            if response["assignment"].is_null() {
                return Ok(());
            }
            let a: Assignment = serde_json::from_value(response["assignment"].clone())
                .map_err(|_| "invalid claim reply")?;
            self.check_identity(&a)?;
            self.state.deadline = start + (a.lease.expires_at - a.lease.controller_now).max(0.0);
            self.state.revision = a.lease.revision;
            self.state.boot_session_id = boot_id;
            self.state.claimed_at = Some(start);
            self.state.assignment = Some(a);
            self.save()?;
        }
        if self.state.cleaned {
            self.state.transfers.recover();
            self.save()?;
            let _ = self.transfer_report_retry(controller);
            // Resource cleanup may progress independently, but its journal retains
            // any command receipt until the next invocation can acknowledge it.
            let _ = self.retry_operation_report(controller);
            return self.finish(controller);
        }
        if self.state.launch_intent || self.state.fenced {
            self.state.transfers.recover();
            self.save()?;
            if let Some(op) = self.state.operations.current.as_mut() {
                op.unknown();
            }
            self.save()?;
            self.fence()?;
            let _ = self.transfer_report_retry(controller);
            let _ = self.retry_operation_report(controller);
            if self.state.stopped {
                return self.finish(controller);
            }
            // Replaying an old pending receipt cannot authorize a recovered launch.
            let _ = self.sync(controller);
            return Err(
                "recovered intent: no relaunch; stop/cleanup proof requires reconciliation",
            );
        }
        let (installed, direct) = match self.admit() {
            Ok(admitted) => admitted,
            Err(reason) => return self.decline(controller, reason),
        };
        let a = self.assignment()?.clone();
        // Even prepare is never retried after an interrupted effect.
        self.state.launch_intent = true;
        self.state.worker_ownership_protocol = Some(1);
        self.state.boot = clock::now().as_secs_f64();
        if let Some((b, pins)) = &direct {
            // A fresh boot attempt is consumed together with launch intent.
            self.state.direct = Some(Direct {
                boot_attempt: random_uuid()?,
                revision: self.state.revision,
                bundle_digest: b.digest.clone(),
                artifacts: pins.clone(),
                medium: None,
                agent_socket: None,
                workspace_disk: None,
                data_nonce: None,
                operator_deny_digest: None,
                data_closed: None,
                ready: false,
                withdrawn: false,
                timings: Timings {
                    claimed: self.state.claimed_at,
                    admitted: Some(self.state.boot),
                    ..Timings::default()
                },
            });
        }
        self.save()?;
        self.dir.workspace()?;
        let remaining = Duration::from_secs_f64(
            (self.state.deadline - clock::now().as_secs_f64()).clamp(0.0, 1800.0),
        );
        let request = match &direct {
            None => Ok(json!({
                "id":a.member_id,"leaseID":a.lease_id,"name":"leased-linux","os":"linux","mode":"headless",
                "cpu":a.resources.cpu,"memoryMiB":a.resources.memory_mi_b,"diskGiB":a.resources.disk_gi_b,
                "image":installed.path,"directory":self.workspace()
            })),
            Some((b, _)) => self.direct_request(&a, b),
        };
        let prepared =
            request.and_then(|r| command(&self.config.helper, &["prepare"], Some(&r), remaining));
        if prepared.is_ok() {
            self.state.prepared = true;
            if let Some(d) = self.state.direct.as_mut() {
                d.timings.prepared = Some(clock::now().as_secs_f64());
            }
            self.save()?;
            self.write_machine("runner-launch.json", json!({"attemptedAt":self.state.boot}))?;
        }
        if prepared.is_err() || self.expired() {
            // The prepare process has exited (or was killed and reaped); no run was started.
            // No data reactor or worker has been constructed on this branch.
            if let Some(d) = self.state.direct.as_mut() {
                d.data_closed = Some(true);
            }
            self.fence_for(if self.expired() {
                StopCause::Deadline
            } else {
                StopCause::Runtime
            })?;
            if self.wait_stopped(None)? {
                self.finish(controller)?;
            }
            return Err("prepare failed or lease expired before run; fenced");
        }
        self.authorize()?;
        let mut child = io(ownership::command(&self.config.helper)
            .arg("run")
            .arg(self.machine()?)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn())?;
        let mut preview_controller = controller.data_transport();
        let mut transfer_controller = controller.data_transport();
        let mut joined_data_closed = false;
        let stopped = std::thread::scope(|scope| -> Result<bool> {
            let transfer_worker = transfer_controller
                .as_mut()
                .map(|c| operations::Worker::spawn(scope, c));
            let preview_worker = preview_controller
                .as_mut()
                .map(|c| operations::Worker::spawn(scope, c));
            let mut previews = preview::Loop::default();
            let mut transfer_inflight = false;
            let mut transfer_polled: Option<clock::Clock> = None;
            let worker = operations::Worker::spawn(scope, controller);
            let mut inflight = false;
            let mut last: Option<clock::Clock> = None;
            let mut polled: Option<clock::Clock> = None;
            let mut session: Option<guest::Session> = None;
            let mut data = data::Lane::owned(
                self.dir.worker_guard(),
                installed.preview_bundle_digest.clone(),
            );
            let supervised = (|| -> Result<()> {
                while !self.state.fenced {
                    // Observe process loss before the deadline margin can mask it.
                    if let Some(cause) =
                        self.supervision_cause(io(child.try_wait())?.is_some(), session.as_ref())
                    {
                        self.fence_for(cause)?;
                        break;
                    }
                    if self.state.direct.is_some()
                        && self.guest_step(&mut session, &mut data, &mut last).is_err()
                    {
                        self.withdraw()?;
                        self.fence_for(self.error_cause(&mut child, session.as_ref()))?;
                        break;
                    }
                    if let Some(s) = session.as_mut() {
                        if self.operation_events(s).is_err() {
                            self.withdraw()?;
                            self.fence_for(self.error_cause(&mut child, session.as_ref()))?;
                            break;
                        }
                    }
                    if let Some(w) = &transfer_worker {
                        self.transfer_events(&data)?;
                        if transfer_inflight {
                            if let Ok((route, sent, reply)) = w.recv.try_recv() {
                                transfer_inflight = false;
                                if let Ok(reply) = reply {
                                    let accepted = match route {
                                        LeaseRoute::TransferPoll => {
                                            self.accept_transfer_poll(reply, sent, &data)
                                        }
                                        LeaseRoute::TransferReport => self
                                            .state
                                            .transfers
                                            .acknowledge(reply)
                                            .and_then(|_| self.save()),
                                        _ => Err("unexpected transfer response"),
                                    };
                                    if accepted.is_err() {
                                        self.transfer_cancel(
                                            &data,
                                            canaveral_guest_protocol::data::CancelReason::Stop,
                                        )?;
                                        self.state.transfers.loss("transport_unknown");
                                        self.state.transfers.blocked = true;
                                        self.save()?;
                                    }
                                }
                            }
                        }
                        if !transfer_inflight
                            && self.state.pending.is_none()
                            && last.is_some()
                            && transfer_polled
                                .is_none_or(|t| t.elapsed() >= Duration::from_millis(200))
                        {
                            let request = if self
                                .state
                                .transfers
                                .current
                                .as_ref()
                                .is_some_and(|s| s.receipt.is_some() && !s.acknowledged)
                            {
                                Some((
                                    LeaseRoute::TransferReport,
                                    self.state.transfers.report(self.operation_binding()?)?,
                                ))
                            } else if self.files_ready
                                && !self.state.transfers.blocked
                                && self.assignment()?.capabilities.iter().any(|c| c == "files")
                            {
                                let poll_id = self.state.transfers.poll_id()?;
                                self.save()?;
                                let mut owner = self.operation_binding()?;
                                owner["pollId"] = json!(poll_id);
                                Some((LeaseRoute::TransferPoll, owner))
                            } else {
                                None
                            };
                            if let Some(request) = request {
                                w.send
                                    .try_send(request)
                                    .map_err(|_| "transfer worker stopped")?;
                                transfer_inflight = true;
                                transfer_polled = Some(clock::Clock::now());
                            }
                        }
                    }
                    if inflight {
                        if let Ok((route, start, reply)) = worker.recv.try_recv() {
                            inflight = false;
                            if let Ok(reply) = reply {
                                let accepted = match route {
                                    LeaseRoute::Report => {
                                        self.accept_runtime_report(reply, start, &mut last)
                                    }
                                    LeaseRoute::OperationPoll => {
                                        self.accept_poll(reply, start, session.as_mut())
                                    }
                                    LeaseRoute::OperationReport => {
                                        self.acknowledge_operation(reply)
                                    }
                                    _ => Err("unexpected controller response"),
                                };
                                if accepted.is_err() {
                                    self.withdraw()?;
                                    self.fence_for(self.error_cause(&mut child, session.as_ref()))?;
                                    break;
                                }
                            }
                        }
                    }
                    if let Some(s) = session.as_mut() {
                        if !self.state.fenced
                            && self.state.revision > s.revision()
                            && s.renew(
                                self.guest_binding(self.state.revision)?,
                                self.state.deadline,
                                clock::now().as_secs_f64(),
                            )
                            .is_err()
                        {
                            self.withdraw()?;
                            self.fence_for(self.error_cause(&mut child, session.as_ref()))?;
                            break;
                        }
                    }
                    let preview_ready = preview_worker.is_some()
                        && self.assignment()?.workspace_io_version == Some(1)
                        && self.state.direct.as_ref().is_some_and(|d| {
                            d.ready && !d.withdrawn && data.preview_ready(&d.bundle_digest)
                        })
                        && !self.state.fenced;
                    if self.preview_ready != preview_ready {
                        self.preview_ready = preview_ready;
                        last = None;
                    }
                    if let Some(w) = &preview_worker {
                        previews.tick(self, session.as_ref(), &data, w)?;
                    }
                    if !inflight && !self.state.fenced {
                        let request = self.runtime_request_tick(
                            &mut last,
                            &mut polled,
                            session
                                .as_ref()
                                .is_some_and(|s| s.ready(clock::now().as_secs_f64())),
                        )?;
                        if let Some(request) = request {
                            worker
                                .send
                                .send(request)
                                .map_err(|_| "controller worker stopped")?;
                            inflight = true;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(if session.is_some() {
                        20
                    } else {
                        100
                    }));
                }
                Ok(())
            })();
            // Revoke data authority and request native fencing before cancellation or journal work.
            let fenced = self.fence_for(self.error_cause(&mut child, session.as_ref()));
            if let Some(op) = self.state.operations.current.as_mut() {
                if op.receipt.is_none() {
                    if let (Some(s), Some(id)) = (session.as_mut(), op.guest_id) {
                        let _ = s.cancel(id);
                        let _ = s.pump(clock::now().as_secs_f64());
                    }
                    op.unknown();
                }
            }
            let cancelled =
                self.transfer_cancel(&data, canaveral_guest_protocol::data::CancelReason::Stop);
            self.state.transfers.loss("authorization_lost");
            let saved = self.save();
            // Fence and prove stop before joining a bounded but potentially stalled HTTP call.
            let closed = data.shutdown();
            if let Some(d) = self.state.direct.as_mut() {
                d.data_closed = Some(false);
                joined_data_closed = closed.complete();
            }
            self.save()?;
            drop(data);
            drop(session);
            drop(worker);
            drop(transfer_worker);
            fenced?;
            let stopped = self.wait_stopped(Some(&mut child))?;
            saved?;
            cancelled?;
            supervised?;
            Ok(stopped)
        });
        if let Some(d) = self.state.direct.as_mut() {
            d.data_closed = Some(joined_data_closed);
        }
        self.save()?;
        let stopped = stopped?;
        let _ = self.transfer_report_retry(controller);
        let _ = self.retry_operation_report(controller);
        if stopped {
            return self.finish(controller);
        }
        Err("stop unproven; reservation held")
    }
}

/// Readonly terminal-journal evidence under the ordinary satellite lock. No helper or VM commands.
pub fn update_status(config: &Config) -> Result<bool> {
    let _identity = Identity::open(&config.identity, &config.origin, &config.binding)
        .map_err(|_| "identity binding rejected")?;
    with_update_status_lock(&config.state, || {
        for name in ["workspace", "state.next"] {
            if !update_path_absent(&config.state.join(name))? {
                return Ok(false);
            }
        }
        let path = config.state.join("state.json");
        if update_path_absent(&path)? {
            for entry in
                std::fs::read_dir(&config.state).map_err(|_| "state inventory unavailable")?
            {
                if entry
                    .map_err(|_| "state inventory unavailable")?
                    .file_name()
                    != "lock"
                {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        let state: Journal = decode(&private::trust_file(&path, true)?)?;
        if state.config != serde_json::to_value(config).map_err(|_| "invalid config")?
            || state.pending.is_some()
            || state
                .operations
                .current
                .as_ref()
                .is_some_and(|op| !op.acknowledged)
        {
            return Ok(false);
        }
        if state.assignment.is_none() {
            return Ok(!state.launch_intent
                && !state.prepared
                && !state.cleaning
                && !state.cleaned);
        }
        // cleaned follows positive native runtime-lock/handle proof and owned workspace removal;
        // released is set only by the exact controller acknowledgment of that complete receipt.
        Ok(state.stopped && state.terminal && state.cleaned && state.released)
    })
}

/// The status probe's exclusive lock, released on drop.
struct ProbeLock(std::fs::File);
impl Drop for ProbeLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // A concurrent spawn holds a copy of this description until it execs.
        // Release the lock before the descriptor closes.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Inspect under the same existing exclusive lock as ordinary execution; never create or repair state.
fn with_update_status_lock(
    path: &std::path::Path,
    inspect: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    use std::os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    };
    let dir = private::walk(path)?;
    let dm = dir.metadata().map_err(|_| "update state unavailable")?;
    if dm.uid() != unsafe { libc::geteuid() } || dm.mode() & 0o7777 != 0o700 {
        return Err("private update state required");
    }
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path.join("lock"))
        .map_err(|_| "existing runtime lock required")?;
    let lm = lock.metadata().map_err(|_| "update lock unavailable")?;
    if !lm.is_file() || lm.nlink() != 1 || lm.uid() != dm.uid() || lm.mode() & 0o7777 != 0o600 {
        return Err("private runtime lock required");
    }
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Ok(false);
    }
    let _held = ProbeLock(lock);
    let check = || -> Result<()> {
        let current = private::walk(path)?
            .metadata()
            .map_err(|_| "update directory changed")?;
        let current_lock =
            std::fs::symlink_metadata(path.join("lock")).map_err(|_| "update lock changed")?;
        if (current.dev(), current.ino()) != (dm.dev(), dm.ino())
            || (current_lock.dev(), current_lock.ino()) != (lm.dev(), lm.ino())
        {
            return Err("update state ownership changed");
        }
        Ok(())
    };
    check()?;
    let result = inspect()?;
    check()?;
    Ok(result)
}
fn update_path_absent(path: &std::path::Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(_) => Err("update path unavailable"),
    }
}

#[cfg(test)]
mod tests {
    mod operations;
    mod reconcile;
    mod transfers;
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    #[test]
    fn dropping_the_status_probe_lock_releases_an_inherited_description() {
        use std::os::fd::AsRawFd;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lock");
        let open = || {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .unwrap()
        };
        let lock = |file: &std::fs::File| unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0
        };
        let file = open();
        assert!(lock(&file));
        let probe = ProbeLock(file);
        // Like a spawn before exec, a duplicate keeps the same open file
        // description alive after the probe's descriptor is closed.
        let inherited = probe.0.try_clone().unwrap();
        drop(probe);
        assert!(lock(&open()));
        drop(inherited);
    }
    /// Detached workers and a concurrent fork may still hold the original lock
    /// after the previous Satellite is dropped. Retry only that exclusion error.
    fn reopen_after_workers(config: Config) -> Satellite {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            match Satellite::open_preflighted(config.clone()) {
                Ok(satellite) => return satellite,
                Err("executor already owned") if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("fixture reopen failed: {error}"),
            }
        }
    }
    fn assert_eventually_idle(config: &Config) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            match update_status(config) {
                Ok(true) => return,
                Ok(false) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                result => panic!("fixture did not become idle: {result:?}"),
            }
        }
    }
    fn boot_id() -> uuid::Uuid {
        uuid::Uuid::from_u128(123)
    }
    fn install_helper(c: &mut Config, script: &str) {
        std::fs::set_permissions(&c.helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&c.helper, script).unwrap();
        std::fs::set_permissions(&c.helper, std::fs::Permissions::from_mode(0o500)).unwrap();
        c.helper_sha256 = hash_file(&c.helper).unwrap();
    }
    fn clock_json() -> Value {
        json!({"continuous":clock::now().as_secs_f64(),"bootSessionID":boot_id(),"version":1})
    }
    fn machine_of(c: &Config) -> PathBuf {
        c.state
            .join("workspace")
            .join(uuid::Uuid::from_u128(12).to_string().to_uppercase())
    }
    fn fixture_with(helper_script: impl Fn(&Path) -> String) -> (tempfile::TempDir, Config) {
        let tmp =
            tempfile::tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let root = tmp.path();
        let helper = root.join("helper");
        std::fs::write(&helper, "").unwrap();
        let image = root.join("linux.raw");
        std::fs::write(&image, b"fixture installed disk").unwrap();
        std::fs::set_permissions(&image, std::fs::Permissions::from_mode(0o400)).unwrap();
        let mut c = Config {
            operator_deny_cidrs: Vec::new(),
            origin: "https://localhost".into(),
            identity: root.join("identity"),
            binding: Binding {
                controller_id: uuid::Uuid::from_u128(1),
                runner_id: uuid::Uuid::from_u128(2),
                generation: 1,
                incarnation_id: uuid::Uuid::from_u128(3),
            },
            state: root.join("state"),
            helper_sha256: String::new(),
            helper,
            signing_requirement: "anchor apple generic".into(),
            ca: None,
            inventory: vec![Installed {
                preview_bundle_digest: None,
                credential_free: true,
                format: bundle::Format::EfiRaw,
                image: Image {
                    id: "linux".into(),
                    revision: "1".into(),
                    arch: host_arch().into(),
                    backend: "appleVirtualization".into(),
                    digest: hash_file(&image).unwrap(),
                },
                path: image,
            }],
            max_cpu: 2,
            max_memory_mi_b: 2048,
            max_disk_gi_b: 4,
            bootstrap_builder: None,
        };
        let script = helper_script(&machine_of(&c));
        install_helper(&mut c, &script);
        (tmp, c)
    }
    /// The fixture returns a fixed clock sample taken when this script is built.
    fn fixture_helper_script() -> String {
        format!(
            "#!/bin/sh\ncase \"$1\" in\nlease-clock) printf '%s' '{}' ;;\ninspect) printf '%s' '{{\"locked\":false}}' ;;\n*) exit 1 ;;\nesac\n",
            clock_json()
        )
    }
    fn fixture() -> (tempfile::TempDir, Config) {
        fixture_with(|_| fixture_helper_script())
    }
    #[test]
    fn update_status_requires_private_lock_and_exact_terminal_cleanup_without_native_commands() {
        let (_tmp, c) = fixture();
        let approval = canaveral_runner_client::Approval {
            id: uuid::Uuid::from_u128(19),
            controller_id: c.binding.controller_id,
            runner_id: c.binding.runner_id,
            generation: c.binding.generation,
            incarnation_id: c.binding.incarnation_id,
            expires_at: 3600.0,
            enrollment_token: "a".repeat(43),
        };
        drop(Identity::prepare(&c.identity, &c.origin, approval).unwrap());
        assert!(update_status(&c).is_err()); // A status probe never initializes missing runtime state.
        let mut satellite = reopen_after_workers(c.clone());
        assert_eq!(update_status(&c), Ok(false));
        drop(satellite);
        assert_eventually_idle(&c);
        satellite = reopen_after_workers(c.clone());
        satellite.state.assignment = Some(assignment(&c, satellite.state.claim_id));
        satellite.save().unwrap();
        drop(satellite);
        assert_eq!(update_status(&c), Ok(false));
        satellite = reopen_after_workers(c.clone());
        satellite.state.stopped = true;
        satellite.state.terminal = true;
        satellite.state.cleaned = true;
        satellite.state.released = true;
        satellite.save().unwrap();
        drop(satellite);
        assert_eventually_idle(&c);
        std::fs::create_dir(c.state.join("workspace")).unwrap();
        assert_eq!(update_status(&c), Ok(false));
    }
    fn assignment(c: &Config, claim: uuid::Uuid) -> Assignment {
        decode(json!({"id":uuid::Uuid::from_u128(10),"claimId":claim,"leaseId":uuid::Uuid::from_u128(11),
            "memberId":uuid::Uuid::from_u128(12),"domainId":uuid::Uuid::from_u128(13),"sequence":0,"closed":false,
            "image":c.inventory[0].image,"resources":{"cpu":1,"memoryMiB":1024,"diskGiB":4},
            "capabilities":["command","files"],"requiredCapabilities":["command"],
            "lease":{"state":"provisioning","revision":1,"expiresAt":101.0,"controllerNow":100.0},
            "stopRequested":false}).to_string().as_bytes()).unwrap()
    }
    #[test]
    fn workspace_assignment_uses_controller_acronym_spelling() {
        let (_tmp, c) = fixture();
        let mut wire = serde_json::to_value(assignment(&c, uuid::Uuid::from_u128(42))).unwrap();
        wire["workspaceIOVersion"] = json!(1);
        wire["workspace"] = json!({"bytes": 16777216, "overheadBytes": 1048576});
        wire["egress"] = json!({"enabled": true, "policy": "public-https-v1"});
        let parsed: Assignment = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(parsed.workspace_io_version, Some(1));
        assert_eq!(serde_json::to_value(parsed).unwrap(), wire);
        wire["workspaceIoVersion"] = wire["workspaceIOVersion"].take();
        wire.as_object_mut().unwrap().remove("workspaceIOVersion");
        assert!(serde_json::from_value::<Assignment>(wire).is_err());
    }
    /// Mirrors the controller's receipt rules that matter to the satellite.
    struct Wire {
        a: Assignment,
        requests: Vec<(&'static str, Value)>,
        lose: bool,
        cancel: bool,
        delay: Duration,
        claim_null: bool,
        /// Consumer release once a ready receipt arrives.
        stop_on_ready: bool,
    }
    impl Controller for Wire {
        fn request(&mut self, route: LeaseRoute, body: Value) -> Result<Value> {
            let name = match route {
                LeaseRoute::Claim => "claim",
                LeaseRoute::Report => "report",
                LeaseRoute::Assignments => "assignments",
                LeaseRoute::PreviewPoll => "previewPoll",
                LeaseRoute::PreviewReport => "previewReport",
                LeaseRoute::TransferPoll => "transferPoll",
                LeaseRoute::TransferReport => "transferReport",
                LeaseRoute::OperationPoll => "operationPoll",
                LeaseRoute::OperationReport => "operationReport",
            };
            self.requests.push((name, body.clone()));
            std::thread::sleep(self.delay);
            if self.lose {
                return Err("lost reply");
            }
            match route {
                LeaseRoute::Claim if self.claim_null => Ok(json!({"assignment":null})),
                LeaseRoute::Claim => Ok(json!({"assignment":self.a})),
                LeaseRoute::Report => {
                    let r = &body["receipt"];
                    if self.stop_on_ready && r["ready"]["command"] == true {
                        assert_eq!(r["runtimeState"], "running");
                        self.cancel = true;
                    }
                    // No cleanup evidence while active; a failure ends the lease.
                    let ends = self.cancel || !r["failure"].is_null();
                    if !ends {
                        assert_eq!(r["cleanup"], "pending");
                        assert_eq!(r["storageRemoved"], false);
                    }
                    if r["runtimeState"] == "stopped" {
                        assert!(self.cancel || !r["failure"].is_null());
                    }
                    let complete = r["cleanup"] == "complete";
                    if complete {
                        assert!(r["executionStopped"] == true && r["credentialsErased"] == true);
                    }
                    Ok(json!({"assignmentId":self.a.id,"sequence":body["sequence"],
                    "lease":{"state":if ends {"failed"} else {"provisioning"},"revision":2,
                        "expiresAt":200.0,"controllerNow":100.0},
                    "stopRequested":ends,"released":complete}))
                }
                _ => Err("unexpected route"),
            }
        }
    }
    fn wire(a: Assignment) -> Wire {
        Wire {
            a,
            requests: vec![],
            lose: false,
            cancel: false,
            delay: Duration::ZERO,
            claim_null: false,
            stop_on_ready: false,
        }
    }
    #[cfg(target_os = "macos")]
    mod direct;
    #[test]
    fn claim_reply_loss_replays_across_restart_and_never_changes_identity() {
        let (_tmp, c) = fixture();
        let mut s = reopen_after_workers(c.clone());
        let mut w = wire(assignment(&c, s.state.claim_id));
        w.lose = true;
        assert!(s.run_once(&mut w).is_err());
        let first = w.requests[0].clone();
        drop(s);
        let mut s = reopen_after_workers(c.clone());
        assert!(s.run_once(&mut w).is_err());
        assert_eq!(first, w.requests[1]);
        drop(s);
        let mut changed = c.clone();
        changed.binding.generation += 1;
        assert!(Satellite::open_preflighted(changed).is_err());
        let mut changed = c;
        changed.inventory[0].image.digest = "sha256:wrong".into();
        assert!(Satellite::open_preflighted(changed).is_err());
    }
    #[test]
    fn idle_claim_does_not_age_a_later_assignment() {
        let (_tmp, c) = fixture();
        let mut s = reopen_after_workers(c.clone());
        let mut a = assignment(&c, s.state.claim_id);
        a.resources.cpu = 3; // declined after recording, so no launch is attempted
        let mut w = wire(a);
        w.claim_null = true;
        s.run_once(&mut w).unwrap();
        std::thread::sleep(Duration::from_millis(1200));
        w.claim_null = false;
        let before = clock::now().as_secs_f64();
        assert!(s.run_once(&mut w).is_err());
        assert!(s.state.assignment.is_some() && !s.state.launch_intent);
        assert!(
            s.state.deadline >= before + 0.99,
            "idle time aged the deadline"
        );
        assert_eq!(w.requests[0], w.requests[1]);
    }
    fn seeded(c: &Config) -> Satellite {
        let mut s = reopen_after_workers(c.clone());
        s.state.assignment = Some(assignment(c, s.state.claim_id));
        s.state.revision = 1;
        s.state.boot_session_id = boot_id();
        s.state.deadline = clock::now().as_secs_f64() + 100.0;
        s.save().unwrap();
        s
    }
    #[test]
    fn fence_revokes_live_authority_even_when_journal_save_fails() {
        let (_tmp, c) = fixture();
        let mut s = seeded(&c);
        let authority = reactor::Authority::new(clock::now() + Duration::from_secs(100));
        s.data_authority = Some(authority.clone());
        assert!(authority.permits());
        // A directory at the journal staging path makes persistence fail.
        std::fs::create_dir(c.state.join("state.next")).unwrap();
        assert!(s.fence_for(StopCause::Runtime).is_err());
        assert!(!authority.permits());
    }
    #[test]
    fn native_fence_is_published_before_a_failed_journal_write() {
        let (_tmp, c) = fixture();
        let mut s = seeded(&c);
        s.dir.workspace().unwrap();
        let machine = s.machine().unwrap();
        std::fs::create_dir(&machine).unwrap();
        std::fs::set_permissions(&machine, std::fs::Permissions::from_mode(0o700)).unwrap();
        s.state.prepared = true;
        std::fs::create_dir(c.state.join("state.next")).unwrap();
        assert!(s.fence_for(StopCause::Runtime).is_err());
        let native: Value = serde_json::from_slice(
            &std::fs::read(machine.join("lease-authorization.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(native["fenced"], true);
        assert!(machine.join("power-off.request").exists());
    }
    #[test]
    fn late_errors_recheck_deadline_but_observed_process_exit_wins() {
        let (_tmp, c) = fixture();
        let mut s = seeded(&c);
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        assert!(matches!(
            s.error_cause(&mut child, None),
            StopCause::Runtime
        ));
        // Move authority end between the loop check and guest/reply processing.
        let (mut guest, _peer) =
            guest::tests::session_pair_with_deadline(clock::now().as_secs_f64() + 5.0);
        assert!(!s.deadline_reached(Some(&guest)));
        clock::advance(Duration::from_secs(6));
        assert!(guest.pump(clock::now().as_secs_f64()).is_err());
        assert!(!s.expired());
        assert!(matches!(
            s.error_cause(&mut child, Some(&guest)),
            StopCause::Deadline
        ));
        clock::advance(Duration::from_secs(101));
        assert!(s.accept_report(json!({}), 0.0).is_err());
        assert!(s.accept_poll(json!({}), 0.0, None).is_err());
        assert!(matches!(
            s.supervision_cause(true, None),
            Some(StopCause::Runtime)
        ));
        assert!(matches!(
            s.supervision_cause(false, None),
            Some(StopCause::Deadline)
        ));
        s.fence_for(s.error_cause(&mut child, None)).unwrap();
        clock::advance(Duration::ZERO);
        assert_eq!(s.receipt().unwrap()["receipt"]["failure"], "deadline");
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(matches!(
            s.error_cause(&mut child, Some(&guest)),
            StopCause::Runtime
        ));
    }
    #[test]
    fn terminal_poll_ok_and_report_prefer_controller_after_deadline() {
        for poll in [false, true] {
            let (_tmp, c) = fixture();
            let mut s = seeded(&c);
            s.state.deadline = clock::now().as_secs_f64() - 1.0;
            if poll {
                s.accept_poll(
                    json!({"command":null,"cancelRequested":false,
                    "lease":{"state":"released","revision":2,"expiresAt":1.0,"controllerNow":2.0}}),
                    0.0,
                    None,
                )
                .unwrap();
            } else {
                let mut w = wire(s.assignment().unwrap().clone());
                w.cancel = true;
                s.report(&mut w).unwrap();
            }
            assert!(s.state.fenced && s.state.terminal);
            assert_eq!(s.receipt().unwrap()["receipt"]["failure"], Value::Null);
        }
    }
    #[test]
    fn legacy_fenced_journal_replays_as_runtime() {
        let (_tmp, c) = fixture();
        let s = seeded(&c);
        let config = serde_json::to_value(&c).unwrap();
        let assignment = serde_json::to_value(s.state.assignment.as_ref().unwrap()).unwrap();
        drop(s);
        // Real pre-15f557e native expiry journal; local paths/bindings are redacted.
        let mut document: Value =
            serde_json::from_str(include_str!("../tests/fixtures/pre-cause-fenced.json")).unwrap();
        assert!(document.get("stopCause").is_none());
        document["config"] = config;
        document["assignment"] = assignment;
        std::fs::write(
            c.state.join("state.json"),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
        let s = reopen_after_workers(c);
        assert!(s.state.fenced);
        assert_eq!(s.receipt().unwrap()["receipt"]["failure"], "runtime");
    }
    #[test]
    fn stop_cause_is_honest_sticky_and_survives_restart() {
        for (cause, expected) in [
            (StopCause::Controller, Value::Null),
            (StopCause::Deadline, json!("deadline")),
            (StopCause::Runtime, json!("runtime")),
        ] {
            let (_tmp, c) = fixture();
            let mut s = seeded(&c);
            s.fence_for(cause).unwrap();
            s.fence().unwrap(); // Later supervision cannot overwrite the first cause.
            assert_eq!(s.receipt().unwrap()["receipt"]["failure"], expected);
            drop(s);
            let mut s = reopen_after_workers(c);
            s.fence().unwrap();
            assert_eq!(s.receipt().unwrap()["receipt"]["failure"], expected);
        }
    }
    #[test]
    fn terminal_controller_reply_fences_without_runtime_failure() {
        let (_tmp, c) = fixture();
        let mut s = seeded(&c);
        let mut w = wire(s.assignment().unwrap().clone());
        w.cancel = true;
        s.report(&mut w).unwrap();
        assert!(s.state.terminal && s.state.fenced);
        assert_eq!(s.receipt().unwrap()["receipt"]["failure"], Value::Null);
    }
    #[test]
    fn pending_report_replayed_exactly_after_loss_and_restart() {
        let (_tmp, c) = fixture();
        let mut s = seeded(&c);
        let mut w = wire(s.assignment().unwrap().clone());
        w.lose = true;
        assert!(s.report(&mut w).is_err());
        let original = w.requests[0].clone();
        drop(s);
        let mut s = reopen_after_workers(c);
        w.lose = false;
        w.cancel = true;
        s.report(&mut w).unwrap();
        assert_eq!(original, w.requests[1]);
        assert_eq!(s.state.sequence, 1);
        assert!(s.state.fenced);
        assert!(s.state.terminal);
    }
    #[test]
    fn expired_deadline_wins_a_newer_revision_and_network_latency() {
        let (_tmp, c) = fixture();
        let mut s = seeded(&c);
        let mut w = wire(s.assignment().unwrap().clone());
        s.state.deadline = clock::now().as_secs_f64() + 0.01;
        w.delay = Duration::from_millis(20);
        s.report(&mut w).unwrap();
        assert!(s.state.fenced);
        assert_eq!(s.state.revision, 1);
        assert_eq!(s.receipt().unwrap()["receipt"]["failure"], "deadline");
        s.state.deadline = clock::now().as_secs_f64() + 100.0;
        s.report(&mut w).unwrap();
        assert!(s.state.fenced);
    }
    #[test]
    fn uncertain_launch_never_prepares_or_runs_and_preserves_unrelated_directory() {
        let (tmp, c) = fixture();
        let mut s = seeded(&c);
        let unrelated = tmp.path().join("unrelated");
        std::fs::create_dir(&unrelated).unwrap();
        std::fs::write(unrelated.join("keep"), b"untouched").unwrap();
        s.state.launch_intent = true;
        s.save().unwrap();
        drop(s);
        let mut s = reopen_after_workers(c);
        let mut w = wire(s.assignment().unwrap().clone());
        assert!(s.run_once(&mut w).is_err());
        assert!(s.state.fenced && !s.state.stopped && !s.state.cleaned);
        assert!(!s.config.state.join("workspace").exists());
        assert_eq!(std::fs::read(unrelated.join("keep")).unwrap(), b"untouched");
        // The recovered report keeps runtime unknown and claims no cleanup evidence.
        for (_, r) in &w.requests {
            assert_eq!(r["receipt"]["runtimeState"], "unknown");
            assert_eq!(r["receipt"]["executionStopped"], false);
            assert_ne!(r["receipt"]["cleanup"], "complete");
        }
        assert!(s.run_once(&mut w).is_err());
        assert!(!s.state.released);
    }
    #[test]
    fn resources_images_and_local_artifacts_fail_closed() {
        let (_tmp, c) = fixture();
        let s = reopen_after_workers(c.clone());
        let mut a = assignment(&c, s.state.claim_id);
        a.resources.cpu = 3;
        assert!(s.validate_assignment(&a).is_err());
        a.resources.cpu = 1;
        a.resources.disk_gi_b = 2; // below the native headless minimum
        assert!(s.validate_assignment(&a).is_err());
        a.resources.disk_gi_b = 4;
        a.image.digest = "sha256:wrong".into();
        assert!(s.validate_assignment(&a).is_err());
        a.image = c.inventory[0].image.clone();
        a.claim_id = uuid::Uuid::nil();
        assert!(s.check_identity(&a).is_err());
        let link = c.state.join("linked.raw");
        symlink(&c.inventory[0].path, &link).unwrap();
        assert!(hash_file(&link).is_err());
        let mut bad = c.clone();
        bad.helper_sha256 = "wrong".into();
        assert!(Satellite::open(bad).is_err());
        let mut nested = c.clone();
        nested.identity = c.state.join("identity");
        assert!(validate_local(&nested).is_err());
        validate_local(&c).unwrap();
        std::fs::set_permissions(&c.inventory[0].path, std::fs::Permissions::from_mode(0o600))
            .unwrap();
        assert!(validate_local(&c).is_err());
        assert!(Satellite::open(c).is_err());
    }
    #[test]
    fn declined_assignment_releases_without_any_local_effect() {
        let (_tmp, c) = fixture();
        let mut s = reopen_after_workers(c.clone());
        let mut a = assignment(&c, s.state.claim_id);
        a.image.digest = "sha256:".to_string() + &"0".repeat(64);
        let mut w = wire(a);
        assert_eq!(
            s.run_once(&mut w).unwrap_err(),
            "assignment image not installed; declined"
        );
        assert!(s.state.released && !s.state.launch_intent);
        assert!(!c.state.join("workspace").exists());
        let (_, r) = w.requests.last().unwrap();
        assert_eq!(r["receipt"]["failure"], "provisioning");
        assert_eq!(r["receipt"]["cleanup"], "complete");
        // A released journal starts a fresh claim identity.
        let old = s.state.claim_id;
        w.claim_null = true;
        s.run_once(&mut w).unwrap();
        assert_ne!(s.state.claim_id, old);
        assert!(s.state.assignment.is_none());
    }
    #[test]
    fn existing_workspace_cannot_be_declined() {
        let (_tmp, c) = fixture();
        let mut s = seeded(&c);
        s.state.deadline = 0.0;
        s.save().unwrap();
        s.dir.workspace().unwrap();
        let mut w = wire(s.assignment().unwrap().clone());
        assert_eq!(
            s.run_once(&mut w).unwrap_err(),
            "unreconciled workspace; hold"
        );
        assert!(w.requests.is_empty() && !s.state.cleaned);
    }
    // Stop proof depends on the host lsof; the satellite's supported host is macOS.
    #[cfg(target_os = "macos")]
    #[test]
    fn fake_subprocess_prepare_clock_run_and_stop_cleanup() {
        fake_lifecycle(false);
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn fake_subprocess_disconnect_past_deadline_stops_then_recovers_cleanup() {
        fake_lifecycle(true);
    }
    #[cfg(target_os = "macos")]
    fn fake_lifecycle(disconnected: bool) {
        let (_tmp, c) = fixture_with(|m| {
            let m = m.display();
            format!(
                "#!/bin/sh\ncase \"$1\" in\nlease-clock) printf '%s' '{}' ;;\nprepare) cat >/dev/null; mkdir -m 700 -p '{m}'; printf x >'{m}/disk.img' ;;\nrun) while [ ! -f '{m}/power-off.request' ]; do sleep 0.01; done ;;\ninspect) printf '%s' '{{\"locked\":false}}' ;;\nesac\n",
                clock_json()
            )
        });
        let mut s = seeded(&c);
        let mut w = wire(s.assignment().unwrap().clone());
        w.cancel = !disconnected;
        w.lose = disconnected;
        if disconnected {
            s.state.deadline = clock::now().as_secs_f64() + 2.0;
            s.save().unwrap();
        }
        let result = s.run_once(&mut w);
        if disconnected {
            assert!(result.is_err());
            assert!(s.state.fenced && s.state.stopped);
            assert!(!s.state.cleaned && !s.state.released);
            assert!(c.state.join("workspace").exists());
            // Durable stop proof lets recovery finish once the controller is reachable.
            drop(s);
            let mut s = reopen_after_workers(c.clone());
            w.lose = false;
            s.run_once(&mut w).unwrap();
            assert!(s.state.cleaned && s.state.released);
        } else {
            result.unwrap();
            assert!(s.state.stopped && s.state.cleaned && s.state.released);
        }
        assert!(!c.state.join("workspace").exists());
        for (_, r) in &w.requests {
            if let Some(receipt) = r.get("receipt") {
                assert_eq!(
                    receipt["ready"],
                    json!({"command":false,"pty":false,"files":false})
                );
            }
        }
    }
    #[test]
    fn cleanup_report_reply_loss_restarts_without_runtime_or_storage() {
        let (_tmp, c) = fixture();
        let mut s = seeded(&c);
        s.state.launch_intent = true;
        s.state.fenced = true;
        s.state.prepared = true;
        s.state.stopped = true;
        s.state.cleaning = true;
        s.state.cleaned = true;
        s.state.terminal = true;
        s.save().unwrap();
        let mut w = wire(s.assignment().unwrap().clone());
        w.cancel = true;
        w.lose = true;
        assert!(s.run_once(&mut w).is_err());
        let pending = w.requests[0].clone();
        drop(s);
        let mut s = reopen_after_workers(c);
        w.lose = false;
        s.run_once(&mut w).unwrap();
        assert_eq!(pending, w.requests[1]);
        assert!(s.state.released);
    }
    #[test]
    fn interrupted_deletion_resumes_only_after_durable_intent() {
        let (_tmp, c) = fixture();
        let mut s = seeded(&c);
        s.state.launch_intent = true;
        s.state.fenced = true;
        s.state.stopped = true;
        s.state.terminal = true;
        s.state.cleaning = true;
        s.save().unwrap();
        // The workspace was fully removed before the crash recorded completion.
        let mut w = wire(s.assignment().unwrap().clone());
        w.cancel = true;
        s.run_once(&mut w).unwrap();
        assert!(s.state.cleaned && s.state.released);
    }
    #[test]
    fn held_runtime_lock_cannot_prove_stop() {
        let (_tmp, c) = fixture_with(|_| "#!/bin/sh\nprintf '%s' '{\"locked\":true}'\n".into());
        let s = seeded(&c);
        std::fs::create_dir_all(s.machine().unwrap()).unwrap();
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        child.wait().unwrap();
        assert!(!s.prove_stopped(Some(&mut child)).unwrap());
        assert!(!s.state.cleaned);
    }
    #[test]
    fn cleanup_never_follows_a_symlink_into_unrelated_storage() {
        let (tmp, c) = fixture();
        let s = reopen_after_workers(c.clone());
        s.dir.workspace().unwrap();
        let other = tmp.path().join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("keep"), b"retained").unwrap();
        symlink(&other, c.state.join("workspace/alias")).unwrap();
        s.dir.cleanup_workspace(false).unwrap();
        assert_eq!(std::fs::read(other.join("keep")).unwrap(), b"retained");
        // Without durable deletion intent, an absent workspace is not cleanup evidence.
        assert!(s.dir.cleanup_workspace(false).is_err());
    }
    #[test]
    fn disconnect_cannot_extend_deadline_or_assert_cleanup() {
        let (_tmp, c) = fixture();
        let mut s = seeded(&c);
        let mut w = wire(s.assignment().unwrap().clone());
        w.lose = true;
        let old = s.state.deadline;
        assert!(s.report(&mut w).is_err());
        assert_eq!(s.state.deadline, old);
        assert!(!s.state.cleaned && !s.state.stopped);
    }
}

pub mod egress;
pub mod native_egress;
